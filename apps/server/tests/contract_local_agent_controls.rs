// SPDX-License-Identifier: AGPL-3.0-or-later

//! Contract tests for the chat-facing local-agent controls (KYO-1014):
//! `restart_local_agent`, `authenticate_local_agent`, the delete hooks, and
//! `UserContext.local_agents_available`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use kyomi_agent::local_agent::{
    LocalAgentFailure, LocalAgentHost, LocalAgentTurn, LocalAgentTurnResult,
};
use kyomi_test_harness::{
    cleanup_test_user, server_fn_url, setup_auth_context_with_local_agents, AuthContext,
};
use kyomi_types::local_agent::{ChatBackend, LocalAgentErrorKind};
use leptos::server_fn::ServerFn;
use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Eq)]
struct RecordedCall {
    kind: &'static str,
    session_id: String,
    detail: String,
}

#[derive(Default)]
struct ReleaseGate {
    entered: tokio::sync::Notify,
    proceed: tokio::sync::Notify,
    used: std::sync::atomic::AtomicBool,
}

/// Records every host call, together with whether the session row existed at
/// that moment (so the tests can prove release happens before delete and work
/// directory removal after it).
struct RecordingHost {
    db: kyomi_core::DbPool,
    calls: Arc<Mutex<Vec<RecordedCall>>>,
    restart_error: Option<String>,
    commit_error: Option<String>,
    release_deletes_session: bool,
    release_gate: Option<Arc<ReleaseGate>>,
    restart_gate: Option<Arc<ReleaseGate>>,
    authenticate_gate: Option<Arc<ReleaseGate>>,
    commit_gate: Option<Arc<ReleaseGate>>,
    release_error: Option<String>,
    permission_requests: Arc<Mutex<Vec<kyomi_types::local_agent::PermissionRequestView>>>,
    permission_answer_error: Option<String>,
}

impl RecordingHost {
    fn new(db: &kyomi_core::DbPool) -> Arc<Self> {
        Arc::new(Self {
            db: db.clone(),
            calls: Arc::new(Mutex::new(Vec::new())),
            restart_error: None,
            commit_error: None,
            release_deletes_session: false,
            release_gate: None,
            restart_gate: None,
            authenticate_gate: None,
            commit_gate: None,
            release_error: None,
            permission_requests: Arc::new(Mutex::new(Vec::new())),
            permission_answer_error: None,
        })
    }

    fn with_restart_error(db: &kyomi_core::DbPool, message: &str) -> Arc<Self> {
        Arc::new(Self {
            db: db.clone(),
            calls: Arc::new(Mutex::new(Vec::new())),
            restart_error: Some(message.to_string()),
            commit_error: None,
            release_deletes_session: false,
            release_gate: None,
            restart_gate: None,
            authenticate_gate: None,
            commit_gate: None,
            release_error: None,
            permission_requests: Arc::new(Mutex::new(Vec::new())),
            permission_answer_error: None,
        })
    }

    fn with_commit_error(db: &kyomi_core::DbPool, message: &str) -> Arc<Self> {
        Arc::new(Self {
            db: db.clone(),
            calls: Arc::new(Mutex::new(Vec::new())),
            restart_error: None,
            commit_error: Some(message.to_string()),
            release_deletes_session: false,
            release_gate: None,
            restart_gate: None,
            authenticate_gate: None,
            commit_gate: None,
            release_error: None,
            permission_requests: Arc::new(Mutex::new(Vec::new())),
            permission_answer_error: None,
        })
    }

    fn deleting_on_release(db: &kyomi_core::DbPool) -> Arc<Self> {
        Arc::new(Self {
            db: db.clone(),
            calls: Arc::new(Mutex::new(Vec::new())),
            restart_error: None,
            commit_error: None,
            release_deletes_session: true,
            release_gate: None,
            restart_gate: None,
            authenticate_gate: None,
            commit_gate: None,
            release_error: None,
            permission_requests: Arc::new(Mutex::new(Vec::new())),
            permission_answer_error: None,
        })
    }

    fn with_blocked_release(db: &kyomi_core::DbPool, gate: Arc<ReleaseGate>) -> Arc<Self> {
        Arc::new(Self {
            db: db.clone(),
            calls: Arc::new(Mutex::new(Vec::new())),
            restart_error: None,
            commit_error: None,
            release_deletes_session: false,
            release_gate: Some(gate),
            restart_gate: None,
            authenticate_gate: None,
            commit_gate: None,
            release_error: None,
            permission_requests: Arc::new(Mutex::new(Vec::new())),
            permission_answer_error: None,
        })
    }

    fn with_blocked_restart(db: &kyomi_core::DbPool, gate: Arc<ReleaseGate>) -> Arc<Self> {
        Arc::new(Self {
            db: db.clone(),
            calls: Arc::new(Mutex::new(Vec::new())),
            restart_error: None,
            commit_error: None,
            release_deletes_session: false,
            release_gate: None,
            restart_gate: Some(gate),
            authenticate_gate: None,
            commit_gate: None,
            release_error: None,
            permission_requests: Arc::new(Mutex::new(Vec::new())),
            permission_answer_error: None,
        })
    }

    fn with_blocked_authenticate(db: &kyomi_core::DbPool, gate: Arc<ReleaseGate>) -> Arc<Self> {
        Arc::new(Self {
            db: db.clone(),
            calls: Arc::new(Mutex::new(Vec::new())),
            restart_error: None,
            commit_error: None,
            release_deletes_session: false,
            release_gate: None,
            restart_gate: None,
            authenticate_gate: Some(gate),
            commit_gate: None,
            release_error: None,
            permission_requests: Arc::new(Mutex::new(Vec::new())),
            permission_answer_error: None,
        })
    }

    fn with_release_error(db: &kyomi_core::DbPool, message: &str) -> Arc<Self> {
        Arc::new(Self {
            db: db.clone(),
            calls: Arc::new(Mutex::new(Vec::new())),
            restart_error: None,
            commit_error: None,
            release_deletes_session: false,
            release_gate: None,
            restart_gate: None,
            authenticate_gate: None,
            commit_gate: None,
            release_error: Some(message.to_string()),
            permission_requests: Arc::new(Mutex::new(Vec::new())),
            permission_answer_error: None,
        })
    }

    fn with_blocked_commit(db: &kyomi_core::DbPool, gate: Arc<ReleaseGate>) -> Arc<Self> {
        Arc::new(Self {
            db: db.clone(),
            calls: Arc::new(Mutex::new(Vec::new())),
            restart_error: None,
            commit_error: None,
            release_deletes_session: false,
            release_gate: None,
            restart_gate: None,
            authenticate_gate: None,
            commit_gate: Some(gate),
            release_error: None,
            permission_requests: Arc::new(Mutex::new(Vec::new())),
            permission_answer_error: None,
        })
    }

    fn with_permissions(
        db: &kyomi_core::DbPool,
        requests: Vec<kyomi_types::local_agent::PermissionRequestView>,
        answer_error: Option<&str>,
    ) -> Arc<Self> {
        Arc::new(Self {
            db: db.clone(),
            calls: Arc::new(Mutex::new(Vec::new())),
            restart_error: None,
            commit_error: None,
            release_deletes_session: false,
            release_gate: None,
            restart_gate: None,
            authenticate_gate: None,
            commit_gate: None,
            release_error: None,
            permission_requests: Arc::new(Mutex::new(requests)),
            permission_answer_error: answer_error.map(str::to_string),
        })
    }

    fn calls(&self) -> Vec<RecordedCall> {
        self.calls.lock().expect("calls lock").clone()
    }

    fn record(&self, kind: &'static str, session_id: &str, detail: String) {
        self.calls.lock().expect("calls lock").push(RecordedCall {
            kind,
            session_id: session_id.to_string(),
            detail,
        });
    }

    async fn session_exists(&self, session_id: &str) -> bool {
        kyomi_core::db_fetch_optional!(
            &self.db,
            (String,),
            "SELECT session_id FROM chat_sessions WHERE session_id = $1",
            session_id
        )
        .expect("read session existence")
        .is_some()
    }
}

#[async_trait::async_trait]
impl LocalAgentHost for RecordingHost {
    fn resolve_chat_binding(&self, _token: &str) -> Option<String> {
        None
    }

    async fn run_turn(
        &self,
        _turn: LocalAgentTurn,
    ) -> Result<LocalAgentTurnResult, LocalAgentFailure> {
        Err(LocalAgentFailure {
            kind: LocalAgentErrorKind::NotConfigured,
            message: "this test host runs no turns".into(),
            agent_name: String::new(),
            thinking_events: Vec::new(),
        })
    }

