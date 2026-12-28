// SPDX-License-Identifier: AGPL-3.0-or-later

//! Types shared by the desktop's local-agent support (KYO-1005).
//!
//! Later sub-issues add the agent, settings and permission views here.

/// HTTP header the MCP stdio bridge (`kyomi-desktop --mcp-stdio-bridge`) sends on
/// every `/mcp` request. Its value is the per-agent-process binding token that the
/// local-agent host maps back to a chat session id. Lower case: it is compared as a
/// header name.
pub const CHAT_BINDING_HEADER: &str = "x-kyomi-chat-binding";

use serde::{Deserialize, Serialize};

/// The key under which a turn's execution context (and so its durable submission)
/// carries the chat's backend. Absent for a Kyomi chat.
const CONTEXT_KEY: &str = "chat_backend";

/// Which backend answers a chat: Kyomi's own model loop, or one of the user's local
/// agents (by id, see `agents.json` in the desktop app).
///
/// Stored in `chat_sessions.chat_backend` as the agent id (`NULL` = Kyomi) and
/// carried in a turn's execution context as `{"chat_backend": {"local_agent": id}}`.
/// These helpers are the only readers and writers of both encodings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatBackend {
    Kyomi,
    LocalAgent(String),
}

impl ChatBackend {
    /// Whether a turn on this backend runs on Kyomi's own LLM (and so needs one
    /// configured, and may have its chat titled by it). A local agent runs on the
    /// user's own subscription.
    pub fn runs_on_kyomi_llm(&self) -> bool {
        matches!(self, Self::Kyomi)
    }

    /// The backend recorded in `chat_sessions.chat_backend`.
    pub fn from_stored(column: Option<&str>) -> Self {
        match column {
            Some(agent_id) => Self::LocalAgent(agent_id.to_owned()),
            None => Self::Kyomi,
        }
    }

    /// The value for `chat_sessions.chat_backend`: the agent id, `None` for Kyomi.
    pub fn stored(&self) -> Option<&str> {
        match self {
            Self::Kyomi => None,
            Self::LocalAgent(agent_id) => Some(agent_id),
        }
    }

    /// Record this backend in a turn's execution context. A Kyomi chat adds nothing,
    /// so its context is exactly what it was before local agents existed.
    pub fn write_into_context(&self, context: &mut serde_json::Value) {
        if let Self::LocalAgent(_) = self {
            context[CONTEXT_KEY] = serde_json::json!(self);
        }
    }

    /// The backend a turn's execution context names; Kyomi when it names none.
    pub fn from_context(context: &serde_json::Value) -> Result<Self, serde_json::Error> {
        match context.get(CONTEXT_KEY) {
            Some(value) => serde_json::from_value(value.clone()),
            None => Ok(Self::Kyomi),
        }
    }
}

/// Which of the two agent options Kyomi shows and sets (design §4.8). No other
/// option of an agent can be named, so none can be set.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentOptionKind {
    /// The agent's `model` category option.
    Model,
    /// The agent's `thought_level` category option.
    Effort,
}

/// One value of an agent option, by the names the agent gives it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentOptionValue {
    /// The id sent back to the agent.
    pub value: String,
    /// What the user reads.
    pub name: String,
}

/// A chat's model and effort, as stored in `chat_sessions.agent_options` and as
/// a client carries them for a chat that has no row yet. An absent field means
/// the agent offers no such option (or the user has not chosen it).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentChoices {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<AgentOptionValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<AgentOptionValue>,
}

impl AgentChoices {
    pub fn get(&self, kind: AgentOptionKind) -> Option<&AgentOptionValue> {
        match kind {
            AgentOptionKind::Model => self.model.as_ref(),
            AgentOptionKind::Effort => self.effort.as_ref(),
        }
    }

    pub fn set(&mut self, kind: AgentOptionKind, value: AgentOptionValue) {
        match kind {
            AgentOptionKind::Model => self.model = Some(value),
            AgentOptionKind::Effort => self.effort = Some(value),
        }
    }

    /// Takes every value `newer` has; the others stay.
    pub fn merge(&mut self, newer: &AgentChoices) {
        if let Some(model) = &newer.model {
            self.model = Some(model.clone());
        }
        if let Some(effort) = &newer.effort {
            self.effort = Some(effort.clone());
        }
    }
}

