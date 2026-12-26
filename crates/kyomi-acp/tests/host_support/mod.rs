// SPDX-License-Identifier: AGPL-3.0-or-later

//! Shared fixtures for the `AcpLocalAgentHost` integration tests (KYO-1010).

#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use kyomi_acp::config::{ConfigStore, CustomAgentInput, EnvValueInput};
use kyomi_acp::env::UserEnv;
use kyomi_acp::host::AcpLocalAgentHost;
use kyomi_agent::durable_chat::DurableChatWorker;
use kyomi_agent::local_agent::{LocalAgentHost, LocalAgentTurn};
use kyomi_auth::chat_service::{self, ChatDispatchOutcome, ChatDispatchParams, MessageItem};
use kyomi_auth::websocket::WebSocketManager;
use kyomi_core::{DbPool, MessageType, WebSocketMessage};
use kyomi_types::local_agent::AgentChoicesFor;
use kyomi_test_db::{seed_membership, seed_user, seed_workspace, sqlite_pool, test_pool};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[cfg(unix)]
#[path = "../common/host.rs"]
pub mod host_common;
#[cfg(unix)]
pub use host_common::{TurnSpec, local_agent_turn, recorded, recorded_token};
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
        Self::new_with_env(test_env()).await
    }

    pub async fn new_with_env(user_env: UserEnv) -> Self {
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
        let host = Arc::new(AcpLocalAgentHost::new(
            host_common::TestHostOptions::new(&root, &db, &ws_manager, KEY, user_env).build(),
        ));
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

    pub fn work_root(&self) -> PathBuf {
        self.record_dir
            .parent()
            .expect("record dir is under the work root")
            .to_path_buf()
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
                id: None,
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

    pub async fn identity(&self, session_id: &str) -> kyomi_auth::chat_service::SessionIdentity {
        kyomi_auth::chat_service::get_session_identity(&self.db, session_id)
            .await
            .expect("read session identity")
            .expect("session exists for identity")
    }

    pub async fn release(
        &self,
        session_id: &str,
    ) -> kyomi_agent::local_agent::ReleaseHold {
        let identity = self.identity(session_id).await;
        self.host
            .release(session_id, &identity)
            .await
            .expect("release")
    }

    pub async fn restart(
        &self,
        session_id: &str,
    ) -> kyomi_core::Result<()> {
        let identity = self.identity(session_id).await;
        self.host.restart(session_id, &identity).await
    }

    pub async fn authenticate(
        &self,
        session_id: &str,
        method_id: &str,
    ) -> kyomi_core::Result<()> {
        let identity = self.identity(session_id).await;
        self.host.authenticate(session_id, &identity, method_id).await
    }

    pub async fn commit_release(&self, hold: kyomi_agent::local_agent::ReleaseHold) {
        self.host
            .commit_release(hold)
            .await
            .expect("commit release");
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

    /// The same data directory and database behind a new host, as when the app
    /// is reopened.
    pub fn reopened(self) -> Self {
        let host = Arc::new(AcpLocalAgentHost::new(
            host_common::TestHostOptions::new(
                &self.work_root(),
                &self.db,
                &self.ws_manager,
                KEY,
                test_env(),
            )
            .build(),
        ));
        Self { host, ..self }
    }

    /// The chat's agent work directory.
    pub fn work_dir(&self, session_id: &str) -> PathBuf {
        self.work_root().join(session_id)
    }

    pub async fn wait_running(&self, run_id: &str) {
        let deadline = Instant::now() + WAIT;
        while run_state(&self.db, run_id).await != "running" {
            assert!(Instant::now() < deadline, "the run was not claimed");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Stops a run, as the chat's Stop button does.
    pub async fn cancel(&self, session_id: &str, run_id: &str) {
        kyomi_auth::conversation_events::ConversationStore::new(
            &self.db,
            &KEY,
            USER_ID,
            WORKSPACE_ID,
        )
        .cancel(
            &agent_runtime::ConversationId(session_id.to_string()),
            &agent_runtime::RunId(run_id.to_string()),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("the clock is after 1970")
                .as_millis() as i64,
        )
        .await
        .expect("cancel the run");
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
            mcp: Arc::new(
                kyomi_auth::mcp_connection_oauth::McpAuthorizer::production(
                    kyomi_core::datasource_registry::Deployment::SelfHosted,
                )
                .expect("MCP transport"),
            ),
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

/// Writes an executable script, creating its directory.
pub fn write_exec(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("parent dir");
    }
    std::fs::write(path, body).expect("write executable");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
}

/// A login shell that prints exactly `vars`, so the captured environment is
/// the test's and not the developer's.
pub fn fake_shell(root: &Path, vars: &[(&str, &str)]) -> PathBuf {
    let path = root.join("fake-login-shell");
    let mut script = String::from("#!/bin/sh\nprintf '%s\\0'");
    for (name, value) in vars {
        script.push_str(&format!(" '{name}={value}'"));
    }
    script.push('\n');
    write_exec(&path, &script);
    path
}

/// A host whose built-in agents' `commands` are scripts around the test agent,
/// for a user whose login shell exports `user_vars`. `wrapper_env` is extra
/// shell lines for those scripts. Returns the directory they record into.
pub async fn preset_fixture(
    temp: &Path,
    commands: &[&str],
    wrapper_env: &str,
    user_vars: &[(&str, &str)],
) -> (HostFixture, PathBuf) {
    let bin = temp.join("bin");
    let records = temp.join("records");
    std::fs::create_dir_all(&records).expect("records");
    for command in commands {
        write_exec(
            &bin.join(command),
            &format!(
                "#!/bin/sh\nexport ACP_TEST_SCRIPT='[]'\nexport ACP_TEST_RECORD_DIR='{}'\n{wrapper_env}\nexec '{}' \"$@\"\n",
                records.to_string_lossy(),
                env!("CARGO_BIN_EXE_acp_test_agent")
            ),
        );
    }
    let home = temp.to_string_lossy().into_owned();
    let path = format!("{}:/usr/bin:/bin", bin.to_string_lossy());
    let mut vars = vec![("PATH", path.as_str()), ("HOME", home.as_str())];
    vars.extend_from_slice(user_vars);
    let shell = fake_shell(temp, &vars);
    let fixture = HostFixture::new_with_env(UserEnv::from_pairs([
        ("SHELL", shell.to_string_lossy().into_owned()),
        ("HOME", home),
        ("PATH", "/nonexistent".to_string()),
    ]))
    .await;
    (fixture, records)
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
    prepare_run_with(db, session_id, is_new_session, message, agent_id, None).await
}

/// [`prepare_run`] with the model and effort a send carries.
pub async fn prepare_run_with(
    db: &DbPool,
    session_id: &str,
    is_new_session: bool,
    message: &str,
    agent_id: &str,
    sent: Option<&AgentChoicesFor>,
) -> PreparedRun {
    let context = sent.map(|sent| {
        let mut context = serde_json::json!({});
        sent.write_into_context(&mut context);
        context
    });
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
        execution_context: context.as_ref(),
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
    local_agent_turn(
        &fixture.ws_manager,
        TurnSpec {
            session_id: &prepared.session_id,
            run_id: &prepared.run_id,
            assistant_message_id: &prepared.assistant_message_id,
            user_id: USER_ID,
            workspace_id: WORKSPACE_ID,
            agent_id,
            user_text,
        },
        CancellationToken::new(),
    )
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

/// The run's current durable state without waiting for it to change.
pub async fn run_state(db: &DbPool, run_id: &str) -> String {
    kyomi_core::db_fetch_scalar!(
        db,
        String,
        "SELECT state FROM conversation_runs WHERE run_id=$1",
        run_id
    )
    .expect("run state")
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
