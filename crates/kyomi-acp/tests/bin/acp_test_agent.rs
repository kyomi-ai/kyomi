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
//! - `ACP_TEST_PROMPT_AUTH_REQUIRED`: when set, `session/new` succeeds and
//!   `session/prompt` and `session/set_config_option` fail with `auth_required`
//!   until `authenticate` has been called.
//! - `ACP_TEST_TERMINAL_AUTH`: when set, the one sign-in method offered is a
//!   terminal one instead.
//! - `ACP_TEST_SIGNED_IN_FILE`: a process that finds this file when it starts is
//!   signed in. Creating it later does not sign a running process in.
//! - `ACP_TEST_AUTH_DELAY_MS`: how long `authenticate` waits before answering.
//! - `ACP_TEST_AUTH_STATUS`: `unauthenticated` or `authenticated` — advertises
//!   `auth.status`, answers `auth/status` with that state and lists the
//!   sign-in method in `initialize` while `session/new` still succeeds.
//! - `ACP_TEST_RECORD_DIR`: a directory the agent writes `initialize.json` and
//!   `session_new.json` to (the requests it received), so a test can check what the
//!   client sent.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    AgentAuthCapabilities, AgentCapabilities, AuthMethod, AuthMethodAgent, AuthMethodTerminal, AuthState,
    AuthStatusCapabilities, AuthStatusRequest, AuthStatusResponse, AuthenticateRequest,
    AuthenticateResponse,
    CancelNotification, ConfigOptionUpdate, ContentBlock, ContentChunk, Implementation,
    InitializeRequest, InitializeResponse, McpServer, NewSessionRequest, NewSessionResponse,
    PermissionOption, PermissionOptionKind, Plan, PlanEntry, PlanEntryPriority,
    SessionConfigOption, SessionConfigOptionCategory, SessionConfigSelectGroup,
    SessionConfigSelectOption, SessionConfigSelectOptions, SetSessionConfigOptionRequest,
    SetSessionConfigOptionResponse,
    PlanEntryStatus, PromptRequest, PromptResponse, ReadTextFileRequest,
    RequestPermissionOutcome, RequestPermissionRequest, SessionId, SessionInfoUpdate,
    SessionNotification, SessionUpdate, StopReason, TextContent, ToolCall, ToolCallContent,
    ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields, ToolKind,
};
use agent_client_protocol::{Agent, ByteStreams, Client, Error, ErrorCode, UntypedMessage};
use serde::Deserialize;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::Notify;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

const AUTH_METHOD: &str = "test-login";

/// One thing the agent does during a turn.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Step {
    /// An `agent_message_chunk`.
    Chunk { text: String },
    /// Walks a step without sending anything, keeping the turn running.
    Delay { ms: u64 },
    /// An `agent_thought_chunk`.
    Thought { text: String },
    /// A new `tool_call`, pending.
    ToolCall { id: String, title: String },
    /// A `tool_call_update` giving the call a status (`in_progress`, `completed`, `failed`).
    ToolUpdate { id: String, status: String },
    /// A `plan` with the given entries, all pending.
    Plan { entries: Vec<String> },
    /// Sends a `session/request_permission` without waiting for its answer and
    /// continues the turn (used to prove a turn ending with a pending request
    /// resolves it). The spawned task records the eventual answer.
    SendPermission {
        tool: String,
        options: Vec<(String, String, String)>,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        kind: Option<String>,
        #[serde(default)]
        raw_input: Option<serde_json::Value>,
        #[serde(default)]
        content: Option<Vec<ToolCallContent>>,
    },
    /// A `session/request_permission` with the options `(id, name, kind)`. Waits for the
    /// answer and then says what it was in a chunk: `permission:selected:<id>` or
    /// `permission:cancelled`. Optional `title`, `kind`, `raw_input` and ACP `content`
    /// fill the tool call; `crash_after_ms` exits the agent (`crash_code`, `crash_stderr`)
    /// while the request is still pending.
    Permission {
        tool: String,
        options: Vec<(String, String, String)>,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        kind: Option<String>,
        #[serde(default)]
        raw_input: Option<serde_json::Value>,
        #[serde(default)]
        content: Option<Vec<ToolCallContent>>,
        #[serde(default)]
        cancel_first: bool,
        #[serde(default)]
        crash_after_ms: Option<u64>,
        #[serde(default)]
        crash_code: Option<i32>,
        #[serde(default)]
        crash_stderr: Option<String>,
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
    /// Answers `session/prompt` with a JSON-RPC error carrying `message`.
    PromptError { message: String },
    /// Announces a session title through `session_info_update`.
    Title { title: String },
    /// Calls a Kyomi MCP tool through the stdio bridge given in `session/new`.
    McpCall { tool: String, args: serde_json::Value },
    /// Says the model and effort the session has in a chunk:
    /// `options:<model>:<effort>`, with `-` for one the agent does not offer.
    SayOptions,
    /// The agent changes its own model or effort and sends `config_option_update`.
    ChangeOptions {
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        effort: Option<String>,
    },
}

