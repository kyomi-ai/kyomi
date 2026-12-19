// SPDX-License-Identifier: AGPL-3.0-or-later

//! MCP through the stdio bridge and chat binding (KYO-1010 done-when 3).

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::host_support::{alive, group_is_empty, recorded_token, test_env, wait_until};
use kyomi_acp::config::{ConfigStore, CustomAgentInput, EnvValueInput};
use kyomi_acp::host::{AcpLocalAgentHost, HostOptions};
use kyomi_acp::process::AgentSpawner;
use kyomi_agent::local_agent::{LocalAgentHost, LocalAgentTurn};
use kyomi_agent::thinking::AgentThinkingTrackerConfig;
use kyomi_auth::websocket::WebSocketManager;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

#[tokio::test]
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
        let spawner = AgentSpawner::start(root_for_closure.join("work"), &root_for_closure)
            .expect("spawner");
        let ws_for_host = ws_manager.clone();
        let root_for_host = root_for_closure.clone();
        let host = Arc::new(AcpLocalAgentHost::new(HostOptions {
            data_dir: root_for_host.clone(),
            encryption_key,
            port,
            db: db.clone(),
            ws_manager: ws_for_host,
            user_env: test_env(),
            spawner,
            bridge_program: PathBuf::from(env!("CARGO_BIN_EXE_kyomi_bridge_fixture")),
        }));
        let store = ConfigStore::new(&root_for_host, encryption_key);
        store
            .add_custom(CustomAgentInput {
                name: "Test Agent".to_string(),
                command: env!("CARGO_BIN_EXE_acp_test_agent").to_string(),
                args: Vec::new(),
                env: vec![
                    (
                        "ACP_TEST_SCRIPT".to_string(),
                        EnvValueInput::Set(
                            json!([{
                                "op": "mcp_call",
                                "tool": "list_knowledge_files",
                                "args": {}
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
    kyomi_core::db_execute!(
        db,
        "INSERT INTO personal_mcp_private_contexts (owner_user_id, workspace_id) VALUES ($1, $2)",
        "user-local",
        "workspace-local"
    )
    .expect("private context");

    let assistant_message_id = uuid::Uuid::new_v4().to_string();
    let turn = LocalAgentTurn {
        session_id: session_id.clone(),
        run_id: uuid::Uuid::new_v4().to_string(),
        assistant_message_id: assistant_message_id.clone(),
        user_id: "user-local".to_string(),
        workspace_id: "workspace-local".to_string(),
        agent_id: agent_id.clone(),
        user_text: "List the documents".to_string(),
        cancel: tokio_util::sync::CancellationToken::new(),
        tracker: AgentThinkingTrackerConfig {
            workspace_id: "workspace-local".to_string(),
            session_id: session_id.clone(),
            user_id: "user-local".to_string(),
            message_id: assistant_message_id,
            ws_manager,
            workspace_user_ids: None,
            context_type: Some("chat".to_string()),
            context_window: 0,
            incremental_flush: None,
        },
    };
    let result = tokio::time::timeout(Duration::from_secs(20), host.run_turn(turn))
        .await
        .expect("turn completes")
        .expect("mcp call succeeds");
    assert!(
        result.content.contains("mcp:") && !result.content.contains("mcp-error"),
        "the tool call must succeed through the bridge: {:?}",
        result.content
    );
    let owner: Option<(Option<String>,)> = kyomi_core::db_fetch_optional!(
        &db,
        (Option<String>,),
        "SELECT personal_data_owner_id FROM chat_sessions WHERE session_id=$1",
        &session_id
    )
    .expect("read chat session");
    assert_eq!(
        owner.and_then(|row| row.0).as_deref(),
        Some("user-local"),
        "the tool ran in the chat's session"
    );

    let token = recorded_token(&record_dir);
    assert_eq!(host.resolve_chat_binding(&token).as_deref(), Some(session_id.as_str()));
    let startups = std::fs::read_to_string(record_dir.join("startups.log"))
        .expect("startups log")
        .lines()
        .filter_map(|line| line.trim().parse::<u32>().ok())
        .collect::<Vec<_>>();
    let pid = startups[0];
    assert!(alive(pid));

    host.release(&session_id).await;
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
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_kyomi_bridge_fixture"))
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