/// What a send carries about the agent's options: the agent the values belong to
/// and the values themselves (a new chat's held values, or an existing chat's one
/// unanswered pick).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentChoicesFor {
    pub agent_id: String,
    pub choices: AgentChoices,
}

/// The key under which a turn's execution context carries the model and effort the
/// client sends with it (design §4.8).
const OPTIONS_CONTEXT_KEY: &str = "agent_options";

impl AgentChoicesFor {
    pub fn write_into_context(&self, context: &mut serde_json::Value) {
        context[OPTIONS_CONTEXT_KEY] = serde_json::json!(self);
    }

    pub fn from_context(context: &serde_json::Value) -> Result<Option<Self>, serde_json::Error> {
        context
            .get(OPTIONS_CONTEXT_KEY)
            .map(|value| serde_json::from_value(value.clone()))
            .transpose()
    }
}

/// A named group of values. An agent with a flat list gives one unnamed group.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentOptionGroup {
    pub name: Option<String>,
    pub values: Vec<AgentOptionValue>,
}

/// One offered option: what is in use and what can be chosen.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentOptionSelect {
    pub current: AgentOptionValue,
    pub groups: Vec<AgentOptionGroup>,
}

impl AgentOptionSelect {
    /// The offered value with this id.
    pub fn find(&self, value: &str) -> Option<&AgentOptionValue> {
        self.groups
            .iter()
            .flat_map(|group| group.values.iter())
            .find(|offered| offered.value == value)
    }
}

/// The two options of a live agent session; `None` where the agent offers none.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentOptionsState {
    pub model: Option<AgentOptionSelect>,
    pub effort: Option<AgentOptionSelect>,
}

impl AgentOptionsState {
    pub fn get(&self, kind: AgentOptionKind) -> Option<&AgentOptionSelect> {
        match kind {
            AgentOptionKind::Model => self.model.as_ref(),
            AgentOptionKind::Effort => self.effort.as_ref(),
        }
    }

    /// The values in use.
    pub fn choices(&self) -> AgentChoices {
        AgentChoices {
            model: self.model.as_ref().map(|select| select.current.clone()),
            effort: self.effort.as_ref().map(|select| select.current.clone()),
        }
    }
}

/// What the chat's model and effort control shows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum AgentOptionsView {
    /// A live agent session's options. `message` is the agent's error for a
    /// value it rejected, or text it sent outside a turn.
    Live {
        options: AgentOptionsState,
        message: Option<String>,
    },
    /// The chat's recorded values; no agent process was started to show them.
    Stored { choices: AgentChoices },
    /// The agent could not be prepared (not installed, sign-in needed, crash).
    Failed { message: String },
}

/// The `local_agent_options` WebSocket message: a chat's options changed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalAgentOptionsEvent {
    pub session_id: String,
    pub view: AgentOptionsView,
}

/// How the user can sign in to an agent that answered `auth_required`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AuthMethodKind {
    /// The agent runs its own login flow when Kyomi calls `authenticate`.
    Agent,
    /// The user runs this command in a terminal; Kyomi does not run terminals.
    Terminal { command: String },
}

/// One sign-in method an agent offered.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthMethodView {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    #[serde(flatten)]
    pub kind: AuthMethodKind,
}

/// One option an agent offered on a permission request
/// (`session/request_permission`, design §6.4). Kyomi shows these options
/// exactly as the agent sent them and sends the chosen one back unchanged.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionOptionView {
    pub option_id: String,
    pub name: String,
    /// The ACP option kind on the wire (`allow_once`, `allow_always`,
    /// `reject_once`, `reject_always`, or a future kind).
    pub kind: String,
}

/// Content the agent attached to the permission request's tool call.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", rename_all_fields = "snake_case")]
pub enum PermissionContent {
    Text {
        text: String,
    },
    Diff {
        path: String,
        old_text: Option<String>,
        new_text: String,
    },
}

