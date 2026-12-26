// SPDX-License-Identifier: AGPL-3.0-or-later

//! The desktop-only `LocalAgentHost` implementation (design §4, §5.2–§5.3, §6.1,
//! §6.5, §11).
//!
//! One [`AcpLocalAgentHost`] owns:
//!
//! - the per-chat registry (`chats`) with its generation fence, binding-token map,
//!   per-chat agent processes and ACP connections;
//! - the configuration store (`DATA_DIR/acp/agents.json`) and the single spawner
//!   thread (`acp-spawner`, [`AgentSpawner`]);
//! - the base environment resolved lazily from the launch-time [`UserEnv`] snapshot;
//! - the host's spawned tasks (start tasks, stop sequences and permission pumps).
//!
//! **Logging rule:** the host never logs an agent's environment variables, the
//! chat binding token, prompt content or `session/new` parameters. Method names,
//! ids, generation numbers, run ids and agent ids are safe.
//!
//! Binding tokens are looked up by exact key in a hash map keyed on the full
//! 256-bit token ([`Chats::bindings`]); no prefix matching and no logging.

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::{Duration, Instant};

use agent_client_protocol::v1::schema::{
    AuthMethod, ContentBlock, EnvVariable, McpServer, McpServerStdio, SessionId,
    StopReason, TextContent,
};
use async_trait::async_trait;
use base64::Engine as _;
use kyomi_agent::local_agent::{
    AgentOptionsRequest,
    LocalAgentFailure, LocalAgentHost, LocalAgentTurn, LocalAgentTurnResult, ReleaseHold,
    TurnSteps,
};
use kyomi_agent::prompt::local_agent_preamble;
use kyomi_agent::thinking::{AgentThinkingTracker, ThinkingEventType};
use kyomi_auth::chat_service;
use kyomi_auth::websocket::WebSocketManager;
use kyomi_core::DbPool;
use kyomi_types::local_agent::{
    AgentOptionKind, AgentOptionsView,
    AuthMethodKind, AuthMethodView, ChatBackend, LocalAgentCheckResult, LocalAgentCheckStage,
    LocalAgentCheckStageResult, LocalAgentCheckStageStatus, LocalAgentErrorKind, LocalAgentKind,
    LocalAgentPermissionEvent, LocalAgentSettings, LocalAgentSettingsUpdate, LocalAgentStatus,
    LocalAgentView, PermissionRequestView,
};
use tokio::sync::{mpsc, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;

use crate::config::{AgentRecipe, ConfigError, ConfigStore};
use crate::connection::{
    AcpConnection, ConnectionError, PermissionRequest, PermissionStream, UpdateStream,
};
use crate::env::{AgentBaseEnv, UserEnv};
use crate::mapper::{AcpMapper, Effect};
use crate::permissions::{
    option_outcome_label, permission_request_view, permission_tool_title, PendingPermission,
    PermissionTimelineEvent, CANCELLED_OUTCOME_LABEL,
};
use crate::presets::session_meta;
use crate::process::{AgentProcess, AgentSpawner, ExitInfo, ProcessWatch, SpawnRequest, STOP_GRACE};
use crate::stop_reason::{
    StopOutcome, completed_content, prompt_error_message, stop_reason_name, stop_reason_outcome,
};
use crate::transcript::build_prior_transcript;

mod agent_options;

use agent_options::{Owner, OwnerCell, Prepared};

/// How long the cancel sequence waits for the agent's `session/prompt` response
/// before stopping its process (design §4.3).
const CANCEL_RESPONSE_WAIT: Duration = Duration::from_secs(5);

/// The most stderr bytes put into a crash message (design §4.4).
const CRASH_STDERR_BYTES: usize = 2 * 1024;

/// Upper bound on terminal release fences retained for never-reused deleted
/// chat ids. Active holds are never pruned; only the oldest idle terminal
/// fences beyond this bound are evicted.
const MAX_TERMINAL_RELEASES: usize = 4096;

/// The inputs the desktop app constructs a host with (design §2.1, §4).
pub struct HostOptions {
    /// `DATA_DIR`: `acp/agents.json` and the reaper's `acp/running.json` live here.
    pub data_dir: PathBuf,
    pub encryption_key: [u8; 32],
    /// The port the embedded server listens on; the MCP bridge URL targets it.
    pub port: u16,
    pub db: DbPool,
    pub ws_manager: WebSocketManager,
    /// The launch-time environment snapshot, taken before Kyomi set anything.
    pub user_env: UserEnv,
    /// The S1 spawner thread (`acp-spawner`).
    pub spawner: AgentSpawner,
    /// The executable spawned for the agent's stdio MCP server entry. The desktop
    /// binary passes `std::env::current_exe()`; the entry runs it with
    /// `--mcp-stdio-bridge`.
    pub bridge_program: PathBuf,
    /// A login-shell environment captured once at startup (desktop ADC
    /// propagation), reused instead of resolving the shell a second time.
    pub precaptured_env: Option<Arc<AgentBaseEnv>>,
}

/// Desktop implementation of [`LocalAgentHost`] (design §2.1, §4).
#[derive(Clone)]
pub struct AcpLocalAgentHost {
    inner: Arc<HostInner>,
}

struct HostInner {
    encryption_key: [u8; 32],
    mcp_url: String,
    db: DbPool,
    ws_manager: WebSocketManager,
    config: ConfigStore,
    spawner: AgentSpawner,
    bridge_program: PathBuf,
    snapshot: UserEnv,
    base_env: tokio::sync::RwLock<Option<Arc<AgentBaseEnv>>>,
    chats: StdMutex<Chats>,
    release_notify: tokio::sync::Notify,
    /// Per-session short async gate serializing identity validation/entry
    /// mutation (`restart`/`authenticate`) against release, work-dir cleanup
    /// and terminal-fence reopening. Never held across long host RPC waits.
    session_ops: StdMutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>,
    /// Per-session short async gate serializing permission state changes
    /// (pending insert/send, answer, cancel/resolve) so a `pending` frame
    /// cannot overtake its `resolved` frame or race the registry.
    permission_ops: StdMutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>,
    /// Per-session ordered permission-frame queues surviving entry/generation
    /// replacement until their queued frames have been delivered.
    permission_outboxes: Arc<PermissionOutboxes>,
    checks: StdMutex<HashMap<String, CheckHandle>>,
    tasks: StdMutex<JoinSet<()>>,
}

struct CheckHandle {
    cancel: CancellationToken,
    stopped: watch::Receiver<bool>,
}

impl AcpLocalAgentHost {
    /// Builds the host, loads its configuration store and reaps any agent tree a
    /// crashed Kyomi instance left behind (design §4.5) before any turn can spawn.
    pub fn new(options: HostOptions) -> Self {
        #[cfg(unix)]
        if let Err(error) = options.spawner.reap_orphans() {
            tracing::warn!(%error, "could not reap leftover local-agent processes");
        }
        let mcp_url = format!("http://127.0.0.1:{}/mcp", options.port);
        let config = ConfigStore::new(&options.data_dir, options.encryption_key);
        Self {
            inner: Arc::new(HostInner {
                encryption_key: options.encryption_key,
                mcp_url,
                db: options.db,
                ws_manager: options.ws_manager,
                config,
                spawner: options.spawner,
                bridge_program: options.bridge_program,
                snapshot: options.user_env,
                base_env: tokio::sync::RwLock::new(options.precaptured_env),
                chats: StdMutex::new(Chats::default()),
                release_notify: tokio::sync::Notify::new(),
                session_ops: StdMutex::new(HashMap::new()),
                permission_ops: StdMutex::new(HashMap::new()),
                permission_outboxes: Arc::new(PermissionOutboxes::default()),
                checks: StdMutex::new(HashMap::new()),
                tasks: StdMutex::new(JoinSet::new()),
            }),
        }
    }
}

#[derive(Default)]
struct Chats {
    next_generation: u64,
    next_release: u64,
    next_terminal_seq: u64,
    entries: HashMap<String, ChatAgent>,
    bindings: HashMap<String, Binding>,
    /// Chat deletion's release fences (design §4.7). A chat is fenced while a
    /// deletion attempt holds it (`active`), and stays terminal (`terminal`)
    /// after a successful delete until a new chat reuses the id (idle terminal
    /// fences are capped by [`MAX_TERMINAL_RELEASES`]). Neither a still-waiting
    /// turn nor a concurrent Restart or Sign-in may start a fresh process
    /// while fenced.
    releases: HashMap<String, ReleaseState>,
    /// Commit order (session id, sequence) of terminal release fences, used to
    /// bound their growth without evicting a newer fence for a reused id.
    terminal_order: VecDeque<(String, u64)>,
    /// Once shutdown starts no new entry may be created.
    shutting_down: bool,
}

impl Chats {
    fn prune_terminal_releases(&mut self) {
        while self.terminal_order.len() > MAX_TERMINAL_RELEASES {
            let Some((session_id, seq)) = self.terminal_order.pop_front() else {
                break;
            };
            let removable = self.releases.get(&session_id).is_some_and(|state| {
                state.terminal && state.active.is_empty() && state.terminal_seq == seq
            });
            if removable {
                self.releases.remove(&session_id);
            }
        }
    }
}

#[derive(Default)]
struct ReleaseState {
    active: HashSet<u64>,
    terminal: bool,
    terminal_seq: u64,
    /// Runs that already existed for the chat when a delete released it. Those
    /// turns are stopped (their run was cancelled/deleted); a run that starts
    /// later is a new chat reusing the id and waits for the release to clear.
    stale_runs: HashSet<String>,
}

#[derive(Clone)]
struct Binding {
    session_id: String,
    generation: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ChatState {
    Starting { run_id: Option<String> },
    Idle,
    Running { run_id: String },
    Stopping,
}

/// One local-agent permission frame to deliver to the chat's owner, in the
/// order the permission state changed.
struct PermissionFrame {
    user_id: String,
    workspace_id: String,
    message_id: Option<String>,
    event: LocalAgentPermissionEvent,
}

struct PermissionOutboxChannel {
    id: u64,
    sender: mpsc::UnboundedSender<PermissionFrame>,
}

#[derive(Default)]
struct PermissionOutboxState {
    next_id: u64,
    channels: HashMap<String, PermissionOutboxChannel>,
    active_workers: usize,
}

/// Chat/session-scoped permission frame delivery queues. A queue is keyed by
/// session id, not by chat entry generation, so resolved frames from an old
/// agent entry always precede a new entry's pending frames for that chat.
#[derive(Default)]
struct PermissionOutboxes {
    state: StdMutex<PermissionOutboxState>,
    drained: tokio::sync::Notify,
}

struct ChatAgent {
    generation: u64,
    state: ChatState,
    state_tx: watch::Sender<ChatState>,
    live: Option<Arc<LiveAgent>>,
    start: Option<Arc<StartGate>>,
    binding_token: String,
    agent_id: String,
    prompt: Option<Arc<PromptGate>>,
    stopped: watch::Receiver<bool>,
    stopped_tx: watch::Sender<bool>,
    /// Unanswered permission requests for this chat's current live agent,
    /// keyed by the agent's JSON-RPC request id (design §6.4).
    pending_permissions: HashMap<String, PendingPermission>,
    next_permission_seq: u64,
    /// The running turn's permission timeline channel, set while a turn is
    /// active and cleared when the entry becomes idle.
    permission_events: Option<mpsc::UnboundedSender<PermissionTimelineEvent>>,
    /// The running turn's assistant message id, so permission frames route
    /// the card under it; set and cleared with `permission_events`.
    permission_message_id: Option<String>,
    /// Whether this process was only opened for its options (design §4.8).
    prepared: Prepared,
}

impl ChatAgent {
    fn set_state(&mut self, state: ChatState) {
        self.state = state.clone();
        self.state_tx.send_replace(state);
    }
}

struct StartGate {
    cancel: CancellationToken,
    outcome: watch::Receiver<Option<StartOutcome>>,
}

#[derive(Clone)]
enum StartOutcome {
    Live(Arc<LiveAgent>),
    AuthRequired { methods: Vec<AuthMethod> },
    Failed { kind: LocalAgentErrorKind, message: String },
    Stopped,
}

struct LiveAgent {
    process: AgentProcess,
    connection: Arc<AcpConnection>,
    acp_session_id: StdMutex<Option<SessionId>>,
    updates: StdMutex<Option<UpdateStream>>,
    first_prompt: AtomicBool,
    /// Who the agent's option changes are sent to.
    owner: OwnerCell,
}

impl LiveAgent {
    fn set_owner(&self, owner: Owner) {
        *self.owner.lock().unwrap_or_else(|p| p.into_inner()) = Some(owner);
    }

    fn session_id(&self) -> Option<SessionId> {
        self.acp_session_id
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn set_session_id(&self, session_id: SessionId) {
        *self
            .acp_session_id
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(session_id);
    }

    fn is_alive(&self) -> bool {
        self.process.exit_info().is_none() && !self.connection.is_closed()
    }
}

struct PromptGate {
    done_tx: watch::Sender<bool>,
    result: StdMutex<Option<Result<StopReason, ConnectionError>>>,
    handle: StdMutex<Option<JoinHandle<()>>>,
}

impl PromptGate {
    fn new() -> Arc<Self> {
        let (done_tx, _) = watch::channel(false);
        Arc::new(Self {
            done_tx,
            result: StdMutex::new(None),
            handle: StdMutex::new(None),
        })
    }

    fn subscribe(&self) -> watch::Receiver<bool> {
        self.done_tx.subscribe()
    }

    fn complete(&self, result: Result<StopReason, ConnectionError>) {
        *self.result.lock().unwrap_or_else(|p| p.into_inner()) = Some(result);
        self.done_tx.send_replace(true);
    }

    fn result(&self) -> Option<Result<StopReason, ConnectionError>> {
        self.result
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn is_done(&self) -> bool {
        *self.subscribe().borrow()
    }

    async fn abort_and_wait(&self) {
        let handle = self.handle.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(handle) = handle {
            handle.abort();
            let _ = handle.await;
        }
        if !self.is_done() {
            self.done_tx.send_replace(true);
        }
    }
}

/// One chat turn's immutable context for the mapper effects and prompt.
struct TurnMeta {
    session_id: String,
    run_id: String,
    assistant_message_id: String,
    user_id: String,
    workspace_id: String,
    agent_id: String,
    agent_name: String,
    user_text: String,
    steps: TurnSteps,
}

impl HostInner {
    fn lock_chats(&self) -> std::sync::MutexGuard<'_, Chats> {
        self.chats.lock().unwrap_or_else(|p| p.into_inner())
    }

    async fn lock_session_op(&self, session_id: &str) -> tokio::sync::OwnedMutexGuard<()> {
        lock_gate(&self.session_ops, session_id).await
    }

    async fn lock_permission_op(&self, session_id: &str) -> tokio::sync::OwnedMutexGuard<()> {
        lock_gate(&self.permission_ops, session_id).await
    }

    fn spawn_task<F>(&self, future: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let mut tasks = self.tasks.lock().unwrap_or_else(|p| p.into_inner());
        while tasks.try_join_next().is_some() {}
        tasks.spawn(future);
    }

    /// The cached agent base environment (captured once lazily, refreshed by
    /// [`Self::recapture_base_env`] when the user runs Check again).
    async fn base_env(&self) -> Arc<AgentBaseEnv> {
        if let Some(env) = self.base_env.read().await.as_ref() {
            return Arc::clone(env);
        }
        let snapshot = self.snapshot.clone();
        let env = Arc::new(
            tokio::task::spawn_blocking(move || AgentBaseEnv::resolve(&snapshot))
                .await
                .expect("the environment capture task panicked"),
        );
        *self.base_env.write().await = Some(Arc::clone(&env));
        env
    }

    /// Re-captures the login-shell environment and replaces the cached base
    /// environment, so a tool installed after launch is seen without restart.
    async fn recapture_base_env(&self) -> Arc<AgentBaseEnv> {
        // Unix re-runs the login shell capture. Windows has no login-shell
        // capture: "Check again" must re-read the process environment rather
        // than reusing the launch snapshot (KYO-1029 platform requirement).
        #[cfg(unix)]
        let snapshot = self.snapshot.clone();
        #[cfg(not(unix))]
        let snapshot = UserEnv::snapshot();
        let env = Arc::new(
            tokio::task::spawn_blocking(move || AgentBaseEnv::resolve(&snapshot))
                .await
                .expect("the environment capture task panicked"),
        );
        *self.base_env.write().await = Some(Arc::clone(&env));
        env
    }

    fn mcp_servers(&self, binding_token: &str) -> Vec<McpServer> {
        vec![McpServer::Stdio(
            McpServerStdio::new("kyomi", &self.bridge_program)
                .args(vec!["--mcp-stdio-bridge".to_string()])
                .env(vec![
                    EnvVariable::new("KYOMI_MCP_URL", &self.mcp_url),
                    EnvVariable::new("KYOMI_CHAT_BINDING", binding_token),
                ]),
        )]
    }

    fn spawn_stop_sequence(self: &Arc<Self>, session_id: &str, generation: u64) {
        self.spawn_stop_sequence_with(session_id, generation, true);
    }

    fn spawn_stop_sequence_with(
        self: &Arc<Self>,
        session_id: &str,
        generation: u64,
        wait_for_prompt: bool,
    ) {
        {
            let mut chats = self.lock_chats();
            let Some(entry) = chats.entries.get_mut(session_id) else {
                return;
            };
            if entry.generation != generation {
                return;
            }
            if matches!(entry.state, ChatState::Stopping) {
                return;
            }
            entry.set_state(ChatState::Stopping);
            if let Some(gate) = &entry.start {
                gate.cancel.cancel();
            }
        }
        self.spawn_stop_task(session_id, generation, wait_for_prompt);
    }

    fn spawn_stop_task(self: &Arc<Self>, session_id: &str, generation: u64, wait_for_prompt: bool) {
        let host = Arc::clone(self);
        let session_id = session_id.to_string();
        self.spawn_task(async move {
            stop_sequence(host, session_id, generation, wait_for_prompt).await;
        });
    }

    /// Shutdown must stop an entry even when a normal stop sequence is already
    /// waiting out the 5 s cancel-response window.
    fn spawn_force_stop(self: &Arc<Self>, session_id: &str, generation: u64) {
        let matched = {
            let mut chats = self.lock_chats();
            let Some(entry) = chats.entries.get_mut(session_id) else {
                return;
            };
            if entry.generation != generation {
                return;
            }
            if !matches!(entry.state, ChatState::Stopping) {
                entry.set_state(ChatState::Stopping);
            }
            if let Some(gate) = &entry.start {
                gate.cancel.cancel();
            }
            true
        };
        if matched {
            self.spawn_stop_task(session_id, generation, false);
        }
    }

    /// Atomically refuses to stop a live turn and starts stopping any idle,
    /// starting or already-stopping entry. Returns the generation's stop signal
    /// when there is an entry to wait for.
    fn begin_stop_for_restart(
        self: &Arc<Self>,
        session_id: &str,
    ) -> Result<Option<watch::Receiver<bool>>, kyomi_core::Error> {
        let mut chats = self.lock_chats();
        if chats.shutting_down {
            return Err(kyomi_core::Error::ServiceUnavailable(
                "The host is shutting down".into(),
            ));
        }
        let Some(entry) = chats.entries.get_mut(session_id) else {
            return Ok(None);
        };
        if matches!(
            entry.state,
            ChatState::Running { .. } | ChatState::Starting { run_id: Some(_) }
        ) {
            return Err(kyomi_core::Error::Conflict(
                "The agent is still answering; stop it first".into(),
            ));
        }
        let stopped = entry.stopped.clone();
        if !matches!(entry.state, ChatState::Stopping) {
            let generation = entry.generation;
            entry.set_state(ChatState::Stopping);
            if let Some(gate) = &entry.start {
                gate.cancel.cancel();
            }
            drop(chats);
            self.spawn_stop_task(session_id, generation, true);
        }
        Ok(Some(stopped))
    }

    fn stopped_by_host(&self, session_id: &str, generation: u64) -> bool {
        let chats = self.lock_chats();
        match chats.entries.get(session_id) {
            Some(entry) if entry.generation == generation => {
                matches!(entry.state, ChatState::Stopping)
            }
            _ => true,
        }
    }

    fn is_shutting_down(&self) -> bool {
        self.lock_chats().shutting_down
    }

    fn is_released(&self, session_id: &str) -> bool {
        self.lock_chats().releases.contains_key(session_id)
    }

    fn release_hold(self: &Arc<Self>, session_id: String, release_id: u64) -> ReleaseHold {
        let host = self.clone();
        ReleaseHold::new(session_id, release_id, move |session_id, release_id| {
            host.rollback_release(session_id, release_id);
        })
    }

    fn rollback_release(&self, session_id: &str, release_id: u64) {
        {
            let mut chats = self.lock_chats();
            if let Some(state) = chats.releases.get_mut(session_id) {
                state.active.remove(&release_id);
                if state.active.is_empty() && !state.terminal {
                    chats.releases.remove(session_id);
                }
            }
        }
        self.release_notify.notify_waiters();
    }
}

async fn lock_gate(
    gates: &StdMutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>,
    key: &str,
) -> tokio::sync::OwnedMutexGuard<()> {
    let lock = {
        let mut map = gates.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        map.retain(|_, weak| weak.strong_count() > 0);
        match map.get(key).and_then(Weak::upgrade) {
            Some(existing) => existing,
            None => {
                let fresh = Arc::new(tokio::sync::Mutex::new(()));
                map.insert(key.to_string(), Arc::downgrade(&fresh));
                fresh
            }
        }
    };
    lock.lock_owned().await
}

/// Whether this turn's durable run still exists for its session. A chat delete
/// cascades its runs away, so a run that vanished cannot start a process.
async fn turn_run_exists(host: &HostInner, meta: &TurnMeta) -> kyomi_core::Result<bool> {
    chat_service::conversation_run_exists(&host.db, &meta.session_id, &meta.run_id).await
}

fn stopped_failure(meta: &TurnMeta, tracker: &AgentThinkingTracker) -> LocalAgentFailure {
    LocalAgentFailure {
        kind: LocalAgentErrorKind::StoppedByKyomi,
        message: "The agent was stopped.".to_string(),
        agent_name: meta.agent_name.clone(),
        thinking_events: tracker.get_events_for_storage(),
    }
}

fn run_check_failure(
    meta: &TurnMeta,
    tracker: &AgentThinkingTracker,
    error: kyomi_core::Error,
) -> LocalAgentFailure {
    LocalAgentFailure {
        kind: LocalAgentErrorKind::AgentError,
        message: format!("Could not verify the chat run: {}", error.user_message()),
        agent_name: meta.agent_name.clone(),
        thinking_events: tracker.get_events_for_storage(),
    }
}

/// Reads the agent's permission requests for one chat's live connection.
/// Each request enters the chat's pending registry and is shown in the UI;
/// when the stream closes (connection ended or process crashed), whatever is
/// still pending is answered `cancelled` (when the connection is up) and
/// resolved in the UI (design §6.4).
async fn run_permission_pump(
    host: Arc<HostInner>,
    session_id: String,
    generation: u64,
    mut permissions: PermissionStream,
) {
    while let Some(request) = permissions.recv().await {
        register_permission_request(&host, &session_id, generation, request).await;
    }
    resolve_pending_permissions(&host, &session_id, generation).await;
}

async fn register_permission_request(
    host: &HostInner,
    session_id: &str,
    generation: u64,
    request: PermissionRequest,
) {
    let request_id = request.request_id();
    let session = match chat_service::get_session(&host.db, session_id).await {
        Ok(Some(session)) => session,
        Ok(None) => {
            let _ = request.cancel();
            return;
        }
        Err(error) => {
            tracing::warn!(%error, "could not read the chat for a permission request");
            let _ = request.cancel();
            return;
        }
    };
    let view = permission_request_view(&request_id, request.request());
    let tool_title = permission_tool_title(request.request());
    let timestamp = chrono::Utc::now().to_rfc3339();
    let _op = host.lock_permission_op(session_id).await;
    let (sender, message_id) = {
        let mut chats = host.lock_chats();
        let Some(entry) = chats.entries.get_mut(session_id) else {
            drop(chats);
            let _ = request.cancel();
            return;
        };
        if entry.generation != generation || !matches!(entry.state, ChatState::Running { .. }) {
            drop(chats);
            tracing::debug!(
                session_id,
                generation,
                "cancelling a permission request outside a running turn"
            );
            let _ = request.cancel();
            return;
        }
        if entry.pending_permissions.contains_key(&request_id) {
            tracing::warn!(
                session_id,
                generation,
                "duplicate local-agent permission request id"
            );
            drop(chats);
            let _ = request.cancel();
            return;
        }
        let message_id = entry.permission_message_id.clone();
        entry.next_permission_seq += 1;
        let seq = entry.next_permission_seq;
        entry.pending_permissions.insert(
            request_id.clone(),
            PendingPermission {
                view: view.clone(),
                request,
                tool_title: tool_title.clone(),
                timestamp: timestamp.clone(),
                seq,
                user_id: session.user_id.clone(),
                workspace_id: session.workspace_id.clone(),
                message_id: message_id.clone(),
            },
        );
        (entry.permission_events.clone(), message_id)
    };
    if let Some(sender) = sender {
        let _ = sender.send(PermissionTimelineEvent {
            request_id,
            tool_title,
            timestamp,
            outcome: None,
        });
    }
    enqueue_permission_frame(
        host,
        session_id,
        PermissionFrame {
            user_id: session.user_id,
            workspace_id: session.workspace_id,
            message_id,
            event: LocalAgentPermissionEvent::pending(view),
        },
    );
}

/// Marks a fenced entry `Stopping` (so a racing permission registration is
/// refused and cancelled rather than inserted) and resolves whatever is
/// already pending. Used by every removal path that does not go through
/// `stop_sequence` (connection-end cleanup, failed starts, authenticate retire).
async fn stop_and_resolve_pending(host: &HostInner, session_id: &str, generation: u64) {
    {
        let mut chats = host.lock_chats();
        if let Some(entry) = chats.entries.get_mut(session_id)
            && entry.generation == generation
            && !matches!(entry.state, ChatState::Stopping)
        {
            entry.set_state(ChatState::Stopping);
            if let Some(gate) = &entry.start {
                gate.cancel.cancel();
            }
        }
    }
    resolve_pending_permissions(host, session_id, generation).await;
}

/// Cancels the drained pending responders, records each outcome on the
/// turn's timeline and enqueues its resolved UI frame, all synchronously in
/// FIFO order for the chat's session outbox.
fn cancel_pending_permissions(
    host: &HostInner,
    session_id: &str,
    pending: Vec<PendingPermission>,
    sender: Option<&mpsc::UnboundedSender<PermissionTimelineEvent>>,
) {
    let mut pending = pending;
    pending.sort_by_key(|pending| pending.seq);
    for pending in pending {
        let PendingPermission {
            view,
            request,
            tool_title,
            timestamp,
            user_id,
            workspace_id,
            message_id,
            ..
        } = pending;
        if let Err(error) = request.cancel() {
            tracing::debug!(%error, "could not answer a pending permission request as cancelled");
        }
        if let Some(sender) = sender {
            let _ = sender.send(PermissionTimelineEvent {
                request_id: view.request_id.clone(),
                tool_title,
                timestamp,
                outcome: Some(CANCELLED_OUTCOME_LABEL.to_string()),
            });
        }
        enqueue_permission_frame(
            host,
            session_id,
            PermissionFrame {
                user_id,
                workspace_id,
                message_id,
                event: LocalAgentPermissionEvent::resolved(&view.request_id),
            },
        );
    }
}

fn create_permission_outbox(
    state: &mut PermissionOutboxState,
    session_id: &str,
    frame: PermissionFrame,
) -> (u64, mpsc::UnboundedReceiver<PermissionFrame>) {
    state.next_id = state.next_id.wrapping_add(1);
    let id = state.next_id;
    let (sender, receiver) = mpsc::unbounded_channel();
    let _ = sender.send(frame);
    state.channels.insert(
        session_id.to_string(),
        PermissionOutboxChannel { id, sender },
    );
    state.active_workers += 1;
    (id, receiver)
}

fn enqueue_permission_frame(host: &HostInner, session_id: &str, frame: PermissionFrame) {
    let (id, receiver) = {
        let mut state = host
            .permission_outboxes
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match state.channels.get(session_id) {
            Some(channel) => match channel.sender.send(frame) {
                Ok(()) => return,
                Err(error) => {
                    state.channels.remove(session_id);
                    create_permission_outbox(&mut state, session_id, error.0)
                }
            },
            None => create_permission_outbox(&mut state, session_id, frame),
        }
    };
    spawn_permission_frame_worker(host, session_id, id, receiver);
}

fn spawn_permission_frame_worker(
    host: &HostInner,
    session_id: &str,
    id: u64,
    mut frames: mpsc::UnboundedReceiver<PermissionFrame>,
) {
    let outboxes = Arc::clone(&host.permission_outboxes);
    let ws_manager = host.ws_manager.clone();
    let session_id = session_id.to_string();
    host.spawn_task(async move {
        let mut pending = frames.recv().await;
        while let Some(frame) = pending {
            kyomi_auth::websocket::helpers::send_local_agent_permission(
                ws_manager.for_workspace(&frame.workspace_id),
                &frame.user_id,
                &session_id,
                frame.message_id.as_deref(),
                &frame.event,
            )
            .await;
            let mut state = outboxes
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            pending = match frames.try_recv() {
                Ok(frame) => Some(frame),
                Err(mpsc::error::TryRecvError::Empty) => {
                    if state
                        .channels
                        .get(&session_id)
                        .is_some_and(|channel| channel.id == id)
                    {
                        state.channels.remove(&session_id);
                    }
                    None
                }
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    if state
                        .channels
                        .get(&session_id)
                        .is_some_and(|channel| channel.id == id)
                    {
                        state.channels.remove(&session_id);
                    }
                    None
                }
            };
        }
        let notify = {
            let mut state = outboxes
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.active_workers = state.active_workers.saturating_sub(1);
            state.active_workers == 0
        };
        if notify {
            outboxes.drained.notify_waiters();
        }
    });
}

/// Drains and resolves every pending permission request of one chat generation.
async fn resolve_pending_permissions(host: &HostInner, session_id: &str, generation: u64) {
    let _op = host.lock_permission_op(session_id).await;
    let mut chats = host.lock_chats();
    let Some(entry) = chats.entries.get_mut(session_id) else {
        return;
    };
    if entry.generation != generation {
        return;
    }
    let pending: Vec<PendingPermission> = std::mem::take(&mut entry.pending_permissions)
        .into_values()
        .collect();
    let sender = entry.permission_events.clone();
    drop(chats);
    cancel_pending_permissions(host, session_id, pending, sender.as_ref());
}

async fn answer_permission_request(
    host: &HostInner,
    session_id: &str,
    request_id: &str,
    option_id: &str,
) -> kyomi_core::Result<()> {
    let _op = host.lock_permission_op(session_id).await;
    let (sender, pending, outcome_label) = {
        let mut chats = host.lock_chats();
        let Some(entry) = chats.entries.get_mut(session_id) else {
            return Err(kyomi_core::Error::NotFound(
                "Permission request not found".into(),
            ));
        };
        if matches!(entry.state, ChatState::Stopping) {
            return Err(kyomi_core::Error::Conflict(
                "The agent is stopping".into(),
            ));
        }
        let label = {
            let Some(pending) = entry.pending_permissions.get(request_id) else {
                return Err(kyomi_core::Error::NotFound(
                    "Permission request not found".into(),
                ));
            };
            let Some(option) = pending
                .view
                .options
                .iter()
                .find(|option| option.option_id == option_id)
            else {
                return Err(kyomi_core::Error::BadRequest(
                    "That answer is not one of the agent's options".into(),
                ));
            };
            option_outcome_label(option)
        };
        let Some(pending) = entry.pending_permissions.remove(request_id) else {
            return Err(kyomi_core::Error::NotFound(
                "Permission request not found".into(),
            ));
        };
        (entry.permission_events.clone(), pending, label)
    };
    let PendingPermission {
        view,
        request,
        tool_title,
        timestamp,
        user_id,
        workspace_id,
        message_id,
        ..
    } = pending;
    let delivered = request.select(option_id.to_string());
    let report = answer_report(delivered, outcome_label, &view.request_id);
    if let Some(sender) = sender {
        let _ = sender.send(PermissionTimelineEvent {
            request_id: view.request_id,
            tool_title,
            timestamp,
            outcome: Some(report.timeline_outcome),
        });
    }
    // The frame goes to the chat's session FIFO outbox under the same gate
    // that removed the pending entry, so pending/resolved order cannot invert.
    enqueue_permission_frame(
        host,
        session_id,
        PermissionFrame {
            user_id,
            workspace_id,
            message_id,
            event: report.resolved,
        },
    );
    report.result
}

/// What an answer attempt records and sends. A failed delivery means the
/// connection is already gone: resolve the request the same way connection-down
/// cleanup does (Cancelled timeline, resolved card, no invented selection) and
/// return the error; never record the selected option as if the agent had
/// received it.
struct AnswerReport {
    timeline_outcome: String,
    resolved: LocalAgentPermissionEvent,
    result: kyomi_core::Result<()>,
}

fn answer_report(
    delivered: Result<(), ConnectionError>,
    selected_outcome: String,
    request_id: &str,
) -> AnswerReport {
    let (timeline_outcome, result) = match delivered {
        Ok(()) => (selected_outcome, Ok(())),
        Err(error) => (
            CANCELLED_OUTCOME_LABEL.to_string(),
            Err(kyomi_core::Error::BadRequest(format!(
                "Could not deliver the answer to the agent: {error}"
            ))),
        ),
    };
    AnswerReport {
        timeline_outcome,
        resolved: LocalAgentPermissionEvent::resolved(request_id),
        result,
    }
}

fn pending_permissions_for_chat(host: &HostInner, session_id: &str) -> Vec<PermissionRequestView> {
    let chats = host.lock_chats();
    let Some(entry) = chats.entries.get(session_id) else {
        return Vec::new();
    };
    let mut pending: Vec<&PendingPermission> = entry.pending_permissions.values().collect();
    pending.sort_by_key(|pending| pending.seq);
    pending
        .into_iter()
        .map(|pending| pending.view.clone())
        .collect()
}

fn new_binding_token() -> String {
    kyomi_auth::redis_ops::generate_token()
}

fn last_bytes(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut start = text.len() - max;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

fn crash_message(agent_name: &str, exit: Option<ExitInfo>, stderr_tail: &str) -> String {
    let mut message = match exit {
        Some(info) => format!("{agent_name} stopped unexpectedly ({info})."),
        None => format!("{agent_name} stopped unexpectedly."),
    };
    let tail = last_bytes(stderr_tail, CRASH_STDERR_BYTES).trim();
    if !tail.is_empty() {
        message.push_str(" Last output: ");
        message.push_str(tail);
    }
    message
}

fn auth_method_views(methods: &[AuthMethod], recipe: Option<&AgentRecipe>) -> Vec<AuthMethodView> {
    methods
        .iter()
        .filter_map(|method| match method {
            AuthMethod::Agent(agent) => Some(AuthMethodView {
                id: agent.id.0.to_string(),
                name: agent.name.clone(),
                description: agent.description.clone(),
                kind: AuthMethodKind::Agent,
            }),
            AuthMethod::Terminal(terminal) => {
                let mut command = recipe.map(|r| r.command.clone()).unwrap_or_default();
                for arg in &terminal.args {
                    if !command.is_empty() {
                        command.push(' ');
                    }
                    command.push_str(arg);
                }
                Some(AuthMethodView {
                    id: terminal.id.0.to_string(),
                    name: terminal.name.clone(),
                    description: terminal.description.clone(),
                    kind: AuthMethodKind::Terminal { command },
                })
            }
            _ => None,
        })
        .collect()
}

fn connection_failure(
    agent_name: &str,
    error: &ConnectionError,
    recipe: Option<&AgentRecipe>,
) -> (LocalAgentErrorKind, String) {
    match error {
        ConnectionError::StdioTaken => (
            LocalAgentErrorKind::SpawnFailed,
            format!("{agent_name} could not be started: {error}"),
        ),
        ConnectionError::ProtocolMismatch { .. } => {
            (LocalAgentErrorKind::ProtocolMismatch, error.to_string())
        }
        ConnectionError::AuthRequired { auth_methods } => (
            LocalAgentErrorKind::AuthRequired {
                methods: auth_method_views(auth_methods, recipe),
            },
            format!("Sign in to {agent_name}"),
        ),
        ConnectionError::TransportEnded { exit, stderr_tail } => (
            LocalAgentErrorKind::Crashed,
            crash_message(agent_name, *exit, stderr_tail),
        ),
        ConnectionError::Agent { message, .. } => (
            LocalAgentErrorKind::AgentError,
            prompt_error_message(agent_name, message),
        ),
    }
}

fn core_error_from_start(kind: &LocalAgentErrorKind, message: String) -> kyomi_core::Error {
    match kind {
        LocalAgentErrorKind::NotFound => kyomi_core::Error::NotFound(message),
        _ => kyomi_core::Error::BadRequest(message),
    }
}

fn not_configured_failure(agent_id: &str, error: ConfigError) -> LocalAgentFailure {
    let message = match error {
        ConfigError::NoSuchAgent(_) => "This chat's agent is no longer configured".to_string(),
        other => format!("This chat's agent is no longer configured ({other})"),
    };
    LocalAgentFailure {
        kind: LocalAgentErrorKind::NotConfigured,
        message,
        agent_name: agent_id.to_string(),
        thinking_events: Vec::new(),
    }
}

async fn run_start_task(
    host: Arc<HostInner>,
    session_id: String,
    generation: u64,
    agent_id: String,
    token: String,
    open_session: bool,
    handle: StartHandle,
) {
    let outcome = start_agent(
        host,
        &session_id,
        generation,
        &agent_id,
        &token,
        open_session,
        &handle.cancel,
    )
    .await;
    handle.outcome_tx.send_replace(Some(outcome));
}

async fn start_agent(
    host: Arc<HostInner>,
    session_id: &str,
    generation: u64,
    agent_id: &str,
    token: &str,
    open_session: bool,
    cancel: &CancellationToken,
) -> StartOutcome {
    let recipe = match host.config.recipe(agent_id) {
        Ok(recipe) => recipe,
        Err(error) => {
            let failure = not_configured_failure(agent_id, error);
            return StartOutcome::Failed {
                kind: failure.kind,
                message: failure.message,
            };
        }
    };
    let agent_name = recipe.name.clone();
    let base_env = host.base_env().await;
    let command = match crate::discovery::resolve_in(base_env.as_ref(), &recipe.command) {
        Ok(command) => command,
        Err(_) => {
            return StartOutcome::Failed {
                kind: LocalAgentErrorKind::NotFound,
                message: format!(
                    "{agent_name} isn't installed or isn't on your PATH: `{}`",
                    recipe.command
                ),
            };
        }
    };
    if cancel.is_cancelled() {
        return StartOutcome::Stopped;
    }
    let mut process = match host
        .spawner
        .spawn(SpawnRequest {
            session_id,
            command: &command,
            args: &recipe.args,
            base_env: base_env.as_ref(),
            agent_env: &recipe.env,
        })
        .await
    {
        Ok(process) => process,
        Err(error) => {
            return StartOutcome::Failed {
                kind: LocalAgentErrorKind::SpawnFailed,
                message: format!("Could not start {agent_name}: {error}"),
            };
        }
    };
    if cancel.is_cancelled() {
        process.stop(STOP_GRACE).await;
        return StartOutcome::Stopped;
    }

    let started = tokio::select! {
        result = AcpConnection::start(&mut process) => Some(result),
        _ = cancel.cancelled() => None,
    };
    let mut connection = match started {
        None => {
            process.stop(STOP_GRACE).await;
            return StartOutcome::Stopped;
        }
        Some(Err(error)) => {
            process.stop(STOP_GRACE).await;
            let (kind, message) = connection_failure(&agent_name, &error, Some(&recipe));
            return StartOutcome::Failed { kind, message };
        }
        Some(Ok(connection)) => connection,
    };
    connection.set_session_meta(session_meta(agent_id, &base_env));
    if cancel.is_cancelled() {
        drop(connection);
        process.stop(STOP_GRACE).await;
        return StartOutcome::Stopped;
    }

    let updates = connection.take_updates();
    let events = connection.take_events();
    let permissions = connection.take_permissions();
    if let Some(permissions) = permissions {
        host.spawn_task(run_permission_pump(
            Arc::clone(&host),
            session_id.to_string(),
            generation,
            permissions,
        ));
    }
    let Some(updates) = updates else {
        drop(connection);
        process.stop(STOP_GRACE).await;
        return StartOutcome::Failed {
            kind: LocalAgentErrorKind::SpawnFailed,
            message: format!("{agent_name} did not provide its update stream"),
        };
    };
    let connection = Arc::new(connection);
    let work_dir = process.work_dir().to_path_buf();

    let (acp_session_id, auth_methods) = if open_session {
        let mcp_servers = host.mcp_servers(token);
        let result = tokio::select! {
            result = connection.new_session(&work_dir, mcp_servers) => Some(result),
            _ = cancel.cancelled() => None,
        };
        match result {
            None => {
                drop(connection);
                process.stop(STOP_GRACE).await;
                return StartOutcome::Stopped;
            }
            Some(Ok(response)) => (Some(response.session_id), None),
            Some(Err(ConnectionError::AuthRequired { auth_methods })) => (None, Some(auth_methods)),
            Some(Err(error)) => {
                drop(connection);
                process.stop(STOP_GRACE).await;
                let (kind, message) = connection_failure(&agent_name, &error, Some(&recipe));
                return StartOutcome::Failed { kind, message };
            }
        }
    } else {
        (None, None)
    };

    let live = Arc::new(LiveAgent {
        process,
        connection,
        acp_session_id: StdMutex::new(acp_session_id),
        updates: StdMutex::new(Some(updates)),
        first_prompt: AtomicBool::new(true),
        owner: OwnerCell::default(),
    });
    if let Some(events) = events {
        host.spawn_task(agent_options::run_option_events(
            Arc::clone(&host),
            session_id.to_string(),
            generation,
            agent_id.to_string(),
            Arc::clone(&live.connection),
            Arc::clone(&live.owner),
            events,
        ));
    }
    let published = {
        let mut chats = host.lock_chats();
        match chats.entries.get_mut(session_id) {
            Some(entry)
                if entry.generation == generation
                    && !matches!(entry.state, ChatState::Stopping)
                    && !cancel.is_cancelled() =>
            {
                entry.live = Some(Arc::clone(&live));
                true
            }
            _ => false,
        }
    };
    if !published {
        live.process.stop(STOP_GRACE).await;
        return StartOutcome::Stopped;
    }
    spawn_live_watcher(&host, session_id, generation, Arc::clone(&live));
    match auth_methods {
        Some(methods) => StartOutcome::AuthRequired { methods },
        None => StartOutcome::Live(live),
    }
}

struct StartHandle {
    gate: Arc<StartGate>,
    cancel: CancellationToken,
    outcome_tx: watch::Sender<Option<StartOutcome>>,
}

fn new_start_handle() -> StartHandle {
    let cancel = CancellationToken::new();
    let (outcome_tx, outcome_rx) = watch::channel(None);
    let gate = Arc::new(StartGate {
        cancel: cancel.clone(),
        outcome: outcome_rx,
    });
    StartHandle {
        gate,
        cancel,
        outcome_tx,
    }
}

/// Spawns a start task for an entry whose `start` gate is already stored.
fn launch_start(
    host: &Arc<HostInner>,
    session_id: &str,
    generation: u64,
    agent_id: &str,
    token: &str,
    open_session: bool,
    handle: StartHandle,
) {
    let host_task = Arc::clone(host);
    let session = session_id.to_string();
    let agent = agent_id.to_string();
    let token = token.to_string();
    host.spawn_task(async move {
        run_start_task(
            host_task,
            session,
            generation,
            agent,
            token,
            open_session,
            handle,
        )
        .await;
    });
}

fn insert_entry_locked(
    chats: &mut Chats,
    session_id: &str,
    agent_id: &str,
    state: ChatState,
) -> (u64, String, StartHandle) {
    let generation = {
        chats.next_generation += 1;
        chats.next_generation
    };
    let token = new_binding_token();
    chats.bindings.insert(
        token.clone(),
        Binding {
            session_id: session_id.to_string(),
            generation,
        },
    );
    let (state_tx, _) = watch::channel(state.clone());
    let (stopped_tx, stopped) = watch::channel(false);
    let start = new_start_handle();
    let entry = ChatAgent {
        generation,
        state,
        state_tx,
        live: None,
        start: Some(Arc::clone(&start.gate)),
        binding_token: token.clone(),
        agent_id: agent_id.to_string(),
        prompt: None,
        stopped,
        stopped_tx,
        pending_permissions: HashMap::new(),
        next_permission_seq: 0,
        permission_events: None,
        permission_message_id: None,
        prepared: Prepared::No,
    };
    chats.entries.insert(session_id.to_string(), entry);
    (generation, token, start)
}

async fn wait_for_connection_ended(mut ended: watch::Receiver<bool>) {
    let _ = ended.wait_for(|closed| *closed).await;
}

/// Watches one live process/connection for an exit while its chat is idle
/// (design §4.4): the entry and its binding token are retired for this
/// generation only, so the next turn starts a fresh process.
fn spawn_live_watcher(
    host: &Arc<HostInner>,
    session_id: &str,
    generation: u64,
    live: Arc<LiveAgent>,
) {
    let watcher_host = Arc::clone(host);
    let session_id = session_id.to_string();
    let ended = live.connection.ended();
    host.spawn_task(async move {
        let host = watcher_host;
        tokio::select! {
            _ = live.process.finished() => {}
            _ = wait_for_connection_ended(ended) => {}
        }
        // An agent may exit while its final prompt response is still being
        // processed (state `Running`) or while an open session is starting.
        // Keep watching the generation until the entry becomes idle or is
        // removed, so an exit during that transition still retires the entry
        // and revokes its binding token (design §4.4).
        loop {
            enum WatchStep {
                Claimed,
                Leave,
                Wait(watch::Receiver<ChatState>),
            }
            let step = {
                let mut chats = host.lock_chats();
                match chats.entries.get_mut(&session_id) {
                    Some(entry) if entry.generation == generation => match entry.state.clone() {
                        ChatState::Idle | ChatState::Starting { run_id: None } => {
                            entry.set_state(ChatState::Stopping);
                            if let Some(gate) = &entry.start {
                                gate.cancel.cancel();
                            }
                            WatchStep::Claimed
                        }
                        ChatState::Stopping => WatchStep::Leave,
                        ChatState::Running { .. } | ChatState::Starting { run_id: Some(_) } => {
                            WatchStep::Wait(entry.state_tx.subscribe())
                        }
                    },
                    _ => WatchStep::Leave,
                }
            };
            match step {
                WatchStep::Claimed => {
                    tracing::debug!(%session_id, generation, "local agent ended while idle");
                    resolve_pending_permissions(&host, &session_id, generation).await;
                    live.process.stop(STOP_GRACE).await;
                    agent_options::remove_unused_work_dir(&host, &session_id, generation).await;
                    remove_entry_fenced(&host, &session_id, generation);
                    return;
                }
                WatchStep::Leave => return,
                WatchStep::Wait(mut state) => {
                    if state
                        .wait_for(|state| {
                            !matches!(
                                state,
                                ChatState::Running { .. }
                                    | ChatState::Starting { run_id: Some(_) }
                            )
                        })
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            }
        }
    });
}

fn remove_entry_fenced(host: &HostInner, session_id: &str, generation: u64) -> bool {
    let mut chats = host.lock_chats();
    let Some(entry) = chats.entries.get(session_id) else {
        return false;
    };
    if entry.generation != generation {
        return false;
    }
    let token = entry.binding_token.clone();
    let stopped_tx = entry.stopped_tx.clone();
    chats.entries.remove(session_id);
    if chats
        .bindings
        .get(&token)
        .is_some_and(|binding| binding.generation == generation)
    {
        chats.bindings.remove(&token);
    }
    stopped_tx.send_replace(true);
    true
}

async fn stop_sequence(
    host: Arc<HostInner>,
    session_id: String,
    generation: u64,
    wait_for_prompt: bool,
) {
    let snapshot = {
        let mut chats = host.lock_chats();
        let Some(entry) = chats.entries.get_mut(&session_id) else {
            return;
        };
        if entry.generation != generation {
            return;
        }
        entry.set_state(ChatState::Stopping);
        (
            entry.live.clone(),
            entry.start.clone(),
            entry.prompt.clone(),
        )
    };
    let (mut live, gate, prompt) = snapshot;

    if wait_for_prompt
        && let Some(live) = &live
        && prompt.is_some()
        && let Some(session) = live.session_id()
        && let Err(error) = live.connection.cancel(&session)
    {
        tracing::debug!(%error, generation, "could not send session/cancel");
    }

    // Answer every pending permission request as cancelled before waiting
    // for the agent's prompt response (design §4.3 step 2).
    resolve_pending_permissions(&host, &session_id, generation).await;

    if live.is_none()
        && let Some(gate) = &gate
    {
        let mut outcome = gate.outcome.clone();
        let _ = outcome.wait_for(|value| value.is_some()).await;
    }
    if live.is_none() {
        live = {
            let chats = host.lock_chats();
            chats
                .entries
                .get(&session_id)
                .filter(|entry| entry.generation == generation)
                .and_then(|entry| entry.live.clone())
        };
    }

    if wait_for_prompt
        && let Some(prompt) = &prompt
    {
        let mut done = prompt.subscribe();
        let _ = tokio::time::timeout(CANCEL_RESPONSE_WAIT, done.wait_for(|done| *done)).await;
    }

    if let Some(live) = &live {
        live.process.stop(STOP_GRACE).await;
    }

    if let Some(prompt) = &prompt {
        prompt.abort_and_wait().await;
    }

    agent_options::remove_unused_work_dir(&host, &session_id, generation).await;
    remove_entry_fenced(&host, &session_id, generation);
    tracing::debug!(%session_id, generation, "local agent stopped");
}

async fn apply_effects(
    host: &HostInner,
    turn: &TurnMeta,
    tracker: &mut AgentThinkingTracker,
    effects: Vec<Effect>,
) {
    // A thought being written changes the record only; anything else in the
    // timeline is a step boundary, where the record is saved.
    let changed = effects
        .iter()
        .any(|e| matches!(e, Effect::UpsertThinking(_) | Effect::ThoughtComplete { .. }));
    let boundary = effects.iter().any(|effect| match effect {
        Effect::ThoughtComplete { .. } => true,
        Effect::UpsertThinking(event) => event.event_type != ThinkingEventType::AgentThought,
        Effect::StreamText { .. } | Effect::SetTitleIfUntitled { .. } => false,
    });
    for effect in effects {
        match effect {
            Effect::StreamText {
                content,
                content_offset,
            } => {
                kyomi_auth::websocket::helpers::send_chat_stream(
                    host.ws_manager.for_workspace(&turn.workspace_id),
                    &turn.user_id,
                    &turn.session_id,
                    &turn.assistant_message_id,
                    &content,
                    content_offset,
                    Some("chat"),
                )
                .await;
            }
            Effect::UpsertThinking(event) => {
                tracker.upsert_event(event).await;
            }
            Effect::ThoughtComplete { event_id } => {
                store_full_text(host, &turn.assistant_message_id, tracker, &event_id).await;
            }
            Effect::SetTitleIfUntitled { title } => {
                match chat_service::get_session(&host.db, &turn.session_id).await {
                    Ok(Some(session))
                        if session
                            .title
                            .as_deref()
                            .is_none_or(|current| current.trim().is_empty()) =>
                    {
                        match chat_service::update_session_title(&host.db, &turn.session_id, &title)
                            .await
                        {
                            Ok(true) => {
                                kyomi_auth::websocket::helpers::send_title_update(
                                    host.ws_manager.for_workspace(&turn.workspace_id),
                                    &turn.user_id,
                                    &turn.session_id,
                                    &title,
                                )
                                .await;
                            }
                            Ok(false) => {}
                            Err(error) => {
                                tracing::warn!(%error, "could not set the chat title");
                            }
                        }
                    }
                    Ok(_) => {}
                    Err(error) => {
                        tracing::warn!(%error, "could not read the chat title");
                    }
                }
            }
        }
    }
    if changed {
        turn.steps.record(&turn.agent_id, &turn.agent_name, tracker);
    }
    if boundary {
        turn.steps.save().await;
    }
}

struct TurnGuard {
    host: Arc<HostInner>,
    session_id: String,
    generation: u64,
    armed: bool,
}

impl TurnGuard {
    fn new(host: Arc<HostInner>, session_id: String, generation: u64) -> Self {
        Self {
            host,
            session_id,
            generation,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TurnGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.host
            .spawn_stop_sequence(&self.session_id, self.generation);
    }
}

enum FenceSnapshot {
    Gone,
    Terminal,
    Active,
}

enum StartDecision {
    Reuse {
        generation: u64,
        live: Arc<LiveAgent>,
    },
    Start {
        generation: u64,
        gate: Arc<StartGate>,
    },
    WaitState {
        generation: u64,
        state: watch::Receiver<ChatState>,
    },
    WaitStopped {
        generation: u64,
        stopped: watch::Receiver<bool>,
    },
    StopOld {
        generation: u64,
        stopped: watch::Receiver<bool>,
    },
    ShuttingDown,
    Released,
}

fn decide_turn(host: &Arc<HostInner>, meta: &TurnMeta) -> StartDecision {
    let mut chats = host.lock_chats();
    if chats.releases.contains_key(&meta.session_id) {
        return StartDecision::Released;
    }
    if chats.shutting_down {
        return StartDecision::ShuttingDown;
    }
    let Some(entry) = chats.entries.get_mut(&meta.session_id) else {
        let state = ChatState::Starting {
            run_id: Some(meta.run_id.clone()),
        };
        let (generation, token, start) =
            insert_entry_locked(&mut chats, &meta.session_id, &meta.agent_id, state);
        let gate = Arc::clone(&start.gate);
        drop(chats);
        launch_start(
            host,
            &meta.session_id,
            generation,
            &meta.agent_id,
            &token,
            true,
            start,
        );
        return StartDecision::Start { generation, gate };
    };
    let generation = entry.generation;
    entry.prepared = Prepared::No;
    match &entry.state {
        ChatState::Stopping => StartDecision::WaitStopped {
            generation,
            stopped: entry.stopped.clone(),
        },
        ChatState::Starting { .. } | ChatState::Running { .. } => StartDecision::WaitState {
            generation,
            state: entry.state_tx.subscribe(),
        },
        ChatState::Idle => {
            if entry.agent_id != meta.agent_id {
                return StartDecision::StopOld {
                    generation,
                    stopped: entry.stopped.clone(),
                };
            }
            let Some(live) = entry.live.clone() else {
                return StartDecision::StopOld {
                    generation,
                    stopped: entry.stopped.clone(),
                };
            };
            if !live.is_alive() {
                return StartDecision::StopOld {
                    generation,
                    stopped: entry.stopped.clone(),
                };
            }
            entry.set_state(ChatState::Starting {
                run_id: Some(meta.run_id.clone()),
            });
            StartDecision::Reuse { generation, live }
        }
    }
}

/// Waits for a chat's `Starting` state to leave the starting states, or its
/// entry to disappear (stopped). Returns after the state changes.
async fn wait_starting_or_running(mut state: watch::Receiver<ChatState>) {
    let _ = state
        .wait_for(|state| {
            !matches!(
                state,
                ChatState::Starting { .. } | ChatState::Running { .. }
            )
        })
        .await;
}

async fn wait_done(done: &mut watch::Receiver<bool>) {
    let _ = done.wait_for(|done| *done).await;
}

fn put_updates_back(live: &LiveAgent, updates: UpdateStream) {
    *live.updates.lock().unwrap_or_else(|p| p.into_inner()) = Some(updates);
}

async fn build_prompt_blocks(
    host: &HostInner,
    meta: &TurnMeta,
    first_prompt: bool,
) -> Result<Vec<ContentBlock>, String> {
    let mut blocks = Vec::new();
    if first_prompt {
        blocks.push(ContentBlock::Text(TextContent::new(local_agent_preamble())));
        if let Some(transcript) = build_prior_transcript(
            &host.db,
            &host.encryption_key,
            &meta.session_id,
            &meta.assistant_message_id,
        )
        .await
        .map_err(|error| format!("Could not read the chat history: {error}"))?
        {
            blocks.push(ContentBlock::Text(TextContent::new(transcript)));
        }
    }
    blocks.push(ContentBlock::Text(TextContent::new(&meta.user_text)));
    Ok(blocks)
}

/// Adds a permission request or its answer to the timeline: a step boundary.
async fn record_permission(
    meta: &TurnMeta,
    tracker: &mut AgentThinkingTracker,
    event: PermissionTimelineEvent,
) {
    tracker.upsert_event(event.into_thinking_event()).await;
    meta.steps.record(&meta.agent_id, &meta.agent_name, tracker);
    meta.steps.save().await;
}

async fn drain_permission_timeline(
    tracker: &mut AgentThinkingTracker,
    permission_rx: &mut mpsc::UnboundedReceiver<PermissionTimelineEvent>,
) {
    while let Ok(event) = permission_rx.try_recv() {
        tracker.upsert_event(event.into_thinking_event()).await;
    }
}

async fn finish_tracker(
    host: &HostInner,
    meta: &TurnMeta,
    tracker: &mut AgentThinkingTracker,
    permission_rx: &mut mpsc::UnboundedReceiver<PermissionTimelineEvent>,
) -> Vec<serde_json::Value> {
    drain_permission_timeline(tracker, permission_rx).await;
    // The thought still open at the end, and any whose earlier write failed.
    for event_id in tracker.unstored_full_texts().into_keys() {
        store_full_text(host, &meta.assistant_message_id, tracker, &event_id).await;
    }
    tracker.finalize();
    tracker.get_events_for_storage()
}

/// Persists one thought's full text, then lets the chat offer it.
async fn store_full_text(
    host: &HostInner,
    assistant_message_id: &str,
    tracker: &mut AgentThinkingTracker,
    event_id: &str,
) {
    let Some(text) = tracker.unstored_full_text(event_id) else {
        return;
    };
    let full_text = std::collections::HashMap::from([(event_id.to_string(), text.to_string())]);
    match chat_service::store_thinking_event_details(
        &host.db,
        &host.encryption_key,
        assistant_message_id,
        &full_text,
    )
    .await
    {
        Ok(()) => tracker.full_text_stored(event_id).await,
        Err(error) => tracing::warn!(%error, "could not store thinking event details"),
    }
}

/// Stops one generation's process immediately and cleans its registry entry,
/// without waiting for a running agent's `session/prompt` response. Used when the
/// turn's connection has already ended or the agent must be replaced.
async fn stop_entry_now(
    host: &HostInner,
    session_id: &str,
    generation: u64,
    live: &Arc<LiveAgent>,
) {
    stop_and_resolve_pending(host, session_id, generation).await;
    live.process.stop(STOP_GRACE).await;
    agent_options::remove_unused_work_dir(host, session_id, generation).await;
    remove_entry_fenced(host, session_id, generation);
}

fn auth_method_views_for(
    host: &HostInner,
    agent_id: &str,
    methods: &[AuthMethod],
) -> Vec<AuthMethodView> {
    let recipe = host.config.recipe(agent_id).ok();
    auth_method_views(methods, recipe.as_ref())
}

/// Returns the entry to `Idle` after a turn ends and resolves any permission
/// request the agent left unanswered. `register_permission_request` only
/// accepts requests while the turn is running, and both paths hold the
/// per-session permission gate, so no request can slip in after this drain.
async fn set_entry_idle(host: &HostInner, session_id: &str, generation: u64) {
    let _op = host.lock_permission_op(session_id).await;
    let (pending, sender) = {
        let mut chats = host.lock_chats();
        let Some(entry) = chats.entries.get_mut(session_id) else {
            return;
        };
        if entry.generation != generation {
            return;
        }
        let sender = entry.permission_events.clone();
        if !matches!(entry.state, ChatState::Stopping) {
            entry.prompt = None;
            entry.start = None;
            entry.permission_events = None;
            entry.permission_message_id = None;
            entry.set_state(ChatState::Idle);
        }
        let pending: Vec<PendingPermission> = std::mem::take(&mut entry.pending_permissions)
            .into_values()
            .collect();
        (pending, sender)
    };
    cancel_pending_permissions(host, session_id, pending, sender.as_ref());
}

/// Whether a sign-in goes through the running process. An agent-type method
/// does. Terminal-type methods are commands the user runs themselves, and a
/// process that started signed out may not see that sign-in, so it is stopped
/// and the next message starts a fresh one (design §3.5).
fn signs_in_through_process(methods: &[AuthMethodView]) -> bool {
    methods.iter().any(|method| method.kind == AuthMethodKind::Agent)
}

/// Settles a chat's entry after its agent asked for a sign-in: kept and `Idle`,
/// or stopped.
async fn settle_signed_out(
    host: &HostInner,
    session_id: &str,
    generation: u64,
    methods: &[AuthMethodView],
) {
    if signs_in_through_process(methods) {
        set_entry_idle(host, session_id, generation).await;
    } else {
        stop_entry_or_remove(host, session_id, generation).await;
    }
}

/// Settles a chat's entry after a turn failed on its live process.
async fn settle_failed_turn(
    host: &HostInner,
    session_id: &str,
    generation: u64,
    live: &Arc<LiveAgent>,
    kind: &LocalAgentErrorKind,
) {
    match kind {
        LocalAgentErrorKind::Crashed | LocalAgentErrorKind::ProtocolMismatch => {
            stop_entry_now(host, session_id, generation, live).await;
        }
        LocalAgentErrorKind::AuthRequired { methods } => {
            settle_signed_out(host, session_id, generation, methods).await;
        }
        _ => set_entry_idle(host, session_id, generation).await,
    }
}

async fn finish_authenticate(
    host: &Arc<HostInner>,
    session_id: &str,
    generation: u64,
    live: &Arc<LiveAgent>,
    method_id: &str,
) -> kyomi_core::Result<()> {
    match live.connection.authenticate(method_id).await {
        Ok(()) => {
            let mut chats = host.lock_chats();
            if let Some(entry) = chats.entries.get_mut(session_id)
                && entry.generation == generation
                && !matches!(entry.state, ChatState::Stopping)
            {
                entry.start = None;
                entry.set_state(ChatState::Idle);
                Ok(())
            } else {
                drop(chats);
                Err(kyomi_core::Error::ServiceUnavailable(
                    "The agent was stopped".into(),
                ))
            }
        }
        Err(error) => {
            if matches!(error, ConnectionError::TransportEnded { .. }) {
                stop_entry_now(host, session_id, generation, live).await;
            } else {
                let mut chats = host.lock_chats();
                if let Some(entry) = chats.entries.get_mut(session_id)
                    && entry.generation == generation
                    && !matches!(entry.state, ChatState::Stopping)
                {
                    entry.start = None;
                    entry.set_state(ChatState::Idle);
                }
            }
            Err(kyomi_core::Error::BadRequest(error.to_string()))
        }
    }
}

fn insert_starting_entry(
    host: &HostInner,
    session_id: &str,
    agent_id: &str,
    run_id: Option<String>,
) -> Option<(u64, String, StartHandle)> {
    let mut chats = host.lock_chats();
    if chats.shutting_down
        || chats.releases.contains_key(session_id)
        || chats.entries.contains_key(session_id)
    {
        return None;
    }
    let state = ChatState::Starting { run_id };
    Some(insert_entry_locked(
        &mut chats, session_id, agent_id, state,
    ))
}

async fn wait_start_outcome(gate: &StartGate) -> Option<StartOutcome> {
    let mut outcome = gate.outcome.clone();
    match outcome.wait_for(|value| value.is_some()).await {
        Ok(value) => value.clone(),
        Err(_) => None,
    }
}

async fn require_local_agent_chat(
    host: &HostInner,
    session_id: &str,
) -> kyomi_core::Result<(chat_service::SessionMetadata, String)> {
    let session = chat_service::get_session(&host.db, session_id)
        .await?
        .ok_or_else(|| kyomi_core::Error::NotFound("Session not found".into()))?;
    let Some(agent_id) = chat_local_agent_id(host, session_id, &session).await? else {
        return Err(kyomi_core::Error::BadRequest(
            "This chat does not use a local agent".into(),
        ));
    };
    Ok((session, agent_id))
}

async fn chat_local_agent_id(
    host: &HostInner,
    session_id: &str,
    session: &chat_service::SessionMetadata,
) -> kyomi_core::Result<Option<String>> {
    let backend = chat_service::get_chat_backend(
        &host.db,
        &session.user_id,
        &session.workspace_id,
        session_id,
    )
    .await?;
    Ok(match backend {
        Some(ChatBackend::LocalAgent(agent_id)) => Some(agent_id),
        _ => None,
    })
}

fn conversation_store<'a>(
    host: &'a HostInner,
    session: &'a chat_service::SessionMetadata,
) -> kyomi_auth::conversation_events::ConversationStore<'a> {
    kyomi_auth::conversation_events::ConversationStore::new(
        &host.db,
        &host.encryption_key,
        &session.user_id,
        &session.workspace_id,
    )
}

async fn cancel_run(
    host: &HostInner,
    session: &chat_service::SessionMetadata,
    session_id: &str,
    run_id: &str,
    failure: &str,
) {
    let store = conversation_store(host, session);
    if let Err(error) = store
        .cancel(
            &agent_runtime::ConversationId(session_id.to_string()),
            &agent_runtime::RunId(run_id.to_string()),
            crate::now_ms(),
        )
        .await
    {
        tracing::warn!(%error, "{failure}");
    }
}

async fn cancel_active_runs(
    host: &HostInner,
    session: &chat_service::SessionMetadata,
    session_id: &str,
) -> Vec<String> {
    let store = conversation_store(host, session);
    match store
        .find_active_runs(&agent_runtime::ConversationId(session_id.to_string()))
        .await
    {
        Ok(run_ids) => {
            let mut cancelled = Vec::with_capacity(run_ids.len());
            for run_id in run_ids {
                let run_id = run_id.as_str().to_string();
                cancel_run(
                    host,
                    session,
                    session_id,
                    &run_id,
                    "could not cancel the chat's active run while stopping its agent",
                )
                .await;
                cancelled.push(run_id);
            }
            cancelled
        }
        Err(error) => {
            tracing::warn!(%error, "could not look up the chat's active runs");
            Vec::new()
        }
    }
}

async fn stop_entry_or_remove(host: &HostInner, session_id: &str, generation: u64) {
    stop_and_resolve_pending(host, session_id, generation).await;
    let live = {
        let chats = host.lock_chats();
        chats
            .entries
            .get(session_id)
            .filter(|entry| entry.generation == generation)
            .and_then(|entry| entry.live.clone())
    };
    if let Some(live) = live {
        live.process.stop(STOP_GRACE).await;
    }
    agent_options::remove_unused_work_dir(host, session_id, generation).await;
    remove_entry_fenced(host, session_id, generation);
}

fn check_stage_not_reached(stage: LocalAgentCheckStage) -> LocalAgentCheckStageResult {
    LocalAgentCheckStageResult {
        stage,
        status: LocalAgentCheckStageStatus::NotReached,
        message: None,
        install_hint: None,
        install_command: None,
        stderr_tail: None,
        node_missing: false,
        auth_methods: Vec::new(),
        network_unreachable: false,
    }
}

fn check_stage_passed(stage: LocalAgentCheckStage) -> LocalAgentCheckStageResult {
    LocalAgentCheckStageResult {
        stage,
        status: LocalAgentCheckStageStatus::Passed,
        ..check_stage_not_reached(stage)
    }
}

fn check_stage_failed(
    stage: LocalAgentCheckStage,
    message: impl Into<String>,
) -> LocalAgentCheckStageResult {
    LocalAgentCheckStageResult {
        stage,
        status: LocalAgentCheckStageStatus::Failed,
        message: Some(message.into()),
        ..check_stage_not_reached(stage)
    }
}

fn finish_check_result(
    agent_id: &str,
    agent_name: &str,
    stages: Vec<LocalAgentCheckStageResult>,
) -> LocalAgentCheckResult {
    let passed = stages
        .iter()
        .all(|s| s.status == LocalAgentCheckStageStatus::Passed);
    LocalAgentCheckResult {
        agent_id: agent_id.to_string(),
        agent_name: agent_name.to_string(),
        passed,
        stages,
    }
}

fn looks_like_missing_node(text: &str) -> bool {
    // GNU env quotes the command name (`env: 'node': No such file...`);
    // strip quotes before matching so both quoted and unquoted forms count.
    let lower = text.to_ascii_lowercase().replace(['\'', '"'], "");
    lower.contains("env: node: no such file or directory")
        || lower.contains("node: no such file or directory")
        || lower.contains("node: command not found")
        || (lower.contains("node") && lower.contains("is not recognized"))
}

struct ProbeTarget {
    host: String,
    port: u16,
}

fn probe_target(preset: &crate::presets::Preset, env: &AgentBaseEnv) -> ProbeTarget {
    for name in preset.base_url_envs {
        let Some(value) = env.get(name) else {
            continue;
        };
        let Ok(url) = url::Url::parse(&value.to_string_lossy()) else {
            continue;
        };
        let Some(host) = url.host_str() else {
            continue;
        };
        return ProbeTarget {
            host: host.to_string(),
            port: url.port_or_known_default().unwrap_or(443),
        };
    }
    ProbeTarget {
        host: preset.probe_host.to_string(),
        port: 443,
    }
}

fn proxy_bypasses(host: &str, no_proxy: &str) -> bool {
    let host = host.to_ascii_lowercase();
    no_proxy.split(',').any(|entry| {
        let entry = entry.trim();
        if entry == "*" {
            return true;
        }
        let entry = entry.split(':').next().unwrap_or(entry);
        let entry = entry.trim_start_matches('.').to_ascii_lowercase();
        !entry.is_empty()
            && (host == entry || host.ends_with(&format!(".{entry}")))
    })
}

struct ProxyConfig {
    host: String,
    port: u16,
    authorization: Option<String>,
}

fn parse_proxy(raw: &str) -> Option<ProxyConfig> {
    let candidate = if raw.contains("://") {
        raw.to_string()
    } else {
        format!("http://{raw}")
    };
    let url = url::Url::parse(&candidate).ok()?;
    let host = url.host_str()?.to_string();
    let port = url.port().unwrap_or(8080);
    let authorization = if url.username().is_empty() && url.password().is_none() {
        None
    } else {
        let credentials = format!(
            "{}:{}",
            url.username(),
            url.password().unwrap_or_default()
        );
        Some(format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(credentials.as_bytes())
        ))
    };
    Some(ProxyConfig {
        host,
        port,
        authorization,
    })
}

async fn probe_network(
    host: &str,
    port: u16,
    env: &AgentBaseEnv,
) -> Result<(), String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let no_proxy = env
        .get("NO_PROXY")
        .or_else(|| env.get("no_proxy"))
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_default();
    let loopback = matches!(host.to_ascii_lowercase().as_str(), "localhost" | "127.0.0.1" | "::1");
    if !loopback
        && !proxy_bypasses(host, &no_proxy)
        && let Some(raw_proxy) = env
            .get("HTTPS_PROXY")
            .or_else(|| env.get("https_proxy"))
        && let Some(proxy) = parse_proxy(&raw_proxy.to_string_lossy())
    {
        let proxy_target = (proxy.host.as_str(), proxy.port);
        let mut stream = match tokio::time::timeout(
            Duration::from_secs(5),
            tokio::net::TcpStream::connect(proxy_target),
        )
        .await
        {
            Ok(Ok(stream)) => stream,
            Ok(Err(error)) => {
                return Err(format!(
                    "Can't reach the network ({host}) through HTTPS_PROXY {}:{}: {error}. Check your internet connection and try again.",
                    proxy.host, proxy.port
                ));
            }
            Err(_) => {
                return Err(format!(
                    "Can't reach the network ({host}) through HTTPS_PROXY {}:{}: the connection timed out. Check your internet connection and try again.",
                    proxy.host, proxy.port
                ));
            }
        };
        let mut request = format!(
            "CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n"
        );
        if let Some(authorization) = proxy.authorization.as_deref() {
            request.push_str(&format!("Proxy-Authorization: {authorization}\r\n"));
        }
        request.push_str("\r\n");
        if tokio::time::timeout(
            Duration::from_secs(5),
            stream.write_all(request.as_bytes()),
        )
        .await
        .is_err()
        {
            return Err(format!(
                "Can't reach the network ({host}) through HTTPS_PROXY {}:{}: the connection timed out. Check your internet connection and try again.",
                proxy.host, proxy.port
            ));
        }
        let mut buf = [0_u8; 256];
        let n = match tokio::time::timeout(
            Duration::from_secs(5),
            stream.read(&mut buf),
        )
        .await
        {
            Ok(Ok(n)) => n,
            Ok(Err(error)) => {
                return Err(format!(
                    "Can't reach the network ({host}) through HTTPS_PROXY {}:{}: {error}. Check your internet connection and try again.",
                    proxy.host, proxy.port
                ));
            }
            Err(_) => {
                return Err(format!(
                    "Can't reach the network ({host}) through HTTPS_PROXY {}:{}: the proxy timed out. Check your internet connection and try again.",
                    proxy.host, proxy.port
                ));
            }
        };
        let response = String::from_utf8_lossy(&buf[..n]);
        let ok = response
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .is_some_and(|code| code.starts_with('2'));
        return if ok {
            Ok(())
        } else {
            Err(format!(
                "Can't reach the network ({host}) through HTTPS_PROXY {}:{}: the proxy refused the tunnel. Check your internet connection and try again.",
                proxy.host, proxy.port
            ))
        };
    }
    probe_network_at(host, port).await
}

async fn probe_network_at(host: &str, port: u16) -> Result<(), String> {
    let target = (host, port);
    match tokio::time::timeout(Duration::from_secs(5), tokio::net::TcpStream::connect(target))
        .await
    {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(error)) => Err(format!(
            "Can't reach the network ({host}): {error}. Check your internet connection and try again."
        )),
        Err(_) => Err(format!(
            "Can't reach the network ({host}): the connection timed out. Check your internet connection and try again."
        )),
    }
}

