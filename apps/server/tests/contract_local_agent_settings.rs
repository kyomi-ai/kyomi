// SPDX-License-Identifier: AGPL-3.0-or-later

//! Contract tests for the Settings → AI "Who answers your chats" server functions
//! (KYO-1012, design §7, §10): permission gating, the hosted/web absence
//! answers, and the exact host calls each mutation makes.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use kyomi_agent::local_agent::{
    LocalAgentFailure, LocalAgentHost, LocalAgentTurn, LocalAgentTurnResult,
};
use kyomi_test_harness::{
    cleanup_test_user, server_fn_url, setup_auth_context_with_local_agents, AuthContext,
};
use kyomi_types::local_agent::{
    ChatBackend, CustomAgentInput, EnvValueInput, LocalAgentCheckResult, LocalAgentCheckStage,
    LocalAgentCheckStageResult, LocalAgentCheckStageStatus, LocalAgentKind, LocalAgentSettings,
    LocalAgentSettingsUpdate, LocalAgentStatus, LocalAgentView,
};
use leptos::server_fn::ServerFn;
use serde_json::{json, Value};

fn sample_settings() -> LocalAgentSettings {
    LocalAgentSettings {
        selected: ChatBackend::LocalAgent("opencode".into()),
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
                id: "c-1".into(),
                name: "Mine".into(),
                kind: LocalAgentKind::Custom,
                command: "/tmp/my-agent".into(),
                args: vec![],
                env_names: vec!["API_KEY".into()],
                status: LocalAgentStatus::NotFound { install_hint: None, install_command: None },
            },
        ],
        shell_env_error: Some("could not read shell".into()),
        selection_explicit: false,
    }
}

struct SettingsHost {
    settings: LocalAgentSettings,
    updates: Arc<Mutex<Vec<LocalAgentSettingsUpdate>>>,
    checks: Arc<Mutex<Vec<(String, bool)>>>,
    auths: Arc<Mutex<Vec<(String, String)>>>,
    update_error: Option<String>,
}

impl SettingsHost {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            settings: sample_settings(),
            updates: Arc::new(Mutex::new(Vec::new())),
            checks: Arc::new(Mutex::new(Vec::new())),
            auths: Arc::new(Mutex::new(Vec::new())),
            update_error: None,
        })
    }

    fn failing(message: &str) -> Arc<Self> {
        Arc::new(Self {
            settings: sample_settings(),
            updates: Arc::new(Mutex::new(Vec::new())),
            checks: Arc::new(Mutex::new(Vec::new())),
            auths: Arc::new(Mutex::new(Vec::new())),
            update_error: Some(message.to_string()),
        })
    }

    fn checks(&self) -> Vec<(String, bool)> {
        self.checks.lock().expect("checks lock").clone()
    }

    fn auths(&self) -> Vec<(String, String)> {
        self.auths.lock().expect("auths lock").clone()
    }

    fn updates(&self) -> Vec<LocalAgentSettingsUpdate> {
        self.updates.lock().expect("updates lock").clone()
    }
}

#[async_trait::async_trait]
impl LocalAgentHost for SettingsHost {
    fn resolve_chat_binding(&self, _token: &str) -> Option<String> {
        None
    }

    async fn run_turn(
        &self,
        _turn: LocalAgentTurn,
    ) -> Result<LocalAgentTurnResult, LocalAgentFailure> {
        Err(LocalAgentFailure {
            kind: kyomi_types::local_agent::LocalAgentErrorKind::NotConfigured,
            message: "this test host runs no turns".into(),
            agent_name: String::new(),
            thinking_events: Vec::new(),
        })
    }

    fn selected_backend(&self) -> ChatBackend {
        self.settings.selected.clone()
    }

    async fn settings(&self) -> kyomi_core::Result<LocalAgentSettings> {
        Ok(self.settings.clone())
    }

    async fn update_settings(&self, update: LocalAgentSettingsUpdate) -> kyomi_core::Result<()> {
        self.updates.lock().expect("updates lock").push(update);
        match &self.update_error {
            Some(message) => Err(kyomi_core::Error::BadRequest(message.clone())),
            None => Ok(()),
        }
    }

