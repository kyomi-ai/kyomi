// SPDX-License-Identifier: AGPL-3.0-or-later

//! Contract tests for the `X-Kyomi-Chat-Binding` header on `POST /mcp` (KYO-1007,
//! design `ACP_DESKTOP_AGENTS.md` §5.3).
//!
//! The effect that proves a call really ran in the chat's session is a
//! session-scoped tool effect: `update_watch_draft` emits a WebSocket
//! `watch_update` carrying `ToolContext.session_id` when the call is bound.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use kyomi_agent::local_agent::{
    LocalAgentFailure, LocalAgentHost, LocalAgentTurn, LocalAgentTurnResult,
};
use kyomi_types::local_agent::{ChatBackend, LocalAgentErrorKind};
use kyomi_test_harness::{
    cleanup_test_user, setup_auth_context_with_local_agents, AuthContext,
};
use serde_json::{json, Value};

const TOKEN: &str = "binding-token-for-the-test-chat";

/// A host that knows exactly one binding token.
struct OneChatHost {
    session_id: String,
}

#[async_trait::async_trait]
impl LocalAgentHost for OneChatHost {
    fn resolve_chat_binding(&self, token: &str) -> Option<String> {
        (token == TOKEN).then(|| self.session_id.clone())
    }

    async fn run_turn(
        &self,
        _turn: LocalAgentTurn,
    ) -> Result<LocalAgentTurnResult, LocalAgentFailure> {
        // These tests only exercise the chat binding; no turn is ever run.
        Err(LocalAgentFailure {
            kind: LocalAgentErrorKind::NotConfigured,
            message: "this test host runs no turns".into(),
            agent_name: String::new(),
            thinking_events: Vec::new(),
        })
    }

    fn selected_backend(&self) -> ChatBackend {
        ChatBackend::Kyomi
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

fn client() -> reqwest::Client {
    reqwest::Client::new()
}

async fn context(
    suffix: &str,
    host: Option<Arc<dyn LocalAgentHost>>,
) -> Option<AuthContext> {
    setup_auth_context_with_local_agents("Binding Test User", "mcpbind", suffix, host).await
}

fn call(ctx: &AuthContext, binding: Option<&str>) -> reqwest::RequestBuilder {
    let mut request = client()
        .post(format!("{}/mcp", ctx.base_url))
        .header("origin", "http://localhost:5173")
        .header("content-type", "application/json")
        .header("cookie", format!("access_token={}", ctx.access_token));
    if let Some(token) = binding {
        request = request.header("x-kyomi-chat-binding", token);
    }
    request.body(
        json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {"name": "update_watch_draft", "arguments": {"summary": "binding proof"}}
        })
        .to_string(),
    )
}

async fn make_chat(ctx: &AuthContext, session_id: &str) {
    kyomi_auth::chat_service::create_session_with_id(
        &ctx.db,
        &ctx.user_id,
        &ctx.workspace_id,
        session_id,
        None,
        "chat",
        None,
    )
    .await
    .expect("chat session");
}

async fn next_watch_update(rx: &mut tokio::sync::mpsc::Receiver<String>) -> Value {
    loop {
        let text = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("watch_update arrives")
            .expect("connection stays open");
        let frame: Value = serde_json::from_str(&text).expect("JSON frame");
        if frame["type"] == "watch_update" {
            return frame;
        }
    }
}

fn tool_error(body: &Value) -> bool {
    body["result"]["isError"] == json!(true)
}

#[tokio::test]
async fn a_bound_call_runs_in_the_chats_session() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let session_id = format!("bound-chat-{suffix}");
    let host: Arc<dyn LocalAgentHost> = Arc::new(OneChatHost {
        session_id: session_id.clone(),
    });
    let Some(ctx) = context(&suffix, Some(host)).await else {
        return;
    };
    make_chat(&ctx, &session_id).await;
    let (_, mut frames) = ctx.ws_manager.connect(&ctx.user_id).expect("connect");

    let response = call(&ctx, Some(TOKEN)).send().await.unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert!(!tool_error(&body), "bound call must succeed: {body}");
    let frame = next_watch_update(&mut frames).await;
    assert_eq!(
        frame["session_id"].as_str(),
        Some(session_id.as_str()),
        "the call ran with the bound chat's session id: {frame}"
    );

    cleanup_test_user(&ctx.db, &format!("mcpbind-test-{suffix}@contract-test.local")).await;
}