    fn selected_backend(&self) -> ChatBackend {
        ChatBackend::LocalAgent("agent-a".into())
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
        _expected: &kyomi_auth::chat_service::SessionIdentity,
    ) -> kyomi_core::Result<kyomi_agent::local_agent::ReleaseHold> {
        let detail = format!("session_exists={}", self.session_exists(session_id).await);
        self.record("release", session_id, detail);
        if let Some(message) = &self.release_error {
            return Err(kyomi_core::Error::Internal(message.clone()));
        }
        let calls = self.calls.clone();
        let hold = kyomi_agent::local_agent::ReleaseHold::new(
            session_id.to_string(),
            1,
            move |session_id, _| {
                calls.lock().expect("calls lock").push(RecordedCall {
                    kind: "rollback_release",
                    session_id: session_id.to_string(),
                    detail: "released".into(),
                });
            },
        );
        if self.release_deletes_session {
            kyomi_core::db_execute!(
                &self.db,
                "DELETE FROM chat_sessions WHERE session_id = $1",
                session_id
            )
            .expect("delete session during release");
        }
        if let Some(gate) = self.release_gate.clone()
            && !gate.used.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            gate.entered.notify_one();
            gate.proceed.notified().await;
        }
        Ok(hold)
    }

    async fn commit_release(
        &self,
        mut hold: kyomi_agent::local_agent::ReleaseHold,
    ) -> kyomi_core::Result<()> {
        let session_id = hold.session_id().to_string();
        let detail = format!("session_exists={}", self.session_exists(&session_id).await);
        self.record("remove_work_dir", &session_id, detail);
        if let Some(gate) = self.commit_gate.clone()
            && !gate.used.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            gate.entered.notify_one();
            gate.proceed.notified().await;
        }
        hold.disarm();
        match &self.commit_error {
            Some(message) => Err(kyomi_core::Error::Internal(message.clone())),
            None => Ok(()),
        }
    }

    async fn reopen_for_new_chat(&self, session_id: &str) {
        let detail = format!("session_exists={}", self.session_exists(session_id).await);
        self.record("reopen_for_new_chat", session_id, detail);
    }

    async fn restart(
        &self,
        session_id: &str,
        _expected: &kyomi_agent::local_agent::SessionIdentity,
    ) -> kyomi_core::Result<()> {
        self.record(
            "restart",
            session_id,
            format!("session_exists={}", self.session_exists(session_id).await),
        );
        if let Some(gate) = self.restart_gate.clone()
            && !gate.used.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            gate.entered.notify_one();
            gate.proceed.notified().await;
        }
        match &self.restart_error {
            Some(message) => Err(kyomi_core::Error::BadRequest(message.clone())),
            None => Ok(()),
        }
    }

    async fn authenticate(
        &self,
        session_id: &str,
        _expected: &kyomi_agent::local_agent::SessionIdentity,
        method_id: &str,
    ) -> kyomi_core::Result<()> {
        self.record(
            "authenticate",
            session_id,
            format!("method_id={method_id}"),
        );
        if let Some(gate) = self.authenticate_gate.clone()
            && !gate.used.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            gate.entered.notify_one();
            gate.proceed.notified().await;
        }
        Ok(())
    }

    fn pending_permissions(
        &self,
        session_id: &str,
    ) -> Vec<kyomi_types::local_agent::PermissionRequestView> {
        self.record("pending_permissions", session_id, String::new());
        self.permission_requests
            .lock()
            .expect("permissions lock")
            .clone()
    }

    async fn answer_permission(
        &self,
        session_id: &str,
        request_id: &str,
        option_id: &str,
    ) -> kyomi_core::Result<()> {
        self.record(
            "answer_permission",
            session_id,
            format!("request_id={request_id} option_id={option_id}"),
        );
        match &self.permission_answer_error {
            Some(message) => Err(kyomi_core::Error::BadRequest(message.clone())),
            None => Ok(()),
        }
    }

    async fn agent_options(
        &self,
        request: kyomi_agent::local_agent::AgentOptionsRequest,
        start: bool,
    ) -> kyomi_core::Result<kyomi_types::local_agent::AgentOptionsView> {
        self.record(
            "agent_options",
            &request.session_id,
            format!("{}:{}:{start}", request.user_id, request.agent_id),
        );
        Ok(kyomi_types::local_agent::AgentOptionsView::Stored {
            choices: request.held,
        })
    }

    async fn set_agent_option(
        &self,
        request: kyomi_agent::local_agent::AgentOptionsRequest,
        kind: kyomi_types::local_agent::AgentOptionKind,
        value: String,
    ) -> kyomi_core::Result<kyomi_types::local_agent::AgentOptionsView> {
        self.record(
            "set_agent_option",
            &request.session_id,
            format!("{}:{kind:?}:{value}", request.user_id),
        );
        Ok(kyomi_types::local_agent::AgentOptionsView::Stored {
            choices: request.held,
        })
    }

    async fn shutdown(&self, _deadline: std::time::Duration) {}
}

fn client() -> reqwest::Client {
    reqwest::Client::new()
}

async fn call_form<T: ServerFn>(
    ctx: &AuthContext,
    fields: &[(&str, &str)],
) -> reqwest::Response {
    client()
        .post(server_fn_url::<T>(&ctx.base_url))
        .header("origin", "http://localhost:5173")
        .header("cookie", format!("access_token={}", ctx.access_token))
        .form(fields)
        .send()
        .await
        .expect("server function request")
}

async fn context(
    suffix: &str,
    host: Option<Arc<RecordingHost>>,
) -> Option<(AuthContext, Option<Arc<RecordingHost>>)> {
    let trait_host: Option<Arc<dyn LocalAgentHost>> =
        host.clone().map(|host| host as Arc<dyn LocalAgentHost>);
    let ctx = setup_auth_context_with_local_agents(
        "Local Agent Controls User",
        "localctl",
        suffix,
        trait_host,
    )
    .await?;
    Some((ctx, host))
}

async fn create_chat(
    ctx: &AuthContext,
    session_id: &str,
    backend: Option<&str>,
) {
    kyomi_auth::chat_service::create_chat_session_with_backend(
        &ctx.db,
        &ctx.user_id,
        &ctx.workspace_id,
        session_id,
        backend,
    )
    .await
    .expect("create chat session");
}

async fn cleanup(ctx: &AuthContext, suffix: &str) {
    cleanup_test_user(
        &ctx.db,
        &format!("localctl-test-{suffix}@contract-test.local"),
    )
    .await;
}

/// A workspace member who is not the owner of `owner`'s chat.
async fn other_member_token(ctx: &AuthContext, suffix: &str) -> (String, String) {
    let email = format!("localctl-other-{suffix}@contract-test.local");
    let user = kyomi_auth::user_service::create_user(&ctx.db, &email, Some("Other Member"), true)
        .await
        .expect("create other user");
    kyomi_core::db_execute!(
        &ctx.db,
        "INSERT INTO workspace_users (workspace_id, user_id, role, active) \
         VALUES ($1, $2, 'workspace_user', true)",
        &ctx.workspace_id,
        &user.user_id
    )
    .expect("add member to owner's workspace");
    let mut extra = HashMap::new();
    extra.insert("user_id".to_string(), serde_json::json!(user.user_id));
    extra.insert("email".to_string(), serde_json::json!(email));
    extra.insert("name".to_string(), serde_json::json!("Other Member"));
    extra.insert(
        "workspace_id".to_string(),
        serde_json::json!(ctx.workspace_id),
    );
    extra.insert(
        "workspace_roles".to_string(),
        serde_json::json!(["workspace_user"]),
    );
    let token = kyomi_auth::jwt::create_access_token_str(
        &user.user_id,
        &ctx.jwt_secret,
        60,
        extra,
    )
    .expect("member access token");
    (email, token)
}

async fn cleanup_member(ctx: &AuthContext, email: &str) {
    cleanup_test_user(&ctx.db, email).await;
}

async fn assert_refused(response: reqwest::Response, label: &str) {
    assert!(
        !response.status().is_success(),
        "{label} must be refused for a non-owner"
    );
    let body = response.text().await.expect("error body");
    assert!(
        body.contains("Session not found or access denied"),
        "{label}: {body}"
    );
}

#[tokio::test]
async fn restart_and_authenticate_require_ownership() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let Some((ctx, _)) = context(&suffix, None).await else {
        return;
    };
    let host = RecordingHost::new(&ctx.db);
    // Re-create the same server with a recording host: the harness owns the
    // host at server construction, so build a fresh context with it.
    cleanup(&ctx, &suffix).await;
    let Some((ctx, _)) = context(&suffix, Some(host.clone())).await else {
        return;
    };
    let session_id = format!("owned-{suffix}");
    create_chat(&ctx, &session_id, Some("agent-a")).await;
    kyomi_auth::chat_service::set_session_shared(&ctx.db, &session_id, true)
        .await
        .expect("share the chat");

    // The owner can restart and authenticate.
    let restart = call_form::<kyomi_ui::server_fns::local_agents::RestartLocalAgent>(
        &ctx,
        &[("session_id", &session_id)],
    )
    .await;
    assert!(
        restart.status().is_success(),
        "owner restart: {}",
        restart.text().await.unwrap()
    );
    let authenticate = call_form::<kyomi_ui::server_fns::local_agents::AuthenticateLocalAgent>(
        &ctx,
        &[("session_id", &session_id), ("method_id", "test-login")],
    )
    .await;
    assert!(
        authenticate.status().is_success(),
        "owner authenticate: {}",
        authenticate.text().await.unwrap()
    );
    assert_eq!(
        host.calls(),
        vec![
            RecordedCall {
                kind: "restart",
                session_id: session_id.clone(),
                detail: "session_exists=true".into(),
            },
            RecordedCall {
                kind: "authenticate",
                session_id: session_id.clone(),
                detail: "method_id=test-login".into(),
            },
        ]
    );

    // Another workspace member cannot restart or sign in to the shared chat.
    let (other_email, other_token) = other_member_token(&ctx, &suffix).await;
    let other = AuthContext {
        base_url: ctx.base_url.clone(),
        access_token: other_token,
        user_id: String::new(),
        workspace_id: ctx.workspace_id.clone(),
        db: ctx.db.clone(),
        kv: ctx.kv.clone(),
        encryption_key: ctx.encryption_key.clone(),
        jwt_secret: ctx.jwt_secret.clone(),
        ws_manager: ctx.ws_manager.clone(),
    };
    let response = call_form::<kyomi_ui::server_fns::local_agents::RestartLocalAgent>(
        &other,
        &[("session_id", &session_id)],
    )
    .await;
    assert_refused(response, "non-owner restart").await;
    let response = call_form::<kyomi_ui::server_fns::local_agents::AuthenticateLocalAgent>(
        &other,
        &[("session_id", &session_id), ("method_id", "test-login")],
    )
    .await;
    assert_refused(response, "non-owner authenticate").await;

    // Missing sessions are refused the same way, with no host call.
    let missing = call_form::<kyomi_ui::server_fns::local_agents::RestartLocalAgent>(
        &ctx,
        &[("session_id", "does-not-exist")],
    )
    .await;
    assert_refused(missing, "missing-session restart").await;
    assert_eq!(host.calls().len(), 2, "no refused call reached the host");

    cleanup_member(&ctx, &other_email).await;
    cleanup(&ctx, &suffix).await;
}

