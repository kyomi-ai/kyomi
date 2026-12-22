// SPDX-License-Identifier: AGPL-3.0-or-later

//! Drives the real bridge process (KYO-1007).
//!
//! The protocol cases run against a real in-process Kyomi server in personal mode
//! (the server an agent's bridge talks to in the desktop app). The header cases
//! run against a recording stub, because a real server does not expose what the
//! bridge sent.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use kyomi_agent::local_agent::{
    LocalAgentFailure, LocalAgentHost, LocalAgentTurn, LocalAgentTurnResult,
};
use kyomi_types::local_agent::{ChatBackend, LocalAgentErrorKind};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

const TOKEN: &str = "bridge-test-binding";
const WAIT: Duration = Duration::from_secs(20);

struct OneChatHost;

#[async_trait::async_trait]
impl LocalAgentHost for OneChatHost {
    fn resolve_chat_binding(&self, token: &str) -> Option<String> {
        (token == TOKEN).then(|| "bridge-test-chat".to_owned())
    }

    async fn run_turn(
        &self,
        _turn: LocalAgentTurn,
    ) -> Result<LocalAgentTurnResult, LocalAgentFailure> {
        // These tests only exercise the chat binding; no turn is ever run.
        Err(LocalAgentFailure {
            kind: LocalAgentErrorKind::NotConfigured,
            message: "this test host runs no turns".into(),
            agent_name: String::new(),
            thinking_events: Vec::new(),
        })
    }

    fn selected_backend(&self) -> ChatBackend {
        ChatBackend::Kyomi
    }

    async fn settings(&self) -> kyomi_core::Result<kyomi_types::local_agent::LocalAgentSettings> {
        Ok(kyomi_types::local_agent::LocalAgentSettings {
            selected: self.selected_backend(),
            agents: Vec::new(),
            shell_env_error: None,
            selection_explicit: false,
        })
    }

    async fn update_settings(
        &self,
        _update: kyomi_types::local_agent::LocalAgentSettingsUpdate,
    ) -> kyomi_core::Result<()> {
        Ok(())
    }

    async fn check_agent(
        &self,
        _agent_id: &str,
        _recapture_env: bool,
    ) -> kyomi_core::Result<kyomi_types::local_agent::LocalAgentCheckResult> {
        Err(kyomi_core::Error::NotImplemented(
            "test host does not check agents".into(),
        ))
    }

    async fn authenticate_agent(
        &self,
        _agent_id: &str,
        _method_id: &str,
    ) -> kyomi_core::Result<()> {
        Err(kyomi_core::Error::NotImplemented(
            "test host does not authenticate agents".into(),
        ))
    }

    async fn release(
        &self,
        session_id: &str,
        _expected: &kyomi_agent::local_agent::SessionIdentity,
    ) -> kyomi_core::Result<kyomi_agent::local_agent::ReleaseHold> {
        Ok(kyomi_agent::local_agent::ReleaseHold::noop(session_id))
    }

    async fn commit_release(
        &self,
        mut hold: kyomi_agent::local_agent::ReleaseHold,
    ) -> kyomi_core::Result<()> {
        hold.disarm();
        Ok(())
    }

    async fn reopen_for_new_chat(&self, _session_id: &str) {}

    async fn restart(
        &self,
        _session_id: &str,
        _expected: &kyomi_agent::local_agent::SessionIdentity,
    ) -> kyomi_core::Result<()> {
        Ok(())
    }

    async fn authenticate(
        &self,
        _session_id: &str,
        _expected: &kyomi_agent::local_agent::SessionIdentity,
        _method_id: &str,
    ) -> kyomi_core::Result<()> {
        Ok(())
    }

    fn pending_permissions(
        &self,
        _session_id: &str,
    ) -> Vec<kyomi_types::local_agent::PermissionRequestView> {
        Vec::new()
    }

    async fn answer_permission(
        &self,
        _session_id: &str,
        _request_id: &str,
        _option_id: &str,
    ) -> kyomi_core::Result<()> {
        Err(kyomi_core::Error::NotFound(
            "Permission request not found".into(),
        ))
    }

    async fn agent_options(
        &self,
        _request: kyomi_agent::local_agent::AgentOptionsRequest,
        _start: bool,
    ) -> kyomi_core::Result<kyomi_types::local_agent::AgentOptionsView> {
        Err(kyomi_core::Error::NotImplemented(
            "test host has no agent options".into(),
        ))
    }

