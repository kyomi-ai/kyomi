// SPDX-License-Identifier: AGPL-3.0-or-later

//! Contract tests for a chat's backend through `send_chat_message` (KYO-1009).
//!
//! The server runs with no LLM keys, so a Kyomi-backend turn is refused by the
//! "no LLM configured" gate and a local-agent turn that gets through proves the gate
//! was skipped. No durable worker runs in these tests: the accepted runs stay queued
//! and the tests read what was stored.

use std::sync::Mutex;
use std::sync::Arc;

use kyomi_agent::local_agent::{
    LocalAgentFailure, LocalAgentHost, LocalAgentTurn, LocalAgentTurnResult,
};
use kyomi_test_harness::{cleanup_test_user, setup_auth_context_with, AuthContext};
use kyomi_types::local_agent::{ChatBackend, LocalAgentErrorKind};
use leptos::server_fn::ServerFn;

/// A host whose selected backend can be changed while a chat exists.
struct SelectableHost {
    selected: Mutex<ChatBackend>,
}

impl SelectableHost {
    fn selecting(backend: ChatBackend) -> Arc<Self> {
        Arc::new(Self {
            selected: Mutex::new(backend),
        })
    }

    fn select(&self, backend: ChatBackend) {
        *self.selected.lock().expect("lock") = backend;
    }
}

#[async_trait::async_trait]
impl LocalAgentHost for SelectableHost {
    fn resolve_chat_binding(&self, _token: &str) -> Option<String> {
        None
    }

    async fn run_turn(
        &self,
        _turn: LocalAgentTurn,
    ) -> Result<LocalAgentTurnResult, LocalAgentFailure> {
        // These tests never run a worker, so no turn is executed.
        Err(LocalAgentFailure {
            kind: LocalAgentErrorKind::NotConfigured,
            message: "this test host runs no turns".into(),
            agent_name: String::new(),
            thinking_events: Vec::new(),
        })
    }

    fn selected_backend(&self) -> ChatBackend {
        self.selected.lock().expect("lock").clone()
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

fn no_llm(config: &mut kyomi_core::Config) {
    config.anthropic_api_key = None;
    config.llm_api_key = None;
}

async fn context(suffix: &str, host: Option<Arc<SelectableHost>>) -> Option<AuthContext> {
    let host = host.map(|host| host as Arc<dyn LocalAgentHost>);
    setup_auth_context_with("Backend Test User", "chatbackend", suffix, &no_llm, host).await
}

async fn send(
    ctx: &AuthContext,
    session_id: &str,
    is_new_session: bool,
    client_msg_id: &str,
) -> reqwest::Response {
    let path = <kyomi_ui::server_fns::chat::SendChatMessage as ServerFn>::PATH;
    reqwest::Client::new()
        .post(format!("{}{path}", ctx.base_url))
        .header("origin", "http://localhost:5173")
        .header("cookie", format!("access_token={}", ctx.access_token))
        .form(&[
            ("message", "hello"),
            ("session_id", session_id),
            ("is_new_session", if is_new_session { "true" } else { "false" }),
            ("skip_ai", "false"),
            ("client_msg_id", client_msg_id),
        ])
        .send()
        .await
        .expect("send_chat_message request")
}

/// The execution context stored with the session's accepted submissions.
async fn submitted_contexts(ctx: &AuthContext, session_id: &str) -> Vec<serde_json::Value> {
    let rows: Vec<(String,)> = kyomi_core::db_fetch_all!(
        &ctx.db,
        (String,),
        "SELECT encrypted_submission FROM conversation_runs WHERE session_id = $1 AND encrypted_submission IS NOT NULL ORDER BY queued_at",
        session_id
    )
    .expect("runs");
    rows.into_iter()
        .map(|(encrypted,)| {
            let json = kyomi_auth::encryption::decrypt(&encrypted, &ctx.encryption_key)
                .expect("decrypt submission");
            let submission: serde_json::Value = serde_json::from_str(&json).expect("submission");
            submission["context"].clone()
        })
        .collect()
}

async fn cleanup(ctx: &AuthContext, suffix: &str) {
    cleanup_test_user(&ctx.db, &format!("chatbackend-test-{suffix}@contract-test.local")).await;
}

#[tokio::test]
async fn a_new_chat_with_no_host_uses_kyomis_backend_and_its_llm_gate() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let Some(ctx) = context(&suffix, None).await else {
        return;
    };
    let session = uuid::Uuid::new_v4().to_string();

    let response = send(&ctx, &session, true, "kyomi-turn").await;

    assert!(!response.status().is_success(), "the LLM gate refuses a Kyomi turn");
    assert!(response.text().await.unwrap().contains("No LLM provider configured"));
    cleanup(&ctx, &suffix).await;
}

#[tokio::test]
async fn a_kyomi_turn_with_no_host_is_accepted_with_no_backend_recorded() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    // The default test configuration has an LLM key, so the gate passes.
    let Some(ctx) =
        kyomi_test_harness::setup_auth_context_with_local_agents("Backend Test User", "chatbackend", &suffix, None)
            .await
    else {
        return;
    };
    let session = uuid::Uuid::new_v4().to_string();