#[tokio::test]
async fn restart_and_authenticate_surface_host_errors() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let Some((probe, _)) = context(&suffix, None).await else {
        return;
    };
    cleanup(&probe, &suffix).await;
    let host = RecordingHost::with_restart_error(&probe.db, "The agent is still answering");
    let Some((ctx, _)) = context(&suffix, Some(host)).await else {
        return;
    };
    let session_id = format!("error-{suffix}");
    create_chat(&ctx, &session_id, Some("agent-a")).await;

    let response = call_form::<kyomi_ui::server_fns::local_agents::RestartLocalAgent>(
        &ctx,
        &[("session_id", &session_id)],
    )
    .await;
    assert!(!response.status().is_success());
    let body = response.text().await.unwrap();
    assert!(body.contains("The agent is still answering"), "{body}");

    cleanup(&ctx, &suffix).await;
}

#[tokio::test]
async fn restart_and_authenticate_are_unavailable_without_a_host() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let Some((ctx, _)) = context(&suffix, None).await else {
        return;
    };
    let session_id = format!("server-build-{suffix}");
    create_chat(&ctx, &session_id, Some("agent-a")).await;

    for (label, response) in [
        (
            "restart",
            call_form::<kyomi_ui::server_fns::local_agents::RestartLocalAgent>(
                &ctx,
                &[("session_id", &session_id)],
            )
            .await,
        ),
        (
            "authenticate",
            call_form::<kyomi_ui::server_fns::local_agents::AuthenticateLocalAgent>(
                &ctx,
                &[("session_id", &session_id), ("method_id", "test-login")],
            )
            .await,
        ),
    ] {
        assert!(!response.status().is_success(), "{label} without a host");
        let body = response.text().await.unwrap();
        assert!(
            body.contains("Local agents are unavailable in this build"),
            "{label}: {body}"
        );
    }
    cleanup(&ctx, &suffix).await;
}

fn sample_permission() -> kyomi_types::local_agent::PermissionRequestView {
    use kyomi_types::local_agent::{
        PermissionContent, PermissionOptionView, PermissionRequestView, PermissionToolCallView,
    };
    PermissionRequestView {
        request_id: "42".into(),
        tool_call: PermissionToolCallView {
            title: Some("Write notes".into()),
            kind: Some("edit".into()),
            raw_input: Some(serde_json::json!({"path": "/tmp/notes.md"})),
            content: vec![PermissionContent::Diff {
                path: "/tmp/notes.md".into(),
                old_text: Some("old\n".into()),
                new_text: "new\n".into(),
            }],
        },
        options: vec![
            PermissionOptionView {
                option_id: "allow".into(),
                name: "Allow once".into(),
                kind: "allow_once".into(),
            },
            PermissionOptionView {
                option_id: "reject".into(),
                name: "Reject once".into(),
                kind: "reject_once".into(),
            },
        ],
    }
}

#[tokio::test]
async fn permission_answers_and_listing_require_ownership_and_reach_the_host() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let Some((probe, _)) = context(&suffix, None).await else {
        return;
    };
    cleanup(&probe, &suffix).await;
    let pending = sample_permission();
    let host = RecordingHost::with_permissions(&probe.db, vec![pending.clone()], None);
    let Some((ctx, _)) = context(&suffix, Some(host.clone())).await else {
        return;
    };
    let session_id = format!("perm-{suffix}");
    create_chat(&ctx, &session_id, Some("agent-a")).await;
    kyomi_auth::chat_service::set_session_shared(&ctx.db, &session_id, true)
        .await
        .expect("share the chat");

    // Owner lists the host's pending request verbatim.
    let listed = call_form::<kyomi_ui::server_fns::local_agents::ListLocalAgentPermissions>(
        &ctx,
        &[("session_id", &session_id)],
    )
    .await;
    assert!(
        listed.status().is_success(),
        "owner list: {}",
        listed.text().await.unwrap()
    );
    let listed: Vec<kyomi_types::local_agent::PermissionRequestView> =
        listed.json().await.expect("permission list JSON");
    assert_eq!(listed, vec![pending]);

    // Owner answers with the agent's exact option id.
    let answered = call_form::<kyomi_ui::server_fns::local_agents::AnswerLocalAgentPermission>(
        &ctx,
        &[
            ("session_id", &session_id),
            ("request_id", "42"),
            ("option_id", "allow"),
        ],
    )
    .await;
    assert!(
        answered.status().is_success(),
        "owner answer: {}",
        answered.text().await.unwrap()
    );
    assert_eq!(
        host.calls(),
        vec![
            RecordedCall {
                kind: "pending_permissions",
                session_id: session_id.clone(),
                detail: String::new(),
            },
            RecordedCall {
                kind: "answer_permission",
                session_id: session_id.clone(),
                detail: "request_id=42 option_id=allow".into(),
            },
        ]
    );

    // Another workspace member cannot list or answer the owner's chat.
    let (other_email, other_token) = other_member_token(&ctx, &suffix).await;
    let other = AuthContext {
        base_url: ctx.base_url.clone(),
        access_token: other_token,
        user_id: String::new(),
        workspace_id: ctx.workspace_id.clone(),
        db: ctx.db.clone(),
        kv: ctx.kv.clone(),
        encryption_key: ctx.encryption_key.clone(),
        jwt_secret: ctx.jwt_secret.clone(),
        ws_manager: ctx.ws_manager.clone(),
    };
    let refused_list =
        call_form::<kyomi_ui::server_fns::local_agents::ListLocalAgentPermissions>(
            &other,
            &[("session_id", &session_id)],
        )
        .await;
    assert_refused(refused_list, "non-owner permission list").await;
    let refused_answer =
        call_form::<kyomi_ui::server_fns::local_agents::AnswerLocalAgentPermission>(
            &other,
            &[
                ("session_id", &session_id),
                ("request_id", "42"),
                ("option_id", "allow"),
            ],
        )
        .await;
    assert_refused(refused_answer, "non-owner permission answer").await;

    // Missing sessions are refused the same way, with no host call.
    let missing_list =
        call_form::<kyomi_ui::server_fns::local_agents::ListLocalAgentPermissions>(
            &ctx,
            &[("session_id", "does-not-exist")],
        )
        .await;
    assert_refused(missing_list, "missing-session list").await;
    let missing_answer =
        call_form::<kyomi_ui::server_fns::local_agents::AnswerLocalAgentPermission>(
            &ctx,
            &[
                ("session_id", "does-not-exist"),
                ("request_id", "42"),
                ("option_id", "allow"),
            ],
        )
        .await;
    assert_refused(missing_answer, "missing-session answer").await;
    assert_eq!(host.calls().len(), 2, "no refused call reached the host");

    cleanup_member(&ctx, &other_email).await;
    cleanup(&ctx, &suffix).await;
}

#[tokio::test]
async fn permission_functions_surface_host_errors_and_absence() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let Some((probe, _)) = context(&suffix, None).await else {
        return;
    };
    cleanup(&probe, &suffix).await;
    let host = RecordingHost::with_permissions(
        &probe.db,
        Vec::new(),
        Some("That answer is not one of the agent's options"),
    );
    let Some((ctx, _)) = context(&suffix, Some(host)).await else {
        return;
    };
    let session_id = format!("perm-err-{suffix}");
    create_chat(&ctx, &session_id, Some("agent-a")).await;
    let response =
        call_form::<kyomi_ui::server_fns::local_agents::AnswerLocalAgentPermission>(
            &ctx,
            &[
                ("session_id", &session_id),
                ("request_id", "42"),
                ("option_id", "not-offered"),
            ],
        )
        .await;
    assert!(!response.status().is_success());
    let body = response.text().await.unwrap();
    assert!(
        body.contains("That answer is not one of the agent's options"),
        "{body}"
    );
    let list = call_form::<kyomi_ui::server_fns::local_agents::ListLocalAgentPermissions>(
        &ctx,
        &[("session_id", &session_id)],
    )
    .await;
    assert!(list.status().is_success());
    let listed: Vec<kyomi_types::local_agent::PermissionRequestView> =
        list.json().await.expect("empty permission list JSON");
    assert!(listed.is_empty());
    cleanup(&ctx, &suffix).await;

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let Some((no_host, _)) = context(&suffix, None).await else {
        return;
    };
    let session_id = format!("perm-no-host-{suffix}");
    create_chat(&no_host, &session_id, Some("agent-a")).await;
    let list = call_form::<kyomi_ui::server_fns::local_agents::ListLocalAgentPermissions>(
        &no_host,
        &[("session_id", &session_id)],
    )
    .await;
    assert!(!list.status().is_success());
    let body = list.text().await.unwrap();
    assert!(
        body.contains("Local agents are unavailable in this build"),
        "{body}"
    );
    let answer =
        call_form::<kyomi_ui::server_fns::local_agents::AnswerLocalAgentPermission>(
            &no_host,
            &[
                ("session_id", &session_id),
                ("request_id", "42"),
                ("option_id", "allow"),
            ],
        )
        .await;
    assert!(!answer.status().is_success());
    let body = answer.text().await.unwrap();
    assert!(
        body.contains("Local agents are unavailable in this build"),
        "{body}"
    );
    cleanup(&no_host, &suffix).await;
}

