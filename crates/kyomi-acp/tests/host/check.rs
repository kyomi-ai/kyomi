// SPDX-License-Identifier: AGPL-3.0-or-later

//! Guided-setup "Check" and sign-in method tests for `AcpLocalAgentHost`
//! (KYO-1029): staged results, install/update commands, Node detection,
//! sign-in methods, shell re-capture, scratch cleanup and server refusal of
//! uninstalled selections.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::host_support::{HostFixture, alive, wait_until};
use kyomi_acp::config::{CustomAgentInput, EnvValueInput};
use kyomi_acp::env::UserEnv;
use kyomi_agent::local_agent::LocalAgentHost;
use kyomi_types::local_agent::{
    AuthMethodKind, LocalAgentCheckStage, LocalAgentCheckStageStatus,
};

fn write_exec(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("parent dir");
    }
    std::fs::write(path, body).expect("write executable");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
}

fn fake_shell(root: &Path, vars: &[(&str, &str)]) -> PathBuf {
    let path = root.join("fake-login-shell");
    let mut script = String::from("#!/bin/sh\nprintf '%s\\0'");
    for (name, value) in vars {
        script.push_str(&format!(" '{name}={value}'"));
    }
    script.push('\n');
    write_exec(&path, &script);
    path
}

fn assert_no_check_scratch(fixture: &HostFixture) {
    let root = fixture.work_root();
    let leftovers: Vec<String> = std::fs::read_dir(&root)
        .expect("work root")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("check-"))
        .collect();
    assert!(leftovers.is_empty(), "scratch directories left behind: {leftovers:?}");
}

#[tokio::test]
async fn missing_preset_reports_found_with_install_command_and_no_scratch() {
    let temp = tempfile::tempdir().expect("tempdir");
    let bin = temp.path().join("bin");
    std::fs::create_dir_all(&bin).expect("bin");
    let shell = fake_shell(
        temp.path(),
        &[
            ("PATH", bin.to_str().expect("utf8 path")),
            ("HOME", temp.path().to_str().expect("utf8 path")),
        ],
    );
    let fixture = HostFixture::new_with_env(UserEnv::from_pairs([
        ("SHELL", shell.to_string_lossy().into_owned()),
        ("HOME", temp.path().to_string_lossy().into_owned()),
        ("PATH", "/nonexistent".to_string()),
    ]))
    .await;

    let result = fixture
        .host
        .check_agent("claude-code", true)
        .await
        .expect("check runs");
    assert!(!result.passed);
    assert_eq!(result.stages.len(), 4);
    let found = &result.stages[0];
    assert_eq!(found.stage, LocalAgentCheckStage::Found);
    assert_eq!(found.status, LocalAgentCheckStageStatus::Failed);
    assert_eq!(
        found.install_command.as_deref(),
        Some("npm i -g @agentclientprotocol/claude-agent-acp")
    );
    assert!(found.install_hint.is_some());
    for stage in &result.stages[1..] {
        assert_eq!(stage.status, LocalAgentCheckStageStatus::NotReached);
    }
    assert_no_check_scratch(&fixture);
}

#[tokio::test]
async fn check_against_a_known_custom_agent_passes_and_stops_its_process() {
    let fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent("Test Agent", serde_json::json!([]), &[]);
    let result = fixture
        .host
        .check_agent(&agent_id, true)
        .await
        .expect("check runs");
    assert!(result.passed, "{result:?}");
    assert_eq!(
        result.stages.iter().map(|s| (s.stage, s.status)).collect::<Vec<_>>(),
        vec![
            (LocalAgentCheckStage::Found, LocalAgentCheckStageStatus::Passed),
            (LocalAgentCheckStage::Starts, LocalAgentCheckStageStatus::Passed),
            (LocalAgentCheckStage::Protocol, LocalAgentCheckStageStatus::Passed),
            (LocalAgentCheckStage::SignedIn, LocalAgentCheckStageStatus::Passed),
        ]
    );
    let pid = fixture.wait_startups(1).await[0];
    wait_until("the check process to be gone", || !alive(pid)).await;
    assert_no_check_scratch(&fixture);
}

