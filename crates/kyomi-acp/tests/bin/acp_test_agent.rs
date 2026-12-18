// SPDX-License-Identifier: AGPL-3.0-or-later

//! A real ACP agent over stdio, for the integration tests (design §11).
//!
//! It is built on the SDK's `Agent.v1()` role, so every exchange except the
//! protocol-version mismatch (which the SDK's agent role cannot produce and the test
//! agent writes as raw JSON-RPC) crosses the pipe as a conforming agent sends it.
//! Its behaviour is scripted through its environment:
//!
//! - `ACP_TEST_SCRIPT`: a JSON array of [`Step`]s, run in order on every
//!   `session/prompt`. A turn that runs off the end stops with `end_turn`.
//! - `ACP_TEST_PROTOCOL_VERSION`: the version `initialize` answers with (default 1).
//! - `ACP_TEST_AUTH_REQUIRED`: when set, `session/new` fails with `auth_required`
//!   until `authenticate` has been called with the one method the agent offers.
//! - `ACP_TEST_RECORD_DIR`: a directory the agent writes `initialize.json` and
//!   `session_new.json` to (the requests it received), so a test can check what the
//!   client sent.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    AgentCapabilities, AuthMethod, AuthMethodAgent, AuthenticateRequest, AuthenticateResponse,
    CancelNotification, ContentBlock, ContentChunk, Implementation,
    InitializeRequest, InitializeResponse, NewSessionRequest, NewSessionResponse,
    PermissionOption, PermissionOptionKind, Plan, PlanEntry, PlanEntryPriority,
    PlanEntryStatus, PromptRequest, PromptResponse, ReadTextFileRequest,
    RequestPermissionOutcome, RequestPermissionRequest, SessionId, SessionNotification,
    SessionUpdate, StopReason, TextContent, ToolCall, ToolCallStatus, ToolCallUpdate,
    ToolCallUpdateFields,
};
use agent_client_protocol::{Agent, ByteStreams, Client, Error, UntypedMessage};
use serde::Deserialize;
use tokio::sync::Notify;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

const AUTH_METHOD: &str = "test-login";

/// One thing the agent does during a turn.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Step {
    /// An `agent_message_chunk`.
    Chunk { text: String },
    /// An `agent_thought_chunk`.
    Thought { text: String },
    /// A new `tool_call`, pending.
    ToolCall { id: String, title: String },
    /// A `tool_call_update` giving the call a status (`in_progress`, `completed`, `failed`).
    ToolUpdate { id: String, status: String },
    /// A `plan` with the given entries, all pending.
    Plan { entries: Vec<String> },
    /// A `session/request_permission` with the options `(id, name, kind)`. Waits for the
    /// answer and then says what it was in a chunk: `permission:selected:<id>` or
    /// `permission:cancelled`.
    Permission {
        tool: String,
        options: Vec<(String, String, String)>,
    },
    /// An `fs/read_text_file` request. Says how it went in a chunk: `fs:ok` or
    /// `fs:error:<code>`.
    ReadFile { path: String },
    /// A request with this method and no parameters, for a client method Kyomi does not
    /// advertise. Says how it went in a chunk: `request:ok` or `request:error:<code>`.
    Request { method: String },
    /// Waits for `session/cancel`, says `cancel:received` in a chunk and ends the turn
    /// with `cancelled`.
    WaitCancel,
    /// Never answers and never looks at `session/cancel`.
    Hang,
    /// Writes `stderr` to stderr and exits with `code`, in the middle of the turn.
    Crash { code: i32, stderr: String },
    /// Starts a `sleep` that outlives the agent unless its tree is killed, and says
    /// `grandchild:<pid>` in a chunk.
    SpawnGrandchild,
    /// Ends the turn now with the stop reason (`end_turn`, `max_tokens`,
    /// `max_turn_requests`, `refusal`, `cancelled`).
    Stop { reason: String },
}

struct State {
    script: Vec<Step>,
    protocol_version: u16,
    auth_required: bool,
    authenticated: AtomicBool,
    record_dir: Option<PathBuf>,
    cancelled: Notify,
}

impl State {
    fn from_env() -> Self {
        let script = kyomi_core::env_vars::var(kyomi_core::env_name!("ACP_TEST_SCRIPT"))
            .map(|raw| serde_json::from_str(&raw).expect("ACP_TEST_SCRIPT is a JSON array of steps"))
            .unwrap_or_default();
        Self {
            script,
            protocol_version: kyomi_core::env_vars::var(kyomi_core::env_name!(
                "ACP_TEST_PROTOCOL_VERSION"
            ))
            .map(|v| v.parse().expect("ACP_TEST_PROTOCOL_VERSION is a number"))
            .unwrap_or(1),
            auth_required: kyomi_core::env_vars::var_os(kyomi_core::env_name!(
                "ACP_TEST_AUTH_REQUIRED"
            ))
            .is_some(),
            authenticated: AtomicBool::new(false),
            record_dir: kyomi_core::env_vars::var_os(kyomi_core::env_name!(
                "ACP_TEST_RECORD_DIR"
            ))
            .map(PathBuf::from),
            cancelled: Notify::new(),
        }
    }