/// `ACP_TEST_OPTIONS`: the model and effort options the agent offers. The first model
/// and its first effort are what a new session starts with. A `mode` option is always
/// offered beside them, which the client must leave alone.
#[derive(Debug, Default, Deserialize)]
struct OptionsScript {
    /// Empty: no `model` option.
    #[serde(default)]
    models: Vec<ModelScript>,
    /// The effort levels when there is no model option. Empty: no effort option.
    #[serde(default)]
    efforts: Vec<String>,
    /// Values `session/set_config_option` refuses.
    #[serde(default)]
    rejected: Vec<String>,
    /// Keeps the effort on a model change when the new model has it; otherwise the
    /// new model's first level is taken.
    #[serde(default)]
    keep_effort: bool,
    /// How long `session/set_config_option` takes to answer.
    #[serde(default)]
    set_delay_ms: u64,
}

#[derive(Debug, Deserialize)]
struct ModelScript {
    value: String,
    name: String,
    /// Models with a group name are listed under it (the whole list is then grouped).
    #[serde(default)]
    group: Option<String>,
    /// Empty: this model has no effort option.
    #[serde(default)]
    efforts: Vec<String>,
    /// Sent as `agent_message_chunk`s, outside any turn, when this model is chosen.
    #[serde(default)]
    notice: Vec<String>,
}

#[derive(Debug, Default, Clone)]
struct CurrentOptions {
    model: Option<String>,
    effort: Option<String>,
}

impl OptionsScript {
    fn efforts_of(&self, model: Option<&str>) -> &[String] {
        self.models
            .iter()
            .find(|offered| Some(offered.value.as_str()) == model)
            .map_or(&self.efforts, |offered| &offered.efforts)
    }

    fn initial(&self) -> CurrentOptions {
        let model = self.models.first().map(|model| model.value.clone());
        let effort = self.efforts_of(model.as_deref()).first().cloned();
        CurrentOptions { model, effort }
    }

    fn set_model(&self, current: &mut CurrentOptions, model: &str) {
        current.model = Some(model.to_string());
        let efforts = self.efforts_of(Some(model));
        let kept = current
            .effort
            .take()
            .filter(|effort| self.keep_effort && efforts.contains(effort));
        current.effort = kept.or_else(|| efforts.first().cloned());
    }

    fn config_options(&self, current: &CurrentOptions) -> Vec<SessionConfigOption> {
        let mut options = vec![
            SessionConfigOption::select(
                "the-mode",
                "Mode",
                "build",
                vec![SessionConfigSelectOption::new("build", "Build")],
            )
            .category(SessionConfigOptionCategory::Mode),
        ];
        if let Some(model) = &current.model {
            let offered = |model: &ModelScript| {
                SessionConfigSelectOption::new(model.value.clone(), model.name.clone())
            };
            let mut groups: Vec<(&str, Vec<SessionConfigSelectOption>)> = Vec::new();
            for entry in &self.models {
                let Some(group) = entry.group.as_deref() else {
                    continue;
                };
                match groups.iter_mut().find(|(name, _)| *name == group) {
                    Some((_, values)) => values.push(offered(entry)),
                    None => groups.push((group, vec![offered(entry)])),
                }
            }
            let values: SessionConfigSelectOptions = if groups.is_empty() {
                self.models.iter().map(offered).collect::<Vec<_>>().into()
            } else {
                groups
                    .into_iter()
                    .map(|(name, values)| {
                        SessionConfigSelectGroup::new(name.to_string(), name, values)
                    })
                    .collect::<Vec<_>>()
                    .into()
            };
            options.push(
                SessionConfigOption::select("the-model", "Model", model.clone(), values)
                    .category(SessionConfigOptionCategory::Model),
            );
        }
        if let Some(effort) = &current.effort {
            let values: Vec<_> = self
                .efforts_of(current.model.as_deref())
                .iter()
                .map(|level| SessionConfigSelectOption::new(level.clone(), title_case(level)))
                .collect();
            options.push(
                SessionConfigOption::select("the-effort", "Effort", effort.clone(), values)
                    .category(SessionConfigOptionCategory::ThoughtLevel),
            );
        }
        options
    }
}