/// The tool call a permission request is about.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PermissionToolCallView {
    pub title: Option<String>,
    /// The ACP tool kind on the wire (`edit`, `execute`, `read`, ...).
    pub kind: Option<String>,
    pub raw_input: Option<serde_json::Value>,
    pub content: Vec<PermissionContent>,
}

/// A pending permission request: what the card shows and the id the answer
/// names. Shared by the host's `pending_permissions`, the
/// `list_local_agent_permissions` server function and the UI.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PermissionRequestView {
    pub request_id: String,
    pub tool_call: PermissionToolCallView,
    pub options: Vec<PermissionOptionView>,
}

/// The WebSocket payload of `local_agent_permission` (design §6.4). A pending
/// event carries the whole request; a resolved event removes its card.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum LocalAgentPermissionEvent {
    Pending {
        request_id: String,
        tool_call: PermissionToolCallView,
        options: Vec<PermissionOptionView>,
    },
    Resolved {
        request_id: String,
    },
}

impl LocalAgentPermissionEvent {
    pub fn pending(request: PermissionRequestView) -> Self {
        Self::Pending {
            request_id: request.request_id,
            tool_call: request.tool_call,
            options: request.options,
        }
    }

    pub fn resolved(request_id: impl Into<String>) -> Self {
        Self::Resolved {
            request_id: request_id.into(),
        }
    }
}

/// How an agent in the Settings list was configured (design §3.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalAgentKind {
    /// One of Kyomi's fixed presets (`crates/kyomi-acp/src/presets.rs`).
    Preset,
    /// A custom agent the user added in `agents.json`.
    Custom,
}

/// Where an agent's command resolves over the base environment's `PATH`
/// (design §3.2), as the Settings card shows it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum LocalAgentStatus {
    /// Found: the resolved absolute path.
    Installed { path: String },
    /// Not found: a preset carries what to install; a custom agent has none.
    NotFound {
        #[serde(default)]
        install_hint: Option<String>,
        /// The preset's copyable install command for this platform.
        #[serde(default)]
        install_command: Option<String>,
    },
}

/// One agent as the Settings → AI "Who answers your chats" card shows it (design §7):
/// both presets and custom agents. For a custom agent the configuration is
/// carried so the edit form can be pre-filled; environment *values* never
/// leave the server, only their names (design §3.3).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalAgentView {
    pub id: String,
    pub name: String,
    pub kind: LocalAgentKind,
    /// The configured command: a bare name looked up on `PATH`, or an
    /// absolute path.
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    /// Environment variable names of a custom agent; empty for a preset.
    #[serde(default)]
    pub env_names: Vec<String>,
    pub status: LocalAgentStatus,
}

/// What the Settings → AI card reads from the host: discovery of every
/// preset and custom agent, the selection, and any shell-environment capture
/// error (design §3.2, §3.3, §7).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalAgentSettings {
    /// The backend new chats use: `Kyomi` (the default) or an agent id.
    pub selected: ChatBackend,
    /// Presets first, then custom agents in file order.
    pub agents: Vec<LocalAgentView>,
    /// Why the login-shell environment capture failed, when it did. The card
    /// shows it; discovery then used the launch snapshot.
    #[serde(default)]
    pub shell_env_error: Option<String>,
    /// True when the user explicitly chose a backend (including Kyomi), so
    /// setup does not override their choice with an auto-preselect.
    #[serde(default)]
    pub selection_explicit: bool,
}

/// One environment variable the custom-agent form sends. The masked value of
/// an existing variable is sent back unchanged as [`Self::Unchanged`], which
/// keeps the stored (encrypted) value (design §3.3).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnvValueInput {
    /// A new value to store.
    Set(String),
    /// The masked value was left unchanged: keep what is stored under this
    /// name.
    Unchanged,
}

impl std::fmt::Debug for EnvValueInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Set(_) => f.write_str("Set(<redacted>)"),
            Self::Unchanged => f.write_str("Unchanged"),
        }
    }
}

/// What the custom-agent form sends to add or change an agent (design §3.1,
/// §3.3, §7). Environment values are never read back by the UI.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomAgentInput {
    /// The existing custom agent this replaces, or `None` to add a new one.
    #[serde(default)]
    pub id: Option<String>,
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: Vec<(String, EnvValueInput)>,
}