#[tokio::test]
async fn an_unbound_call_is_unchanged() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let session_id = format!("unbound-chat-{suffix}");
    let host: Arc<dyn LocalAgentHost> = Arc::new(OneChatHost {
        session_id: session_id.clone(),
    });
    let Some(ctx) = context(&suffix, Some(host)).await else {
        return;
    };
    make_chat(&ctx, &session_id).await;
    let (_, mut frames) = ctx.ws_manager.connect(&ctx.user_id).expect("connect");

    let response = call(&ctx, None).send().await.unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert!(!tool_error(&body), "with no header the call still succeeds: {body}");
    let frame = next_watch_update(&mut frames).await;
    assert_eq!(
        frame.get("session_id"),
        None,
        "with no header the call has no session: {frame}"
    );

    cleanup_test_user(&ctx.db, &format!("mcpbind-test-{suffix}@contract-test.local")).await;
}

#[tokio::test]
async fn an_unknown_token_is_rejected() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let host: Arc<dyn LocalAgentHost> = Arc::new(OneChatHost {
        session_id: "any".into(),
    });
    let Some(ctx) = context(&suffix, Some(host)).await else {
        return;
    };

    let response = call(&ctx, Some("not-the-token")).send().await.unwrap();
    assert_eq!(response.status(), 401);

    cleanup_test_user(&ctx.db, &format!("mcpbind-test-{suffix}@contract-test.local")).await;
}

#[tokio::test]
async fn a_binding_header_without_a_host_is_rejected() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let Some(ctx) = context(&suffix, None).await else {
        return;
    };

    let response = call(&ctx, Some(TOKEN)).send().await.unwrap();
    assert_eq!(response.status(), 401);

    cleanup_test_user(&ctx.db, &format!("mcpbind-test-{suffix}@contract-test.local")).await;
}

/// A host whose token can be revoked while the chat is running.
struct RevocableHost {
    session_id: String,
    revoked: AtomicBool,
}

#[async_trait::async_trait]
impl LocalAgentHost for RevocableHost {
    fn resolve_chat_binding(&self, token: &str) -> Option<String> {
        (token == TOKEN && !self.revoked.load(Ordering::SeqCst)).then(|| self.session_id.clone())
    }

    async fn run_turn(
        &self,
        _turn: LocalAgentTurn,
    ) -> Result<LocalAgentTurnResult, LocalAgentFailure> {
        // These tests only exercise the chat binding; no turn is ever run.
        Err(LocalAgentFailure {
            kind: LocalAgentErrorKind::NotConfigured,
            message: "this test host runs no turns".into(),
            agent_name: String::new(),
            thinking_events: Vec::new(),
        })
    }

    fn selected_backend(&self) -> ChatBackend {
        ChatBackend::Kyomi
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

#[tokio::test]
async fn a_revoked_token_is_rejected_on_the_next_call() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let host = Arc::new(RevocableHost {
        session_id: format!("revoked-chat-{suffix}"),
        revoked: AtomicBool::new(false),
    });
    let Some(ctx) = context(&suffix, Some(host.clone())).await else {
        return;
    };

    assert_eq!(call(&ctx, Some(TOKEN)).send().await.unwrap().status(), 200);
    host.revoked.store(true, Ordering::SeqCst);
    assert_eq!(call(&ctx, Some(TOKEN)).send().await.unwrap().status(), 401);

    cleanup_test_user(&ctx.db, &format!("mcpbind-test-{suffix}@contract-test.local")).await;
}

#[tokio::test]
async fn the_binding_header_only_applies_to_post() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    // No host: a POST with the header is 401, but DELETE ignores it.
    let Some(ctx) = context(&suffix, None).await else {
        return;
    };

    let response = client()
        .delete(format!("{}/mcp", ctx.base_url))
        .header("origin", "http://localhost:5173")
        .header("cookie", format!("access_token={}", ctx.access_token))
        .header("x-kyomi-chat-binding", "anything")
        .send()
        .await
        .unwrap();
    assert_ne!(response.status(), 401);

    cleanup_test_user(&ctx.db, &format!("mcpbind-test-{suffix}@contract-test.local")).await;
}
