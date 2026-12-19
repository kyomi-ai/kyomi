// SPDX-License-Identifier: AGPL-3.0-or-later

//! Shared fixtures for the `AcpLocalAgentHost` integration tests (KYO-1010).

#![cfg(unix)]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use kyomi_acp::config::{ConfigStore, CustomAgentInput, EnvValueInput};
use kyomi_acp::env::UserEnv;
use kyomi_acp::host::{AcpLocalAgentHost, HostOptions};
use kyomi_acp::process::AgentSpawner;
use kyomi_agent::durable_chat::DurableChatWorker;
use kyomi_agent::local_agent::{LocalAgentHost, LocalAgentTurn};
use kyomi_agent::thinking::AgentThinkingTrackerConfig;
use kyomi_auth::chat_service::{self, ChatDispatchOutcome, ChatDispatchParams, MessageItem};
use kyomi_auth::websocket::WebSocketManager;
use kyomi_core::{DbPool, MessageType, WebSocketMessage};
use kyomi_test_db::{seed_membership, seed_user, seed_workspace, sqlite_pool, test_pool};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[path = "../common/procs.rs"]
pub mod procs;
pub use procs::{alive, group_is_empty, wait_until};

pub const USER_ID: &str = "user-a";
pub const WORKSPACE_ID: &str = "ws-1";
pub const KEY: [u8; 32] = [7u8; 32];
pub const WAIT: Duration = Duration::from_secs(20);

pub struct HostFixture {
    _temp: tempfile::TempDir,
    pub db: DbPool,
    pub ws_manager: WebSocketManager,
    pub frames: mpsc::Receiver<String>,
    pub host: Arc<AcpLocalAgentHost>,
    pub config: ConfigStore,
    pub record_dir: PathBuf,
}