async fn user_context(ctx: &AuthContext) -> Value {
    let response = call_form::<kyomi_ui::server_fns::context::GetUserContext>(ctx, &[]).await;
    assert!(
        response.status().is_success(),
        "get_user_context: {}",
        response.text().await.unwrap()
    );
    response.json::<Value>().await.expect("UserContext JSON")
}

#[tokio::test]
async fn local_agents_available_is_false_on_a_server_build_and_true_with_a_host() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let Some((plain, _)) = context(&suffix, None).await else {
        return;
    };
    let context_without_host = user_context(&plain).await;
    assert_eq!(
        context_without_host["local_agents_available"],
        serde_json::json!(false)
    );
    cleanup(&plain, &suffix).await;

    let Some((with_host, _)) = context(&suffix, Some(RecordingHost::new(&plain.db))).await else {
        return;
    };
    let context_with_host = user_context(&with_host).await;
    assert_eq!(
        context_with_host["local_agents_available"],
        serde_json::json!(true)
    );
    cleanup(&with_host, &suffix).await;
}

#[tokio::test]
async fn deleting_a_local_agent_chat_releases_then_deletes_then_removes_the_work_dir() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let Some((probe, _)) = context(&suffix, None).await else {
        return;
    };
    let host = RecordingHost::new(&probe.db);
    cleanup(&probe, &suffix).await;
    let Some((ctx, _)) = context(&suffix, Some(host.clone())).await else {
        return;
    };
    let session_id = format!("delete-local-{suffix}");
    create_chat(&ctx, &session_id, Some("agent-a")).await;

    let response = call_form::<kyomi_ui::server_fns::chat::DeleteChatSession>(
        &ctx,
        &[("session_id", &session_id)],
    )
    .await;
    assert!(
        response.status().is_success(),
        "delete: {}",
        response.text().await.unwrap()
    );
    assert_eq!(
        host.calls(),
        vec![
            RecordedCall {
                kind: "release",
                session_id: session_id.clone(),
                detail: "session_exists=true".into(),
            },
            RecordedCall {
                kind: "remove_work_dir",
                session_id: session_id.clone(),
                detail: "session_exists=false".into(),
            },
        ],
        "release runs before the DB delete, work-dir removal after it"
    );
    assert!(
        kyomi_auth::chat_service::get_session(&ctx.db, &session_id)
            .await
            .unwrap()
            .is_none()
    );
    cleanup(&ctx, &suffix).await;
}

#[tokio::test]
async fn deleting_a_kyomi_chat_behaves_as_today_and_never_touches_the_host() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let Some((probe, _)) = context(&suffix, None).await else {
        return;
    };
    let host = RecordingHost::new(&probe.db);
    cleanup(&probe, &suffix).await;
    let Some((ctx, _)) = context(&suffix, Some(host.clone())).await else {
        return;
    };
    let session_id = format!("delete-kyomi-{suffix}");
    create_chat(&ctx, &session_id, None).await;

    let response = call_form::<kyomi_ui::server_fns::chat::DeleteChatSession>(
        &ctx,
        &[("session_id", &session_id)],
    )
    .await;
    assert!(
        response.status().is_success(),
        "delete: {}",
        response.text().await.unwrap()
    );
    assert!(host.calls().is_empty());
    assert!(
        kyomi_auth::chat_service::get_session(&ctx.db, &session_id)
            .await
            .unwrap()
            .is_none()
    );
    cleanup(&ctx, &suffix).await;
}

#[tokio::test]
async fn deleting_another_users_shared_local_agent_chat_releases_nothing() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let Some((ctx, _)) = context(&suffix, None).await else {
        return;
    };
    let host = RecordingHost::new(&ctx.db);
    cleanup(&ctx, &suffix).await;
    let Some((ctx, _)) = context(&suffix, Some(host.clone())).await else {
        return;
    };
    let session_id = format!("shared-owner-{suffix}");
    create_chat(&ctx, &session_id, Some("agent-a")).await;
    kyomi_auth::chat_service::set_session_shared(&ctx.db, &session_id, true)
        .await
        .expect("share chat");
    let (other_email, other_token) = other_member_token(&ctx, &suffix).await;

    let response = client()
        .post(server_fn_url::<kyomi_ui::server_fns::chat::DeleteChatSession>(
            &ctx.base_url,
        ))
        .header("origin", "http://localhost:5173")
        .header("cookie", format!("access_token={other_token}"))
        .form(&[("session_id", &session_id)])
        .send()
        .await
        .expect("delete request");
    assert!(!response.status().is_success());
    assert!(host.calls().is_empty(), "a non-owner delete must not release the owner's agent");
    assert!(
        kyomi_auth::chat_service::get_session(&ctx.db, &session_id)
            .await
            .unwrap()
            .is_some()
    );
    cleanup_member(&ctx, &other_email).await;
    cleanup(&ctx, &suffix).await;
}

#[tokio::test]
async fn bulk_delete_releases_every_owned_local_agent_chat_before_deleting_then_removes_their_work_dirs() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let Some((probe, _)) = context(&suffix, None).await else {
        return;
    };
    let host = RecordingHost::new(&probe.db);
    cleanup(&probe, &suffix).await;
    let Some((ctx, _)) = context(&suffix, Some(host.clone())).await else {
        return;
    };
    let local_a = format!("bulk-local-a-{suffix}");
    let local_b = format!("bulk-local-b-{suffix}");
    let kyomi = format!("bulk-kyomi-{suffix}");
    create_chat(&ctx, &local_a, Some("agent-a")).await;
    create_chat(&ctx, &local_b, Some("agent-b")).await;
    create_chat(&ctx, &kyomi, None).await;

    let response = client()
        .post(server_fn_url::<kyomi_ui::server_fns::chat::BulkDeleteSessions>(
            &ctx.base_url,
        ))
        .header("origin", "http://localhost:5173")
        .header("cookie", format!("access_token={}", ctx.access_token))
        .form(&[
            ("session_ids[0]", local_a.as_str()),
            ("session_ids[1]", kyomi.as_str()),
            ("session_ids[2]", local_b.as_str()),
        ])
        .send()
        .await
        .expect("bulk delete request");
    assert!(
        response.status().is_success(),
        "bulk delete: {}",
        response.text().await.unwrap()
    );

    let calls = host.calls();
    let releases: Vec<_> = calls.iter().filter(|call| call.kind == "release").collect();
    let removals: Vec<_> = calls
        .iter()
        .filter(|call| call.kind == "remove_work_dir")
        .collect();
    let mut release_ids: Vec<_> = releases.iter().map(|call| call.session_id.clone()).collect();
    release_ids.sort();
    let mut expected_ids = vec![local_a.clone(), local_b.clone()];
    expected_ids.sort();
    assert_eq!(release_ids, expected_ids, "{calls:?}");
    assert!(
        releases.iter().all(|call| call.detail == "session_exists=true"),
        "every release must run before the DB delete: {calls:?}"
    );
    let mut removal_ids: Vec<_> = removals.iter().map(|call| call.session_id.clone()).collect();
    removal_ids.sort();
    assert_eq!(removal_ids, expected_ids, "{calls:?}");
    assert!(
        removals.iter().all(|call| call.detail == "session_exists=false"),
        "every work dir is removed after the DB delete: {calls:?}"
    );
    assert!(
        calls.iter().all(|call| call.session_id != kyomi),
        "the Kyomi-backend chat must not touch the host: {calls:?}"
    );
    assert!(
        !calls.iter().any(|call| call.kind == "rollback_release"),
        "a successful bulk delete keeps its terminal fences: {calls:?}"
    );
    let last_release = calls
        .iter()
        .rposition(|call| call.kind == "release")
        .expect("releases");
    let first_remove = calls
        .iter()
        .position(|call| call.kind == "remove_work_dir")
        .expect("removals");
    assert!(
        last_release < first_remove,
        "every local-agent release precedes every work-dir removal: {calls:?}"
    );
    for session_id in [&local_a, &local_b, &kyomi] {
        assert!(
            kyomi_auth::chat_service::get_session(&ctx.db, session_id)
                .await
                .unwrap()
                .is_none()
        );
    }
    cleanup(&ctx, &suffix).await;
}


#[tokio::test]
async fn a_chat_that_vanishes_during_delete_commits_its_release_fence() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let Some((probe, _)) = context(&suffix, None).await else {
        return;
    };
    let host = RecordingHost::deleting_on_release(&probe.db);
    cleanup(&probe, &suffix).await;
    let Some((ctx, _)) = context(&suffix, Some(host.clone())).await else {
        return;
    };
    let session_id = format!("vanishing-{suffix}");
    create_chat(&ctx, &session_id, Some("agent-a")).await;

    let response = call_form::<kyomi_ui::server_fns::chat::DeleteChatSession>(
        &ctx,
        &[("session_id", &session_id)],
    )
    .await;
    assert!(!response.status().is_success());
    let calls = host.calls();
    assert_eq!(
        calls,
        vec![
            RecordedCall {
                kind: "release",
                session_id: session_id.clone(),
                detail: "session_exists=true".into(),
            },
            RecordedCall {
                kind: "remove_work_dir",
                session_id: session_id.clone(),
                detail: "session_exists=false".into(),
            },
        ],
        "a row already gone when the delete runs keeps its committed fence and has its work dir removed: {calls:?}"
    );
    cleanup(&ctx, &suffix).await;
}