fn title_case(word: &str) -> String {
    let mut letters = word.chars();
    letters
        .next()
        .map(|first| first.to_uppercase().chain(letters).collect())
        .unwrap_or_default()
}

struct State {
    script: Vec<Step>,
    protocol_version: u16,
    auth_required: bool,
    prompt_auth_required: bool,
    terminal_auth: bool,
    auth_status: Option<AuthState>,
    auth_delay: Duration,
    authenticated: AtomicBool,
    record_dir: Option<PathBuf>,
    cancelled: Notify,
    start_delay: Duration,
    mcp_servers: Mutex<Vec<McpServer>>,
    options: Option<OptionsScript>,
    current: Mutex<CurrentOptions>,
}

impl State {
    fn from_env() -> Self {
        let script = kyomi_core::env_vars::var(kyomi_core::env_name!("ACP_TEST_SCRIPT"))
            .map(|raw| serde_json::from_str(&raw).expect("ACP_TEST_SCRIPT is a JSON array of steps"))
            .unwrap_or_default();
        let start_delay = kyomi_core::env_vars::var(kyomi_core::env_name!(
            "ACP_TEST_START_DELAY_MS"
        ))
        .map(|raw| Duration::from_millis(raw.parse().expect("ACP_TEST_START_DELAY_MS is a number")))
        .unwrap_or(Duration::ZERO);
        let auth_delay = kyomi_core::env_vars::var(kyomi_core::env_name!(
            "ACP_TEST_AUTH_DELAY_MS"
        ))
        .map(|raw| Duration::from_millis(raw.parse().expect("ACP_TEST_AUTH_DELAY_MS is a number")))
        .unwrap_or(Duration::ZERO);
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
            prompt_auth_required: kyomi_core::env_vars::var_os(kyomi_core::env_name!(
                "ACP_TEST_PROMPT_AUTH_REQUIRED"
            ))
            .is_some(),
            auth_status: kyomi_core::env_vars::var(kyomi_core::env_name!("ACP_TEST_AUTH_STATUS"))
                .ok()
                .map(|state| match state.as_str() {
                    "unauthenticated" => AuthState::Unauthenticated,
                    "authenticated" => AuthState::Authenticated,
                    other => panic!("unknown ACP_TEST_AUTH_STATUS: {other}"),
                }),
            auth_delay,
            terminal_auth: kyomi_core::env_vars::var_os(kyomi_core::env_name!(
                "ACP_TEST_TERMINAL_AUTH"
            ))
            .is_some(),
            authenticated: AtomicBool::new(
                kyomi_core::env_vars::var_os(kyomi_core::env_name!("ACP_TEST_SIGNED_IN_FILE"))
                    .is_some_and(|path| PathBuf::from(path).exists()),
            ),
            record_dir: kyomi_core::env_vars::var_os(kyomi_core::env_name!(
                "ACP_TEST_RECORD_DIR"
            ))
            .map(PathBuf::from),
            cancelled: Notify::new(),
            start_delay,
            mcp_servers: Mutex::new(Vec::new()),
            options: kyomi_core::env_vars::var(kyomi_core::env_name!("ACP_TEST_OPTIONS"))
                .ok()
                .map(|raw| serde_json::from_str(&raw).expect("ACP_TEST_OPTIONS is an object")),
            current: Mutex::new(CurrentOptions::default()),
        }
    }

    fn record(&self, name: &str, request: &impl serde::Serialize) {
        if let Some(dir) = &self.record_dir {
            let json = serde_json::to_string(request).expect("serialize request");
            std::fs::write(dir.join(name), json).expect("write the recorded request");
        }
    }

    fn record_startup(&self) {
        if let Some(dir) = &self.record_dir {
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join("startups.log"))
                .expect("open startups log");
            writeln!(file, "{}", std::process::id()).expect("record startup");
        }
    }

    /// The whole option list as the session has it, or none without `ACP_TEST_OPTIONS`.
    fn config_options(&self) -> Option<Vec<SessionConfigOption>> {
        let current = self.current.lock().expect("options lock").clone();
        self.options
            .as_ref()
            .map(|script| script.config_options(&current))
    }

    /// Whether a session that opened still refuses to work until a sign-in.
    fn signed_out(&self) -> bool {
        self.prompt_auth_required && !self.authenticated.load(Ordering::SeqCst)
    }

    fn record_line(&self, name: &str, line: &serde_json::Value) {
        if let Some(dir) = &self.record_dir {
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join(name))
                .expect("open the record log");
            writeln!(file, "{line}").expect("record a line");
        }
    }

    fn record_permission_answer(&self, tool: &str, option_id: Option<&str>) {
        if let Some(dir) = &self.record_dir {
            use std::io::Write;
            let line = match option_id {
                Some(id) => serde_json::json!({
                    "tool": tool,
                    "outcome": "selected",
                    "option_id": id,
                }),
                None => serde_json::json!({"tool": tool, "outcome": "cancelled"}),
            };
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join("permissions.log"))
                .expect("open permissions log");
            writeln!(file, "{line}").expect("record permission answer");
        }
    }
}