    let response = send(&ctx, &session, true, "kyomi-accepted").await;

    assert!(response.status().is_success(), "{}", response.text().await.unwrap());
    assert_eq!(
        kyomi_auth::chat_service::get_chat_backend(&ctx.db, &ctx.user_id, &ctx.workspace_id, &session)
            .await
            .unwrap(),
        Some(ChatBackend::Kyomi)
    );
    let contexts = submitted_contexts(&ctx, &session).await;
    assert_eq!(contexts.len(), 1);
    assert!(
        contexts[0].get("chat_backend").is_none(),
        "a Kyomi turn's context is what it was before local agents existed: {}",
        contexts[0]
    );
    cleanup(&ctx, &suffix).await;
}

#[tokio::test]
async fn a_new_chat_follows_the_hosts_selection_and_skips_the_llm_gate() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let host = SelectableHost::selecting(ChatBackend::LocalAgent("agent-a".into()));
    let Some(ctx) = context(&suffix, Some(host)).await else {
        return;
    };
    let session = uuid::Uuid::new_v4().to_string();

    let response = send(&ctx, &session, true, "agent-turn").await;

    assert!(response.status().is_success(), "{}", response.text().await.unwrap());
    assert_eq!(
        kyomi_auth::chat_service::get_chat_backend(&ctx.db, &ctx.user_id, &ctx.workspace_id, &session)
            .await
            .unwrap(),
        Some(ChatBackend::LocalAgent("agent-a".into()))
    );
    let contexts = submitted_contexts(&ctx, &session).await;
    assert_eq!(contexts.len(), 1);
    assert_eq!(
        ChatBackend::from_context(&contexts[0]).unwrap(),
        ChatBackend::LocalAgent("agent-a".into()),
        "the accepted turn carries the backend for the worker"
    );
    cleanup(&ctx, &suffix).await;
}

#[tokio::test]
async fn an_existing_chat_keeps_its_backend_when_the_selection_changes() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let host = SelectableHost::selecting(ChatBackend::LocalAgent("agent-a".into()));
    let Some(ctx) = context(&suffix, Some(host.clone())).await else {
        return;
    };
    let session = uuid::Uuid::new_v4().to_string();
    assert!(send(&ctx, &session, true, "first").await.status().is_success());

    // The user now selects Kyomi (and then another agent) for new chats.
    host.select(ChatBackend::Kyomi);
    let second = send(&ctx, &session, false, "second").await;
    assert!(
        second.status().is_success(),
        "the chat is still a local-agent chat, so no LLM is needed: {}",
        second.text().await.unwrap()
    );
    host.select(ChatBackend::LocalAgent("agent-b".into()));
    assert!(send(&ctx, &session, false, "third").await.status().is_success());

    assert_eq!(
        kyomi_auth::chat_service::get_chat_backend(&ctx.db, &ctx.user_id, &ctx.workspace_id, &session)
            .await
            .unwrap(),
        Some(ChatBackend::LocalAgent("agent-a".into()))
    );
    for stored in submitted_contexts(&ctx, &session).await {
        assert_eq!(
            ChatBackend::from_context(&stored).unwrap(),
            ChatBackend::LocalAgent("agent-a".into())
        );
    }

    // A new chat while Kyomi is selected is a Kyomi chat again.
    host.select(ChatBackend::Kyomi);
    let kyomi_session = uuid::Uuid::new_v4().to_string();
    let refused = send(&ctx, &kyomi_session, true, "kyomi").await;
    assert!(!refused.status().is_success());
    cleanup(&ctx, &suffix).await;
}