#[tokio::test]
async fn bulk_delete_commits_fences_when_rows_vanish_during_release() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let Some((probe, _)) = context(&suffix, None).await else {
        return;
    };
    let host = RecordingHost::deleting_on_release(&probe.db);
    cleanup(&probe, &suffix).await;
    let Some((ctx, _)) = context(&suffix, Some(host.clone())).await else {
        return;
    };
    let local_a = format!("bulk-vanish-a-{suffix}");
    let local_b = format!("bulk-vanish-b-{suffix}");
    create_chat(&ctx, &local_a, Some("agent-a")).await;
    create_chat(&ctx, &local_b, Some("agent-b")).await;

    let response = call_form::<kyomi_ui::server_fns::chat::BulkDeleteSessions>(
        &ctx,
        &[
            ("session_ids[0]", local_a.as_str()),
            ("session_ids[1]", local_b.as_str()),
        ],
    )
    .await;
    assert!(
        response.status().is_success(),
        "bulk delete: {}",
        response.text().await.unwrap()
    );
    let calls = host.calls();
    assert_eq!(
        calls.iter().filter(|call| call.kind == "release").count(),
        2,
        "{calls:?}"
    );
    assert!(
        !calls.iter().any(|call| call.kind == "rollback_release"),
        "rows gone by another delete keep their terminal fence: {calls:?}"
    );
    let removals: Vec<_> = calls
        .iter()
        .filter(|call| call.kind == "remove_work_dir")
        .collect();
    assert_eq!(removals.len(), 2, "{calls:?}");
    assert!(
        removals
            .iter()
            .all(|call| call.detail == "session_exists=false"),
        "work dirs are removed after the rows are gone: {calls:?}"
    );
    cleanup(&ctx, &suffix).await;
}

#[tokio::test]
async fn failed_delete_of_a_still_existing_chat_clears_its_release_fence() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let Some((probe, _)) = context(&suffix, None).await else {
        return;
    };
    let host = RecordingHost::new(&probe.db);
    cleanup(&probe, &suffix).await;
    let Some((ctx, _)) = context(&suffix, Some(host.clone())).await else {
        return;
    };
    let session_id = format!("failed-delete-{suffix}");
    create_chat(&ctx, &session_id, Some("agent-a")).await;

    let function = format!("kyo1014_fail_delete_{suffix}");
    let trigger = format!("kyo1014_fail_delete_trg_{suffix}");
    let create_function = format!(
        "CREATE OR REPLACE FUNCTION {function}() RETURNS trigger AS $$ \
         BEGIN \
           IF OLD.session_id = '{session_id}' THEN \
             RAISE EXCEPTION 'simulated delete failure'; \
           END IF; \
           RETURN OLD; \
         END; \
         $$ LANGUAGE plpgsql"
    );
    kyomi_core::db_execute!(
        &ctx.db,
        sqlx::AssertSqlSafe(create_function)
    )
    .expect("create failure trigger function");
    let create_trigger = format!(
        "CREATE TRIGGER {trigger} BEFORE DELETE ON chat_sessions \
         FOR EACH ROW EXECUTE FUNCTION {function}()"
    );
    kyomi_core::db_execute!(
        &ctx.db,
        sqlx::AssertSqlSafe(create_trigger)
    )
    .expect("create failure trigger");

    let response = call_form::<kyomi_ui::server_fns::chat::DeleteChatSession>(
        &ctx,
        &[("session_id", &session_id)],
    )
    .await;
    // Remove the trigger before assertions/cleanup so it cannot affect other
    // tests or the test user's cleanup deletes.
    kyomi_core::db_execute!(
        &ctx.db,
        sqlx::AssertSqlSafe(format!("DROP TRIGGER IF EXISTS {trigger} ON chat_sessions"))
    )
    .expect("drop failure trigger");
    kyomi_core::db_execute!(
        &ctx.db,
        sqlx::AssertSqlSafe(format!("DROP FUNCTION IF EXISTS {function}()"))
    )
    .expect("drop failure trigger function");

    assert!(!response.status().is_success(), "delete must report the DB failure");
    let calls = host.calls();
    assert!(
        calls.iter().any(|call| call.kind == "release" && call.session_id == session_id),
        "{calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|call| call.kind == "rollback_release" && call.session_id == session_id),
        "the still-existing chat must be reopened: {calls:?}"
    );
    assert!(
        !calls.iter().any(|call| call.kind == "remove_work_dir"),
        "work dir stays with the still-existing chat: {calls:?}"
    );
    assert!(
        kyomi_auth::chat_service::get_session(&ctx.db, &session_id)
            .await
            .unwrap()
            .is_some(),
        "the failed delete must leave the session row intact"
    );

    // The chat works again: restarting it reaches the host.
    let restart = call_form::<kyomi_ui::server_fns::local_agents::RestartLocalAgent>(
        &ctx,
        &[("session_id", &session_id)],
    )
    .await;
    assert!(
        restart.status().is_success(),
        "restart after a failed delete: {}",
        restart.text().await.unwrap()
    );
    cleanup(&ctx, &suffix).await;
}

#[tokio::test]
async fn failed_bulk_delete_reopens_every_chat_whose_row_still_exists() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let Some((probe, _)) = context(&suffix, None).await else {
        return;
    };
    let host = RecordingHost::new(&probe.db);
    cleanup(&probe, &suffix).await;
    let Some((ctx, _)) = context(&suffix, Some(host.clone())).await else {
        return;
    };
    let local_a = format!("failed-bulk-a-{suffix}");
    let local_b = format!("failed-bulk-b-{suffix}");
    create_chat(&ctx, &local_a, Some("agent-a")).await;
    create_chat(&ctx, &local_b, Some("agent-b")).await;

    let function = format!("kyo1014_fail_bulk_{suffix}");
    let trigger = format!("kyo1014_fail_bulk_trg_{suffix}");
    kyomi_core::db_execute!(
        &ctx.db,
        sqlx::AssertSqlSafe(format!(
            "CREATE OR REPLACE FUNCTION {function}() RETURNS trigger AS $$ \
             BEGIN \
               IF OLD.session_id = '{local_a}' THEN \
                 RAISE EXCEPTION 'simulated bulk delete failure'; \
               END IF; \
               RETURN OLD; \
             END; \
             $$ LANGUAGE plpgsql"
        ))
    )
    .expect("create bulk failure trigger function");
    kyomi_core::db_execute!(
        &ctx.db,
        sqlx::AssertSqlSafe(format!(
            "CREATE TRIGGER {trigger} BEFORE DELETE ON chat_sessions \
             FOR EACH ROW EXECUTE FUNCTION {function}()"
        ))
    )
    .expect("create bulk failure trigger");

    let response = call_form::<kyomi_ui::server_fns::chat::BulkDeleteSessions>(
        &ctx,
        &[
            ("session_ids[0]", local_a.as_str()),
            ("session_ids[1]", local_b.as_str()),
        ],
    )
    .await;
    kyomi_core::db_execute!(
        &ctx.db,
        sqlx::AssertSqlSafe(format!("DROP TRIGGER IF EXISTS {trigger} ON chat_sessions"))
    )
    .expect("drop bulk failure trigger");
    kyomi_core::db_execute!(
        &ctx.db,
        sqlx::AssertSqlSafe(format!("DROP FUNCTION IF EXISTS {function}()"))
    )
    .expect("drop bulk failure trigger function");

    assert!(
        !response.status().is_success(),
        "bulk delete must report the DB failure"
    );
    let calls = host.calls();
    let cleared: Vec<_> = calls
        .iter()
        .filter(|call| call.kind == "rollback_release")
        .map(|call| call.session_id.clone())
        .collect();
    assert_eq!(cleared.len(), 2, "{calls:?}");
    assert!(cleared.contains(&local_a) && cleared.contains(&local_b));
    assert!(
        !calls.iter().any(|call| call.kind == "remove_work_dir"),
        "work dirs stay with still-existing chats: {calls:?}"
    );
    for id in [&local_a, &local_b] {
        assert!(
            kyomi_auth::chat_service::get_session(&ctx.db, id)
                .await
                .unwrap()
                .is_some(),
            "the failed bulk delete must leave every session row intact"
        );
    }
    cleanup(&ctx, &suffix).await;
}

#[tokio::test]
async fn a_new_session_request_for_an_existing_chat_keeps_its_release_fence() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let Some((probe, _)) = context(&suffix, None).await else {
        return;
    };
    let host = RecordingHost::new(&probe.db);
    cleanup(&probe, &suffix).await;
    let Some((ctx, _)) = context(&suffix, Some(host.clone())).await else {
        return;
    };
    let session_id = uuid::Uuid::new_v4().to_string();
    create_chat(&ctx, &session_id, Some("agent-a")).await;

    let response = call_form::<kyomi_ui::server_fns::chat::SendChatMessage>(
        &ctx,
        &[
            ("message", "hello"),
            ("session_id", &session_id),
            ("is_new_session", "true"),
            ("skip_ai", "false"),
            ("client_msg_id", "existing-client-msg"),
        ],
    )
    .await;
    assert!(!response.status().is_success(), "duplicate new-chat id is refused");
    let calls = host.calls();
    assert!(
        !calls
            .iter()
            .any(|call| call.kind == "reopen_for_new_chat"),
        "a request naming an existing chat must not clear its fence: {calls:?}"
    );
    cleanup(&ctx, &suffix).await;
}