    fn record(&self, name: &str, request: &impl serde::Serialize) {
        if let Some(dir) = &self.record_dir {
            let json = serde_json::to_string(request).expect("serialize request");
            std::fs::write(dir.join(name), json).expect("write the recorded request");
        }
    }
}

fn text_chunk(text: impl Into<String>) -> ContentChunk {
    ContentChunk::new(ContentBlock::Text(TextContent::new(text)))
}

fn status(name: &str) -> ToolCallStatus {
    match name {
        "pending" => ToolCallStatus::Pending,
        "in_progress" => ToolCallStatus::InProgress,
        "completed" => ToolCallStatus::Completed,
        "failed" => ToolCallStatus::Failed,
        other => panic!("unknown tool call status {other}"),
    }
}

fn permission_kind(name: &str) -> PermissionOptionKind {
    match name {
        "allow_once" => PermissionOptionKind::AllowOnce,
        "allow_always" => PermissionOptionKind::AllowAlways,
        "reject_once" => PermissionOptionKind::RejectOnce,
        "reject_always" => PermissionOptionKind::RejectAlways,
        other => panic!("unknown permission option kind {other}"),
    }
}

fn stop_reason(name: &str) -> StopReason {
    match name {
        "end_turn" => StopReason::EndTurn,
        "max_tokens" => StopReason::MaxTokens,
        "max_turn_requests" => StopReason::MaxTurnRequests,
        "refusal" => StopReason::Refusal,
        "cancelled" => StopReason::Cancelled,
        other => panic!("unknown stop reason {other}"),
    }
}

/// Runs the script for one turn. `Ok(reason)` is how the turn ended.
async fn run_turn(
    state: &State,
    connection: &ConnectionTo<Client>,
    session_id: &SessionId,
) -> Result<StopReason, Error> {
    let update = |update: SessionUpdate| {
        connection.send_notification(SessionNotification::new(session_id.clone(), update))
    };
    for step in &state.script {
        match step {
            Step::Chunk { text } => update(SessionUpdate::AgentMessageChunk(text_chunk(text)))?,
            Step::Thought { text } => update(SessionUpdate::AgentThoughtChunk(text_chunk(text)))?,
            Step::ToolCall { id, title } => update(SessionUpdate::ToolCall(
                ToolCall::new(id.clone(), title.clone()).status(ToolCallStatus::Pending),
            ))?,
            Step::ToolUpdate { id, status: name } => update(SessionUpdate::ToolCallUpdate(
                ToolCallUpdate::new(id.clone(), ToolCallUpdateFields::new().status(status(name))),
            ))?,
            Step::Plan { entries } => update(SessionUpdate::Plan(Plan::new(
                entries
                    .iter()
                    .map(|content| {
                        PlanEntry::new(
                            content.clone(),
                            PlanEntryPriority::Medium,
                            PlanEntryStatus::Pending,
                        )
                    })
                    .collect(),
            )))?,
            Step::Permission { tool, options } => {
                let options = options
                    .iter()
                    .map(|(id, name, kind)| {
                        PermissionOption::new(id.clone(), name.clone(), permission_kind(kind))
                    })
                    .collect();
                let request = RequestPermissionRequest::new(
                    session_id.clone(),
                    ToolCallUpdate::new(tool.clone(), ToolCallUpdateFields::new()),
                    options,
                );
                let response = connection.send_request(request).block_task().await?;
                let said = match response.outcome {
                    RequestPermissionOutcome::Selected(selected) => {
                        format!("permission:selected:{}", selected.option_id.0)
                    }
                    RequestPermissionOutcome::Cancelled => "permission:cancelled".to_string(),
                    _ => "permission:unknown".to_string(),
                };
                update(SessionUpdate::AgentMessageChunk(text_chunk(said)))?;
            }
            Step::ReadFile { path } => {
                let result = connection
                    .send_request(ReadTextFileRequest::new(session_id.clone(), path.clone()))
                    .block_task()
                    .await;
                let said = match result {
                    Ok(_) => "fs:ok".to_string(),
                    Err(error) => format!("fs:error:{}", i32::from(error.code)),
                };
                update(SessionUpdate::AgentMessageChunk(text_chunk(said)))?;
            }
            Step::Request { method } => {
                let result = connection
                    .send_request(UntypedMessage::new(method, serde_json::json!({}))?)
                    .block_task()
                    .await;
                let said = match result {
                    Ok(_) => "request:ok".to_string(),
                    Err(error) => format!("request:error:{}", i32::from(error.code)),
                };
                update(SessionUpdate::AgentMessageChunk(text_chunk(said)))?;
            }
            Step::WaitCancel => {
                state.cancelled.notified().await;
                update(SessionUpdate::AgentMessageChunk(text_chunk("cancel:received")))?;
                return Ok(StopReason::Cancelled);
            }
            Step::Hang => std::future::pending::<()>().await,
            Step::Crash { code, stderr } => {
                // Let the notifications sent so far leave the outgoing queue.
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                eprintln!("{stderr}");
                std::process::exit(*code);
            }
            Step::SpawnGrandchild => {
                let mut child = std::process::Command::new("sleep")
                    .arg("600")
                    .spawn()
                    .expect("spawn the grandchild");
                let pid = child.id();
                // Reaped if it ever ends, so it is not a zombie of this agent.
                std::thread::spawn(move || child.wait());
                update(SessionUpdate::AgentMessageChunk(text_chunk(format!(
                    "grandchild:{pid}"
                ))))?;
            }
            Step::Stop { reason } => return Ok(stop_reason(reason)),
        }
    }
    Ok(StopReason::EndTurn)
}