async fn call_mcp_tool(
    stdio: &agent_client_protocol::v1::schema::McpServerStdio,
    tool: &str,
    args: &serde_json::Value,
) -> Result<String, String> {
    let mut command = tokio::process::Command::new(&stdio.command);
    command
        .args(&stdio.args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    for var in &stdio.env {
        command.env(&var.name, &var.value);
    }
    let mut child = command.spawn().map_err(|e| format!("spawn: {e}"))?;
    let mut stdin = child.stdin.take().ok_or("no stdin")?;
    let stdout = child.stdout.take().ok_or("no stdout")?;
    let mut lines = BufReader::new(stdout).lines();

    let initialize = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "acp-test-agent", "version": "0.0.0"}}
    });
    stdin
        .write_all(format!("{initialize}\n").as_bytes())
        .await
        .map_err(|e| format!("write initialize: {e}"))?;
    let _ = lines
        .next_line()
        .await
        .map_err(|e| format!("read initialize: {e}"))?
        .ok_or("bridge closed after initialize")?;
    stdin
        .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
        .await
        .map_err(|e| format!("write initialized: {e}"))?;
    let call = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {"name": tool, "arguments": args}
    });
    stdin
        .write_all(format!("{call}\n").as_bytes())
        .await
        .map_err(|e| format!("write tools/call: {e}"))?;
    let response = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
        .await
        .map_err(|_| "tools/call timed out".to_string())?
        .map_err(|e| format!("read tools/call: {e}"))?
        .ok_or("bridge closed after tools/call")?;
    drop(stdin);
    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
    let value: serde_json::Value =
        serde_json::from_str(&response).map_err(|e| format!("parse: {e}"))?;
    if let Some(error) = value.get("error") {
        return Err(format!("json-rpc error {error}"));
    }
    let result = &value["result"];
    if result.get("isError").and_then(|v| v.as_bool()) == Some(true) {
        return Err(format!("tool error {result}"));
    }
    Ok(result["content"][0]["text"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| result.to_string()))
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