#[tokio::test]
async fn creating_a_new_chat_reopens_a_reused_deleted_id() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let Some((probe, _)) = context(&suffix, None).await else {
        return;
    };
    let host = RecordingHost::new(&probe.db);
    cleanup(&probe, &suffix).await;
    let Some((ctx, _)) = context(&suffix, Some(host.clone())).await else {
        return;
    };
    let session_id = uuid::Uuid::new_v4().to_string();

    let response = call_form::<kyomi_ui::server_fns::chat::SendChatMessage>(
        &ctx,
        &[
            ("message", "hello"),
            ("session_id", &session_id),
            ("is_new_session", "true"),
            ("skip_ai", "false"),
            ("client_msg_id", "reuse-client-msg"),
        ],
    )
    .await;
    assert!(
        response.status().is_success(),
        "send: {}",
        response.text().await.unwrap()
    );
    let calls = host.calls();
    assert!(
        calls
            .iter()
            .any(|call| call.kind == "reopen_for_new_chat" && call.session_id == session_id),
        "a new chat must clear any release fence for the reused id: {calls:?}"
    );
    assert!(
        kyomi_auth::chat_service::get_chat_backend(
            &ctx.db,
            &ctx.user_id,
            &ctx.workspace_id,
            &session_id
        )
        .await
        .unwrap()
        .is_some()
    );
    cleanup(&ctx, &suffix).await;
}

#[tokio::test]
async fn a_new_session_request_for_another_users_private_chat_keeps_its_release_fence() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let Some((probe, _)) = context(&suffix, None).await else {
        return;
    };
    let host = RecordingHost::new(&probe.db);
    cleanup(&probe, &suffix).await;
    let Some((ctx, _)) = context(&suffix, Some(host.clone())).await else {
        return;
    };
    let session_id = uuid::Uuid::new_v4().to_string();
    create_chat(&ctx, &session_id, Some("agent-a")).await;
    let (other_email, other_token) = other_member_token(&ctx, &suffix).await;

    let response = client()
        .post(server_fn_url::<kyomi_ui::server_fns::chat::SendChatMessage>(
            &ctx.base_url,
        ))
        .header("origin", "http://localhost:5173")
        .header("cookie", format!("access_token={other_token}"))
        .form(&[
            ("message", "hello"),
            ("session_id", session_id.as_str()),
            ("is_new_session", "true"),
            ("skip_ai", "false"),
            ("client_msg_id", "other-member-client-msg"),
        ])
        .send()
        .await
        .expect("send request");
    assert!(
        !response.status().is_success(),
        "another member cannot create a chat over an existing private id"
    );
    let calls = host.calls();
    assert!(
        !calls
            .iter()
            .any(|call| call.kind == "reopen_for_new_chat"),
        "a visibility-scoped lookup miss for another user's chat must not reopen it: {calls:?}"
    );
    assert!(
        kyomi_auth::chat_service::get_session(&ctx.db, &session_id)
            .await
            .unwrap()
            .is_some()
    );
    cleanup_member(&ctx, &other_email).await;
    cleanup(&ctx, &suffix).await;
}

#[tokio::test]
async fn a_work_dir_removal_failure_is_reported_and_clears_the_release_hold() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let Some((probe, _)) = context(&suffix, None).await else {
        return;
    };
    let host = RecordingHost::with_commit_error(&probe.db, "simulated work-dir failure");
    cleanup(&probe, &suffix).await;
    let Some((ctx, _)) = context(&suffix, Some(host.clone())).await else {
        return;
    };
    let session_id = format!("workdir-failure-{suffix}");
    create_chat(&ctx, &session_id, Some("agent-a")).await;

    let response = call_form::<kyomi_ui::server_fns::chat::DeleteChatSession>(
        &ctx,
        &[("session_id", &session_id)],
    )
    .await;
    assert!(
        !response.status().is_success(),
        "a work-dir removal failure must surface as a delete error"
    );
    let calls = host.calls();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert_eq!(calls[0].kind, "release");
    assert_eq!(calls[1].kind, "remove_work_dir");
    assert!(
        !calls.iter().any(|call| call.kind == "rollback_release"),
        "commit clears the hold even when work-dir removal fails: {calls:?}"
    );
    assert!(
        kyomi_auth::chat_service::get_session(&ctx.db, &session_id)
            .await
            .unwrap()
            .is_none()
    );
    cleanup(&ctx, &suffix).await;
}

#[tokio::test]
async fn identity_bound_delete_refuses_a_new_row_reusing_the_id() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let Some((probe, _)) = context(&suffix, None).await else {
        return;
    };
    cleanup(&probe, &suffix).await;
    let Some((ctx, _)) = context(&suffix, None).await else {
        return;
    };
    let session_id = uuid::Uuid::new_v4().to_string();
    create_chat(&ctx, &session_id, Some("agent-a")).await;
    let old_identity = kyomi_auth::chat_service::get_session_identity(&ctx.db, &session_id)
        .await
        .unwrap()
        .expect("old identity");
    assert!(
        kyomi_auth::chat_service::delete_session(
            &ctx.db,
            &ctx.user_id,
            &session_id,
            Some(&ctx.workspace_id),
        )
        .await
        .unwrap()
    );
    create_chat(&ctx, &session_id, Some("agent-a")).await;
    let new_identity = kyomi_auth::chat_service::get_session_identity(&ctx.db, &session_id)
        .await
        .unwrap()
        .expect("new identity");
    assert_ne!(old_identity, new_identity);

    let outcome = kyomi_auth::chat_service::delete_session_if_identity(
        &ctx.db,
        &ctx.user_id,
        &session_id,
        Some(&ctx.workspace_id),
        &old_identity,
    )
    .await
    .unwrap();
    assert_eq!(
        outcome,
        kyomi_auth::chat_service::SessionDeleteOutcome::Changed
    );
    assert_eq!(
        kyomi_auth::chat_service::get_session_identity(&ctx.db, &session_id)
            .await
            .unwrap()
            .as_ref(),
        Some(&new_identity),
        "the new row reusing the id must survive the stale delete"
    );

    let bulk = kyomi_auth::chat_service::bulk_delete_sessions_if_identities(
        &ctx.db,
        &ctx.user_id,
        &ctx.workspace_id,
        std::slice::from_ref(&old_identity),
    )
    .await
    .unwrap();
    assert!(bulk.deleted_ids.is_empty(), "{bulk:?}");
    assert_eq!(bulk.changed_ids, vec![session_id.clone()]);
    assert_eq!(
        kyomi_auth::chat_service::get_session_identity(&ctx.db, &session_id)
            .await
            .unwrap()
            .as_ref(),
        Some(&new_identity),
        "identity-bound bulk delete must also preserve the new row"
    );
    cleanup(&ctx, &suffix).await;
}