async fn remove_check_scratch(host: &HostInner, scratch: &str) {
    if let Err(error) = host.spawner.remove_work_dir(scratch).await {
        tracing::warn!(%error, "could not remove a Check scratch directory");
    }
}

struct CheckRegistration {
    host: Arc<HostInner>,
    id: String,
    stopped: watch::Sender<bool>,
}

impl Drop for CheckRegistration {
    fn drop(&mut self) {
        self.host
            .checks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.id);
        let _ = self.stopped.send(true);
    }
}

fn register_check(
    host: &Arc<HostInner>,
    id: &str,
) -> kyomi_core::Result<(CheckRegistration, CancellationToken)> {
    let chats = host.lock_chats();
    if chats.shutting_down {
        return Err(kyomi_core::Error::ServiceUnavailable(
            "Kyomi is shutting down".into(),
        ));
    }
    let cancel = CancellationToken::new();
    let (stopped, stopped_rx) = watch::channel(false);
    host.checks
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(
            id.to_string(),
            CheckHandle {
                cancel: cancel.clone(),
                stopped: stopped_rx,
            },
        );
    drop(chats);
    Ok((
        CheckRegistration {
            host: host.clone(),
            id: id.to_string(),
            stopped,
        },
        cancel,
    ))
}

struct CheckScratchCleanup {
    host: Arc<HostInner>,
    scratch_id: String,
    watch: Option<ProcessWatch>,
    armed: bool,
}