fn permission_tool_kind(name: &str) -> ToolKind {
    match name {
        "read" => ToolKind::Read,
        "edit" => ToolKind::Edit,
        "delete" => ToolKind::Delete,
        "move" => ToolKind::Move,
        "search" => ToolKind::Search,
        "execute" => ToolKind::Execute,
        "think" => ToolKind::Think,
        "fetch" => ToolKind::Fetch,
        "switch_mode" => ToolKind::SwitchMode,
        other => panic!("unknown tool kind {other}"),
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
            Step::Delay { ms } => tokio::time::sleep(std::time::Duration::from_millis(*ms)).await,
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
            Step::SendPermission {
                tool,
                options,
                title,
                kind,
                raw_input,
                content,
            } => {
                let options = options
                    .iter()
                    .map(|(id, name, kind)| {
                        PermissionOption::new(id.clone(), name.clone(), permission_kind(kind))
                    })
                    .collect();
                let mut fields = ToolCallUpdateFields::new();
                if let Some(title) = title {
                    fields = fields.title(title.clone());
                }
                if let Some(kind) = kind {
                    fields = fields.kind(permission_tool_kind(kind));
                }
                if let Some(raw_input) = raw_input {
                    fields = fields.raw_input(raw_input.clone());
                }
                if let Some(content) = content {
                    fields = fields.content(content.clone());
                }
                let request = RequestPermissionRequest::new(
                    session_id.clone(),
                    ToolCallUpdate::new(tool.clone(), fields),
                    options,
                );
                let task_connection = connection.clone();
                let _ = connection.spawn(async move {
                    task_connection
                        .send_request(request)
                        .block_task()
                        .await
                        .map(|_| ())
                });
            }
            Step::Permission {
                tool,
                options,
                title,
                kind,
                raw_input,
                content,
                cancel_first,
                crash_after_ms,
                crash_code,
                crash_stderr,
            } => {
                let options = options
                    .iter()
                    .map(|(id, name, kind)| {
                        PermissionOption::new(id.clone(), name.clone(), permission_kind(kind))
                    })
                    .collect();
                let mut fields = ToolCallUpdateFields::new();
                if let Some(title) = title {
                    fields = fields.title(title.clone());
                }
                if let Some(kind) = kind {
                    fields = fields.kind(permission_tool_kind(kind));
                }
                if let Some(raw_input) = raw_input {
                    fields = fields.raw_input(raw_input.clone());
                }
                if let Some(content) = content {
                    fields = fields.content(content.clone());
                }
                let request = RequestPermissionRequest::new(
                    session_id.clone(),
                    ToolCallUpdate::new(tool.clone(), fields),
                    options,
                );
                let response = if *cancel_first {
                    // Answers session/cancel by ending the turn while the
                    // permission request is still outstanding.
                    tokio::select! {
                        result = connection.send_request(request).block_task() => result?,
                        _ = state.cancelled.notified() => return Ok(StopReason::Cancelled),
                    }
                } else if let Some(ms) = crash_after_ms {
                    match tokio::time::timeout(
                        Duration::from_millis(*ms),
                        connection.send_request(request).block_task(),
                    )
                    .await
                    {
                        Ok(result) => result?,
                        Err(_) => {
                            if let Some(stderr) = crash_stderr {
                                eprintln!("{stderr}");
                            }
                            std::process::exit(crash_code.unwrap_or(1));
                        }
                    }
                } else {
                    connection.send_request(request).block_task().await?
                };
                let selected_id = match &response.outcome {
                    RequestPermissionOutcome::Selected(selected) => {
                        Some(selected.option_id.0.to_string())
                    }
                    _ => None,
                };
                state.record_permission_answer(tool, selected_id.as_deref());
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
            Step::PromptError { message } => {
                return Err(Error::new(ErrorCode::INTERNAL_ERROR, message.clone()));
            }
            Step::Title { title } => update(SessionUpdate::SessionInfoUpdate(
                SessionInfoUpdate::new().title(title.clone()),
            ))?,
            Step::McpCall { tool, args } => {
                let server = state
                    .mcp_servers
                    .lock()
                    .expect("mcp servers lock")
                    .iter()
                    .find_map(|server| match server {
                        McpServer::Stdio(stdio) => Some(stdio.clone()),
                        _ => None,
                    });
                let said = match server {
                    Some(stdio) => match call_mcp_tool(&stdio, tool, args).await {
                        Ok(text) => format!("mcp:{text}"),
                        Err(error) => format!("mcp-error:{error}"),
                    },
                    None => "mcp-error:no stdio server in session/new".to_string(),
                };
                update(SessionUpdate::AgentMessageChunk(text_chunk(said)))?;
            }
            Step::SayOptions => {
                let current = state.current.lock().expect("options lock").clone();
                update(SessionUpdate::AgentMessageChunk(text_chunk(format!(
                    "options:{}:{}",
                    current.model.as_deref().unwrap_or("-"),
                    current.effort.as_deref().unwrap_or("-"),
                ))))?;
            }
            Step::ChangeOptions { model, effort } => {
                let script = state
                    .options
                    .as_ref()
                    .expect("change_options needs ACP_TEST_OPTIONS");
                let options = {
                    let mut current = state.current.lock().expect("options lock");
                    if let Some(model) = model {
                        script.set_model(&mut current, model);
                    }
                    if let Some(effort) = effort {
                        current.effort = Some(effort.clone());
                    }
                    script.config_options(&current)
                };
                update(SessionUpdate::ConfigOptionUpdate(ConfigOptionUpdate::new(options)))?;
            }
        }
    }
    Ok(StopReason::EndTurn)
}