impl HostFixture {
    pub async fn new() -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().to_path_buf();
        let db = test_pool().await;
        let sq = sqlite_pool(&db);
        seed_user(sq, USER_ID, "a@test.local").await;
        seed_workspace(sq, WORKSPACE_ID, USER_ID).await;
        seed_membership(sq, WORKSPACE_ID, USER_ID, "workspace_admin", true).await;
        let ws_manager = WebSocketManager::new(None, db.clone());
        let (_connection, frames) = ws_manager.connect(USER_ID).expect("connect websocket");
        let record_dir = root.join("records");
        std::fs::create_dir_all(&record_dir).expect("record dir");
        let spawner = AgentSpawner::start(root.join("work"), &root).expect("spawner");
        let host = Arc::new(AcpLocalAgentHost::new(HostOptions {
            data_dir: root.clone(),
            encryption_key: KEY,
            port: 0,
            db: db.clone(),
            ws_manager: ws_manager.clone(),
            user_env: test_env(),
            spawner,
            bridge_program: PathBuf::from(env!("CARGO_BIN_EXE_kyomi_bridge_fixture")),
        }));
        let config = ConfigStore::new(&root, KEY);
        Self {
            _temp: temp,
            db,
            ws_manager,
            frames,
            host,
            config,
            record_dir,
        }
    }

    pub fn add_agent(&self, name: &str, script: Value, extra: &[(&str, &str)]) -> String {
        let mut env = vec![
            (
                "ACP_TEST_SCRIPT".to_string(),
                EnvValueInput::Set(script.to_string()),
            ),
            (
                "ACP_TEST_RECORD_DIR".to_string(),
                EnvValueInput::Set(self.record_dir.to_string_lossy().into_owned()),
            ),
        ];
        for (name, value) in extra {
            env.push((
                (*name).to_string(),
                EnvValueInput::Set((*value).to_string()),
            ));
        }
        self.config
            .add_custom(CustomAgentInput {
                name: name.to_string(),
                command: env!("CARGO_BIN_EXE_acp_test_agent").to_string(),
                args: Vec::new(),
                env,
            })
            .expect("add custom agent")
    }

    pub fn startups(&self) -> Vec<u32> {
        std::fs::read_to_string(self.record_dir.join("startups.log"))
            .map(|text| {
                text.lines()
                    .filter_map(|line| line.trim().parse().ok())
                    .collect()
            })
            .unwrap_or_default()
    }

    pub async fn wait_startups(&self, count: usize) -> Vec<u32> {
        let deadline = Instant::now() + WAIT;
        loop {
            let startups = self.startups();
            if startups.len() >= count {
                return startups;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {count} agent startups: {startups:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    pub fn start_worker(&self) -> Worker {
        let kv = kyomi_core::kv_store_memory::InMemoryKVStore::new_pool();
        let shutdown = CancellationToken::new();
        let host: Arc<dyn LocalAgentHost> = self.host.clone();
        let handle = DurableChatWorker {
            db: self.db.clone(),
            kv,
            encryption_key: Arc::new(KEY),
            embedding: kyomi_embed::LazyEmbedding::new(),
            ws_manager: self.ws_manager.clone(),
            app_config: Arc::new(kyomi_core::Config::test_config()),
            connect_registry: None,
            local_agents: Some(host),
            platforms: Arc::new(kyomi_core::platform::PlatformRegistry::new()),
            owner: "host-test-worker".to_string(),
            shutdown: shutdown.clone(),
        }
        .start();
        Worker {
            shutdown,
            handle: Some(handle),
        }
    }
}

pub struct Worker {
    shutdown: CancellationToken,
    handle: Option<tokio::task::JoinHandle<()>>,
}

impl Worker {
    pub async fn stop(mut self) {
        self.shutdown.cancel();
        if let Some(handle) = self.handle.take() {
            let _ = handle.await;
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

pub fn test_env() -> UserEnv {
    UserEnv::from_pairs([("PATH", "/usr/bin:/bin"), ("HOME", "/tmp")])
}

pub struct PreparedRun {
    pub session_id: String,
    pub run_id: String,
    pub assistant_message_id: String,
}

pub async fn prepare_run(
    db: &DbPool,
    session_id: &str,
    is_new_session: bool,
    message: &str,
    agent_id: &str,
) -> PreparedRun {
    let outcome = chat_service::prepare_chat_dispatch(ChatDispatchParams {
        db,
        encryption_key: &KEY,
        ws_manager: None,
        user_id: USER_ID,
        workspace_id: WORKSPACE_ID,
        user_display_name: "User A",
        session_id,
        is_new_session,
        message,
        current_time_user_tz: None,
        message_source: Some("web"),
        skip_ai: false,
        client_msg_id: None,
        execution_context: None,
        chat_backend: Some(agent_id),
        owner_instance: "host-test",
    })
    .await
    .expect("prepare chat dispatch");
    match outcome {
        ChatDispatchOutcome::Ready {
            session_id,
            run_id,
            assistant_message_id,
            ..
        } => PreparedRun {
            session_id,
            run_id,
            assistant_message_id,
        },
        _ => panic!("expected a ready dispatch"),
    }
}

pub fn local_turn(
    fixture: &HostFixture,
    agent_id: &str,
    prepared: &PreparedRun,
    user_text: &str,
) -> LocalAgentTurn {
    LocalAgentTurn {
        session_id: prepared.session_id.clone(),
        run_id: prepared.run_id.clone(),
        assistant_message_id: prepared.assistant_message_id.clone(),
        user_id: USER_ID.to_string(),
        workspace_id: WORKSPACE_ID.to_string(),
        agent_id: agent_id.to_string(),
        user_text: user_text.to_string(),
        cancel: CancellationToken::new(),
        tracker: AgentThinkingTrackerConfig {
            workspace_id: WORKSPACE_ID.to_string(),
            session_id: prepared.session_id.clone(),
            user_id: USER_ID.to_string(),
            message_id: prepared.assistant_message_id.clone(),
            ws_manager: fixture.ws_manager.clone(),
            workspace_user_ids: None,
            context_type: Some("chat".to_string()),
            context_window: 0,
            incremental_flush: None,
        },
    }
}

pub fn drain_frames(frames: &mut mpsc::Receiver<String>) -> Vec<WebSocketMessage> {
    let mut out = Vec::new();
    while let Ok(raw) = frames.try_recv() {
        if let Ok(message) = serde_json::from_str::<WebSocketMessage>(&raw)
            && message.message_type != MessageType::Heartbeat
        {
            out.push(message);
        }
    }
    out
}

pub async fn wait_frames(
    frames: &mut mpsc::Receiver<String>,
    timeout: Duration,
    mut done: impl FnMut(&[WebSocketMessage]) -> bool,
) -> Vec<WebSocketMessage> {
    let deadline = Instant::now() + timeout;
    let mut seen = Vec::new();
    loop {
        seen.extend(drain_frames(frames));
        if done(&seen) {
            return seen;
        }
        assert!(Instant::now() < deadline, "timed out waiting for WebSocket frames: {seen:?}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

pub async fn wait_run_state(db: &DbPool, run_id: &str, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    loop {
        let state = kyomi_core::db_fetch_scalar!(
            db,
            String,
            "SELECT state FROM conversation_runs WHERE run_id=$1",
            run_id
        )
        .expect("run state");
        if !matches!(state.as_str(), "queued" | "running") {
            return state;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for run {run_id} to finish (still {state})"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

pub async fn assistant_message(
    db: &DbPool,
    session_id: &str,
    assistant_message_id: &str,
) -> MessageItem {
    chat_service::get_session_messages(db, &KEY, session_id, 100)
        .await
        .expect("session messages")
        .into_iter()
        .find(|message| message.message_id == assistant_message_id)
        .expect("assistant message")
}

pub fn recorded(record_dir: &std::path::Path, name: &str) -> Option<Value> {
    std::fs::read_to_string(record_dir.join(name))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
}

pub fn recorded_token(record_dir: &std::path::Path) -> String {
    let session_new = recorded(record_dir, "session_new.json").expect("session_new.json recorded");
    session_new["mcpServers"]
        .as_array()
        .and_then(|servers| servers.first())
        .and_then(|server| server["env"].as_array())
        .and_then(|env| {
            env.iter().find_map(|entry| {
                (entry["name"] == "KYOMI_CHAT_BINDING")
                    .then(|| entry["value"].as_str().map(str::to_string))
                    .flatten()
            })
        })
        .expect("binding token in session/new")
}