impl CheckScratchCleanup {
    fn new(host: Arc<HostInner>, scratch_id: String) -> Self {
        Self {
            host,
            scratch_id,
            watch: None,
            armed: true,
        }
    }

    fn track(&mut self, process: &AgentProcess) {
        self.watch = Some(process.watch());
    }

    async fn cleanup_now(&mut self) {
        self.armed = false;
        remove_check_scratch(&self.host, &self.scratch_id).await;
    }
}

impl Drop for CheckScratchCleanup {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let host = self.host.clone();
        let scratch_id = self.scratch_id.clone();
        let watch = self.watch.take();
        handle.spawn(async move {
            if let Some(watch) = watch {
                let _ = tokio::time::timeout(STOP_GRACE, watch.finished()).await;
            }
            remove_check_scratch(&host, &scratch_id).await;
        });
    }
}

async fn run_agent_check(
    host: Arc<HostInner>,
    agent_id: &str,
    recapture_env: bool,
) -> kyomi_core::Result<LocalAgentCheckResult> {
    let scratch_id = format!("check-{}", uuid::Uuid::new_v4());
    let (registration, cancel) = register_check(&host, &scratch_id)?;
    let result = tokio::select! {
        _ = cancel.cancelled() => Err(kyomi_core::Error::ServiceUnavailable(
            "The agent check was stopped.".into(),
        )),
        result = run_agent_check_body(host, agent_id, recapture_env, scratch_id) => result,
    };
    drop(registration);
    result
}