#[tokio::test]
async fn check_again_recaptures_the_login_shell_to_see_a_fresh_install() {
    let temp = tempfile::tempdir().expect("tempdir");
    let bin = temp.path().join("bin");
    std::fs::create_dir_all(&bin).expect("bin");
    let shell = fake_shell(
        temp.path(),
        &[
            ("PATH", bin.to_str().expect("utf8 path")),
            ("HOME", temp.path().to_str().expect("utf8 path")),
        ],
    );
    let fixture = HostFixture::new_with_env(UserEnv::from_pairs([
        ("SHELL", shell.to_string_lossy().into_owned()),
        ("HOME", temp.path().to_string_lossy().into_owned()),
        ("PATH", "/nonexistent".to_string()),
    ]))
    .await;
    let agent_id = fixture
        .config
        .add_custom(CustomAgentInput {
            id: None,
            name: "Fresh Agent".into(),
            command: "fresh-agent".into(),
            args: Vec::new(),
            env: vec![
                (
                    "ACP_TEST_RECORD_DIR".to_string(),
                    EnvValueInput::Set(fixture.record_dir.to_string_lossy().into_owned()),
                ),
                (
                    "ACP_TEST_SCRIPT".to_string(),
                    EnvValueInput::Set("[]".to_string()),
                ),
            ],
        })
        .expect("add custom agent");

    // First check without re-capturing: the cached shell environment has no
    // fresh-agent yet.
    let first = fixture
        .host
        .check_agent(&agent_id, false)
        .await
        .expect("first check");
    assert!(!first.passed);
    assert_eq!(first.stages[0].status, LocalAgentCheckStageStatus::Failed);

    // Install it after launch; "Check again" (recapture_env = true) sees it.
    std::os::unix::fs::symlink(
        env!("CARGO_BIN_EXE_acp_test_agent"),
        bin.join("fresh-agent"),
    )
    .expect("symlink agent");
    let second = fixture
        .host
        .check_agent(&agent_id, true)
        .await
        .expect("second check");
    assert!(second.passed, "{second:?}");
    assert_no_check_scratch(&fixture);
}

#[tokio::test]
async fn check_names_missing_node_for_a_preset_script() {
    let temp = tempfile::tempdir().expect("tempdir");
    let bin = temp.path().join("bin");
    write_exec(
        &bin.join("claude-agent-acp"),
        "#!/usr/bin/env node\n",
    );
    let shell = fake_shell(
        temp.path(),
        &[
            ("PATH", bin.to_str().expect("utf8 path")),
            ("HOME", temp.path().to_str().expect("utf8 path")),
        ],
    );
    let fixture = HostFixture::new_with_env(UserEnv::from_pairs([
        ("SHELL", shell.to_string_lossy().into_owned()),
        ("HOME", temp.path().to_string_lossy().into_owned()),
        ("PATH", "/nonexistent".to_string()),
    ]))
    .await;

    let result = fixture
        .host
        .check_agent("claude-code", true)
        .await
        .expect("check runs");
    assert!(!result.passed);
    assert_eq!(result.stages[0].status, LocalAgentCheckStageStatus::Passed);
    let starts = &result.stages[1];
    assert_eq!(starts.stage, LocalAgentCheckStage::Starts);
    assert_eq!(starts.status, LocalAgentCheckStageStatus::Failed);
    assert!(starts.node_missing, "{starts:?}");
    assert!(
        starts
            .message
            .as_deref()
            .unwrap_or_default()
            .contains("Node.js is missing"),
        "{starts:?}"
    );
    assert_eq!(
        result.stages[2].status,
        LocalAgentCheckStageStatus::NotReached
    );
    assert_no_check_scratch(&fixture);
}

#[tokio::test]
async fn protocol_mismatch_reports_update_with_install_command() {
    let temp = tempfile::tempdir().expect("tempdir");
    let bin = temp.path().join("bin");
    write_exec(
        &bin.join("claude-agent-acp"),
        &format!(
            "#!/bin/sh\nACP_TEST_PROTOCOL_VERSION=2 exec \"{}\"\n",
            env!("CARGO_BIN_EXE_acp_test_agent")
        ),
    );
    let shell = fake_shell(
        temp.path(),
        &[
            ("PATH", bin.to_str().expect("utf8 path")),
            ("HOME", temp.path().to_str().expect("utf8 path")),
        ],
    );
    let fixture = HostFixture::new_with_env(UserEnv::from_pairs([
        ("SHELL", shell.to_string_lossy().into_owned()),
        ("HOME", temp.path().to_string_lossy().into_owned()),
        ("PATH", "/nonexistent".to_string()),
    ]))
    .await;

    let result = fixture
        .host
        .check_agent("claude-code", true)
        .await
        .expect("check runs");
    assert!(!result.passed);
    assert_eq!(result.stages[0].status, LocalAgentCheckStageStatus::Passed);
    assert_eq!(result.stages[1].status, LocalAgentCheckStageStatus::Passed);
    let protocol = &result.stages[2];
    assert_eq!(protocol.stage, LocalAgentCheckStage::Protocol);
    assert_eq!(protocol.status, LocalAgentCheckStageStatus::Failed);
    assert!(
        protocol
            .message
            .as_deref()
            .unwrap_or_default()
            .contains("Update the agent"),
        "{protocol:?}"
    );
    assert_eq!(
        protocol.install_command.as_deref(),
        Some("npm i -g @agentclientprotocol/claude-agent-acp")
    );
    assert_eq!(
        result.stages[3].status,
        LocalAgentCheckStageStatus::NotReached
    );
    assert_no_check_scratch(&fixture);
}

