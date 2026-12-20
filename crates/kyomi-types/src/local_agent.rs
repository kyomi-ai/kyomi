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