async fn run_agent_check_body(
    host: Arc<HostInner>,
    agent_id: &str,
    recapture_env: bool,
    scratch_id: String,
) -> kyomi_core::Result<LocalAgentCheckResult> {
    let recipe = host.config.recipe(agent_id).map_err(config_error_to_core)?;
    let agent_name = recipe.name.clone();
    let preset = crate::presets::preset(agent_id);
    let install_hint = preset.map(|p| p.install_hint.to_string());
    let install_command = preset.map(|p| p.install_command().to_string());
    let mut stages = vec![
        check_stage_not_reached(LocalAgentCheckStage::Found),
        check_stage_not_reached(LocalAgentCheckStage::Starts),
        check_stage_not_reached(LocalAgentCheckStage::Protocol),
        check_stage_not_reached(LocalAgentCheckStage::SignedIn),
    ];
    let base_env = if recapture_env {
        host.recapture_base_env().await
    } else {
        host.base_env().await
    };
    let command = match crate::discovery::resolve_in(base_env.as_ref(), &recipe.command) {
        Ok(command) => command,
        Err(error) => {
            let mut stage = check_stage_failed(
                LocalAgentCheckStage::Found,
                format!("{agent_name} isn't installed or isn't on your PATH: {error}"),
            );
            stage.install_hint = install_hint;
            stage.install_command = install_command;
            stages[0] = stage;
            return Ok(finish_check_result(agent_id, &agent_name, stages));
        }
    };
    stages[0] = check_stage_passed(LocalAgentCheckStage::Found);

    let mut cleanup = CheckScratchCleanup::new(host.clone(), scratch_id.clone());
    let mut process = match host
        .spawner
        .spawn(SpawnRequest {
            session_id: &scratch_id,
            command: &command,
            args: &recipe.args,
            base_env: base_env.as_ref(),
            agent_env: &recipe.env,
        })
        .await
    {
        Ok(process) => {
            cleanup.track(&process);
            process
        }
        Err(error) => {
            cleanup.cleanup_now().await;
            let text = error.to_string();
            let node_missing = looks_like_missing_node(&text);
            let mut stage = check_stage_failed(
                LocalAgentCheckStage::Starts,
                if node_missing {
                    "Node.js is missing. Install Node.js, then check again.".to_string()
                } else {
                    format!("Could not start {agent_name}: {text}")
                },
            );
            stage.node_missing = node_missing;
            stages[1] = stage;
            return Ok(finish_check_result(agent_id, &agent_name, stages));
        }
    };

    let started = tokio::time::timeout(
        Duration::from_secs(30),
        AcpConnection::start(&mut process),
    )
    .await;
    let connection = match started {
        Err(_) => {
            let tail = process.watch().stderr_tail();
            process.stop(STOP_GRACE).await;
            cleanup.cleanup_now().await;
            let mut stage = check_stage_failed(
                LocalAgentCheckStage::Starts,
                format!("{agent_name} did not finish initializing within 30 seconds."),
            );
            if !tail.is_empty() {
                stage.stderr_tail = Some(tail);
            }
            stages[1] = stage;
            return Ok(finish_check_result(agent_id, &agent_name, stages));
        }
        Ok(Err(error)) => {
            let tail = process.watch().stderr_tail();
            process.stop(STOP_GRACE).await;
            cleanup.cleanup_now().await;
            match error {
                ConnectionError::ProtocolMismatch { agent } => {
                    stages[1] = check_stage_passed(LocalAgentCheckStage::Starts);
                    let mut stage = check_stage_failed(
                        LocalAgentCheckStage::Protocol,
                        format!(
                            "Update the agent: {agent_name} speaks ACP version {agent}; Kyomi supports ACP version 1."
                        ),
                    );
                    stage.install_hint = install_hint;
                    stage.install_command = install_command;
                    stages[2] = stage;
                }
                ConnectionError::TransportEnded { stderr_tail, .. } => {
                    let tail = if stderr_tail.trim().is_empty() {
                        tail
                    } else {
                        stderr_tail
                    };
                    let node_missing = looks_like_missing_node(&tail);
                    let mut stage = check_stage_failed(
                        LocalAgentCheckStage::Starts,
                        if node_missing {
                            "Node.js is missing. Install Node.js, then check again.".to_string()
                        } else {
                            format!("{agent_name} stopped before it was ready.")
                        },
                    );
                    if !tail.trim().is_empty() {
                        stage.stderr_tail = Some(tail);
                    }
                    stage.node_missing = node_missing;
                    stages[1] = stage;
                }
                other => {
                    let message = connection_failure(&agent_name, &other, Some(&recipe)).1;
                    stages[1] = check_stage_failed(LocalAgentCheckStage::Starts, message);
                }
            }
            return Ok(finish_check_result(agent_id, &agent_name, stages));
        }
        Ok(Ok(connection)) => connection,
    };
    stages[1] = check_stage_passed(LocalAgentCheckStage::Starts);
    stages[2] = check_stage_passed(LocalAgentCheckStage::Protocol);

    // Required offline behaviour: agents such as Claude Code can report a
    // successful `session/new` (and an authenticated `auth/status`) from
    // cached state while the network is down, so the preset's API endpoint is
    // probed too. `probe_target` honours a configured endpoint override, and
    // proxy authentication is supported below; real `AuthRequired` failures
    // and agent/protocol errors still take precedence over the probe.
    let network_error = match preset {
        Some(preset) => {
            let target = probe_target(preset, base_env.as_ref());
            probe_network(&target.host, target.port, base_env.as_ref())
                .await
                .err()
        }
        None => None,
    };

    let new_session = tokio::time::timeout(
        Duration::from_secs(30),
        connection.new_session(process.work_dir(), Vec::new()),
    )
    .await;

    let mut signed_in = match new_session {
        Err(_) => check_stage_failed(
            LocalAgentCheckStage::SignedIn,
            format!("{agent_name} did not create a session within 30 seconds."),
        ),
        Ok(Err(error)) => match &error {
            // A real auth_required answer always shows the agent's sign-in
            // methods; the network probe must not replace it.
            ConnectionError::AuthRequired { auth_methods } => {
                let mut stage = check_stage_failed(
                    LocalAgentCheckStage::SignedIn,
                    format!("Sign in to {agent_name}"),
                );
                stage.auth_methods = auth_method_views(auth_methods, Some(&recipe));
                stage
            }
            _ => {
                if let Some(message) = network_error.clone() {
                    let mut stage = check_stage_failed(LocalAgentCheckStage::SignedIn, message);
                    stage.network_unreachable = true;
                    stage
                } else {
                    let message = connection_failure(&agent_name, &error, Some(&recipe)).1;
                    check_stage_failed(LocalAgentCheckStage::SignedIn, message)
                }
            }
        },
        Ok(Ok(_)) => {
            let auth_status = tokio::time::timeout(
                Duration::from_secs(10),
                connection.auth_status(),
            )
            .await
            .unwrap_or_else(|_| {
                Err(ConnectionError::Agent {
                    code: 0,
                    message: "auth/status timed out".into(),
                })
            });
            match auth_status {
                Ok(Some(status))
                    if AcpConnection::auth_status_requires_sign_in(&status) =>
                {
                    let mut stage = check_stage_failed(
                        LocalAgentCheckStage::SignedIn,
                        format!("Sign in to {agent_name}"),
                    );
                    stage.auth_methods = auth_method_views(
                        &connection.agent().auth_methods,
                        Some(&recipe),
                    );
                    stage
                }
                Ok(_) => {
                    if let Some(message) = network_error {
                        let mut stage = check_stage_failed(LocalAgentCheckStage::SignedIn, message);
                        stage.network_unreachable = true;
                        stage
                    } else {
                        check_stage_passed(LocalAgentCheckStage::SignedIn)
                    }
                }
                Err(error) => {
                    let message = connection_failure(&agent_name, &error, Some(&recipe)).1;
                    check_stage_failed(LocalAgentCheckStage::SignedIn, message)
                }
            }
        }
    };
    if signed_in.status == LocalAgentCheckStageStatus::Passed {
        signed_in = check_stage_passed(LocalAgentCheckStage::SignedIn);
    }
    stages[3] = signed_in;

    connection.close().await;
    process.stop(STOP_GRACE).await;
    cleanup.cleanup_now().await;
    Ok(finish_check_result(agent_id, &agent_name, stages))
}