impl std::fmt::Debug for CustomAgentInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CustomAgentInput")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("command", &self.command)
            .field("args", &self.args)
            .field(
                "env_names",
                &self.env.iter().map(|(n, _)| n).collect::<Vec<_>>(),
            )
            .finish()
    }
}

/// The stages of the guided-setup "Check" action for one agent (KYO-1029).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalAgentCheckStage {
    Found,
    Starts,
    Protocol,
    SignedIn,
}

/// One stage's outcome in [`LocalAgentCheckResult`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalAgentCheckStageStatus {
    Passed,
    Failed,
    NotReached,
}

/// One stage of the "Check" action result, with the details the UI shows
/// when that stage failed (install command, stderr tail, sign-in methods).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalAgentCheckStageResult {
    pub stage: LocalAgentCheckStage,
    pub status: LocalAgentCheckStageStatus,
    #[serde(default)]
    pub message: Option<String>,
    /// For Found/Protocol failures: what to install/update, and the copyable
    /// command (when the preset has one).
    #[serde(default)]
    pub install_hint: Option<String>,
    #[serde(default)]
    pub install_command: Option<String>,
    /// For Starts failures: the tail of what the agent wrote to stderr.
    #[serde(default)]
    pub stderr_tail: Option<String>,
    /// For Starts failures: stderr showed the script could not find Node.js.
    #[serde(default)]
    pub node_missing: bool,
    /// For SignedIn failures: the agent's own sign-in methods.
    #[serde(default)]
    pub auth_methods: Vec<AuthMethodView>,
    /// For SignedIn failures: the failure is that the network is unreachable,
    /// not that the user is signed out.
    #[serde(default)]
    pub network_unreachable: bool,
}

/// Result of checking one local agent end to end without a chat: resolve,
/// spawn, initialize, session/new, then shut down and clean up.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalAgentCheckResult {
    pub agent_id: String,
    pub agent_name: String,
    /// True only when every stage passed.
    pub passed: bool,
    /// Always one entry for Found, Starts, Protocol and SignedIn, in order.
    pub stages: Vec<LocalAgentCheckStageResult>,
}

/// One change to `agents.json` through [`LocalAgentHost::update_settings`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LocalAgentSettingsUpdate {
    /// Select Kyomi's own backend or a preset/custom agent for new chats.
    Select(ChatBackend),
    /// Add a custom agent (`input.id == None`) or replace one (`input.id ==
    /// Some(id)`).
    SaveCustomAgent(CustomAgentInput),
    /// Remove a custom agent. If it was selected, the selection returns to
    /// Kyomi's own backend.
    DeleteCustomAgent(String),
}

/// Why a local-agent turn failed. Stored in the assistant message's
/// `extra_metadata` and sent with `chat_complete`, so the chat can offer the right
/// button (Restart, Sign in).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LocalAgentErrorKind {
    NotFound,
    SpawnFailed,
    ProtocolMismatch,
    AuthRequired { methods: Vec<AuthMethodView> },
    Crashed,
    AgentError,
    NotConfigured,
    /// The chat uses a local agent but this build has no local-agent host.
    DesktopOnly,
    /// The agent was stopped by Kyomi (Stop or deleting the chat). The durable store
    /// finishes such a run as cancelled; this is never stored on a message.
    StoppedByKyomi,
}