#[tokio::test]
async fn retrying_a_new_chat_request_after_the_selection_changed_is_a_duplicate_not_a_conflict() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let host = SelectableHost::selecting(ChatBackend::LocalAgent("agent-a".into()));
    let Some(ctx) = context(&suffix, Some(host.clone())).await else {
        return;
    };
    let session = uuid::Uuid::new_v4().to_string();
    assert!(send(&ctx, &session, true, "same-request").await.status().is_success());

    // The user changes the selection, then the client retries the same request.
    host.select(ChatBackend::Kyomi);
    let retry = send(&ctx, &session, true, "same-request").await;

    assert!(retry.status().is_success(), "{}", retry.text().await.unwrap());
    assert_eq!(submitted_contexts(&ctx, &session).await.len(), 1, "no second turn was accepted");
    cleanup(&ctx, &suffix).await;
}

/// KYO-1012: the send response and session detail carry the chat's backend so
/// the chat footer label appears immediately on a new chat and survives a
/// reload / another view, while new chats follow the current selection.
#[tokio::test]
async fn send_and_session_detail_carry_each_chats_own_backend() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let host = SelectableHost::selecting(ChatBackend::LocalAgent("agent-a".into()));
    let trait_host: Arc<dyn LocalAgentHost> = host.clone();
    // The Kyomi-backend new chat below needs the default (LLM-configured)
    // test configuration, so this test sets up its own context.
    let Some(ctx) = kyomi_test_harness::setup_auth_context_with_local_agents(
        "Backend Test User",
        "chatbackend",
        &suffix,
        Some(trait_host),
    )
    .await
    else {
        return;
    };
    let agent_session = uuid::Uuid::new_v4().to_string();

    let response = send(&ctx, &agent_session, true, "agent-turn").await;
    assert!(response.status().is_success(), "{}", response.text().await.unwrap());
    let sent: serde_json::Value = response.json().await.expect("send response JSON");
    assert_eq!(sent["chat_backend"], serde_json::json!("agent-a"));

    let session_json = get_session(&ctx, &agent_session).await;
    assert_eq!(session_json["chat_backend"], serde_json::json!("agent-a"));

    // Changing the selection does not change an existing chat's backend.
    host.select(ChatBackend::Kyomi);
    let second = send(&ctx, &agent_session, false, "second").await;
    assert!(second.status().is_success(), "{}", second.text().await.unwrap());
    let sent_existing: serde_json::Value = second.json().await.expect("send response JSON");
    assert_eq!(sent_existing["chat_backend"], serde_json::json!("agent-a"));
    assert_eq!(
        get_session(&ctx, &agent_session).await["chat_backend"],
        serde_json::json!("agent-a")
    );

    // A new chat while Kyomi is selected is a Kyomi chat (no local backend).
    let kyomi_session = uuid::Uuid::new_v4().to_string();
    let kyomi = send(&ctx, &kyomi_session, true, "kyomi-turn").await;
    assert!(kyomi.status().is_success(), "{}", kyomi.text().await.unwrap());
    let sent_kyomi: serde_json::Value = kyomi.json().await.expect("send response JSON");
    assert_eq!(sent_kyomi["chat_backend"], serde_json::Value::Null);
    assert_eq!(
        get_session(&ctx, &kyomi_session).await["chat_backend"],
        serde_json::Value::Null
    );
    cleanup(&ctx, &suffix).await;
}

async fn get_session(ctx: &AuthContext, session_id: &str) -> serde_json::Value {
    let path = <kyomi_ui::server_fns::chat::GetSessionMessages as ServerFn>::PATH;
    let response = reqwest::Client::new()
        .post(format!("{}{path}", ctx.base_url))
        .header("origin", "http://localhost:5173")
        .header("cookie", format!("access_token={}", ctx.access_token))
        .form(&[("session_id", session_id)])
        .send()
        .await
        .expect("get_session_messages request");
    assert!(
        response.status().is_success(),
        "{}",
        response.text().await.unwrap()
    );
    let body: serde_json::Value = response.json().await.expect("session messages JSON");
    body["session"].clone()
}