async fn run_agent_authenticate(
    host: Arc<HostInner>,
    agent_id: &str,
    method_id: &str,
) -> kyomi_core::Result<()> {
    let scratch_id = format!("check-{}", uuid::Uuid::new_v4());
    let (registration, cancel) = register_check(&host, &scratch_id)?;
    let result = tokio::select! {
        _ = cancel.cancelled() => Err(kyomi_core::Error::ServiceUnavailable(
            "The sign-in was stopped.".into(),
        )),
        result = run_agent_authenticate_body(host, agent_id, method_id, scratch_id) => result,
    };
    drop(registration);
    result
}

async fn run_agent_authenticate_body(
    host: Arc<HostInner>,
    agent_id: &str,
    method_id: &str,
    scratch_id: String,
) -> kyomi_core::Result<()> {
    let recipe = host.config.recipe(agent_id).map_err(config_error_to_core)?;
    let agent_name = recipe.name.clone();
    let base_env = host.base_env().await;
    let command = crate::discovery::resolve_in(base_env.as_ref(), &recipe.command)
        .map_err(|error| kyomi_core::Error::BadRequest(error.to_string()))?;
    let mut cleanup = CheckScratchCleanup::new(host.clone(), scratch_id.clone());
    let mut process = match host
        .spawner
        .spawn(SpawnRequest {
            session_id: &scratch_id,
            command: &command,
            args: &recipe.args,
            base_env: base_env.as_ref(),
            agent_env: &recipe.env,
        })
        .await
    {
        Ok(process) => {
            cleanup.track(&process);
            process
        }
        Err(error) => {
            cleanup.cleanup_now().await;
            return Err(kyomi_core::Error::BadRequest(format!(
                "Could not start {agent_name}: {error}"
            )));
        }
    };
    let connection = match tokio::time::timeout(
        Duration::from_secs(30),
        AcpConnection::start(&mut process),
    )
    .await
    {
        Ok(Ok(connection)) => connection,
        Ok(Err(error)) => {
            process.stop(STOP_GRACE).await;
            cleanup.cleanup_now().await;
            return Err(core_error_from_start(
                &connection_failure(&agent_name, &error, Some(&recipe)).0,
                connection_failure(&agent_name, &error, Some(&recipe)).1,
            ));
        }
        Err(_) => {
            process.stop(STOP_GRACE).await;
            cleanup.cleanup_now().await;
            return Err(kyomi_core::Error::BadRequest(format!(
                "{agent_name} did not finish initializing within 30 seconds."
            )));
        }
    };
    let method_exists = connection.agent().auth_methods.iter().any(|method| {
        matches!(method, AuthMethod::Agent(agent) if agent.id.0.as_ref() == method_id)
    });
    if !method_exists {
        connection.close().await;
        process.stop(STOP_GRACE).await;
        cleanup.cleanup_now().await;
        return Err(kyomi_core::Error::BadRequest(
            "This agent does not offer that sign-in method.".to_string(),
        ));
    }
    let authenticated = tokio::time::timeout(
        Duration::from_secs(300),
        connection.authenticate(method_id),
    )
    .await;
    connection.close().await;
    process.stop(STOP_GRACE).await;
    cleanup.cleanup_now().await;
    match authenticated {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(kyomi_core::Error::BadRequest(error.to_string())),
        Err(_) => Err(kyomi_core::Error::BadRequest(
            "The sign-in did not finish within 5 minutes.".to_string(),
        )),
    }
}

