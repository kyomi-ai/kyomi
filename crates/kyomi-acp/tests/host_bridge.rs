// SPDX-License-Identifier: AGPL-3.0-or-later

//! MCP through the stdio bridge and chat binding (KYO-1010 done-when 3).
//!
//! This test binary also serves as the browser-less equivalent of the desktop's
//! `--mcp-stdio-bridge` entry: the ACP test agent spawns the executable itself
//! with that flag, and `main` hands the process to the real
//! `kyomi_mcp_bridge::run_from_process`.

use std::process::ExitCode;

#[cfg(unix)]
#[path = "common/host.rs"]
mod host_common;
#[cfg(unix)]
#[path = "common/procs.rs"]
mod procs;

fn main() -> ExitCode {
    #[cfg(unix)]
    {
        if std::env::args().nth(1).as_deref() == Some("--mcp-stdio-bridge") {
            kyomi_mcp_bridge::run_from_process()
        } else {
            unix::run_test()
        }
    }
    #[cfg(not(unix))]
    {
        eprintln!("host_bridge test is only supported on Unix");
        ExitCode::SUCCESS
    }
}

#[cfg(unix)]
mod unix {
    use std::process::ExitCode;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use kyomi_acp::config::{ConfigStore, CustomAgentInput, EnvValueInput};
    use kyomi_acp::host::AcpLocalAgentHost;
    use kyomi_agent::local_agent::LocalAgentHost;
    use kyomi_auth::websocket::WebSocketManager;
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    use super::host_common::{self, TestHostOptions, TurnSpec};
    use super::procs::{alive, group_is_empty, wait_until};