/// Answers `session/set_config_option`, after the notice a chosen model sends.
fn set_config_option(
    state: &State,
    connection: &ConnectionTo<Client>,
    request: &SetSessionConfigOptionRequest,
) -> Result<SetSessionConfigOptionResponse, Error> {
    let script = state.options.as_ref().ok_or_else(Error::method_not_found)?;
    let config_id = request.config_id.0.as_ref();
    let value = request
        .value
        .as_value_id()
        .ok_or_else(Error::invalid_params)?
        .0
        .to_string();
    if script.rejected.contains(&value) {
        return Err(Error::new(
            ErrorCode::INVALID_PARAMS,
            format!("{value} is not available"),
        ));
    }
    let (options, notice) = {
        let mut current = state.current.lock().expect("options lock");
        let mut notice = Vec::new();
        match config_id {
            "the-model" => {
                let model = script
                    .models
                    .iter()
                    .find(|model| model.value == value)
                    .ok_or_else(Error::invalid_params)?;
                script.set_model(&mut current, &value);
                notice = model.notice.clone();
            }
            "the-effort" => {
                if !script.efforts_of(current.model.as_deref()).contains(&value) {
                    return Err(Error::invalid_params());
                }
                current.effort = Some(value);
            }
            _ => return Err(Error::invalid_params()),
        }
        (script.config_options(&current), notice)
    };
    for chunk in notice {
        connection.send_notification(SessionNotification::new(
            request.session_id.clone(),
            SessionUpdate::AgentMessageChunk(text_chunk(chunk)),
        ))?;
    }
    Ok(SetSessionConfigOptionResponse::new(options))
}