impl AcpLocalAgentHost {
    /// Tests use this to know a message has joined a preparing agent, so that
    /// stopping it stops the agent too. No production caller.
    #[doc(hidden)]
    pub fn turn_joined_preparation(&self, session_id: &str) -> bool {
        self.inner
            .lock_chats()
            .entries
            .get(session_id)
            .is_some_and(|entry| {
                matches!(entry.state, ChatState::Starting { .. }) && entry.prepared == Prepared::No
            })
    }
}

#[async_trait]
impl LocalAgentHost for AcpLocalAgentHost {
    fn resolve_chat_binding(&self, token: &str) -> Option<String> {
        if token.is_empty() {
            return None;
        }
        let chats = self.inner.lock_chats();
        chats
            .bindings
            .get(token)
            .map(|binding| binding.session_id.clone())
    }

    async fn agent_options(
        &self,
        request: AgentOptionsRequest,
        start: bool,
    ) -> kyomi_core::Result<AgentOptionsView> {
        agent_options::agent_options(&self.inner, request, start).await
    }

    async fn set_agent_option(
        &self,
        request: AgentOptionsRequest,
        kind: AgentOptionKind,
        value: String,
    ) -> kyomi_core::Result<AgentOptionsView> {
        agent_options::set_agent_option(&self.inner, request, kind, value).await
    }

    async fn run_turn(
        &self,
        turn: LocalAgentTurn,
    ) -> Result<LocalAgentTurnResult, LocalAgentFailure> {
        let host = self.inner.clone();
        let agent_name = match host.config.recipe(&turn.agent_id) {
            Ok(recipe) => recipe.name,
            Err(error) => return Err(not_configured_failure(&turn.agent_id, error)),
        };
        let meta = TurnMeta {
            session_id: turn.session_id.clone(),
            run_id: turn.run_id.clone(),
            assistant_message_id: turn.assistant_message_id.clone(),
            user_id: turn.user_id.clone(),
            workspace_id: turn.workspace_id.clone(),
            agent_id: turn.agent_id.clone(),
            agent_name,
            user_text: turn.user_text.clone(),
            steps: turn.steps,
        };
        let mut tracker = AgentThinkingTracker::new(turn.tracker);
        let (generation, live, mut guard) = loop {
            // A deleted chat cascades its durable runs away. Check before each
            // start attempt so a stale worker cannot start an agent after the
            // chat's fence was opened for a new chat reusing the id.
            match turn_run_exists(&host, &meta).await {
                Ok(true) => {}
                Ok(false) => return Err(stopped_failure(&meta, &tracker)),
                Err(error) => {
                    tracing::warn!(%error, session_id = %meta.session_id, "could not check the chat run before starting its agent");
                    return Err(run_check_failure(&meta, &tracker, error));
                }
            }
            match decide_turn(&host, &meta) {
                StartDecision::ShuttingDown => return Err(stopped_failure(&meta, &tracker)),
                StartDecision::Released => {
                    // A release fence blocks this turn unless it is a terminal
                    // fence left by the deleted chat that previously owned the
                    // id this run's new chat now reuses. An active delete must
                    // finish first; a run deleted with its old chat aborts
                    // instead of waiting for a fence that will never clear.
                    loop {
                        let stale = {
                            let chats = host.lock_chats();
                            chats.releases.get(&meta.session_id).is_some_and(|state| {
                                state.stale_runs.contains(&meta.run_id)
                            })
                        };
                        if stale {
                            return Err(stopped_failure(&meta, &tracker));
                        }
                        // Register before reading the fence or the run so a
                        // commit/rollback notification cannot slip through the
                        // gap between the check and the wait.
                        let notified = host.release_notify.notified();
                        tokio::pin!(notified);
                        let _ = notified.as_mut().enable();
                        let snapshot = {
                            let chats = host.lock_chats();
                            match chats.releases.get(&meta.session_id) {
                                None => FenceSnapshot::Gone,
                                Some(state) if state.active.is_empty() => {
                                    FenceSnapshot::Terminal
                                }
                                Some(_) => FenceSnapshot::Active,
                            }
                        };
                        match snapshot {
                            FenceSnapshot::Active => notified.await,
                            FenceSnapshot::Gone | FenceSnapshot::Terminal => {
                                match turn_run_exists(&host, &meta).await {
                                    Ok(true) => {}
                                    Ok(false) => return Err(stopped_failure(&meta, &tracker)),
                                    Err(error) => {
                                        tracing::warn!(%error, session_id = %meta.session_id, "could not check the chat run while waiting on its release fence");
                                        return Err(run_check_failure(&meta, &tracker, error));
                                    }
                                }
                                if matches!(snapshot, FenceSnapshot::Terminal) {
                                    let mut chats = host.lock_chats();
                                    match chats
                                        .releases
                                        .get(&meta.session_id)
                                        .map(|state| state.active.is_empty())
                                    {
                                        Some(true) => {
                                            // The old chat is gone and its
                                            // deletion committed; this run
                                            // belongs to the new chat that now
                                            // owns the id.
                                            chats.releases.remove(&meta.session_id);
                                        }
                                        None => {}
                                        Some(false) => {
                                            drop(chats);
                                            continue;
                                        }
                                    }
                                    drop(chats);
                                    host.release_notify.notify_waiters();
                                }
                                break;
                            }
                        }
                    }
                }
                StartDecision::WaitStopped {
                    generation,
                    mut stopped,
                } => {
                    let mut wait_guard =
                        TurnGuard::new(host.clone(), meta.session_id.clone(), generation);
                    let _ = stopped.wait_for(|stopped| *stopped).await;
                    wait_guard.disarm();
                }
                StartDecision::WaitState { generation, state } => {
                    let mut wait_guard =
                        TurnGuard::new(host.clone(), meta.session_id.clone(), generation);
                    wait_starting_or_running(state).await;
                    wait_guard.disarm();
                }
                StartDecision::StopOld {
                    generation,
                    mut stopped,
                } => {
                    host.spawn_stop_sequence(&meta.session_id, generation);
                    let _ = stopped.wait_for(|stopped| *stopped).await;
                }
                StartDecision::Reuse { generation, live } => {
                    let guard = TurnGuard::new(host.clone(), meta.session_id.clone(), generation);
                    break (generation, live, guard);
                }
                StartDecision::Start { generation, gate } => {
                    let guard = TurnGuard::new(host.clone(), meta.session_id.clone(), generation);
                    match wait_start_outcome(&gate).await {
                        Some(StartOutcome::Live(live)) => break (generation, live, guard),
                        Some(StartOutcome::AuthRequired { methods }) => {
                            let mut guard = guard;
                            let methods = auth_method_views_for(&host, &meta.agent_id, &methods);
                            settle_signed_out(&host, &meta.session_id, generation, &methods).await;
                            guard.disarm();
                            let agent_name = meta.agent_name.clone();
                            return Err(LocalAgentFailure {
                                kind: LocalAgentErrorKind::AuthRequired { methods },
                                message: format!("Sign in to {agent_name}"),
                                agent_name,
                                thinking_events: Vec::new(),
                            });
                        }
                        Some(StartOutcome::Failed { kind, message }) => {
                            let mut guard = guard;
                            stop_entry_or_remove(&host, &meta.session_id, generation).await;
                            guard.disarm();
                            return Err(LocalAgentFailure {
                                kind,
                                message,
                                agent_name: meta.agent_name,
                                thinking_events: Vec::new(),
                            });
                        }
                        Some(StartOutcome::Stopped) | None => {
                            let mut guard = guard;
                            stop_entry_or_remove(&host, &meta.session_id, generation).await;
                            guard.disarm();
                            return Err(LocalAgentFailure {
                                kind: LocalAgentErrorKind::StoppedByKyomi,
                                message: "The agent was stopped.".to_string(),
                                agent_name: meta.agent_name,
                                thinking_events: Vec::new(),
                            });
                        }
                    }
                }
            }
        };

        if live.session_id().is_none() {
            let token = {
                let chats = host.lock_chats();
                chats
                    .entries
                    .get(&meta.session_id)
                    .filter(|entry| entry.generation == generation)
                    .map(|entry| entry.binding_token.clone())
            };
            let Some(token) = token else {
                guard.disarm();
                return Err(LocalAgentFailure {
                    kind: LocalAgentErrorKind::StoppedByKyomi,
                    message: "The agent was stopped.".to_string(),
                    agent_name: meta.agent_name,
                    thinking_events: tracker.get_events_for_storage(),
                });
            };
            let work_dir = match host.spawner.work_dir(&meta.session_id) {
                Ok(dir) => dir,
                Err(error) => {
                    stop_entry_now(&host, &meta.session_id, generation, &live).await;
                    guard.disarm();
                    return Err(LocalAgentFailure {
                        kind: LocalAgentErrorKind::SpawnFailed,
                        message: error.to_string(),
                        agent_name: meta.agent_name,
                        thinking_events: tracker.get_events_for_storage(),
                    });
                }
            };
            let mcp_servers = host.mcp_servers(&token);
            match live.connection.new_session(&work_dir, mcp_servers).await {
                Ok(response) => live.set_session_id(response.session_id),
                Err(ConnectionError::AuthRequired { auth_methods }) => {
                    if host.stopped_by_host(&meta.session_id, generation) {
                        guard.disarm();
                        return Err(LocalAgentFailure {
                            kind: LocalAgentErrorKind::StoppedByKyomi,
                            message: "The agent was stopped.".to_string(),
                            agent_name: meta.agent_name,
                            thinking_events: tracker.get_events_for_storage(),
                        });
                    }
                    let methods = auth_method_views_for(&host, &meta.agent_id, &auth_methods);
                    settle_signed_out(&host, &meta.session_id, generation, &methods).await;
                    guard.disarm();
                    let agent_name = meta.agent_name.clone();
                    return Err(LocalAgentFailure {
                        kind: LocalAgentErrorKind::AuthRequired { methods },
                        message: format!("Sign in to {agent_name}"),
                        agent_name,
                        thinking_events: tracker.get_events_for_storage(),
                    });
                }
                Err(error) => {
                    if host.stopped_by_host(&meta.session_id, generation) {
                        guard.disarm();
                        return Err(LocalAgentFailure {
                            kind: LocalAgentErrorKind::StoppedByKyomi,
                            message: "The agent was stopped.".to_string(),
                            agent_name: meta.agent_name,
                            thinking_events: tracker.get_events_for_storage(),
                        });
                    }
                    let (kind, message) = connection_failure(
                        &meta.agent_name,
                        &error,
                        host.config.recipe(&meta.agent_id).ok().as_ref(),
                    );
                    stop_entry_now(&host, &meta.session_id, generation, &live).await;
                    guard.disarm();
                    return Err(LocalAgentFailure {
                        kind,
                        message,
                        agent_name: meta.agent_name,
                        thinking_events: tracker.get_events_for_storage(),
                    });
                }
            }
        }

        let Some(acp_session_id) = live.session_id() else {
            stop_entry_now(&host, &meta.session_id, generation, &live).await;
            guard.disarm();
            return Err(LocalAgentFailure {
                kind: LocalAgentErrorKind::AgentError,
                message: format!("{} has no open session", meta.agent_name),
                agent_name: meta.agent_name,
                thinking_events: tracker.get_events_for_storage(),
            });
        };

        let owner = Owner {
            user_id: meta.user_id.clone(),
            workspace_id: meta.workspace_id.clone(),
        };
        live.set_owner(owner.clone());
        // The chat's chosen model and effort are applied before every prompt
        // (design §4.8); the agent never answers with ones the user did not choose.
        let applied = match chat_service::get_agent_options(&host.db, &meta.session_id).await {
            Ok(chosen) => agent_options::apply_choices(
                &live.connection,
                &acp_session_id,
                &chosen.unwrap_or_default(),
            )
            .await
            .map_err(|error| {
                connection_failure(
                    &meta.agent_name,
                    &error,
                    host.config.recipe(&meta.agent_id).ok().as_ref(),
                )
            }),
            Err(error) => Err((LocalAgentErrorKind::AgentError, error.to_string())),
        };
        let applied = match applied {
            Ok(()) => agent_options::record_in_use(
                &host,
                &meta.session_id,
                &meta.agent_id,
                &live.connection,
            )
            .await
            .map_err(|error| (LocalAgentErrorKind::AgentError, error.to_string())),
            failed => failed,
        };
        // The control shows what the session now has, whether or not the agent
        // took the chosen values.
        if live.is_alive() {
            let view = agent_options::live_view(&live, None);
            agent_options::send_view(&host, &meta.session_id, &owner, view).await;
        }
        if let Err((kind, message)) = applied {
            if host.stopped_by_host(&meta.session_id, generation) {
                guard.disarm();
                return Err(stopped_failure(&meta, &tracker));
            }
            settle_failed_turn(&host, &meta.session_id, generation, &live, &kind).await;
            guard.disarm();
            return Err(LocalAgentFailure {
                kind,
                message,
                agent_name: meta.agent_name,
                thinking_events: tracker.get_events_for_storage(),
            });
        }

        let Some(mut updates) = live
            .updates
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        else {
            stop_entry_now(&host, &meta.session_id, generation, &live).await;
            guard.disarm();
            return Err(LocalAgentFailure {
                kind: LocalAgentErrorKind::AgentError,
                message: format!("{} has no update stream", meta.agent_name),
                agent_name: meta.agent_name,
                thinking_events: tracker.get_events_for_storage(),
            });
        };

        let first_prompt = live.first_prompt.swap(false, Ordering::SeqCst);
        let blocks = match build_prompt_blocks(&host, &meta, first_prompt).await {
            Ok(blocks) => blocks,
            Err(message) => {
                if host.stopped_by_host(&meta.session_id, generation) {
                    guard.disarm();
                    return Err(LocalAgentFailure {
                        kind: LocalAgentErrorKind::StoppedByKyomi,
                        message: "The agent was stopped.".to_string(),
                        agent_name: meta.agent_name,
                        thinking_events: tracker.get_events_for_storage(),
                    });
                }
                put_updates_back(&live, updates);
                stop_entry_now(&host, &meta.session_id, generation, &live).await;
                guard.disarm();
                return Err(LocalAgentFailure {
                    kind: LocalAgentErrorKind::AgentError,
                    message,
                    agent_name: meta.agent_name,
                    thinking_events: tracker.get_events_for_storage(),
                });
            }
        };

        let gate = PromptGate::new();
        let (permission_tx, mut permission_rx) = mpsc::unbounded_channel();
        {
            let mut chats = host.lock_chats();
            match chats.entries.get_mut(&meta.session_id) {
                Some(entry)
                    if entry.generation == generation
                        && !matches!(entry.state, ChatState::Stopping) =>
                {
                    entry.prompt = Some(Arc::clone(&gate));
                    entry.start = None;
                    entry.permission_events = Some(permission_tx);
                    entry.permission_message_id = Some(meta.assistant_message_id.clone());
                    entry.set_state(ChatState::Running {
                        run_id: meta.run_id.clone(),
                    });
                }
                _ => {
                    put_updates_back(&live, updates);
                    drop(chats);
                    guard.disarm();
                    return Err(LocalAgentFailure {
                        kind: LocalAgentErrorKind::StoppedByKyomi,
                        message: "The agent was stopped.".to_string(),
                        agent_name: meta.agent_name,
                        thinking_events: tracker.get_events_for_storage(),
                    });
                }
            }
        }

        let prompt_gate = Arc::clone(&gate);
        let prompt_connection = Arc::clone(&live.connection);
        let prompt_session = acp_session_id.clone();
        let handle = tokio::spawn(async move {
            let result = prompt_connection.prompt(&prompt_session, blocks).await;
            prompt_gate.complete(result);
        });
        *gate.handle.lock().unwrap_or_else(|p| p.into_inner()) = Some(handle);

        let mut mapper = AcpMapper::new();
        let mut done = gate.subscribe();
        let mut updates_open = true;
        let mut permission_events_open = true;
        loop {
            tokio::select! {
                _ = wait_done(&mut done) => break,
                update = updates.recv(), if updates_open => match update {
                    Some(notification) => {
                        let effects = mapper.map(&notification.update);
                        apply_effects(&host, &meta, &mut tracker, effects).await;
                    }
                    None => updates_open = false,
                },
                event = permission_rx.recv(), if permission_events_open => match event {
                    Some(event) => record_permission(&meta, &mut tracker, event).await,
                    None => permission_events_open = false,
                },
            }
        }
        while let Ok(notification) = updates.try_recv() {
            let effects = mapper.map(&notification.update);
            apply_effects(&host, &meta, &mut tracker, effects).await;
        }

        if host.stopped_by_host(&meta.session_id, generation) {
            // A prompt response caused by session/cancel can race the stop
            // sequence's permission resolution; resolve it here too before
            // draining so the Cancelled timeline outcome cannot be missed.
            resolve_pending_permissions(&host, &meta.session_id, generation).await;
            let thinking_events =
                finish_tracker(&host, &meta, &mut tracker, &mut permission_rx).await;
            guard.disarm();
            return Err(LocalAgentFailure {
                kind: LocalAgentErrorKind::StoppedByKyomi,
                message: "The agent was stopped.".to_string(),
                agent_name: meta.agent_name,
                thinking_events,
            });
        }
        drain_permission_timeline(&mut tracker, &mut permission_rx).await;

        let prompt_result = gate.result();
        let outcome = match prompt_result {
            Some(Ok(stop_reason)) => match stop_reason_outcome(stop_reason) {
                StopOutcome::Completed { note } => {
                    put_updates_back(&live, updates);
                    set_entry_idle(&host, &meta.session_id, generation).await;
                    let events = finish_tracker(&host, &meta, &mut tracker, &mut permission_rx).await;
                    Ok((completed_content(mapper.response(), note), stop_reason_name(stop_reason).to_string(), events))
                }
                StopOutcome::Failed { message } => {
                    put_updates_back(&live, updates);
                    set_entry_idle(&host, &meta.session_id, generation).await;
                    let events = finish_tracker(&host, &meta, &mut tracker, &mut permission_rx).await;
                    Err((LocalAgentErrorKind::AgentError, message, events))
                }
            },
            Some(Err(error)) => {
                let (kind, message) = connection_failure(
                    &meta.agent_name,
                    &error,
                    host.config.recipe(&meta.agent_id).ok().as_ref(),
                );
                // An agent that refused for a sign-in never took the prompt,
                // so the next one carries the instructions again.
                if first_prompt && matches!(kind, LocalAgentErrorKind::AuthRequired { .. }) {
                    live.first_prompt.store(true, Ordering::SeqCst);
                }
                put_updates_back(&live, updates);
                settle_failed_turn(&host, &meta.session_id, generation, &live, &kind).await;
                let events = finish_tracker(&host, &meta, &mut tracker, &mut permission_rx).await;
                Err((kind, message, events))
            }
            None => {
                stop_entry_now(&host, &meta.session_id, generation, &live).await;
                let events = finish_tracker(&host, &meta, &mut tracker, &mut permission_rx).await;
                Err((
                    LocalAgentErrorKind::StoppedByKyomi,
                    "The agent was stopped.".to_string(),
                    events,
                ))
            }
        };
        guard.disarm();
        match outcome {
            Ok((content, stop_reason, thinking_events)) => Ok(LocalAgentTurnResult {
                content,
                stop_reason,
                agent_name: meta.agent_name,
                thinking_events,
            }),
            Err((kind, message, thinking_events)) => Err(LocalAgentFailure {
                kind,
                message,
                agent_name: meta.agent_name,
                thinking_events,
            }),
        }
    }