    async fn check_agent(
        &self,
        agent_id: &str,
        recapture_env: bool,
    ) -> kyomi_core::Result<LocalAgentCheckResult> {
        self.checks
            .lock()
            .expect("checks lock")
            .push((agent_id.to_string(), recapture_env));
        let stage = |stage, status| LocalAgentCheckStageResult {
            stage,
            status,
            message: None,
            install_hint: None,
            install_command: None,
            stderr_tail: None,
            node_missing: false,
            auth_methods: Vec::new(),
            network_unreachable: false,
        };
        Ok(LocalAgentCheckResult {
            agent_id: agent_id.to_string(),
            agent_name: "Checked agent".to_string(),
            passed: true,
            stages: vec![
                stage(LocalAgentCheckStage::Found, LocalAgentCheckStageStatus::Passed),
                stage(LocalAgentCheckStage::Starts, LocalAgentCheckStageStatus::Passed),
                stage(LocalAgentCheckStage::Protocol, LocalAgentCheckStageStatus::Passed),
                stage(LocalAgentCheckStage::SignedIn, LocalAgentCheckStageStatus::Passed),
            ],
        })
    }

    async fn authenticate_agent(
        &self,
        agent_id: &str,
        method_id: &str,
    ) -> kyomi_core::Result<()> {
        self.auths
            .lock()
            .expect("auths lock")
            .push((agent_id.to_string(), method_id.to_string()));
        Ok(())
    }

    async fn release(
        &self,
        session_id: &str,
        _expected: &kyomi_auth::chat_service::SessionIdentity,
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
        _expected: &kyomi_auth::chat_service::SessionIdentity,
    ) -> kyomi_core::Result<()> {
        Ok(())
    }

    async fn authenticate(
        &self,
        _session_id: &str,
        _expected: &kyomi_auth::chat_service::SessionIdentity,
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
        Err(kyomi_core::Error::NotFound("not found".into()))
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

async fn context(suffix: &str, host: Option<Arc<SettingsHost>>) -> Option<AuthContext> {
    let host = host.map(|host| host as Arc<dyn LocalAgentHost>);
    setup_auth_context_with_local_agents("Settings Test User", "agentsettings", suffix, host).await
}

fn client() -> reqwest::Client {
    reqwest::Client::new()
}

async fn get_settings(ctx: &AuthContext) -> reqwest::Response {
    client()
        .post(server_fn_url::<kyomi_ui::server_fns::local_agents::GetLocalAgentSettings>(
            &ctx.base_url,
        ))
        .header("origin", "http://localhost:5173")
        .header("cookie", format!("access_token={}", ctx.access_token))
        .send()
        .await
        .expect("get_local_agent_settings request")
}

async fn call_json<T: ServerFn>(ctx: &AuthContext, body: &Value) -> reqwest::Response {
    client()
        .post(server_fn_url::<T>(&ctx.base_url))
        .header("origin", "http://localhost:5173")
        .header("cookie", format!("access_token={}", ctx.access_token))
        .json(body)
        .send()
        .await
        .expect("JSON server function request")
}

async fn member_context(ctx: &AuthContext, suffix: &str) -> kyomi_test_harness::AuthContext {
    let member_email = format!("agentsettings-member-{suffix}@example.invalid");
    let member = kyomi_auth::user_service::create_user(
        &ctx.db,
        &member_email,
        Some("Member"),
        true,
    )
    .await
    .expect("create member");
    kyomi_auth::workspace_service::create_workspace_user(
        &ctx.db,
        &ctx.workspace_id,
        &member.user_id,
        "workspace_user",
    )
    .await
    .expect("add member");
    let claims = HashMap::from([
        ("workspace_id".to_string(), json!(ctx.workspace_id)),
        ("email".to_string(), json!(member_email)),
    ]);
    let access_token =
        kyomi_auth::jwt::create_access_token_str(&member.user_id, &ctx.jwt_secret, 60, claims)
            .expect("member token");
    kyomi_test_harness::AuthContext {
        base_url: ctx.base_url.clone(),
        access_token,
        user_id: member.user_id,
        workspace_id: ctx.workspace_id.clone(),
        db: ctx.db.clone(),
        kv: ctx.kv.clone(),
        encryption_key: ctx.encryption_key.clone(),
        jwt_secret: ctx.jwt_secret.clone(),
        ws_manager: ctx.ws_manager.clone(),
    }
}

async fn cleanup(ctx: &AuthContext, suffix: &str) {
    cleanup_test_user(&ctx.db, &format!("agentsettings-test-{suffix}@contract-test.local"))
        .await;
    cleanup_test_user(&ctx.db, &format!("agentsettings-member-{suffix}@example.invalid")).await;
}

#[tokio::test]
async fn a_server_build_has_no_settings_and_refuses_changes_as_unavailable() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let Some(ctx) = context(&suffix, None).await else {
        return;
    };

    let response = get_settings(&ctx).await;
    assert!(
        response.status().is_success(),
        "get_local_agent_settings should answer Ok(None), got {}: {}",
        response.status(),
        response.text().await.unwrap_or_default()
    );
    assert_eq!(
        response.json::<Value>().await.expect("settings JSON"),
        Value::Null,
        "no host means no settings card data"
    );

    let select = call_json::<kyomi_ui::server_fns::local_agents::SelectChatBackend>(
        &ctx,
        &json!({"backend": {"local_agent": "opencode"}}),
    )
    .await;
    assert!(!select.status().is_success());
    let body = select.text().await.expect("select error body");
    assert!(body.contains("Local agents are unavailable in this build"), "{body}");

    let save = call_json::<kyomi_ui::server_fns::local_agents::SaveCustomAgent>(
        &ctx,
        &json!({"input": {
            "name": "Mine",
            "command": "my-agent",
            "args": ["--acp"],
            "env": [["API_KEY", {"set": "secret"}]]
        }}),
    )
    .await;
    assert!(!save.status().is_success());
    let body = save.text().await.expect("save error body");
    assert!(body.contains("Local agents are unavailable in this build"), "{body}");

    let delete = call_json::<kyomi_ui::server_fns::local_agents::DeleteCustomAgent>(
        &ctx,
        &json!({"id": "c-1"}),
    )
    .await;
    assert!(!delete.status().is_success());
    let body = delete.text().await.expect("delete error body");
    assert!(body.contains("Local agents are unavailable in this build"), "{body}");

    let check = call_json::<kyomi_ui::server_fns::local_agents::CheckLocalAgent>(
        &ctx,
        &json!({"agent_id": "opencode"}),
    )
    .await;
    assert!(!check.status().is_success());
    let body = check.text().await.expect("check error body");
    assert!(body.contains("Local agents are unavailable in this build"), "{body}");

    let auth = call_json::<kyomi_ui::server_fns::local_agents::AuthenticateLocalAgentCheck>(
        &ctx,
        &json!({"agent_id": "opencode", "method_id": "test-login"}),
    )
    .await;
    assert!(!auth.status().is_success());
    let body = auth.text().await.expect("auth error body");
    assert!(body.contains("Local agents are unavailable in this build"), "{body}");

    cleanup(&ctx, &suffix).await;
}

#[tokio::test]
async fn settings_functions_require_manage_ai_config() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let Some(owner) = context(&suffix, Some(SettingsHost::new())).await else {
        return;
    };
    let member = member_context(&owner, &suffix).await;