impl LocalAgentErrorKind {
    /// Parse the serialized error carried under `"local_agent_error"` in a JSON
    /// object — a message's stored `extra_metadata` or a `chat_complete` frame's
    /// `data`. `Ok(None)` when the key is absent (or null).
    pub fn from_metadata(metadata: &serde_json::Value) -> Result<Option<Self>, serde_json::Error> {
        let Some(value) = metadata.get("local_agent_error") else {
            return Ok(None);
        };
        if value.is_null() {
            return Ok(None);
        }
        serde_json::from_value(value.clone()).map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn stored_column_round_trips() {
        assert_eq!(ChatBackend::from_stored(None), ChatBackend::Kyomi);
        assert_eq!(ChatBackend::Kyomi.stored(), None);
        let agent = ChatBackend::from_stored(Some("opencode"));
        assert_eq!(agent, ChatBackend::LocalAgent("opencode".into()));
        assert_eq!(agent.stored(), Some("opencode"));
    }

    #[test]
    fn context_round_trips_and_kyomi_adds_nothing() {
        let mut kyomi = json!({"model_name": null});
        ChatBackend::Kyomi.write_into_context(&mut kyomi);
        assert_eq!(kyomi, json!({"model_name": null}));
        assert_eq!(ChatBackend::from_context(&kyomi).unwrap(), ChatBackend::Kyomi);

        let mut local = json!({});
        ChatBackend::LocalAgent("c-1".into()).write_into_context(&mut local);
        assert_eq!(local, json!({"chat_backend": {"local_agent": "c-1"}}));
        assert_eq!(
            ChatBackend::from_context(&local).unwrap(),
            ChatBackend::LocalAgent("c-1".into())
        );
    }

    #[test]
    fn only_the_kyomi_backend_runs_on_kyomis_llm() {
        assert!(ChatBackend::Kyomi.runs_on_kyomi_llm());
        assert!(!ChatBackend::LocalAgent("a".into()).runs_on_kyomi_llm());
    }

    #[test]
    fn an_unreadable_context_backend_is_an_error() {
        assert!(ChatBackend::from_context(&json!({"chat_backend": 3})).is_err());
    }

    #[test]
    fn metadata_parser_reads_the_local_agent_error_entry() {
        let kind = LocalAgentErrorKind::Crashed;
        let metadata = json!({"local_agent_error": kind, "other": 1});
        assert_eq!(
            LocalAgentErrorKind::from_metadata(&metadata).unwrap(),
            Some(kind)
        );
        assert_eq!(
            LocalAgentErrorKind::from_metadata(&json!({"other": 1})).unwrap(),
            None
        );
        assert_eq!(
            LocalAgentErrorKind::from_metadata(&json!({"local_agent_error": null})).unwrap(),
            None
        );
        assert!(
            LocalAgentErrorKind::from_metadata(&json!({"local_agent_error": {"kind": "nope"}}))
                .is_err()
        );
    }

    #[test]
    fn settings_views_serialize_without_environment_values() {
        let settings = LocalAgentSettings {
            selected: ChatBackend::LocalAgent("c-1".into()),
            agents: vec![
                LocalAgentView {
                    id: "opencode".into(),
                    name: "OpenCode".into(),
                    kind: LocalAgentKind::Preset,
                    command: "opencode".into(),
                    args: vec!["acp".into()],
                    env_names: Vec::new(),
                    status: LocalAgentStatus::Installed {
                        path: "/opt/homebrew/bin/opencode".into(),
                    },
                },
                LocalAgentView {
                    id: "claude-code".into(),
                    name: "Claude Code".into(),
                    kind: LocalAgentKind::Preset,
                    command: "claude-agent-acp".into(),
                    args: Vec::new(),
                    env_names: Vec::new(),
                    status: LocalAgentStatus::NotFound {
                        install_hint: Some("npm i -g @agentclientprotocol/claude-agent-acp".into()),
                        install_command: None,
                    },
                },
                LocalAgentView {
                    id: "c-1".into(),
                    name: "Mine".into(),
                    kind: LocalAgentKind::Custom,
                    command: "/tmp/my-agent".into(),
                    args: vec!["--acp".into()],
                    env_names: vec!["API_KEY".into()],
                    status: LocalAgentStatus::NotFound { install_hint: None, install_command: None },
                },
            ],
            shell_env_error: Some("could not start /bin/zsh: exit status 1".into()),
            selection_explicit: false,
        };
        let json = serde_json::to_value(&settings).expect("serialize settings");
        assert_eq!(
            json["selected"],
            serde_json::json!({"local_agent": "c-1"}),
            "selection carries the backend"
        );
        assert_eq!(
            json["agents"][0]["status"],
            serde_json::json!({"state": "installed", "path": "/opt/homebrew/bin/opencode"})
        );
        assert_eq!(
            json["agents"][1]["status"],
            serde_json::json!({
                "state": "not_found",
                "install_hint": "npm i -g @agentclientprotocol/claude-agent-acp",
                "install_command": null
            })
        );
        assert_eq!(json["agents"][2]["env_names"], serde_json::json!(["API_KEY"]));
        assert_eq!(
            json["shell_env_error"],
            serde_json::json!("could not start /bin/zsh: exit status 1")
        );
        let round_trip: LocalAgentSettings =
            serde_json::from_value(json).expect("deserialize settings");
        assert_eq!(round_trip, settings);
    }

    #[test]
    fn custom_agent_input_round_trips_and_redacts_values_in_debug() {
        let input = CustomAgentInput {
            id: Some("c-1".into()),
            name: "Mine".into(),
            command: "my-agent".into(),
            args: vec!["--acp".into()],
            env: vec![
                ("API_KEY".into(), EnvValueInput::Set("sk-secret-123".into())),
                ("MODE".into(), EnvValueInput::Unchanged),
            ],
        };
        let json = serde_json::to_value(&input).expect("serialize input");
        assert_eq!(
            json,
            serde_json::json!({
                "id": "c-1",
                "name": "Mine",
                "command": "my-agent",
                "args": ["--acp"],
                "env": [
                    ["API_KEY", {"set": "sk-secret-123"}],
                    ["MODE", "unchanged"]
                ]
            })
        );
        let round_trip: CustomAgentInput =
            serde_json::from_value(json).expect("deserialize input");
        assert_eq!(round_trip, input);
        let debug = format!("{input:?}");
        assert!(!debug.contains("sk-secret-123"), "{debug}");
        assert!(debug.contains("API_KEY"), "{debug}");
        assert!(!format!("{:?}", EnvValueInput::Set("sk-secret-123".into()))
            .contains("sk-secret-123"));
    }

    #[test]
    fn permission_events_serialize_to_the_documented_wire_shape() {
        use serde_json::json;

        let request = PermissionRequestView {
            request_id: "42".into(),
            tool_call: PermissionToolCallView {
                title: Some("Write file".into()),
                kind: Some("edit".into()),
                raw_input: Some(json!({"path": "/tmp/a.txt"})),
                content: vec![PermissionContent::Diff {
                    path: "/tmp/a.txt".into(),
                    old_text: Some("old".into()),
                    new_text: "new".into(),
                }],
            },
            options: vec![PermissionOptionView {
                option_id: "allow".into(),
                name: "Allow once".into(),
                kind: "allow_once".into(),
            }],
        };
        let pending = serde_json::to_value(LocalAgentPermissionEvent::pending(request.clone()))
            .expect("serialize pending event");
        assert_eq!(
            pending,
            json!({
                "state": "pending",
                "request_id": "42",
                "tool_call": {
                    "title": "Write file",
                    "kind": "edit",
                    "raw_input": {"path": "/tmp/a.txt"},
                    "content": [{
                        "type": "diff",
                        "path": "/tmp/a.txt",
                        "old_text": "old",
                        "new_text": "new"
                    }]
                },
                "options": [{
                    "option_id": "allow",
                    "name": "Allow once",
                    "kind": "allow_once"
                }]
            })
        );
        let resolved =
            serde_json::to_value(LocalAgentPermissionEvent::resolved("42")).expect("serialize");
        assert_eq!(resolved, json!({"state": "resolved", "request_id": "42"}));
        let parsed: LocalAgentPermissionEvent =
            serde_json::from_value(pending).expect("parse pending event");
        assert_eq!(parsed, LocalAgentPermissionEvent::pending(request));
    }

    #[test]
    fn error_kind_serializes_with_its_payload() {
        let kind = LocalAgentErrorKind::AuthRequired {
            methods: vec![AuthMethodView {
                id: "login".into(),
                name: "Log in".into(),
                description: None,
                kind: AuthMethodKind::Terminal { command: "claude /login".into() },
            }],
        };
        let value = serde_json::to_value(&kind).unwrap();
        assert_eq!(serde_json::from_value::<LocalAgentErrorKind>(value).unwrap(), kind);
        assert_eq!(
            serde_json::to_value(LocalAgentErrorKind::DesktopOnly).unwrap(),
            json!({"kind": "desktop_only"})
        );
    }
}