    fn selected_backend(&self) -> ChatBackend {
        match self.inner.config.selected() {
            Ok(selected) if selected == crate::presets::KYOMI_BACKEND_ID => ChatBackend::Kyomi,
            Ok(selected) => ChatBackend::LocalAgent(selected),
            Err(error) => {
                tracing::error!(%error, "could not read the selected chat backend; using Kyomi");
                ChatBackend::Kyomi
            }
        }
    }

    async fn settings(&self) -> kyomi_core::Result<LocalAgentSettings> {
        let file = self.inner.config.load().map_err(config_error_to_core)?;
        let env = self.inner.base_env().await;
        let discovered = crate::discovery::discover(env.as_ref(), &file.custom_agents);
        let custom: HashMap<&str, &crate::config::CustomAgent> = file
            .custom_agents
            .iter()
            .map(|agent| (agent.id.as_str(), agent))
            .collect();
        let agents = discovered
            .into_iter()
            .map(|discovered| {
                let (kind, command, args, env_names) =
                    match custom.get(discovered.id.as_str()) {
                        Some(agent) => (
                            LocalAgentKind::Custom,
                            agent.command.clone(),
                            agent.args.clone(),
                            agent.env.iter().map(|(name, _)| name.clone()).collect(),
                        ),
                        None => {
                            let preset = crate::presets::preset(&discovered.id)
                                .expect("discovery lists a preset for every preset id");
                            (
                                LocalAgentKind::Preset,
                                preset.command.to_string(),
                                preset.args.iter().map(|arg| (*arg).to_string()).collect(),
                                Vec::new(),
                            )
                        }
                    };
                let status = match discovered.command {
                    Ok(path) => LocalAgentStatus::Installed {
                        path: path.to_string_lossy().into_owned(),
                    },
                    Err(_) => LocalAgentStatus::NotFound {
                        install_hint: discovered.install_hint.map(str::to_string),
                    },
                };
                LocalAgentView {
                    id: discovered.id,
                    name: discovered.name,
                    kind,
                    command,
                    args,
                    env_names,
                    status,
                }
            })
            .collect();
        let selected = if file.selected == crate::presets::KYOMI_BACKEND_ID {
            ChatBackend::Kyomi
        } else {
            ChatBackend::LocalAgent(file.selected)
        };
        Ok(LocalAgentSettings {
            selected,
            agents,
            shell_env_error: env.capture_error().map(ToString::to_string),
            selection_explicit: file.selection_explicit,
        })
    }

    async fn update_settings(&self, update: LocalAgentSettingsUpdate) -> kyomi_core::Result<()> {
        match update {
            LocalAgentSettingsUpdate::Select(backend) => {
                let id = backend.stored().unwrap_or(crate::presets::KYOMI_BACKEND_ID);
                if let Some(agent_id) = backend.stored() {
                    let recipe = self.inner.config.recipe(agent_id).map_err(config_error_to_core)?;
                    let env = self.inner.base_env().await;
                    if crate::discovery::resolve_in(env.as_ref(), &recipe.command).is_err() {
                        return Err(kyomi_core::Error::BadRequest(format!(
                            "{} is not installed, so it cannot be selected",
                            recipe.name
                        )));
                    }
                }
                self.inner.config.set_selected(id).map_err(config_error_to_core)
            }
            LocalAgentSettingsUpdate::SaveCustomAgent(input) => match input.id.clone() {
                Some(id) => self.inner.config.update_custom(&id, input),
                None => self.inner.config.add_custom(input).map(|_| ()),
            }
            .map_err(config_error_to_core),
            LocalAgentSettingsUpdate::DeleteCustomAgent(id) => self
                .inner
                .config
                .remove_custom(&id)
                .map_err(config_error_to_core),
        }
    }

    async fn check_agent(
        &self,
        agent_id: &str,
        recapture_env: bool,
    ) -> kyomi_core::Result<LocalAgentCheckResult> {
        run_agent_check(self.inner.clone(), agent_id, recapture_env).await
    }

    async fn authenticate_agent(
        &self,
        agent_id: &str,
        method_id: &str,
    ) -> kyomi_core::Result<()> {
        run_agent_authenticate(self.inner.clone(), agent_id, method_id).await
    }

    async fn release(
        &self,
        session_id: &str,
        expected: &chat_service::SessionIdentity,
    ) -> kyomi_core::Result<ReleaseHold> {
        let host = self.inner.clone();
        let op = host.lock_session_op(session_id).await;
        let release_id = {
            let mut chats = host.lock_chats();
            chats.next_release = chats.next_release.wrapping_add(1);
            let release_id = chats.next_release;
            chats
                .releases
                .entry(session_id.to_string())
                .or_default()
                .active
                .insert(release_id);
            release_id
        };
        let hold = host.release_hold(session_id.to_string(), release_id);
        let session = match chat_service::get_session_identity(&host.db, session_id).await {
            Ok(Some(identity)) if &identity == expected => {
                match chat_service::get_session(&host.db, session_id).await {
                    Ok(session) => session,
                    Err(error) => {
                        tracing::warn!(%error, "could not read the chat before stopping its agent");
                        None
                    }
                }
            }
            Ok(Some(_)) => {
                // The id now belongs to a different row: leave that chat alone
                // and return an inert hold after rolling back our fence.
                drop(hold);
                return Ok(ReleaseHold::noop(session_id));
            }
            Ok(None) => None,
            Err(error) => {
                tracing::warn!(%error, session_id, "could not read the chat identity before stopping its agent");
                return Err(error);
            }
        };
        drop(op);
        let entry_run_id = {
            let chats = host.lock_chats();
            chats
                .entries
                .get(session_id)
                .and_then(|entry| match &entry.state {
                    ChatState::Running { run_id } => Some(run_id.clone()),
                    ChatState::Starting {
                        run_id: Some(run_id),
                    } => Some(run_id.clone()),
                    _ => None,
                })
        };
        let mut cancelled_runs = HashSet::new();
        if let Some(session) = &session {
            match chat_local_agent_id(&host, session_id, session).await {
                Ok(Some(_)) => {
                    cancelled_runs.extend(
                        cancel_active_runs(&host, session, session_id).await,
                    );
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(
                        %error,
                        "could not read the chat backend while stopping its agent"
                    );
                }
            }
            if let Some(run_id) = &entry_run_id
                && !cancelled_runs.contains(run_id)
            {
                cancel_run(
                    &host,
                    session,
                    session_id,
                    run_id,
                    "could not cancel the chat's run while stopping its agent",
                )
                .await;
                cancelled_runs.insert(run_id.clone());
            }
        }
        if let Some(run_id) = entry_run_id {
            cancelled_runs.insert(run_id);
        }
        {
            let mut chats = host.lock_chats();
            if let Some(state) = chats.releases.get_mut(session_id) {
                state.stale_runs.extend(cancelled_runs);
            }
        }
        host.release_notify.notify_waiters();
        let stopped = {
            let mut chats = host.lock_chats();
            match chats.entries.get_mut(session_id) {
                Some(entry) => {
                    let generation = entry.generation;
                    let stopped = entry.stopped.clone();
                    let start_stop = if matches!(entry.state, ChatState::Stopping) {
                        false
                    } else {
                        entry.set_state(ChatState::Stopping);
                        if let Some(gate) = &entry.start {
                            gate.cancel.cancel();
                        }
                        true
                    };
                    Some((generation, stopped, start_stop))
                }
                None => None,
            }
        };
        if let Some((generation, mut stopped, start_stop)) = stopped {
            if start_stop {
                host.spawn_stop_task(session_id, generation, true);
            }
            let _ = stopped.wait_for(|stopped| *stopped).await;
        }
        Ok(hold)
    }

    async fn commit_release(&self, hold: ReleaseHold) -> kyomi_core::Result<()> {
        if hold.release_id() == 0 {
            let mut hold = hold;
            hold.disarm();
            return Ok(());
        }
        let host = self.inner.clone();
        // Run the work-dir removal in a detached task that owns the hold: if
        // this future is cancelled, the task still finishes removing the dir
        // before clearing the fence, so a new chat cannot race the removal.
        let task = tokio::spawn(async move {
            let mut hold = hold;
            let session_id = hold.session_id().to_string();
            let release_id = hold.release_id();
            let _op = host.lock_session_op(&session_id).await;
            let removal = host.spawner.remove_work_dir(&session_id).await;
            {
                let mut chats = host.lock_chats();
                chats.next_terminal_seq = chats.next_terminal_seq.wrapping_add(1);
                let seq = chats.next_terminal_seq;
                {
                    let state = chats.releases.entry(session_id.clone()).or_default();
                    state.active.remove(&release_id);
                    state.terminal = true;
                    state.terminal_seq = seq;
                    state.stale_runs.clear();
                }
                chats.terminal_order.push_back((session_id.clone(), seq));
                chats.prune_terminal_releases();
            }
            hold.disarm();
            host.release_notify.notify_waiters();
            removal.map_err(|error| {
                kyomi_core::Error::Internal(format!(
                    "could not remove the chat's agent work directory: {error}"
                ))
            })
        });
        task.await
            .map_err(|error| kyomi_core::Error::Internal(format!("work-dir removal task failed: {error}")))?
    }

    async fn reopen_for_new_chat(&self, session_id: &str) {
        let host = self.inner.clone();
        loop {
            let notified = host.release_notify.notified();
            tokio::pin!(notified);
            let _ = notified.as_mut().enable();
            let op = host.lock_session_op(session_id).await;
            let state = {
                let mut chats = host.lock_chats();
                match chats.releases.get(session_id) {
                    Some(state) if !state.active.is_empty() => 0u8,
                    Some(_) => {
                        chats.releases.remove(session_id);
                        1u8
                    }
                    None => 2u8,
                }
            };
            match state {
                0 => {
                    drop(op);
                    notified.await;
                }
                1 => {
                    drop(op);
                    host.release_notify.notify_waiters();
                    return;
                }
                _ => return,
            }
        }
    }