fn dump_env_if_requested() {
    #[cfg(unix)]
    if let Some(path) = kyomi_core::env_vars::var_os(kyomi_core::env_name!("ACP_TEST_ENV_DUMP")) {
        let output = std::process::Command::new("/usr/bin/env")
            .output()
            .expect("/usr/bin/env runs");
        std::fs::write(path, output.stdout).expect("write environment dump");
    }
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

/// An agent that exits the instant it has written its final prompt response,
/// with the response already in the pipe. Used to test the host noticing a
/// process exit while the turn's final response is still being processed.
fn answer_raw_and_exit_after_response(state: &State) {
    use std::io::{BufRead, Write};
    let mut session_id = String::new();
    let stdin = std::io::stdin();
    let mut lines = stdin.lock().lines();
    while let Some(Ok(line)) = lines.next() {
        let Ok(request) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        let Some(id) = request.get("id").cloned() else {
            continue;
        };
        let method = request["method"].as_str().unwrap_or("");
        let result = match method {
            "initialize" => {
                state.record("initialize.json", &request["params"]);
                serde_json::json!({
                    "protocolVersion": 1,
                    "agentCapabilities": {},
                    "authMethods": [],
                    "agentInfo": {"name": "acp-test-agent", "version": "0.0.0"}
                })
            }
            "session/new" => {
                state.record("session_new.json", &request["params"]);
                session_id = "raw-test-session".to_string();
                serde_json::json!({"sessionId": session_id})
            }
            "authenticate" => serde_json::json!({}),
            "session/prompt" => {
                let notification = serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "sessionId": session_id,
                        "update": {
                            "sessionUpdate": "agent_message_chunk",
                            "content": {"type": "text", "text": "answer"}
                        }
                    }
                });
                let response = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {"stopReason": "end_turn"}
                });
                let mut stdout = std::io::stdout().lock();
                writeln!(stdout, "{notification}").expect("write notification");
                writeln!(stdout, "{response}").expect("write response");
                stdout.flush().expect("flush");
                std::process::exit(0);
            }
            _ => continue,
        };
        let response = serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result});
        let mut stdout = std::io::stdout().lock();
        if writeln!(stdout, "{response}").is_err() || stdout.flush().is_err() {
            return;
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    let state = Arc::new(State::from_env());
    state.record_startup();
    dump_env_if_requested();
    if kyomi_core::env_vars::var_os(kyomi_core::env_name!(
        "ACP_TEST_EXIT_AFTER_RESPONSE"
    ))
    .is_some()
    {
        answer_raw_and_exit_after_response(&state);
        return Ok(());
    }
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
    let auth_status_state = state.clone();
    let set_option_state = state.clone();

    Agent
        .v1()
        .name("acp-test-agent")
        .on_receive_request(
            async move |request: InitializeRequest, responder, _connection| {
                initialize_state.record("initialize.json", &request);
                if !initialize_state.start_delay.is_zero() {
                    tokio::time::sleep(initialize_state.start_delay).await;
                }
                let mut capabilities = AgentCapabilities::new();
                if initialize_state.auth_status.is_some() {
                    capabilities = capabilities.auth(
                        AgentAuthCapabilities::new()
                            .status(AuthStatusCapabilities::new()),
                    );
                }
                let mut response = InitializeResponse::new(ProtocolVersion::from(
                    initialize_state.protocol_version,
                ))
                .agent_capabilities(capabilities)
                .agent_info(Implementation::new("acp-test-agent", "0.0.0"));
                if initialize_state.auth_required
                    || initialize_state.prompt_auth_required
                    || initialize_state.auth_status.is_some()
                {
                    let method = if initialize_state.terminal_auth {
                        AuthMethod::Terminal(
                            AuthMethodTerminal::new(AUTH_METHOD, "Test terminal login")
                                .args(vec!["login".to_string()]),
                        )
                    } else {
                        AuthMethod::Agent(AuthMethodAgent::new(AUTH_METHOD, "Test login"))
                    };
                    response = response.auth_methods(vec![method]);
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
                *new_session_state
                    .mcp_servers
                    .lock()
                    .expect("mcp servers lock") = request.mcp_servers.clone();
                let n = sessions.fetch_add(1, Ordering::SeqCst);
                if let Some(script) = &new_session_state.options {
                    *new_session_state.current.lock().expect("options lock") = script.initial();
                }
                responder.respond(
                    NewSessionResponse::new(format!("test-session-{n}"))
                        .config_options(new_session_state.config_options()),
                )
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: SetSessionConfigOptionRequest, responder, connection| {
                // On its own task, so that a slow answer does not stop the dispatch loop.
                let state = set_option_state.clone();
                let task_connection = connection.clone();
                connection.spawn(async move {
                    // Recorded when asked, so a test can act while the answer is pending.
                    state.record_line(
                        "set_options.log",
                        &serde_json::json!({
                            "config_id": request.config_id.0.as_ref(),
                            "value": request.value.as_value_id().map(|value| value.0.as_ref()),
                        }),
                    );
                    let delay = state.options.as_ref().map_or(0, |script| script.set_delay_ms);
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                    if state.signed_out() {
                        return responder.respond_with_error(Error::auth_required());
                    }
                    match set_config_option(&state, &task_connection, &request) {
                        Ok(response) => responder.respond(response),
                        Err(error) => responder.respond_with_error(error),
                    }
                })
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: AuthenticateRequest, responder, _connection| {
                if request.method_id.0.as_ref() != AUTH_METHOD {
                    return responder.respond_with_error(Error::invalid_params());
                }
                if !authenticate_state.auth_delay.is_zero() {
                    tokio::time::sleep(authenticate_state.auth_delay).await;
                }
                authenticate_state.authenticated.store(true, Ordering::SeqCst);
                responder.respond(AuthenticateResponse::new())
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |_request: AuthStatusRequest, responder, _connection| {
                let state = match auth_status_state.auth_status {
                    Some(AuthState::Unauthenticated) => AuthState::Unauthenticated,
                    Some(AuthState::Authenticated) => AuthState::Authenticated,
                    Some(AuthState::NotRequired) => AuthState::NotRequired,
                    Some(AuthState::Unknown) => AuthState::Unknown,
                    _ => AuthState::NotRequired,
                };
                responder.respond(AuthStatusResponse::new(state))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: PromptRequest, responder, connection| {
                // The turn runs on its own task so that the dispatch loop keeps reading
                // (a `session/cancel` and the client's answers arrive through it).
                prompt_state.record("prompt.json", &request);
                if prompt_state.signed_out() {
                    return responder.respond_with_error(Error::auth_required());
                }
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