#[tokio::test]
async fn signed_out_agents_report_their_sign_in_methods() {
    let fixture = HostFixture::new().await;

    // Claude-style: session/new succeeds, auth/status says unauthenticated.
    let status_agent = fixture.add_agent(
        "Signed Out Status",
        serde_json::json!([]),
        &[("ACP_TEST_AUTH_STATUS", "unauthenticated")],
    );
    let result = fixture
        .host
        .check_agent(&status_agent, true)
        .await
        .expect("check runs");
    assert!(!result.passed);
    assert_eq!(result.stages[0].status, LocalAgentCheckStageStatus::Passed);
    assert_eq!(result.stages[1].status, LocalAgentCheckStageStatus::Passed);
    assert_eq!(result.stages[2].status, LocalAgentCheckStageStatus::Passed);
    let signed_in = &result.stages[3];
    assert_eq!(signed_in.stage, LocalAgentCheckStage::SignedIn);
    assert_eq!(signed_in.status, LocalAgentCheckStageStatus::Failed);
    assert_eq!(signed_in.auth_methods.len(), 1, "{signed_in:?}");
    assert_eq!(signed_in.auth_methods[0].id, "test-login");
    assert_eq!(signed_in.auth_methods[0].name, "Test login");
    assert_eq!(signed_in.auth_methods[0].kind, AuthMethodKind::Agent);

    // The agent's own sign-in method can be run without a chat.
    fixture
        .host
        .authenticate_agent(&status_agent, "test-login")
        .await
        .expect("agent sign-in runs");
    let error = fixture
        .host
        .authenticate_agent(&status_agent, "no-such-method")
        .await
        .expect_err("unknown method is refused");
    assert!(error.user_message().contains("does not offer"), "{}", error.user_message());

    // A signed-in agent passes the check.
    let signed_in_agent = fixture.add_agent(
        "Signed In Status",
        serde_json::json!([]),
        &[("ACP_TEST_AUTH_STATUS", "authenticated")],
    );
    let passed = fixture
        .host
        .check_agent(&signed_in_agent, true)
        .await
        .expect("signed-in check runs");
    assert!(passed.passed, "{passed:?}");

    // And an agent that rejects session/new with auth_required shows its methods.
    let required_agent = fixture.add_agent(
        "Auth Required",
        serde_json::json!([]),
        &[("ACP_TEST_AUTH_REQUIRED", "1")],
    );
    let required = fixture
        .host
        .check_agent(&required_agent, true)
        .await
        .expect("auth-required check runs");
    assert!(!required.passed);
    let signed_in = &required.stages[3];
    assert_eq!(signed_in.status, LocalAgentCheckStageStatus::Failed);
    assert_eq!(signed_in.auth_methods.len(), 1, "{signed_in:?}");
    assert_eq!(signed_in.auth_methods[0].id, "test-login");
    assert_no_check_scratch(&fixture);
}

#[tokio::test]
async fn authenticate_spawn_failure_removes_its_scratch_directory() {
    let temp = tempfile::tempdir().expect("tempdir");
    let broken = temp.path().join("broken-agent");
    write_exec(&broken, "#!/definitely/not/a/real/interpreter\n");
    let home = temp.path().to_string_lossy().into_owned();
    let fixture = HostFixture::new_with_env(UserEnv::from_pairs([
        ("PATH", "/usr/bin:/bin"),
        ("HOME", home.as_str()),
    ]))
    .await;
    let agent_id = fixture
        .config
        .add_custom(CustomAgentInput {
            id: None,
            name: "Broken Agent".into(),
            command: broken.to_string_lossy().into_owned(),
            args: Vec::new(),
            env: Vec::new(),
        })
        .expect("add broken agent");
    let error = fixture
        .host
        .authenticate_agent(&agent_id, "test-login")
        .await
        .expect_err("a failed spawn cannot authenticate");
    assert!(error.user_message().contains("Could not start"), "{}", error.user_message());
    assert_no_check_scratch(&fixture);
}