    async fn restart(
        &self,
        session_id: &str,
        expected: &chat_service::SessionIdentity,
    ) -> kyomi_core::Result<()> {
        let host = self.inner.clone();
        let (op_guard, generation, token, start, agent_id) = loop {
            let op = host.lock_session_op(session_id).await;
            let current_identity = chat_service::get_session_identity(&host.db, session_id)
                .await?
                .ok_or_else(|| kyomi_core::Error::NotFound("Session not found".into()))?;
            if &current_identity != expected {
                return Err(kyomi_core::Error::Conflict(
                    "The chat changed while restarting the agent".into(),
                ));
            }
            let (_, agent_id) = require_local_agent_chat(&host, session_id).await?;
            let Some(mut stopped) = host.begin_stop_for_restart(session_id)? else {
                let Some((generation, token, start)) =
                    insert_starting_entry(&host, session_id, &agent_id, None)
                else {
                    if host.is_shutting_down() {
                        return Err(kyomi_core::Error::ServiceUnavailable(
                            "The host is shutting down".into(),
                        ));
                    }
                    if host.is_released(session_id) {
                        return Err(kyomi_core::Error::ServiceUnavailable(
                            "The agent was stopped".into(),
                        ));
                    }
                    return Err(kyomi_core::Error::Conflict(
                        "The agent is starting".into(),
                    ));
                };
                break (op, generation, token, start, agent_id);
            };
            drop(op);
            let _ = stopped.wait_for(|stopped| *stopped).await;
        };
        let mut guard = TurnGuard::new(host.clone(), session_id.to_string(), generation);
        let gate = Arc::clone(&start.gate);
        launch_start(&host, session_id, generation, &agent_id, &token, true, start);
        drop(op_guard);
        match wait_start_outcome(&gate).await {
            Some(StartOutcome::Live(live)) => {
                if let Some(methods) =
                    agent_options::apply_after_restart(&host, session_id, &agent_id, &live).await
                    && !signs_in_through_process(&methods)
                {
                    settle_signed_out(&host, session_id, generation, &methods).await;
                    guard.disarm();
                    return Ok(());
                }
                let ready = {
                    let mut chats = host.lock_chats();
                    if let Some(entry) = chats.entries.get_mut(session_id)
                        && entry.generation == generation
                        && !matches!(entry.state, ChatState::Stopping)
                    {
                        entry.start = None;
                        entry.set_state(ChatState::Idle);
                        true
                    } else {
                        false
                    }
                };
                if ready {
                    guard.disarm();
                    Ok(())
                } else {
                    stop_entry_now(&host, session_id, generation, &live).await;
                    guard.disarm();
                    Err(kyomi_core::Error::ServiceUnavailable(
                        "The agent was stopped".into(),
                    ))
                }
            }
            Some(StartOutcome::AuthRequired { .. }) => {
                stop_entry_or_remove(&host, session_id, generation).await;
                guard.disarm();
                let agent_name = host
                    .config
                    .recipe(&agent_id)
                    .map(|recipe| recipe.name)
                    .unwrap_or_else(|_| agent_id.clone());
                Err(kyomi_core::Error::BadRequest(format!(
                    "Sign in to {agent_name}"
                )))
            }
            Some(StartOutcome::Failed { kind, message }) => {
                stop_entry_or_remove(&host, session_id, generation).await;
                guard.disarm();
                Err(core_error_from_start(&kind, message))
            }
            Some(StartOutcome::Stopped) | None => {
                stop_entry_or_remove(&host, session_id, generation).await;
                guard.disarm();
                Err(kyomi_core::Error::ServiceUnavailable(
                    "The agent was stopped".into(),
                ))
            }
        }
    }

    async fn authenticate(
        &self,
        session_id: &str,
        expected: &chat_service::SessionIdentity,
        method_id: &str,
    ) -> kyomi_core::Result<()> {
        let host = self.inner.clone();
        loop {
            enum Step {
                WaitStopped(watch::Receiver<bool>),
                WaitState(watch::Receiver<ChatState>),
                Retire {
                    generation: u64,
                    live: Option<Arc<LiveAgent>>,
                },
                Call {
                    generation: u64,
                    live: Arc<LiveAgent>,
                },
                Create,
            }
            let op = host.lock_session_op(session_id).await;
            let current_identity = chat_service::get_session_identity(&host.db, session_id)
                .await?
                .ok_or_else(|| kyomi_core::Error::NotFound("Session not found".into()))?;
            if &current_identity != expected {
                return Err(kyomi_core::Error::Conflict(
                    "The chat changed while signing in".into(),
                ));
            }
            let step = {
                let mut chats = host.lock_chats();
                if chats.shutting_down {
                    return Err(kyomi_core::Error::ServiceUnavailable(
                        "The host is shutting down".into(),
                    ));
                }
                if chats.releases.contains_key(session_id) {
                    return Err(kyomi_core::Error::ServiceUnavailable(
                        "The agent was stopped".into(),
                    ));
                }
                match chats.entries.get_mut(session_id) {
                    Some(entry)
                        if matches!(
                            entry.state,
                            ChatState::Running { .. } | ChatState::Starting { run_id: Some(_) }
                        ) =>
                    {
                        return Err(kyomi_core::Error::Conflict(
                            "The agent is still answering; stop it first".into(),
                        ));
                    }
                    Some(entry) if matches!(entry.state, ChatState::Stopping) => {
                        Step::WaitStopped(entry.stopped.clone())
                    }
                    Some(entry) if matches!(entry.state, ChatState::Starting { run_id: None }) => {
                        Step::WaitState(entry.state_tx.subscribe())
                    }
                    Some(entry) if matches!(entry.state, ChatState::Idle) => {
                        match entry.live.clone() {
                            Some(live) if live.is_alive() => {
                                let generation = entry.generation;
                                entry.prepared = Prepared::No;
                                entry.set_state(ChatState::Starting { run_id: None });
                                Step::Call { generation, live }
                            }
                            live => Step::Retire {
                                generation: entry.generation,
                                live,
                            },
                        }
                    }
                    Some(entry) => Step::Retire {
                        generation: entry.generation,
                        live: entry.live.clone(),
                    },
                    None => Step::Create,
                }
            };
            match step {
                Step::WaitStopped(mut stopped) => {
                    drop(op);
                    let _ = stopped.wait_for(|stopped| *stopped).await;
                }
                Step::WaitState(state) => {
                    drop(op);
                    wait_starting_or_running(state).await;
                }
                Step::Retire { generation, live } => {
                    drop(op);
                    stop_and_resolve_pending(&host, session_id, generation).await;
                    if let Some(live) = live {
                        live.process.stop(STOP_GRACE).await;
                    }
                    remove_entry_fenced(&host, session_id, generation);
                }
                Step::Call { generation, live } => {
                    let mut guard =
                        TurnGuard::new(host.clone(), session_id.to_string(), generation);
                    drop(op);
                    let result =
                        finish_authenticate(&host, session_id, generation, &live, method_id).await;
                    guard.disarm();
                    return result;
                }
                Step::Create => {
                    let (_, agent_id) = require_local_agent_chat(&host, session_id).await?;
                    let Some((generation, token, start)) =
                        insert_starting_entry(&host, session_id, &agent_id, None)
                    else {
                        if host.is_shutting_down() {
                            return Err(kyomi_core::Error::ServiceUnavailable(
                                "The host is shutting down".into(),
                            ));
                        }
                        if host.is_released(session_id) {
                            return Err(kyomi_core::Error::ServiceUnavailable(
                                "The agent was stopped".into(),
                            ));
                        }
                        continue;
                    };
                    let mut guard =
                        TurnGuard::new(host.clone(), session_id.to_string(), generation);
                    let gate = Arc::clone(&start.gate);
                    launch_start(&host, session_id, generation, &agent_id, &token, false, start);
                    drop(op);
                    match wait_start_outcome(&gate).await {
                        Some(StartOutcome::Live(live)) => {
                            let result = finish_authenticate(
                                &host,
                                session_id,
                                generation,
                                &live,
                                method_id,
                            )
                            .await;
                            guard.disarm();
                            return result;
                        }
                        Some(StartOutcome::Failed { kind, message }) => {
                            stop_entry_or_remove(&host, session_id, generation).await;
                            guard.disarm();
                            return Err(core_error_from_start(&kind, message));
                        }
                        Some(StartOutcome::AuthRequired { .. })
                        | Some(StartOutcome::Stopped)
                        | None => {
                            stop_entry_or_remove(&host, session_id, generation).await;
                            guard.disarm();
                            return Err(kyomi_core::Error::ServiceUnavailable(
                                "The agent was stopped".into(),
                            ));
                        }
                    }
                }
            }
        }
    }

    fn pending_permissions(&self, session_id: &str) -> Vec<PermissionRequestView> {
        pending_permissions_for_chat(&self.inner, session_id)
    }

    async fn answer_permission(
        &self,
        session_id: &str,
        request_id: &str,
        option_id: &str,
    ) -> kyomi_core::Result<()> {
        answer_permission_request(&self.inner, session_id, request_id, option_id).await
    }

    async fn shutdown(&self, deadline: Duration) {
        let host = self.inner.clone();
        let (entries, checks): (
            Vec<(String, u64, watch::Receiver<bool>)>,
            Vec<watch::Receiver<bool>>,
        ) = {
            let mut chats = host.lock_chats();
            chats.shutting_down = true;
            let checks_guard = host.checks.lock().unwrap_or_else(|p| p.into_inner());
            for handle in checks_guard.values() {
                handle.cancel.cancel();
            }
            let checks = checks_guard
                .values()
                .map(|handle| handle.stopped.clone())
                .collect();
            let entries = chats
                .entries
                .iter()
                .map(|(session_id, entry)| {
                    (session_id.clone(), entry.generation, entry.stopped.clone())
                })
                .collect();
            (entries, checks)
        };
        for (session_id, generation, _) in &entries {
            // App quit stops each process directly (design §4.5 → §4.6): it does
            // not wait for the 5 s session/cancel response inside the deadline,
            // and escalates an entry whose normal stop sequence is already waiting.
            host.spawn_force_stop(session_id, *generation);
        }
        let started = Instant::now();
        for (session_id, generation, mut stopped) in entries {
            let remaining = deadline.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                tracing::warn!(%session_id, generation, "agent shutdown ran out of time");
                break;
            }
            if tokio::time::timeout(remaining, stopped.wait_for(|stopped| *stopped))
                .await
                .is_err()
            {
                tracing::warn!(%session_id, generation, "agent shutdown timed out");
                break;
            }
        }
        for mut stopped in checks {
            let remaining = deadline.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                tracing::warn!("agent check shutdown ran out of time");
                break;
            }
            if tokio::time::timeout(remaining, stopped.wait_for(|stopped| *stopped))
                .await
                .is_err()
            {
                tracing::warn!("agent check shutdown timed out");
                break;
            }
        }
        let remaining = deadline.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            tracing::warn!("permission frame delivery ran out of time during agent shutdown");
            return;
        }
        let outboxes = Arc::clone(&host.permission_outboxes);
        let drained = async move {
            loop {
                let notified = outboxes.drained.notified();
                tokio::pin!(notified);
                let _ = notified.as_mut().enable();
                let empty = {
                    let state = outboxes
                        .state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    state.active_workers == 0
                };
                if empty {
                    break;
                }
                notified.await;
            }
        };
        if tokio::time::timeout(remaining, drained).await.is_err() {
            tracing::warn!("permission frame delivery timed out during agent shutdown");
        }
    }
}

/// Map a configuration-store error onto the host trait's error type, keeping
/// the message (path, reason) the Settings card shows.
fn config_error_to_core(error: ConfigError) -> kyomi_core::Error {
    match error {
        ConfigError::NoSuchAgent(id) => {
            kyomi_core::Error::NotFound(format!("agent {id} does not exist"))
        }
        ConfigError::Validation(message) => kyomi_core::Error::BadRequest(message),
        other => kyomi_core::Error::Internal(other.to_string()),
    }
}

#[cfg(test)]
mod answer_outcome_tests {
    use super::*;

    #[test]
    fn failed_delivery_is_not_recorded_as_the_selected_option() {
        let ok = answer_report(Ok(()), "Allowed once".to_string(), "req-1");
        assert_eq!(ok.timeline_outcome, "Allowed once");
        assert_eq!(
            ok.resolved,
            LocalAgentPermissionEvent::resolved("req-1")
        );
        assert!(ok.result.is_ok());

        let failed = answer_report(
            Err(ConnectionError::TransportEnded {
                exit: None,
                stderr_tail: String::new(),
            }),
            "Allowed once".to_string(),
            "req-1",
        );
        assert_eq!(failed.timeline_outcome, CANCELLED_OUTCOME_LABEL);
        assert_ne!(failed.timeline_outcome, "Allowed once");
        assert_eq!(
            failed.resolved,
            LocalAgentPermissionEvent::resolved("req-1")
        );
        let error = failed.result.expect_err("delivery failure returns an error");
        assert!(
            error.user_message().contains("Could not deliver the answer"),
            "{}",
            error.user_message()
        );
    }
}

#[cfg(test)]
mod release_pruning_tests {
    use super::*;

    #[test]
    fn terminal_release_fences_are_bounded_while_active_holds_are_kept() {
        let mut chats = Chats::default();
        for index in 0..=MAX_TERMINAL_RELEASES {
            let id = format!("terminal-{index}");
            chats.next_terminal_seq += 1;
            chats.releases.insert(
                id.clone(),
                ReleaseState {
                    terminal: true,
                    terminal_seq: chats.next_terminal_seq,
                    ..Default::default()
                },
            );
            chats
                .terminal_order
                .push_back((id, chats.next_terminal_seq));
            chats.prune_terminal_releases();
        }
        chats.releases.insert(
            "active-delete".to_string(),
            ReleaseState {
                active: [1].into_iter().collect(),
                terminal: false,
                ..Default::default()
            },
        );
        chats
            .terminal_order
            .push_front(("active-delete".to_string(), 0));
        chats.prune_terminal_releases();
        assert_eq!(chats.releases.len(), MAX_TERMINAL_RELEASES + 1);
        assert!(chats.releases.contains_key("active-delete"));
        assert!(!chats.releases.contains_key("terminal-0"));
        let newest = format!("terminal-{MAX_TERMINAL_RELEASES}");
        assert!(chats.releases.contains_key(newest.as_str()));
    }

    #[test]
    fn stale_order_entry_for_a_reused_id_does_not_evict_its_newer_terminal_fence() {
        let mut chats = Chats::default();
        chats.releases.insert(
            "reused".to_string(),
            ReleaseState {
                terminal: true,
                terminal_seq: 2,
                ..Default::default()
            },
        );
        chats.terminal_order.push_back(("reused".to_string(), 1));
        for index in 0..MAX_TERMINAL_RELEASES {
            let id = format!("other-{index}");
            chats.releases.insert(
                id.clone(),
                ReleaseState {
                    terminal: true,
                    terminal_seq: 100 + index as u64,
                    ..Default::default()
                },
            );
            chats
                .terminal_order
                .push_back((id, 100 + index as u64));
        }
        chats.terminal_order.push_back(("reused".to_string(), 2));
        chats.prune_terminal_releases();
        assert!(
            chats.releases.contains_key("reused"),
            "the newer terminal fence for the reused id must stay"
        );
        assert_eq!(chats.releases["reused"].terminal_seq, 2);
    }
}


#[cfg(test)]
mod check_probe_tests {
    use super::*;

    #[tokio::test]
    async fn probe_network_reports_an_unreachable_target_distinctly() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind probe listener");
        let port = listener.local_addr().expect("local addr").port();
        drop(listener);
        let error = probe_network_at("127.0.0.1", port)
            .await
            .expect_err("a closed local port is unreachable");
        assert!(error.starts_with("Can't reach the network (127.0.0.1):"), "{error}");
    }

    #[test]
    fn base_url_override_selects_the_probe_endpoint() {
        let preset = crate::presets::preset("claude-code").expect("claude preset");
        let env = AgentBaseEnv::from_snapshot(&UserEnv::from_pairs([
            ("ANTHROPIC_BASE_URL", "http://127.0.0.1:8443/v1"),
        ]));
        let target = probe_target(preset, &env);
        assert_eq!(target.host, "127.0.0.1");
        assert_eq!(target.port, 8443);
    }

    #[test]
    fn no_proxy_matches_hosts_and_parent_domains() {
        assert!(proxy_bypasses("api.anthropic.com", "api.anthropic.com"));
        assert!(proxy_bypasses("api.anthropic.com", ".anthropic.com"));
        assert!(proxy_bypasses("anything.example", "*"));
        assert!(!proxy_bypasses("api.anthropic.com", "api.openai.com"));
    }

    #[tokio::test]
    async fn probe_network_sends_proxy_authorization_from_the_proxy_url() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind proxy listener");
        let port = listener.local_addr().expect("local addr").port();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let mut buf = [0_u8; 512];
            let n = stream.read(&mut buf).await.expect("read request");
            let request = String::from_utf8_lossy(&buf[..n]).into_owned();
            stream
                .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                .await
                .expect("write response");
            request
        });
        let env = AgentBaseEnv::from_snapshot(&UserEnv::from_pairs([(
            "HTTPS_PROXY",
            format!("http://user:pass@127.0.0.1:{port}"),
        )]));
        probe_network("api.anthropic.com", 443, &env)
            .await
            .expect("authenticated proxy tunnel succeeds");
        let request = server.await.expect("proxy task");
        assert!(request.starts_with("CONNECT api.anthropic.com:443 HTTP/1.1\r\n"), "{request}");
        assert!(
            request.contains("Proxy-Authorization: Basic dXNlcjpwYXNz\r\n"),
            "{request}"
        );
    }

    #[tokio::test]
    async fn probe_network_accepts_a_reachable_target() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind probe listener");
        let port = listener.local_addr().expect("local addr").port();
        let accept = tokio::spawn(async move {
            let _ = listener.accept().await;
        });
        probe_network_at("127.0.0.1", port)
            .await
            .expect("a listening port is reachable");
        accept.abort();
    }

    #[test]
    fn missing_node_is_recognised_in_agent_stderr() {
        assert!(looks_like_missing_node(
            "/usr/bin/env: 'node': No such file or directory"
        ));
        assert!(looks_like_missing_node("node: command not found"));
        assert!(!looks_like_missing_node("Claude Code crashed"));
    }
}