    async fn set_agent_option(
        &self,
        _request: kyomi_agent::local_agent::AgentOptionsRequest,
        _kind: kyomi_types::local_agent::AgentOptionKind,
        _value: String,
    ) -> kyomi_core::Result<kyomi_types::local_agent::AgentOptionsView> {
        Err(kyomi_core::Error::NotImplemented(
            "test host has no agent options".into(),
        ))
    }

    async fn shutdown(&self, _deadline: std::time::Duration) {}
}

struct Bridge {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: Option<BufReader<ChildStdout>>,
}

impl Bridge {
    fn start(url: &str, binding: &str) -> Self {
        Self::start_with_env(url, binding, &[])
    }

    fn start_with_env(url: &str, binding: &str, env: &[(&str, &str)]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_kyomi-mcp-bridge"))
            .envs(env.iter().copied())
            .env("KYOMI_MCP_URL", url)
            .env("KYOMI_CHAT_BINDING", binding)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .expect("bridge starts");
        let stdin = child.stdin.take();
        let stdout = Some(BufReader::new(child.stdout.take().expect("stdout is piped")));
        Self {
            child,
            stdin,
            stdout,
        }
    }

    async fn send(&mut self, message: Value) {
        let stdin = self.stdin.as_mut().expect("stdin is open");
        stdin
            .write_all(format!("{message}\n").as_bytes())
            .await
            .expect("write to bridge");
        stdin.flush().await.expect("flush to bridge");
    }

    async fn line(&mut self) -> Value {
        let mut line = String::new();
        let read = tokio::time::timeout(WAIT, self.stdout.as_mut().expect("stdout is open").read_line(&mut line))
            .await
            .expect("bridge answers in time")
            .expect("read from bridge");
        assert!(read > 0, "bridge closed stdout");
        assert!(line.ends_with('\n') && !line[..line.len() - 1].contains('\n'));
        serde_json::from_str(&line).expect("one JSON value per line")
    }

    async fn request(&mut self, message: Value) -> Value {
        self.send(message).await;
        self.line().await
    }

    /// Close stdin and expect a clean exit with nothing further on stdout.
    async fn finish(mut self) {
        drop(self.stdin.take());
        let status = tokio::time::timeout(WAIT, self.child.wait())
            .await
            .expect("bridge exits on stdin EOF")
            .expect("wait");
        assert!(status.success(), "clean exit, got {status}");
        let mut rest = String::new();
        self.stdout.as_mut().expect("stdout is open").read_line(&mut rest).await.expect("read rest");
        assert_eq!(rest, "", "nothing more on stdout");
    }
}

fn initialize(id: u64) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":"initialize","params":{}})
}

#[tokio::test]
async fn forwards_initialize_list_and_call_against_a_real_server() {
    let host: Arc<dyn LocalAgentHost> = Arc::new(OneChatHost);
    let server = kyomi_test_harness::setup_personal_server(Some(host)).await;
    let mut bridge = Bridge::start(&format!("{}/mcp", server.base_url), TOKEN);

    let init = bridge.request(initialize(1)).await;
    assert_eq!(init["id"], 1);
    assert_eq!(init["result"]["serverInfo"]["name"], "kyomi-mcp");

    // A notification gets no output line: the next line is the next answer.
    bridge
        .send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
        .await;

    let list = bridge
        .request(json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}))
        .await;
    assert_eq!(list["id"], 2);
    let tools = list["result"]["tools"].as_array().expect("tools");
    assert!(tools.iter().any(|tool| tool["name"] == "list_knowledge_files"));

    let call = bridge
        .request(json!({
            "jsonrpc":"2.0","id":3,"method":"tools/call",
            "params":{"name":"list_knowledge_files","arguments":{}}
        }))
        .await;
    assert_eq!(call["id"], 3);
    assert!(call["result"]["content"][0]["text"].is_string(), "{call}");
    assert_ne!(call["result"]["isError"], true, "{call}");

    bridge.finish().await;
}

