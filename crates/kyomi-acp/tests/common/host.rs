// SPDX-License-Identifier: AGPL-3.0-or-later

//! Host fixtures shared by the `AcpLocalAgentHost` integration test binaries
//! (KYO-1010): construction inputs, a turn builder and the binding token the
//! test agent recorded.

use std::path::{Path, PathBuf};

use kyomi_acp::env::UserEnv;
use kyomi_acp::host::HostOptions;
use kyomi_acp::process::AgentSpawner;
use kyomi_agent::local_agent::{LocalAgentTurn, TurnSteps};
use kyomi_agent::thinking::AgentThinkingTrackerConfig;
use kyomi_auth::websocket::WebSocketManager;
use kyomi_core::DbPool;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

/// Builds the desktop's [`HostOptions`] shape from per-test paths and services.
pub struct TestHostOptions {
    pub data_dir: PathBuf,
    pub work_root: PathBuf,
    pub encryption_key: [u8; 32],
    pub port: u16,
    pub db: DbPool,
    pub ws_manager: WebSocketManager,
    pub user_env: UserEnv,
    pub bridge_program: PathBuf,
}

impl TestHostOptions {
    pub fn new(
        data_dir: &Path,
        db: &DbPool,
        ws_manager: &WebSocketManager,
        encryption_key: [u8; 32],
        user_env: UserEnv,
    ) -> Self {
        Self {
            data_dir: data_dir.to_path_buf(),
            work_root: data_dir.to_path_buf(),
            encryption_key,
            port: 0,
            db: db.clone(),
            ws_manager: ws_manager.clone(),
            user_env,
            bridge_program: unused_bridge_program(),
        }
    }

    pub fn build(self) -> HostOptions {
        let spawner = AgentSpawner::start(self.work_root, &self.data_dir).expect("spawner");
        HostOptions {
            data_dir: self.data_dir,
            encryption_key: self.encryption_key,
            port: self.port,
            db: self.db,
            ws_manager: self.ws_manager,
            user_env: self.user_env,
            spawner,
            bridge_program: self.bridge_program,
            precaptured_env: None,
        }
    }
}

/// A bridge program path for tests that never call an MCP tool. The real
/// bridge is exercised by the `host_bridge` test binary.
fn unused_bridge_program() -> PathBuf {
    PathBuf::from("kyomi-mcp-bridge")
}

/// Identifies one chat turn built as the durable worker builds it.
pub struct TurnSpec<'a> {
    pub session_id: &'a str,
    pub run_id: &'a str,
    pub assistant_message_id: &'a str,
    pub user_id: &'a str,
    pub workspace_id: &'a str,
    pub agent_id: &'a str,
    pub user_text: &'a str,
}

pub fn local_agent_turn(
    ws_manager: &WebSocketManager,
    turn: TurnSpec<'_>,
    cancel: CancellationToken,
) -> LocalAgentTurn {
    LocalAgentTurn {
        session_id: turn.session_id.to_string(),
        run_id: turn.run_id.to_string(),
        assistant_message_id: turn.assistant_message_id.to_string(),
        user_id: turn.user_id.to_string(),
        workspace_id: turn.workspace_id.to_string(),
        agent_id: turn.agent_id.to_string(),
        user_text: turn.user_text.to_string(),
        cancel,
        steps: TurnSteps::default(),
        tracker: AgentThinkingTrackerConfig {
            workspace_id: turn.workspace_id.to_string(),
            session_id: turn.session_id.to_string(),
            user_id: turn.user_id.to_string(),
            message_id: turn.assistant_message_id.to_string(),
            ws_manager: ws_manager.clone(),
            workspace_user_ids: None,
            context_type: Some("chat".to_string()),
            context_window: 0,
            incremental_flush: None,
        },
    }
}

/// The chat binding token the ACP test agent received in `session/new`.
pub fn recorded_token(record_dir: &Path) -> String {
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

pub fn recorded(record_dir: &Path, name: &str) -> Option<Value> {
    std::fs::read_to_string(record_dir.join(name))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
}