/// An agent that answers `initialize` with another protocol version. The SDK's own
/// agent role will not send one, so this peer speaks the one line of JSON-RPC itself.
fn answer_initialize_with_version(version: u16) {
    use std::io::{BufRead, Write};
    let mut line = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut line)
        .expect("read initialize");
    let request: serde_json::Value = serde_json::from_str(&line).expect("initialize JSON");
    let response = serde_json::json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "result": { "protocolVersion": version }
    });
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{response}").expect("write the answer");
    stdout.flush().expect("flush");
    // Stay up like a real agent until the client goes away.
    let _ = std::io::stdin().lock().lines().count();
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    let state = Arc::new(State::from_env());
    if state.protocol_version != 1 {
        answer_initialize_with_version(state.protocol_version);
        return Ok(());
    }
    let sessions = Arc::new(std::sync::atomic::AtomicU32::new(0));

    let initialize_state = state.clone();
    let new_session_state = state.clone();
    let authenticate_state = state.clone();
    let prompt_state = state.clone();
    let cancel_state = state.clone();

    Agent
        .v1()
        .name("acp-test-agent")
        .on_receive_request(
            async move |request: InitializeRequest, responder, _connection| {
                initialize_state.record("initialize.json", &request);
                let mut response = InitializeResponse::new(ProtocolVersion::from(
                    initialize_state.protocol_version,
                ))
                .agent_capabilities(AgentCapabilities::new())
                .agent_info(Implementation::new("acp-test-agent", "0.0.0"));
                if initialize_state.auth_required {
                    response = response.auth_methods(vec![AuthMethod::Agent(AuthMethodAgent::new(
                        AUTH_METHOD,
                        "Test login",
                    ))]);
                }
                responder.respond(response)
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: NewSessionRequest, responder, _connection| {
                new_session_state.record("session_new.json", &request);
                if new_session_state.auth_required
                    && !new_session_state.authenticated.load(Ordering::SeqCst)
                {
                    return responder.respond_with_error(Error::auth_required());
                }
                let n = sessions.fetch_add(1, Ordering::SeqCst);
                responder.respond(NewSessionResponse::new(format!("test-session-{n}")))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: AuthenticateRequest, responder, _connection| {
                if request.method_id.0.as_ref() != AUTH_METHOD {
                    return responder.respond_with_error(Error::invalid_params());
                }
                authenticate_state.authenticated.store(true, Ordering::SeqCst);
                responder.respond(AuthenticateResponse::new())
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: PromptRequest, responder, connection| {
                // The turn runs on its own task so that the dispatch loop keeps reading
                // (a `session/cancel` and the client's answers arrive through it).
                let state = prompt_state.clone();
                let task_connection = connection.clone();
                connection.spawn(async move {
                    match run_turn(&state, &task_connection, &request.session_id).await {
                        Ok(reason) => responder.respond(PromptResponse::new(reason)),
                        Err(error) => responder.respond_with_error(error),
                    }
                })
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            async move |_cancel: CancelNotification, _connection| {
                cancel_state.cancelled.notify_one();
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_to(ByteStreams::new(
            tokio::io::stdout().compat_write(),
            tokio::io::stdin().compat(),
        ))
        .await
}
