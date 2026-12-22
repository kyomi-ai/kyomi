// SPDX-License-Identifier: AGPL-3.0-or-later

//! Contract tests for the desktop guided-setup checklist and redirect state
//! (KYO-1029), plus the hosted/self-hosted absence of both.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use kyomi_agent::local_agent::{
    LocalAgentFailure, LocalAgentHost, LocalAgentTurn, LocalAgentTurnResult,
};
use kyomi_test_harness::{
    cleanup_test_user, server_fn_url, setup_auth_context, setup_auth_context_with,
    setup_personal_server, TestServer,
};
use kyomi_types::local_agent::{
    ChatBackend, LocalAgentCheckResult, LocalAgentCheckStage,
    LocalAgentCheckStageResult, LocalAgentCheckStageStatus, LocalAgentKind, LocalAgentSettings,
    LocalAgentSettingsUpdate, LocalAgentStatus, LocalAgentView,
};
use kyomi_ui::server_fns::setup::SetupChecklist;
use leptos::server_fn::ServerFn;
use serde_json::Value;

fn client() -> reqwest::Client {
    reqwest::Client::new()
}

async fn post_empty(request: reqwest::RequestBuilder) -> reqwest::Response {
    request
        .header("origin", "http://localhost:5173")
        .header("content-type", "application/x-www-form-urlencoded")
        .body("")
        .send()
        .await
        .expect("server function request")
}

async fn personal_call<T: ServerFn>(server: &TestServer) -> reqwest::Response {
    post_empty(client().post(server_fn_url::<T>(&server.base_url))).await
}

async fn personal_json<T: ServerFn>(server: &TestServer) -> Value {
    let response = personal_call::<T>(server).await;
    assert!(
        response.status().is_success(),
        "{}: {}",
        std::any::type_name::<T>(),
        response.text().await.unwrap_or_default()
    );
    response.json().await.expect("JSON response")
}

async fn hosted_call<T: ServerFn>(
    base_url: &str,
    access_token: &str,
) -> reqwest::Response {
    post_empty(
        client()
            .post(server_fn_url::<T>(base_url))
            .header("cookie", format!("access_token={access_token}")),
    )
    .await
}

#[tokio::test]
async fn personal_setup_redirects_until_completed_or_dismissed_and_survives_reload() {
    let server = setup_personal_server(None).await;

    let checklist: SetupChecklist = serde_json::from_value(
        personal_json::<kyomi_ui::server_fns::setup::GetSetupChecklist>(&server).await,
    )
    .expect("setup checklist");
    assert!(checklist.personal_mode);
    assert!(!checklist.chat_agent_done);
    assert!(!checklist.data_done);
    assert!(!checklist.try_it_done);
    assert!(!checklist.completed);
    assert!(!checklist.dismissed);

    assert_eq!(
        personal_json::<kyomi_ui::server_fns::home::GetLandingConfig>(&server).await["setup_required"],
        true
    );
    assert_eq!(
        personal_json::<kyomi_ui::server_fns::sidebar::GetSidebarUser>(&server).await
            ["show_setup_entry"],
        true
    );

    // Item status is derived from real state: an active datasource marks Data done.
    let db = server.db.as_ref().expect("personal server has a db");
    let encryption_key = server.encryption_key.clone().expect("personal encryption key");
    kyomi_auth::datasource_service::create_datasource(
        db,
        kyomi_auth::datasource_service::CreateDatasourceParams {
            workspace_id: "workspace-local",
            name: "Proof Data",
            slug: Some("proof-data"),
            ds_type: "postgres",
            connection_config: serde_json::json!({
                "host": "localhost",
                "port": 5432,
                "database": "proof"
            }),
            connection_type: None,
            encryption_key: encryption_key.as_ref(),
            deployment: kyomi_core::datasource_registry::Deployment::SelfHosted,
        },
    )
    .await
    .expect("create proof datasource");
    let with_data: SetupChecklist = serde_json::from_value(
        personal_json::<kyomi_ui::server_fns::setup::GetSetupChecklist>(&server).await,
    )
    .expect("checklist with data");
    assert!(with_data.data_done);

    // Skip for now: stays reachable, destination no longer redirects.
    personal_json::<kyomi_ui::server_fns::setup::DismissSetup>(&server).await;
    let dismissed: SetupChecklist = serde_json::from_value(
        personal_json::<kyomi_ui::server_fns::setup::GetSetupChecklist>(&server).await,
    )
    .expect("dismissed checklist");
    assert!(dismissed.dismissed);
    assert!(!dismissed.completed);
    assert_eq!(
        personal_json::<kyomi_ui::server_fns::home::GetLandingConfig>(&server).await["setup_required"],
        false
    );
    assert_eq!(
        personal_json::<kyomi_ui::server_fns::sidebar::GetSidebarUser>(&server).await
            ["show_setup_entry"],
        false
    );

    // A completed checklist also stops redirecting even if dismissal is cleared.
    kyomi_auth::workspace_service::update_workspace_setup_state(db, "workspace-local", |_state| {
        kyomi_core::models::WorkspaceSetupState {
            completed: true,
            dismissed: false,
        }
    })
    .await
    .expect("mark setup completed");
    let completed: SetupChecklist = serde_json::from_value(
        personal_json::<kyomi_ui::server_fns::setup::GetSetupChecklist>(&server).await,
    )
    .expect("completed checklist");
    assert!(completed.completed);
    assert!(completed.try_it_done);
    assert_eq!(
        personal_json::<kyomi_ui::server_fns::home::GetLandingConfig>(&server).await["setup_required"],
        false
    );
    assert_eq!(
        personal_json::<kyomi_ui::server_fns::sidebar::GetSidebarUser>(&server).await
            ["show_setup_entry"],
        false
    );
}