    let response = get_settings(&member).await;
    assert!(!response.status().is_success());
    let body = response.text().await.expect("member get body");
    assert!(body.contains("Workspace admin access required"), "{body}");

    let select = call_json::<kyomi_ui::server_fns::local_agents::SelectChatBackend>(
        &member,
        &json!({"backend": "kyomi"}),
    )
    .await;
    assert!(!select.status().is_success());
    let body = select.text().await.expect("member select body");
    assert!(body.contains("Workspace admin access required"), "{body}");

    let save = call_json::<kyomi_ui::server_fns::local_agents::SaveCustomAgent>(
        &member,
        &json!({"input": {"name": "Mine", "command": "my-agent", "args": [], "env": []}}),
    )
    .await;
    assert!(!save.status().is_success());
    let body = save.text().await.expect("member save body");
    assert!(body.contains("Workspace admin access required"), "{body}");

    let delete = call_json::<kyomi_ui::server_fns::local_agents::DeleteCustomAgent>(
        &member,
        &json!({"id": "c-1"}),
    )
    .await;
    assert!(!delete.status().is_success());
    let body = delete.text().await.expect("member delete body");
    assert!(body.contains("Workspace admin access required"), "{body}");

    let check = call_json::<kyomi_ui::server_fns::local_agents::CheckLocalAgent>(
        &member,
        &json!({"agent_id": "opencode"}),
    )
    .await;
    assert!(!check.status().is_success());
    let body = check.text().await.expect("member check body");
    assert!(body.contains("Workspace admin access required"), "{body}");

    let auth = call_json::<kyomi_ui::server_fns::local_agents::AuthenticateLocalAgentCheck>(
        &member,
        &json!({"agent_id": "opencode", "method_id": "test-login"}),
    )
    .await;
    assert!(!auth.status().is_success());
    let body = auth.text().await.expect("member auth body");
    assert!(body.contains("Workspace admin access required"), "{body}");

    cleanup(&owner, &suffix).await;
}