/// Wait until `users` requests hold or wait for `session_id`'s session lock.
async fn wait_for_session_lock_users(session_id: &str, users: usize) {
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        while kyomi_ui::server_fns::session_lock_users(session_id) < users {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{users} requests never reached the session lock"));
}

#[tokio::test]
async fn concurrent_deletes_cannot_delete_a_new_chat_that_reused_the_id() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let Some((probe, _)) = context(&suffix, None).await else {
        return;
    };
    let gate = Arc::new(ReleaseGate::default());
    let host = RecordingHost::with_blocked_release(&probe.db, gate.clone());
    cleanup(&probe, &suffix).await;
    let Some((ctx, _)) = context(&suffix, Some(host.clone())).await else {
        return;
    };
    let session_id = uuid::Uuid::new_v4().to_string();
    create_chat(&ctx, &session_id, Some("agent-a")).await;
    let old_identity = kyomi_auth::chat_service::get_session_identity(&ctx.db, &session_id)
        .await
        .unwrap()
        .expect("old identity");

    let post_delete = |session_id: String| {
        let base = ctx.base_url.clone();
        let token = ctx.access_token.clone();
        async move {
            client()
                .post(server_fn_url::<kyomi_ui::server_fns::chat::DeleteChatSession>(&base))
                .header("origin", "http://localhost:5173")
                .header("cookie", format!("access_token={token}"))
                .form(&[("session_id", session_id.as_str())])
                .send()
                .await
                .expect("delete request")
        }
    };
    let first_delete = tokio::spawn(post_delete(session_id.clone()));
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        gate.entered.notified(),
    )
    .await
    .expect("first delete reached release");
    assert!(
        kyomi_auth::chat_service::get_session(&ctx.db, &session_id)
            .await
            .unwrap()
            .is_some(),
        "the blocked first delete must not have removed the old row yet"
    );

    let second_delete = tokio::spawn(post_delete(session_id.clone()));
    // The stale delete must have read the old row and queued on the session
    // lock, behind the first delete, before the new chat asks for it.
    wait_for_session_lock_users(&session_id, 2).await;
    let create_new = {
        let base = ctx.base_url.clone();
        let token = ctx.access_token.clone();
        let session_id = session_id.clone();
        tokio::spawn(async move {
            client()
                .post(server_fn_url::<kyomi_ui::server_fns::chat::SendChatMessage>(&base))
                .header("origin", "http://localhost:5173")
                .header("cookie", format!("access_token={token}"))
                .form(&[
                    ("message", "hello new chat"),
                    ("session_id", session_id.as_str()),
                    ("is_new_session", "true"),
                    ("skip_ai", "false"),
                    ("client_msg_id", "reuse-concurrent-msg"),
                ])
                .send()
                .await
                .expect("new chat request")
        })
    };
    let stale_restart = {
        let base = ctx.base_url.clone();
        let token = ctx.access_token.clone();
        let session_id = session_id.clone();
        tokio::spawn(async move {
            client()
                .post(server_fn_url::<kyomi_ui::server_fns::local_agents::RestartLocalAgent>(&base))
                .header("origin", "http://localhost:5173")
                .header("cookie", format!("access_token={token}"))
                .form(&[("session_id", session_id.as_str())])
                .send()
                .await
                .expect("restart request")
        })
    };
    let stale_auth = {
        let base = ctx.base_url.clone();
        let token = ctx.access_token.clone();
        let session_id = session_id.clone();
        tokio::spawn(async move {
            client()
                .post(server_fn_url::<kyomi_ui::server_fns::local_agents::AuthenticateLocalAgent>(&base))
                .header("origin", "http://localhost:5173")
                .header("cookie", format!("access_token={token}"))
                .form(&[("session_id", session_id.as_str()), ("method_id", "test-login")])
                .send()
                .await
                .expect("authenticate request")
        })
    };
    // The new chat and both stale requests are queued behind the two deletes.
    wait_for_session_lock_users(&session_id, 5).await;
    gate.proceed.notify_one();

    let first = tokio::time::timeout(std::time::Duration::from_secs(10), first_delete)
        .await
        .expect("first delete timeout")
        .expect("first delete task");
    let second = tokio::time::timeout(std::time::Duration::from_secs(10), second_delete)
        .await
        .expect("second delete timeout")
        .expect("second delete task");
    let new_chat = tokio::time::timeout(std::time::Duration::from_secs(10), create_new)
        .await
        .expect("new chat timeout")
        .expect("new chat task");
    let stale_restart = tokio::time::timeout(std::time::Duration::from_secs(10), stale_restart)
        .await
        .expect("restart timeout")
        .expect("restart task");
    let stale_auth = tokio::time::timeout(std::time::Duration::from_secs(10), stale_auth)
        .await
        .expect("authenticate timeout")
        .expect("authenticate task");
    assert!(
        !stale_restart.status().is_success(),
        "a restart bound to the old row must not act on the reused id"
    );
    assert!(
        !stale_auth.status().is_success(),
        "a sign-in bound to the old row must not act on the reused id"
    );
    assert!(
        first.status().is_success(),
        "first delete: {}",
        first.text().await.unwrap()
    );
    assert!(
        !second.status().is_success(),
        "the stale concurrent delete must not succeed"
    );
    assert!(
        new_chat.status().is_success(),
        "new chat: {}",
        new_chat.text().await.unwrap()
    );
    let new_identity = kyomi_auth::chat_service::get_session_identity(&ctx.db, &session_id)
        .await
        .unwrap()
        .expect("new chat row survives");
    assert_ne!(
        new_identity, old_identity,
        "the reused id must belong to a new row, not the deleted one"
    );
    let calls = host.calls();
    assert_eq!(
        calls.iter().filter(|call| call.kind == "release").count(),
        1,
        "only the delete that captured the old row releases it: {calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|call| call.kind == "reopen_for_new_chat" && call.session_id == session_id),
        "the new chat reopens the reused id: {calls:?}"
    );
    assert!(
        !calls.iter().any(|call| call.kind == "rollback_release"),
        "neither the committed delete nor a stale request leaves a rollback: {calls:?}"
    );
    assert!(
        calls
            .iter()
            .all(|call| call.kind != "restart" && call.kind != "authenticate"),
        "stale restart/sign-in requests must not reach the host: {calls:?}"
    );
    cleanup(&ctx, &suffix).await;
}

#[tokio::test]
async fn deleting_a_chat_does_not_wait_for_an_in_progress_sign_in() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let Some((probe, _)) = context(&suffix, None).await else {
        return;
    };
    let gate = Arc::new(ReleaseGate::default());
    let host = RecordingHost::with_blocked_authenticate(&probe.db, gate.clone());
    cleanup(&probe, &suffix).await;
    let Some((ctx, _)) = context(&suffix, Some(host.clone())).await else {
        return;
    };
    let session_id = uuid::Uuid::new_v4().to_string();
    create_chat(&ctx, &session_id, Some("agent-a")).await;

    let base = ctx.base_url.clone();
    let token = ctx.access_token.clone();
    let auth_session = session_id.clone();
    let authenticate = tokio::spawn(async move {
        client()
            .post(server_fn_url::<kyomi_ui::server_fns::local_agents::AuthenticateLocalAgent>(&base))
            .header("origin", "http://localhost:5173")
            .header("cookie", format!("access_token={token}"))
            .form(&[
                ("session_id", auth_session.as_str()),
                ("method_id", "test-login"),
            ])
            .send()
            .await
            .expect("authenticate request")
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), gate.entered.notified())
        .await
        .expect("authenticate reached the host");
    assert!(
        host.calls()
            .iter()
            .any(|call| call.kind == "authenticate"),
        "auth is blocked inside the host"
    );

    let delete = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        call_form::<kyomi_ui::server_fns::chat::DeleteChatSession>(
            &ctx,
            &[("session_id", &session_id)],
        ),
    )
    .await
    .expect("delete must not wait for the in-progress sign-in");
    assert!(
        delete.status().is_success(),
        "delete: {}",
        delete.text().await.unwrap()
    );
    assert!(
        kyomi_auth::chat_service::get_session(&ctx.db, &session_id)
            .await
            .unwrap()
            .is_none()
    );
    gate.proceed.notify_one();
    let auth = tokio::time::timeout(std::time::Duration::from_secs(5), authenticate)
        .await
        .expect("authenticate finishes")
        .expect("authenticate task");
    let _ = auth.status();
    cleanup(&ctx, &suffix).await;
}

#[tokio::test]
async fn deleting_a_chat_does_not_wait_for_an_in_progress_restart() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let Some((probe, _)) = context(&suffix, None).await else {
        return;
    };
    let gate = Arc::new(ReleaseGate::default());
    let host = RecordingHost::with_blocked_restart(&probe.db, gate.clone());
    cleanup(&probe, &suffix).await;
    let Some((ctx, _)) = context(&suffix, Some(host.clone())).await else {
        return;
    };
    let session_id = uuid::Uuid::new_v4().to_string();
    create_chat(&ctx, &session_id, Some("agent-a")).await;

    let base = ctx.base_url.clone();
    let token = ctx.access_token.clone();
    let restart_session = session_id.clone();
    let restart = tokio::spawn(async move {
        client()
            .post(server_fn_url::<kyomi_ui::server_fns::local_agents::RestartLocalAgent>(&base))
            .header("origin", "http://localhost:5173")
            .header("cookie", format!("access_token={token}"))
            .form(&[("session_id", restart_session.as_str())])
            .send()
            .await
            .expect("restart request")
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), gate.entered.notified())
        .await
        .expect("restart reached the host");
    assert!(
        host.calls().iter().any(|call| call.kind == "restart"),
        "restart is blocked inside the host"
    );

    let delete = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        call_form::<kyomi_ui::server_fns::chat::DeleteChatSession>(
            &ctx,
            &[("session_id", &session_id)],
        ),
    )
    .await
    .expect("delete must not wait for the in-progress restart");
    assert!(
        delete.status().is_success(),
        "delete: {}",
        delete.text().await.unwrap()
    );
    assert!(
        kyomi_auth::chat_service::get_session(&ctx.db, &session_id)
            .await
            .unwrap()
            .is_none()
    );
    gate.proceed.notify_one();
    let restart = tokio::time::timeout(std::time::Duration::from_secs(5), restart)
        .await
        .expect("restart finishes")
        .expect("restart task");
    let _ = restart.status();
    cleanup(&ctx, &suffix).await;
}

#[tokio::test]
async fn bulk_work_dir_failure_is_reported_after_every_hold_is_cleared() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let Some((probe, _)) = context(&suffix, None).await else {
        return;
    };
    let host = RecordingHost::with_commit_error(&probe.db, "simulated bulk work-dir failure");
    cleanup(&probe, &suffix).await;
    let Some((ctx, _)) = context(&suffix, Some(host.clone())).await else {
        return;
    };
    let local_a = format!("failed-workdir-a-{suffix}");
    let local_b = format!("failed-workdir-b-{suffix}");
    create_chat(&ctx, &local_a, Some("agent-a")).await;
    create_chat(&ctx, &local_b, Some("agent-b")).await;

    let response = call_form::<kyomi_ui::server_fns::chat::BulkDeleteSessions>(
        &ctx,
        &[
            ("session_ids[0]", local_a.as_str()),
            ("session_ids[1]", local_b.as_str()),
        ],
    )
    .await;
    assert!(
        !response.status().is_success(),
        "a work-dir cleanup failure in bulk delete must surface"
    );
    let calls = host.calls();
    assert_eq!(
        calls.iter().filter(|call| call.kind == "release").count(),
        2,
        "{calls:?}"
    );
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.kind == "remove_work_dir")
            .count(),
        2,
        "every released hold is committed even after another cleanup fails: {calls:?}"
    );
    assert!(
        !calls.iter().any(|call| call.kind == "rollback_release"),
        "failed cleanup still clears each hold: {calls:?}"
    );
    for id in [&local_a, &local_b] {
        assert!(
            kyomi_auth::chat_service::get_session(&ctx.db, id)
                .await
                .unwrap()
                .is_none()
        );
    }
    cleanup(&ctx, &suffix).await;
}