#[tokio::test]
async fn an_http_error_becomes_a_json_rpc_error_for_that_id() {
    // The host does not know this token, so the server answers 401.
    let host: Arc<dyn LocalAgentHost> = Arc::new(OneChatHost);
    let server = kyomi_test_harness::setup_personal_server(Some(host)).await;
    let mut bridge = Bridge::start(&format!("{}/mcp", server.base_url), "unknown-token");

    let answer = bridge.request(initialize(41)).await;
    assert_eq!(answer["id"], 41);
    assert!(answer.get("result").is_none());
    assert_eq!(answer["error"]["code"], -32000);
    assert!(
        answer["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("401")),
        "{answer}"
    );

    bridge.finish().await;
}

#[derive(Clone, Default)]
struct Recorded(Arc<Mutex<Vec<Request>>>);

/// What the stub saw: binding header, session header, JSON-RPC message.
type Request = (Option<String>, Option<String>, Value);

/// A stub MCP endpoint: `initialize` hands out session `S1`, a `ping` answers
/// with a replacement session `S2` (the server's auto-heal), notifications get
/// `202`, and a `boom` method answers HTTP 500.
async fn stub() -> (String, Recorded) {
    use axum::{
        Router,
        http::{HeaderMap, StatusCode},
        response::{IntoResponse, Response},
        routing::post,
    };
    let recorded = Recorded::default();
    let sink = recorded.clone();
    let app = Router::new().route(
        "/mcp",
        post(move |headers: HeaderMap, body: String| {
            let sink = sink.clone();
            async move {
                let message: Value = serde_json::from_str(&body).expect("bridge sends JSON");
                let header = |name: &str| {
                    headers
                        .get(name)
                        .and_then(|value| value.to_str().ok())
                        .map(str::to_owned)
                };
                sink.0.lock().expect("lock").push((
                    header("x-kyomi-chat-binding"),
                    header("mcp-session-id"),
                    message.clone(),
                ));
                let id = message.get("id").cloned();
                let reply = |session: Option<&str>| -> Response {
                    let mut response = axum::Json(json!({"jsonrpc":"2.0","id":id,"result":{}}))
                        .into_response();
                    if let Some(session) = session {
                        response
                            .headers_mut()
                            .insert("mcp-session-id", session.parse().expect("header"));
                    }
                    response
                };
                match message["method"].as_str().unwrap_or("") {
                    "initialize" => reply(Some("S1")),
                    "ping" => reply(Some("S2")),
                    "boom" => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
                    m if m.starts_with("notifications/") => StatusCode::ACCEPTED.into_response(),
                    _ => reply(None),
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    tokio::spawn(async move { axum::serve(listener, app).await.expect("stub serves") });
    (format!("http://{address}/mcp"), recorded)
}

#[tokio::test]
async fn sends_the_binding_and_adopts_session_ids() {
    let (url, recorded) = stub().await;
    let mut bridge = Bridge::start(&url, "the-binding");

    bridge.request(initialize(1)).await;
    bridge
        .send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
        .await;
    bridge
        .request(json!({"jsonrpc":"2.0","id":2,"method":"ping"}))
        .await; // answered with a healed session S2
    bridge
        .request(json!({"jsonrpc":"2.0","id":3,"method":"tools/list"}))
        .await;
    let failed = bridge
        .request(json!({"jsonrpc":"2.0","id":4,"method":"boom"}))
        .await;
    assert_eq!(failed["id"], 4);
    assert_eq!(failed["error"]["code"], -32000);
    bridge.finish().await;

    let seen = recorded.0.lock().expect("lock").clone();
    let sessions: Vec<Option<&str>> = seen.iter().map(|(_, s, _)| s.as_deref()).collect();
    // initialize: none yet; initialized: S1; ping: S1; tools/list: S2 (adopted); boom: S2.
    assert_eq!(
        sessions,
        [None, Some("S1"), Some("S1"), Some("S2"), Some("S2")]
    );
    assert!(
        seen.iter()
            .all(|(binding, _, _)| binding.as_deref() == Some("the-binding"))
    );
}

#[tokio::test]
async fn a_failing_notification_writes_nothing_and_missing_config_exits_with_an_error() {
    let (url, _) = stub().await;
    let mut bridge = Bridge::start(&url, "b");
    bridge
        .send(json!({"jsonrpc":"2.0","method":"boom"}))
        .await;
    // The next answer on stdout belongs to the next request.
    let next = bridge
        .request(json!({"jsonrpc":"2.0","id":9,"method":"tools/list"}))
        .await;
    assert_eq!(next["id"], 9);
    bridge.finish().await;

    let status = Command::new(env!("CARGO_BIN_EXE_kyomi-mcp-bridge"))
        .env_remove("KYOMI_MCP_URL")
        .env_remove("KYOMI_CHAT_BINDING")
        .stdin(std::process::Stdio::null())
        .status()
        .await
        .expect("runs");
    assert!(!status.success());
}

/// A stub that accepts a request and never answers it.
async fn stalled_stub() -> String {
    use axum::{Router, routing::post};
    let app = Router::new().route(
        "/mcp",
        post(|| async {
            std::future::pending::<()>().await;
            ""
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    tokio::spawn(async move { axum::serve(listener, app).await.expect("stub serves") });
    format!("http://{address}/mcp")
}

#[tokio::test]
async fn exits_on_stdin_eof_even_with_a_request_still_in_flight() {
    let mut bridge = Bridge::start(&stalled_stub().await, "b");
    bridge
        .send(json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{}}))
        .await;
    bridge.finish().await;
}

#[tokio::test]
async fn exits_with_an_error_when_stdout_can_no_longer_be_written() {
    let (url, _) = stub().await;
    let mut bridge = Bridge::start(&url, "b");
    // The reader goes away, stdin stays open.
    bridge.stdout = None;
    bridge.send(initialize(1)).await;
    let status = tokio::time::timeout(WAIT, bridge.child.wait())
        .await
        .expect("bridge exits when stdout is gone")
        .expect("wait");
    assert!(!status.success());
}

#[tokio::test]
async fn unparseable_input_gets_a_json_rpc_error_and_is_not_forwarded() {
    let (url, recorded) = stub().await;
    let mut bridge = Bridge::start(&url, "b");
    bridge.stdin.as_mut().expect("stdin").write_all(b"not json\n").await.expect("write");
    let parse = bridge.line().await;
    assert_eq!(parse["id"], Value::Null);
    assert_eq!(parse["error"]["code"], -32700);
    let batch = bridge
        .request(json!([{"jsonrpc":"2.0","id":1,"method":"ping"}]))
        .await;
    assert_eq!(batch["error"]["code"], -32600);
    bridge.finish().await;
    assert!(recorded.0.lock().expect("lock").is_empty());
}

#[tokio::test]
async fn a_bad_final_line_is_answered_even_when_stdin_closes_at_once() {
    let (url, _) = stub().await;
    let mut bridge = Bridge::start(&url, "b");
    let stdin = bridge.stdin.as_mut().expect("stdin");
    stdin.write_all(b"garbage\n\xff\xfe\nnot terminated").await.expect("write");
    drop(bridge.stdin.take());
    for _ in 0..3 {
        let answer = bridge.line().await;
        assert_eq!(answer["id"], Value::Null);
        assert_eq!(answer["error"]["code"], -32700);
    }
    let status = tokio::time::timeout(WAIT, bridge.child.wait())
        .await
        .expect("exit")
        .expect("wait");
    assert!(status.success());
}

#[tokio::test]
async fn never_uses_a_proxy_from_the_environment() {
    let (url, recorded) = stub().await;
    // Nothing listens on port 1: a request sent through this proxy would fail.
    let proxy = "http://127.0.0.1:1";
    let mut bridge = Bridge::start_with_env(
        &url,
        "b",
        &[
            ("HTTP_PROXY", proxy),
            ("http_proxy", proxy),
            ("ALL_PROXY", proxy),
            ("all_proxy", proxy),
            ("HTTPS_PROXY", proxy),
            ("https_proxy", proxy),
        ],
    );
    let answer = bridge.request(initialize(1)).await;
    assert_eq!(answer["id"], 1);
    assert!(answer.get("error").is_none(), "{answer}");
    bridge.finish().await;
    assert_eq!(recorded.0.lock().expect("lock").len(), 1);
}

#[tokio::test]
async fn the_adopted_session_id_makes_the_real_server_return_an_interactive_chart() {
    let host: Arc<dyn LocalAgentHost> = Arc::new(OneChatHost);
    let server = kyomi_test_harness::setup_personal_server(Some(host)).await;
    let mut bridge = Bridge::start(&format!("{}/mcp", server.base_url), TOKEN);

    // The MCP Apps capability is recorded on the session `initialize` creates; a call
    // without that session id gets a PNG instead of structuredContent.
    let init = bridge
        .request(json!({
            "jsonrpc":"2.0","id":1,"method":"initialize",
            "params":{"capabilities":{"extensions":{"io.modelcontextprotocol/ui":{
                "mimeTypes":["text/html;profile=mcp-app"]}}}}
        }))
        .await;
    assert!(init.get("error").is_none(), "{init}");
    let chart = "type: chart\ntitle: Revenue\ndata:\n  provider: inline\n  rows:\n    - {month: Jan, revenue: 10}\n    - {month: Feb, revenue: 20}\nvisualize:\n  type: bar\n  columns: month\n  rows: revenue\n";
    let call = bridge
        .request(json!({
            "jsonrpc":"2.0","id":2,"method":"tools/call",
            "params":{"name":"render_chart","arguments":{"chartml":chart}}
        }))
        .await;
    assert!(
        call["result"].get("structuredContent").is_some(),
        "an interactive chart needs the adopted session id: {call}"
    );
    bridge.finish().await;
}