#[tokio::test]
async fn hosted_build_has_no_setup_redirect_and_no_agent_checklist() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let Some(ctx) = setup_auth_context("Setup Hosted Test", "setuphosted", &suffix).await else {
        return;
    };

    let response = hosted_call::<kyomi_ui::server_fns::setup::GetSetupChecklist>(
        &ctx.base_url,
        &ctx.access_token,
    )
    .await;
    assert!(
        response.status().is_success(),
        "{}",
        response.text().await.unwrap_or_default()
    );
    let checklist: SetupChecklist = response.json().await.expect("setup checklist");
    assert!(!checklist.personal_mode);
    assert!(!checklist.chat_agent_done);
    assert!(!checklist.completed && !checklist.dismissed);

    let landing = hosted_call::<kyomi_ui::server_fns::home::GetLandingConfig>(
        &ctx.base_url,
        &ctx.access_token,
    )
    .await;
    assert!(landing.status().is_success());
    let landing: Value = landing.json().await.expect("landing config");
    assert_eq!(landing["is_personal_mode"], false);
    assert_eq!(landing["setup_required"], false);

    let sidebar = hosted_call::<kyomi_ui::server_fns::sidebar::GetSidebarUser>(
        &ctx.base_url,
        &ctx.access_token,
    )
    .await;
    assert!(sidebar.status().is_success());
    let sidebar: Value = sidebar.json().await.expect("sidebar user");
    assert_eq!(sidebar["is_personal_mode"], false);
    assert_eq!(sidebar["show_setup_entry"], false);

    cleanup_test_user(&ctx.db, &format!("setuphosted-test-{suffix}@contract-test.local")).await;
}

struct ChecklistHost {
    pass: AtomicBool,
    fail_settings: AtomicBool,
    fail_check: AtomicBool,
    checks: std::sync::Mutex<Vec<(String, bool)>>,
}

impl ChecklistHost {
    fn new(pass: bool) -> Arc<Self> {
        Arc::new(Self {
            pass: AtomicBool::new(pass),
            fail_settings: AtomicBool::new(false),
            fail_check: AtomicBool::new(false),
            checks: std::sync::Mutex::new(Vec::new()),
        })
    }

    fn set_pass(&self, pass: bool) {
        self.pass.store(pass, Ordering::SeqCst);
    }

    fn set_fail_settings(&self, fail: bool) {
        self.fail_settings.store(fail, Ordering::SeqCst);
    }

    fn set_fail_check(&self, fail: bool) {
        self.fail_check.store(fail, Ordering::SeqCst);
    }

    fn checks(&self) -> Vec<(String, bool)> {
        self.checks.lock().expect("checks lock").clone()
    }
}