#[tokio::test]
async fn shutdown_cancels_an_in_progress_check_and_removes_its_scratch() {
    let fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Slow Check",
        serde_json::json!([]),
        &[("ACP_TEST_START_DELAY_MS", "5000")],
    );
    let host = fixture.host.clone();
    let check = tokio::spawn(async move { host.check_agent(&agent_id, true).await });
    fixture.wait_startups(1).await;
    fixture.host.shutdown(Duration::from_secs(5)).await;
    let result = check.await.expect("check task join");
    assert!(result.is_err(), "shutdown stops the in-progress Check: {result:?}");
    wait_until("the cancelled Check's scratch directory to be removed", || {
        std::fs::read_dir(fixture.work_root())
            .map(|entries| {
                entries.filter_map(|entry| entry.ok()).all(|entry| {
                    !entry.file_name().to_string_lossy().starts_with("check-")
                })
            })
            .unwrap_or(false)
    })
    .await;
    assert_no_check_scratch(&fixture);
}

async fn preset_check_fixture(
    temp: &tempfile::TempDir,
    agent_env: &str,
    anthropic_base_url: &str,
) -> HostFixture {
    let bin = temp.path().join("bin");
    std::fs::create_dir_all(&bin).expect("bin");
    let records = temp.path().join("records");
    std::fs::create_dir_all(&records).expect("records");
    let wrapper = bin.join("claude-agent-acp");
    write_exec(
        &wrapper,
        &format!(
            "#!/bin/sh\nexport ACP_TEST_SCRIPT='[]'\nexport ACP_TEST_RECORD_DIR='{}'\n{agent_env}\nexec '{}' \"$@\"\n",
            records.to_string_lossy(),
            env!("CARGO_BIN_EXE_acp_test_agent")
        ),
    );
    let home = temp.path().to_string_lossy().into_owned();
    let path = format!("{}:/usr/bin:/bin", bin.to_string_lossy());
    let shell = fake_shell(
        temp.path(),
        &[
            ("PATH", path.as_str()),
            ("HOME", home.as_str()),
            ("ANTHROPIC_BASE_URL", anthropic_base_url),
        ],
    );
    HostFixture::new_with_env(UserEnv::from_pairs([
        ("SHELL", shell.to_string_lossy().into_owned()),
        ("HOME", home),
        ("PATH", "/nonexistent".to_string()),
    ]))
    .await
}

fn closed_local_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")
        .expect("bind closed-port probe");
    let port = listener.local_addr().expect("local addr").port();
    drop(listener);
    port
}

#[tokio::test]
async fn auth_required_still_shows_sign_in_methods_when_the_network_probe_fails() {
    let temp = tempfile::tempdir().expect("tempdir");
    let port = closed_local_port();
    let fixture = preset_check_fixture(
        &temp,
        "export ACP_TEST_AUTH_REQUIRED=1",
        &format!("http://127.0.0.1:{port}"),
    )
    .await;
    let result = fixture
        .host
        .check_agent("claude-code", true)
        .await
        .expect("auth-required check runs");
    assert!(!result.passed);
    let signed_in = &result.stages[3];
    assert_eq!(signed_in.stage, LocalAgentCheckStage::SignedIn);
    assert_eq!(signed_in.status, LocalAgentCheckStageStatus::Failed);
    assert!(!signed_in.network_unreachable, "real AuthRequired wins: {signed_in:?}");
    assert_eq!(signed_in.auth_methods.len(), 1, "{signed_in:?}");
    assert_eq!(signed_in.auth_methods[0].id, "test-login");
    assert_no_check_scratch(&fixture);
}

#[tokio::test]
async fn signed_in_agent_reports_network_unreachable_when_the_probe_endpoint_is_down() {
    let temp = tempfile::tempdir().expect("tempdir");
    let port = closed_local_port();
    let fixture = preset_check_fixture(
        &temp,
        "export ACP_TEST_AUTH_STATUS=authenticated",
        &format!("http://127.0.0.1:{port}"),
    )
    .await;
    let result = fixture
        .host
        .check_agent("claude-code", true)
        .await
        .expect("offline-pin check runs");
    assert!(!result.passed);
    let signed_in = &result.stages[3];
    assert_eq!(signed_in.stage, LocalAgentCheckStage::SignedIn);
    assert_eq!(signed_in.status, LocalAgentCheckStageStatus::Failed);
    assert!(signed_in.network_unreachable, "{signed_in:?}");
    assert!(
        signed_in
            .message
            .as_deref()
            .is_some_and(|message| message.starts_with("Can't reach the network (127.0.0.1)")),
        "{signed_in:?}"
    );
    assert_no_check_scratch(&fixture);
}
