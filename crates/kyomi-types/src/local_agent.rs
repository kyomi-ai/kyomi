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