    pub fn run_test() -> ExitCode {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                eprintln!("could not start the test runtime: {error}");
                return ExitCode::FAILURE;
            }
        };
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            runtime.block_on(the_test_agent_calls_a_kyomi_tool_in_its_chat_session_through_the_bridge());
        })) {
            Ok(()) => {
                println!("test the_test_agent_calls_a_kyomi_tool_in_its_chat_session_through_the_bridge ... ok");
                ExitCode::SUCCESS
            }
            Err(_) => {
                eprintln!("test the_test_agent_calls_a_kyomi_tool_in_its_chat_session_through_the_bridge ... FAILED");
                ExitCode::FAILURE
            }
        }
    }

    async fn the_test_agent_calls_a_kyomi_tool_in_its_chat_session_through_the_bridge() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().to_path_buf();
        let record_dir = root.join("records");
        std::fs::create_dir_all(&record_dir).expect("record dir");
        let host_slot: Arc<Mutex<Option<Arc<AcpLocalAgentHost>>>> = Arc::new(Mutex::new(None));
        let host_slot_for_closure = host_slot.clone();
        let root_for_closure = root.clone();
        let record_for_closure = record_dir.clone();

        let server = kyomi_test_harness::setup_personal_server_with_agents(move |db, port| {
            let config = kyomi_core::Config::test_config();
            let encryption_key = kyomi_auth::encryption::derive_key(&config.encryption_key)
                .expect("test encryption key");
            let ws_manager = WebSocketManager::new(None, db.clone());
            let root_for_host = root_for_closure.clone();
            let bridge_program = std::env::current_exe().expect("current test executable");
            let mut options = TestHostOptions::new(
                &root_for_host,
                db,
                &ws_manager,
                encryption_key,
                kyomi_acp::env::UserEnv::from_pairs([
                    ("PATH", "/usr/bin:/bin"),
                    ("HOME", "/tmp"),
                ]),
            );
            options.port = port;
            options.bridge_program = bridge_program;
            let host = Arc::new(AcpLocalAgentHost::new(options.build()));
            let store = ConfigStore::new(&root_for_host, encryption_key);
            store
                .add_custom(CustomAgentInput {
                    id: None,
                    name: "Test Agent".to_string(),
                    command: env!("CARGO_BIN_EXE_acp_test_agent").to_string(),
                    args: Vec::new(),
                    env: vec![
                        (
                            "ACP_TEST_SCRIPT".to_string(),
                            EnvValueInput::Set(
                                json!([{
                                    "op": "mcp_call",
                                    "tool": "update_watch_draft",
                                    "args": {"summary": "binding proof"}
                                }])
                                .to_string(),
                            ),
                        ),
                        (
                            "ACP_TEST_RECORD_DIR".to_string(),
                            EnvValueInput::Set(record_for_closure.to_string_lossy().into_owned()),
                        ),
                    ],
                })
                .expect("add test agent");
            *host_slot_for_closure.lock().expect("slot") = Some(host.clone());
            let trait_host: Arc<dyn LocalAgentHost> = host;
            Some(trait_host)
        })
        .await;
        let host = host_slot.lock().expect("slot").clone().expect("host built");
        let db = server.db.clone().expect("personal server database");
        let ws_manager = WebSocketManager::new(None, db.clone());
        let session_id = format!("bridge-chat-{}", std::process::id());
        kyomi_auth::chat_service::create_chat_session_with_backend(
            &db,
            "user-local",
            "workspace-local",
            &session_id,
            Some("c1"),
        )
        .await
        .expect("chat session");
        // The test agent's config store generated an id `c-<uuid>`; find it by reading
        // the config store's custom agents.
        let config = ConfigStore::new(&root, kyomi_auth::encryption::derive_key(
            &kyomi_core::Config::test_config().encryption_key,
        ).expect("key"));
        let agent_id = config
            .views()
            .expect("agent views")
            .into_iter()
            .next()
            .expect("test agent configured")
            .id;
        // Set the chat's backend to the generated custom agent id.
        kyomi_core::db_execute!(
            db,
            "UPDATE chat_sessions SET chat_backend=$1 WHERE session_id=$2",
            &agent_id,
            &session_id
        )
        .expect("set chat backend");
        let server_ws = server.ws_manager.clone().expect("server ws manager");
        let (_, mut frames) = server_ws.connect("user-local").expect("connect frames");

        let assistant_message_id = uuid::Uuid::new_v4().to_string();
        let run_id = uuid::Uuid::new_v4().to_string();
        kyomi_core::db_execute!(
            &db,
            "INSERT INTO conversation_runs (run_id, session_id, state) VALUES ($1, $2, 'running')",
            &run_id,
            &session_id
        )
        .expect("seed conversation run");
        let turn = host_common::local_agent_turn(
            &ws_manager,
            TurnSpec {
                session_id: &session_id,
                run_id: &run_id,
                assistant_message_id: &assistant_message_id,
                user_id: "user-local",
                workspace_id: "workspace-local",
                agent_id: &agent_id,
                user_text: "Draft a watch update",
            },
            tokio_util::sync::CancellationToken::new(),
        );
        let result = tokio::time::timeout(Duration::from_secs(20), host.run_turn(turn))
            .await
            .expect("turn completes")
            .expect("mcp call succeeds");
        assert!(
            result.content.contains("mcp:") && !result.content.contains("mcp-error"),
            "the tool call must succeed through the bridge: {:?}",
            result.content
        );
        let frame = loop {
            let text = tokio::time::timeout(Duration::from_secs(5), frames.recv())
                .await
                .expect("watch_update arrives")
                .expect("connection stays open");
            let frame: Value = serde_json::from_str(&text).expect("JSON frame");
            if frame["type"] == "watch_update" {
                break frame;
            }
        };
        assert_eq!(
            frame["session_id"].as_str(),
            Some(session_id.as_str()),
            "the tool ran in the chat's session: {frame}"
        );

        let token = host_common::recorded_token(&record_dir);
        assert_eq!(host.resolve_chat_binding(&token).as_deref(), Some(session_id.as_str()));
        let startups = std::fs::read_to_string(record_dir.join("startups.log"))
            .expect("startups log")
            .lines()
            .filter_map(|line| line.trim().parse::<u32>().ok())
            .collect::<Vec<_>>();
        let pid = startups[0];
        assert!(alive(pid));

        let identity = kyomi_auth::chat_service::get_session_identity(&db, &session_id)
            .await
            .expect("read session identity")
            .expect("session identity");
        let _release_hold = host
            .release(&session_id, &identity)
            .await
            .expect("release");
        assert_eq!(host.resolve_chat_binding(&token), None);
        wait_until("the stopped agent to be gone", || !alive(pid)).await;
        wait_until("the stopped agent's process group to be gone", || group_is_empty(pid)).await;

        // The bridge with the revoked token gets 401 from `/mcp`.
        let answer = bridge_request_initialize(&server.base_url, &token).await;
        assert!(answer.get("result").is_none(), "{answer}");
        assert_eq!(answer["error"]["code"], -32000, "{answer}");
        assert!(
            answer["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("401")),
            "{answer}"
        );
        host.shutdown(Duration::from_secs(5)).await;
    }

    async fn bridge_request_initialize(base_url: &str, token: &str) -> Value {
        let bridge = std::env::current_exe().expect("current test executable");
        let mut child = tokio::process::Command::new(bridge)
            .arg("--mcp-stdio-bridge")
            .env("KYOMI_MCP_URL", format!("{base_url}/mcp"))
            .env("KYOMI_CHAT_BINDING", token)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("bridge starts");
        let mut stdin = child.stdin.take().expect("stdin");
        let mut lines = BufReader::new(child.stdout.take().expect("stdout")).lines();
        let request = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}});
        stdin
            .write_all(format!("{request}\n").as_bytes())
            .await
            .expect("write initialize");
        let line = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
            .await
            .expect("bridge answers")
            .expect("read line")
            .expect("line present");
        drop(stdin);
        let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
        serde_json::from_str(&line).expect("JSON-RPC answer")
    }
}