#[tokio::test]
async fn an_admin_reads_settings_and_each_mutation_reaches_the_host_unchanged() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let host = SettingsHost::new();
    let Some(ctx) = context(&suffix, Some(host.clone())).await else {
        return;
    };

    let response = get_settings(&ctx).await;
    assert!(
        response.status().is_success(),
        "{}",
        response.text().await.unwrap_or_default()
    );
    let returned: LocalAgentSettings = response.json().await.expect("settings JSON");
    assert_eq!(returned, sample_settings());
    assert!(host.updates().is_empty(), "reading settings never mutates");

    let select = call_json::<kyomi_ui::server_fns::local_agents::SelectChatBackend>(
        &ctx,
        &json!({"backend": {"local_agent": "c-1"}}),
    )
    .await;
    assert!(select.status().is_success(), "{}", select.text().await.unwrap_or_default());

    let select_kyomi = call_json::<kyomi_ui::server_fns::local_agents::SelectChatBackend>(
        &ctx,
        &json!({"backend": "kyomi"}),
    )
    .await;
    assert!(
        select_kyomi.status().is_success(),
        "{}",
        select_kyomi.text().await.unwrap_or_default()
    );

    let input = CustomAgentInput {
        id: None,
        name: "Mine".into(),
        command: "my-agent".into(),
        args: vec!["--acp".into()],
        env: vec![
            ("API_KEY".into(), EnvValueInput::Set("sk-secret".into())),
            ("MODE".into(), EnvValueInput::Unchanged),
        ],
    };
    let save = call_json::<kyomi_ui::server_fns::local_agents::SaveCustomAgent>(
        &ctx,
        &json!({"input": input}),
    )
    .await;
    assert!(save.status().is_success(), "{}", save.text().await.unwrap_or_default());

    let delete = call_json::<kyomi_ui::server_fns::local_agents::DeleteCustomAgent>(
        &ctx,
        &json!({"id": "c-1"}),
    )
    .await;
    assert!(delete.status().is_success(), "{}", delete.text().await.unwrap_or_default());

    let check = call_json::<kyomi_ui::server_fns::local_agents::CheckLocalAgent>(
        &ctx,
        &json!({"agent_id": "opencode"}),
    )
    .await;
    assert!(check.status().is_success(), "{}", check.text().await.unwrap_or_default());
    let checked: LocalAgentCheckResult = check.json().await.expect("check JSON");
    assert!(checked.passed);
    assert_eq!(checked.agent_id, "opencode");
    assert_eq!(checked.stages.len(), 4);

    let auth = call_json::<kyomi_ui::server_fns::local_agents::AuthenticateLocalAgentCheck>(
        &ctx,
        &json!({"agent_id": "opencode", "method_id": "test-login"}),
    )
    .await;
    assert!(auth.status().is_success(), "{}", auth.text().await.unwrap_or_default());
    assert_eq!(host.checks(), vec![("opencode".to_string(), true)]);
    assert_eq!(
        host.auths(),
        vec![("opencode".to_string(), "test-login".to_string())]
    );

    assert_eq!(
        host.updates(),
        vec![
            LocalAgentSettingsUpdate::Select(ChatBackend::LocalAgent("c-1".into())),
            LocalAgentSettingsUpdate::Select(ChatBackend::Kyomi),
            LocalAgentSettingsUpdate::SaveCustomAgent(input),
            LocalAgentSettingsUpdate::DeleteCustomAgent("c-1".into()),
        ]
    );

    cleanup(&ctx, &suffix).await;
}

#[tokio::test]
async fn host_errors_reach_the_caller_as_messages() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let host = SettingsHost::failing("invalid environment variable name");
    let Some(ctx) = context(&suffix, Some(host)).await else {
        return;
    };

    let save = call_json::<kyomi_ui::server_fns::local_agents::SaveCustomAgent>(
        &ctx,
        &json!({"input": {"name": "Mine", "command": "my-agent", "args": [], "env": []}}),
    )
    .await;
    assert!(!save.status().is_success());
    let body = save.text().await.expect("save error body");
    assert!(body.contains("invalid environment variable name"), "{body}");

    let select = call_json::<kyomi_ui::server_fns::local_agents::SelectChatBackend>(
        &ctx,
        &json!({"backend": {"local_agent": "claude-code"}}),
    )
    .await;
    assert!(!select.status().is_success());
    let body = select.text().await.expect("select error body");
    assert!(body.contains("invalid environment variable name"), "{body}");

    cleanup(&ctx, &suffix).await;
}