#[async_trait::async_trait]
impl LocalAgentHost for ChecklistHost {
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
        ChatBackend::LocalAgent("claude-code".into())
    }

    async fn settings(&self) -> kyomi_core::Result<LocalAgentSettings> {
        if self.fail_settings.load(Ordering::SeqCst) {
            return Err(kyomi_core::Error::ServiceUnavailable(
                "unreadable agents config".into(),
            ));
        }
        Ok(LocalAgentSettings {
            selected: ChatBackend::LocalAgent("claude-code".into()),
            agents: vec![LocalAgentView {
                id: "claude-code".into(),
                name: "Claude Code".into(),
                kind: LocalAgentKind::Preset,
                command: "claude-agent-acp".into(),
                args: Vec::new(),
                env_names: Vec::new(),
                status: LocalAgentStatus::Installed {
                    path: "/opt/homebrew/bin/claude-agent-acp".into(),
                },
            }],
            shell_env_error: None,
            selection_explicit: false,
        })
    }

    async fn update_settings(&self, _update: LocalAgentSettingsUpdate) -> kyomi_core::Result<()> {
        Ok(())
    }

    async fn check_agent(
        &self,
        agent_id: &str,
        recapture_env: bool,
    ) -> kyomi_core::Result<LocalAgentCheckResult> {
        if self.fail_check.load(Ordering::SeqCst) {
            return Err(kyomi_core::Error::ServiceUnavailable(
                "agent did not run".into(),
            ));
        }
        self.checks
            .lock()
            .expect("checks lock")
            .push((agent_id.to_string(), recapture_env));
        let passed = self.pass.load(Ordering::SeqCst);
        let stage_status = if passed {
            LocalAgentCheckStageStatus::Passed
        } else {
            LocalAgentCheckStageStatus::Failed
        };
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
            agent_name: "Claude Code".into(),
            passed,
            stages: vec![
                stage(LocalAgentCheckStage::Found, LocalAgentCheckStageStatus::Passed),
                stage(LocalAgentCheckStage::Starts, LocalAgentCheckStageStatus::Passed),
                stage(LocalAgentCheckStage::Protocol, LocalAgentCheckStageStatus::Passed),
                stage(LocalAgentCheckStage::SignedIn, stage_status),
            ],
        })
    }

    async fn authenticate_agent(
        &self,
        _agent_id: &str,
        _method_id: &str,
    ) -> kyomi_core::Result<()> {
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
        Ok(())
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
async fn personal_checklist_stays_loadable_when_agent_settings_or_check_fail() {
    let host = ChecklistHost::new(false);
    host.set_fail_settings(true);
    let server = setup_personal_server(Some(host.clone())).await;

    let checklist: SetupChecklist = serde_json::from_value(
        personal_json::<kyomi_ui::server_fns::setup::GetSetupChecklist>(&server).await,
    )
    .expect("unreadable settings must not block the checklist");
    assert!(checklist.personal_mode);
    assert!(!checklist.chat_agent_done);

    host.set_fail_settings(false);
    host.set_fail_check(true);
    let checklist: SetupChecklist = serde_json::from_value(
        personal_json::<kyomi_ui::server_fns::setup::GetSetupChecklist>(&server).await,
    )
    .expect("a failed agent check must not block the checklist");
    assert!(!checklist.chat_agent_done);
    assert!(!checklist.dismissed);
}

#[tokio::test]
async fn personal_checklist_derives_chat_agent_done_from_the_host_check() {
    let host = ChecklistHost::new(false);
    let server = setup_personal_server(Some(host.clone())).await;

    let before: SetupChecklist = serde_json::from_value(
        personal_json::<kyomi_ui::server_fns::setup::GetSetupChecklist>(&server).await,
    )
    .expect("checklist");
    assert!(before.personal_mode);
    assert!(!before.chat_agent_done, "failing host check is not done");
    assert_eq!(
        host.checks(),
        vec![("claude-code".to_string(), false)],
        "the checklist asks the selected agent's host check without recapturing"
    );

    host.set_pass(true);
    let after: SetupChecklist = serde_json::from_value(
        personal_json::<kyomi_ui::server_fns::setup::GetSetupChecklist>(&server).await,
    )
    .expect("checklist");
    assert!(after.chat_agent_done, "passing host check marks Chat agent done");
}

#[tokio::test]
async fn self_hosted_build_has_no_setup_redirect_and_no_agent_checklist() {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let Some(ctx) = setup_auth_context_with(
        "Setup SelfHosted Test",
        "setupselfhosted",
        &suffix,
        &|config| {
            config.mode = kyomi_core::config::KyomiMode::SelfHosted;
            config.self_hosted = true;
        },
        None,
    )
    .await
    else {
        return;
    };
    let checklist: SetupChecklist = hosted_call::<kyomi_ui::server_fns::setup::GetSetupChecklist>(
        &ctx.base_url,
        &ctx.access_token,
    )
    .await
    .json()
    .await
    .expect("setup checklist");
    assert!(!checklist.personal_mode);
    assert!(!checklist.chat_agent_done);
    let landing = hosted_call::<kyomi_ui::server_fns::home::GetLandingConfig>(
        &ctx.base_url,
        &ctx.access_token,
    )
    .await;
    let landing: Value = landing.json().await.expect("landing config");
    assert_eq!(landing["is_personal_mode"], false);
    assert_eq!(landing["setup_required"], false);
    cleanup_test_user(
        &ctx.db,
        &format!("setupselfhosted-test-{suffix}@contract-test.local"),
    )
    .await;
}