#[tokio::test]
async fn a_release_error_aborts_delete_before_removing_the_row() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let Some((probe, _)) = context(&suffix, None).await else {
        return;
    };
    let host = RecordingHost::with_release_error(&probe.db, "simulated release failure");
    cleanup(&probe, &suffix).await;
    let Some((ctx, _)) = context(&suffix, Some(host.clone())).await else {
        return;
    };
    let session_id = format!("release-error-{suffix}");
    create_chat(&ctx, &session_id, Some("agent-a")).await;

    let response = call_form::<kyomi_ui::server_fns::chat::DeleteChatSession>(
        &ctx,
        &[("session_id", &session_id)],
    )
    .await;
    assert!(
        !response.status().is_success(),
        "a release error must abort the delete"
    );
    let calls = host.calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(calls[0].kind, "release");
    assert!(
        kyomi_auth::chat_service::get_session(&ctx.db, &session_id)
            .await
            .unwrap()
            .is_some(),
        "the row must remain when release fails"
    );
    cleanup(&ctx, &suffix).await;
}

#[tokio::test]
async fn a_deleted_chat_finishes_work_dir_cleanup_after_the_client_request_is_dropped() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let Some((probe, _)) = context(&suffix, None).await else {
        return;
    };
    let gate = Arc::new(ReleaseGate::default());
    let host = RecordingHost::with_blocked_commit(&probe.db, gate.clone());
    cleanup(&probe, &suffix).await;
    let Some((ctx, _)) = context(&suffix, Some(host.clone())).await else {
        return;
    };
    let session_id = format!("client-drop-{suffix}");
    create_chat(&ctx, &session_id, Some("agent-a")).await;

    let base = ctx.base_url.clone();
    let token = ctx.access_token.clone();
    let request_session = session_id.clone();
    let request = tokio::spawn(async move {
        client()
            .post(server_fn_url::<kyomi_ui::server_fns::chat::DeleteChatSession>(&base))
            .header("origin", "http://localhost:5173")
            .header("cookie", format!("access_token={token}"))
            .form(&[("session_id", request_session.as_str())])
            .send()
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), gate.entered.notified())
        .await
        .expect("delete reached cleanup");
    request.abort();
    let _ = request.await;

    gate.proceed.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let done = host.calls().iter().any(|call| call.kind == "remove_work_dir");
            if done {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("cleanup completes after the client request disappears");
    assert!(
        kyomi_auth::chat_service::get_session(&ctx.db, &session_id)
            .await
            .unwrap()
            .is_none()
    );
    let calls = host.calls();
    assert!(
        !calls.iter().any(|call| call.kind == "rollback_release"),
        "the detached delete task must finish the commit, not roll it back: {calls:?}"
    );
    cleanup(&ctx, &suffix).await;
}

async fn call_json<T: ServerFn>(ctx: &AuthContext, token: &str, body: Value) -> reqwest::Response {
    client()
        .post(server_fn_url::<T>(&ctx.base_url))
        .header("origin", "http://localhost:5173")
        .header("cookie", format!("access_token={token}"))
        .json(&body)
        .send()
        .await
        .expect("server function request")
}

#[tokio::test]
async fn model_and_effort_functions_require_ownership_and_accept_a_new_chat() {
    use kyomi_ui::server_fns::local_agents::{GetLocalAgentOptions, SetLocalAgentOption};

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let Some((ctx, _)) = context(&suffix, None).await else {
        return;
    };
    let host = RecordingHost::new(&ctx.db);
    cleanup(&ctx, &suffix).await;
    let Some((ctx, _)) = context(&suffix, Some(host.clone())).await else {
        return;
    };
    let owned = uuid::Uuid::new_v4().to_string();
    create_chat(&ctx, &owned, Some("agent-a")).await;
    kyomi_auth::chat_service::set_session_shared(&ctx.db, &owned, true)
        .await
        .expect("share the chat");
    let new_chat = uuid::Uuid::new_v4().to_string();
    let get = |session_id: &str| {
        serde_json::json!({
            "session_id": session_id, "agent_id": "agent-a", "held": {}, "start": true,
        })
    };
    let set = |session_id: &str| {
        serde_json::json!({
            "session_id": session_id, "agent_id": "agent-a", "held": {},
            "which": "effort", "value": "high",
        })
    };

    for session_id in [&owned, &new_chat] {
        let response = call_json::<GetLocalAgentOptions>(&ctx, &ctx.access_token, get(session_id)).await;
        assert!(response.status().is_success(), "{}", response.text().await.unwrap());
        let response = call_json::<SetLocalAgentOption>(&ctx, &ctx.access_token, set(session_id)).await;
        assert!(response.status().is_success(), "{}", response.text().await.unwrap());
    }
    let calls = host.calls();
    assert_eq!(
        calls.iter().map(|call| (call.kind, call.session_id.clone())).collect::<Vec<_>>(),
        vec![
            ("agent_options", owned.clone()),
            ("set_agent_option", owned.clone()),
            ("agent_options", new_chat.clone()),
            ("set_agent_option", new_chat.clone()),
        ]
    );
    assert_eq!(calls[1].detail, format!("{}:Effort:high", ctx.user_id));

    // No other option of the agent can be named.
    let mut other = set(&owned);
    other["which"] = serde_json::json!("mode");
    let response = call_json::<SetLocalAgentOption>(&ctx, &ctx.access_token, other).await;
    assert!(!response.status().is_success());

    // A member who can read the shared chat is not its owner.
    let (email, token) = other_member_token(&ctx, &suffix).await;
    assert_refused(
        call_json::<GetLocalAgentOptions>(&ctx, &token, get(&owned)).await,
        "get",
    )
    .await;
    assert_refused(
        call_json::<SetLocalAgentOption>(&ctx, &token, set(&owned)).await,
        "set",
    )
    .await;
    assert_eq!(host.calls().len(), 4);

    cleanup_member(&ctx, &email).await;
    cleanup(&ctx, &suffix).await;
}

#[tokio::test]
async fn model_and_effort_functions_are_unavailable_without_a_host() {
    use kyomi_ui::server_fns::local_agents::GetLocalAgentOptions;

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let Some((ctx, _)) = context(&suffix, None).await else {
        return;
    };
    let response = call_json::<GetLocalAgentOptions>(
        &ctx,
        &ctx.access_token,
        serde_json::json!({
            "session_id": uuid::Uuid::new_v4().to_string(),
            "agent_id": "agent-a", "held": {}, "start": false,
        }),
    )
    .await;
    assert!(!response.status().is_success());
    cleanup(&ctx, &suffix).await;
}

#[tokio::test]
async fn a_sent_message_stores_the_model_and_effort_it_carries_with_the_turn() {
    use kyomi_ui::server_fns::chat::SendChatMessage;

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let Some((ctx, _)) = context(&suffix, None).await else {
        return;
    };
    let host = RecordingHost::new(&ctx.db);
    cleanup(&ctx, &suffix).await;
    let Some((ctx, _)) = context(&suffix, Some(host.clone())).await else {
        return;
    };
    // The recording host's selected backend is `agent-a`.
    let session_id = uuid::Uuid::new_v4().to_string();
    let send = |is_new: &'static str, extra: Vec<(&'static str, &'static str)>| {
        let mut fields = vec![
            ("message", "hello"),
            ("session_id", session_id.as_str()),
            ("is_new_session", is_new),
            ("skip_ai", "false"),
        ];
        fields.extend(extra);
        let ctx = &ctx;
        async move {
            let response = call_form::<SendChatMessage>(ctx, &fields).await;
            assert!(response.status().is_success(), "{}", response.text().await.unwrap());
        }
    };
    let stored = || async {
        kyomi_auth::chat_service::get_agent_options(&ctx.db, &session_id)
            .await
            .expect("read agent options")
            .expect("stored")
    };

    send(
        "true",
        vec![
            ("models[agent_choices][agent_id]", "agent-a"),
            ("models[agent_choices][choices][model][value]", "m1"),
            ("models[agent_choices][choices][model][name]", "Model One"),
            ("models[agent_choices][choices][effort][value]", "low"),
            ("models[agent_choices][choices][effort][name]", "Low"),
        ],
    )
    .await;
    assert_eq!(stored().await.model.expect("model").name, "Model One");

    // A later send carries only the pick whose set has not answered.
    send(
        "false",
        vec![
            ("models[agent_choices][agent_id]", "agent-a"),
            ("models[agent_choices][choices][effort][value]", "high"),
            ("models[agent_choices][choices][effort][name]", "High"),
        ],
    )
    .await;
    let choices = stored().await;
    assert_eq!(choices.model.expect("model").value, "m1");
    assert_eq!(choices.effort.expect("effort").value, "high");

    // Values of another agent are not written.
    send(
        "false",
        vec![
            ("models[agent_choices][agent_id]", "agent-b"),
            ("models[agent_choices][choices][model][value]", "other"),
            ("models[agent_choices][choices][model][name]", "Other"),
        ],
    )
    .await;
    assert_eq!(stored().await.model.expect("model").value, "m1");
    cleanup(&ctx, &suffix).await;
}
