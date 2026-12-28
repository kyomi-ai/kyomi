// SPDX-License-Identifier: AGPL-3.0-or-later

//! `AcpLocalAgentHost` settings and configuration changes over `agents.json`
//! and discovery (KYO-1012, design §3.1–§3.3, §7).
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use kyomi_acp::config::{ConfigStore, CustomAgentInput, EnvValueInput};
use kyomi_acp::env::UserEnv;
use kyomi_acp::process::AgentSpawner;
use kyomi_acp::{AcpLocalAgentHost, HostOptions};
use kyomi_agent::local_agent::LocalAgentHost as _;
use kyomi_auth::websocket::WebSocketManager;
use kyomi_core::DbPool;
use kyomi_types::local_agent::{
    ChatBackend, LocalAgentKind, LocalAgentSettings, LocalAgentSettingsUpdate, LocalAgentStatus,
};

const KEY: [u8; 32] = [7u8; 32];

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    host: AcpLocalAgentHost,
    config: ConfigStore,
    db: DbPool,
    ws_manager: WebSocketManager,
}

impl Fixture {
    async fn new(shell: &Path, snapshot_path: &Path) -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().to_path_buf();
        std::fs::create_dir_all(root.join("work")).expect("work dir");
        let db = kyomi_test_db::test_pool().await;
        let ws_manager = WebSocketManager::new(None, db.clone());
        let user_env = UserEnv::from_pairs([
            ("SHELL", shell.to_string_lossy().into_owned()),
            ("HOME", root.to_string_lossy().into_owned()),
            ("PATH", snapshot_path.to_string_lossy().into_owned()),
        ]);
        let host = build_host(&root, &db, &ws_manager, user_env);
        let config = ConfigStore::new(&root, KEY);
        Self {
            _temp: temp,
            root,
            host,
            config,
            db,
            ws_manager,
        }
    }

    fn installed(&self, name: &str) -> PathBuf {
        let path = self.root.join("bin").join(name);
        make_exec(&path);
        path
    }

    fn input(&self, name: &str, command: &str) -> CustomAgentInput {
        CustomAgentInput {
            id: None,
            name: name.into(),
            command: command.into(),
            args: vec!["--acp".into()],
            env: vec![
                ("API_KEY".into(), EnvValueInput::Set("sk-secret-123".into())),
                ("MODE".into(), EnvValueInput::Set("fast".into())),
            ],
        }
    }
}

fn build_host(
    root: &Path,
    db: &DbPool,
    ws_manager: &WebSocketManager,
    user_env: UserEnv,
) -> AcpLocalAgentHost {
    let spawner = AgentSpawner::start(root.join("work"), root).expect("spawner");
    AcpLocalAgentHost::new(HostOptions {
        data_dir: root.to_path_buf(),
        encryption_key: KEY,
        port: 0,
        db: db.clone(),
        ws_manager: ws_manager.clone(),
        user_env,
        spawner,
        bridge_program: PathBuf::from("kyomi-mcp-bridge"),
        precaptured_env: None,
    })
}

fn make_exec(path: &Path) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("parent dir");
    }
    std::fs::write(path, "#!/bin/sh\nexit 0\n").expect("write executable");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
}

/// A fake login shell that prints the given `NAME=value` pairs as `env -0`
/// output, ignoring its arguments.
fn fake_shell(root: &Path, vars: &[(&str, &str)]) -> PathBuf {
    let path = root.join("fake-login-shell");
    let mut script = String::from("#!/bin/sh\nprintf '%s\\0'");
    for (name, value) in vars {
        script.push_str(&format!(" '{name}={value}'"));
    }
    script.push('\n');
    std::fs::write(&path, script).expect("write fake shell");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    path
}

fn failing_shell(root: &Path) -> PathBuf {
    let path = root.join("failing-login-shell");
    std::fs::write(&path, "#!/bin/sh\nexit 3\n").expect("write failing shell");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    path
}

fn agent<'a>(settings: &'a LocalAgentSettings, id: &str) -> &'a kyomi_types::local_agent::LocalAgentView {
    settings
        .agents
        .iter()
        .find(|agent| agent.id == id)
        .unwrap_or_else(|| panic!("agent {id} missing from {:?}", settings.agents))
}

#[tokio::test]
async fn settings_lists_kyomi_presets_and_custom_agents_with_discovery_status() {
    let probe = tempfile::tempdir().expect("probe");
    let shell = fake_shell(probe.path(), &[]);
    let mut fixture = Fixture::new(&shell, Path::new("/nonexistent")).await;
    // The fake shell prints the bin directory the installed commands live in.
    let bin = fixture.root.join("bin");
    let shell = fake_shell(
        probe.path(),
        &[
            ("PATH", bin.to_str().expect("utf8 path")),
            ("HOME", fixture.root.to_str().expect("utf8 path")),
        ],
    );
    fixture.host = {
        let user_env = UserEnv::from_pairs([
            ("SHELL", shell.to_string_lossy().into_owned()),
            ("HOME", fixture.root.to_string_lossy().into_owned()),
            ("PATH", "/nonexistent".to_string()),
        ]);
        build_host(&fixture.root, &fixture.db, &fixture.ws_manager, user_env)
    };

    let opencode = fixture.installed("opencode");
    let custom_command = fixture.installed("my-agent");
    let custom_id = fixture
        .config
        .add_custom(fixture.input("Mine", "my-agent"))
        .expect("add custom");
    let missing_id = fixture
        .config
        .add_custom(fixture.input("Missing", "not-installed-agent"))
        .expect("add missing custom");

    let settings = fixture.host.settings().await.expect("settings");
    assert_eq!(settings.selected, ChatBackend::Kyomi, "Kyomi is the default");
    assert_eq!(settings.shell_env_error, None);
    assert_eq!(
        settings.agents.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(),
        vec![
            "opencode",
            "claude-code",
            "codex",
            "gemini",
            custom_id.as_str(),
            missing_id.as_str()
        ],
        "presets in table order, then custom agents in file order"
    );

    let opencode_view = agent(&settings, "opencode");
    assert_eq!(opencode_view.kind, LocalAgentKind::Preset);
    assert_eq!(
        opencode_view.status,
        LocalAgentStatus::Installed {
            path: opencode.to_string_lossy().into_owned()
        }
    );
    assert_eq!(opencode_view.args, vec!["acp".to_string()]);

    let claude = agent(&settings, "claude-code");
    assert_eq!(claude.kind, LocalAgentKind::Preset);
    assert_eq!(claude.command, "claude-agent-acp");
    assert!(matches!(
        &claude.status,
        LocalAgentStatus::NotFound { install_hint: Some(hint), install_command: Some(command) }
            if hint.contains("@agentclientprotocol/claude-agent-acp") && hint.contains(command.as_str())
    ));

    let codex = agent(&settings, "codex");
    assert!(matches!(
        &codex.status,
        LocalAgentStatus::NotFound { install_hint: Some(hint), install_command: Some(command) }
            if hint.contains("@agentclientprotocol/codex-acp") && hint.contains(command.as_str())
    ));
    let gemini = agent(&settings, "gemini");
    assert!(matches!(
        &gemini.status,
        LocalAgentStatus::NotFound { install_hint: Some(_), install_command: Some(_) }
    ));

    let custom_view = agent(&settings, &custom_id);
    assert_eq!(custom_view.kind, LocalAgentKind::Custom);
    assert_eq!(custom_view.name, "Mine");
    assert_eq!(custom_view.command, "my-agent");
    assert_eq!(custom_view.args, vec!["--acp".to_string()]);
    assert_eq!(
        custom_view.env_names,
        vec!["API_KEY".to_string(), "MODE".to_string()]
    );
    assert_eq!(
        custom_view.status,
        LocalAgentStatus::Installed {
            path: custom_command.to_string_lossy().into_owned()
        }
    );
    let json = serde_json::to_string(&settings).expect("serialize settings");
    assert!(!json.contains("sk-secret-123"), "{json}");
    assert!(!json.contains("\"fast\""), "{json}");

    let missing_view = agent(&settings, &missing_id);
    assert_eq!(missing_view.kind, LocalAgentKind::Custom);
    assert_eq!(
        missing_view.status,
        LocalAgentStatus::NotFound { install_hint: None, install_command: None }
    );
}

#[tokio::test]
async fn settings_update_selection_and_custom_agents_and_persist() {
    let shell_dir = tempfile::tempdir().expect("shell dir");
    let shell = fake_shell(shell_dir.path(), &[]);
    let fixture = Fixture::new(&shell, Path::new("/nonexistent")).await;
    let bin = fixture.root.join("bin");
    let shell = fake_shell(
        shell_dir.path(),
        &[("PATH", bin.to_str().expect("utf8 path"))],
    );
    let user_env = UserEnv::from_pairs([
        ("SHELL", shell.to_string_lossy().into_owned()),
        ("PATH", "/nonexistent".to_string()),
    ]);
    let host = build_host(&fixture.root, &fixture.db, &fixture.ws_manager, user_env.clone());
    make_exec(&bin.join("opencode"));

    // Selecting a preset persists across a new host over the same data dir.
    host.update_settings(LocalAgentSettingsUpdate::Select(ChatBackend::LocalAgent(
        "opencode".into(),
    )))
    .await
    .expect("select opencode");
    assert_eq!(
        host.settings().await.expect("settings").selected,
        ChatBackend::LocalAgent("opencode".into())
    );
    let restarted = build_host(&fixture.root, &fixture.db, &fixture.ws_manager, user_env);
    assert_eq!(
        restarted.settings().await.expect("settings").selected,
        ChatBackend::LocalAgent("opencode".into()),
        "the selection survives an app restart"
    );
    restarted
        .update_settings(LocalAgentSettingsUpdate::Select(ChatBackend::Kyomi))
        .await
        .expect("select Kyomi again");
    assert_eq!(
        restarted.settings().await.expect("settings").selected,
        ChatBackend::Kyomi
    );

    // Add a custom agent.
    restarted
        .update_settings(LocalAgentSettingsUpdate::SaveCustomAgent(fixture.input(
            "Mine",
            "my-agent",
        )))
        .await
        .expect("add custom agent");
    let settings = restarted.settings().await.expect("settings");
    let custom = settings
        .agents
        .iter()
        .find(|agent| agent.kind == LocalAgentKind::Custom)
        .expect("custom agent listed");
    let id = custom.id.clone();

    // Edit it, leaving the stored API_KEY value unchanged and replacing MODE.
    restarted
        .update_settings(LocalAgentSettingsUpdate::SaveCustomAgent(
            CustomAgentInput {
                id: Some(id.clone()),
                name: "Renamed".into(),
                command: "my-agent".into(),
                args: vec![],
                env: vec![
                    ("API_KEY".into(), EnvValueInput::Unchanged),
                    ("MODE".into(), EnvValueInput::Set("slow".into())),
                ],
            },
        ))
        .await
        .expect("edit custom agent");
    let settings = restarted.settings().await.expect("settings");
    let renamed = agent(&settings, &id);
    assert_eq!(renamed.name, "Renamed");
    assert_eq!(renamed.env_names, vec!["API_KEY".to_string(), "MODE".to_string()]);
    let recipe = fixture.config.recipe(&id).expect("recipe");
    assert_eq!(
        recipe.env,
        vec![
            ("API_KEY".to_string(), "sk-secret-123".to_string()),
            ("MODE".to_string(), "slow".to_string()),
        ]
    );

    // Selecting the custom agent and deleting it returns the selection to Kyomi.
    make_exec(&bin.join("my-agent"));
    restarted
        .update_settings(LocalAgentSettingsUpdate::Select(ChatBackend::LocalAgent(
            id.clone(),
        )))
        .await
        .expect("select custom");
    restarted
        .update_settings(LocalAgentSettingsUpdate::DeleteCustomAgent(id.clone()))
        .await
        .expect("delete custom");
    let settings = restarted.settings().await.expect("settings");
    assert_eq!(settings.selected, ChatBackend::Kyomi);
    assert!(!settings.agents.iter().any(|agent| agent.id == id));

    // Errors map to not-found/bad-request messages, and nothing is replaced.
    assert!(matches!(
        restarted
            .update_settings(LocalAgentSettingsUpdate::Select(ChatBackend::LocalAgent(
                "ghost".into()
            )))
            .await,
        Err(kyomi_core::Error::NotFound(_))
    ));
    assert!(matches!(
        restarted
            .update_settings(LocalAgentSettingsUpdate::SaveCustomAgent(
                CustomAgentInput {
                    id: Some("c-missing".into()),
                    ..fixture.input("X", "x")
                }
            ))
            .await,
        Err(kyomi_core::Error::NotFound(_))
    ));
    assert!(matches!(
        restarted
            .update_settings(LocalAgentSettingsUpdate::DeleteCustomAgent(
                "c-missing".into()
            ))
            .await,
        Err(kyomi_core::Error::NotFound(_))
    ));
    assert!(
        matches!(
            restarted
                .update_settings(LocalAgentSettingsUpdate::SaveCustomAgent(
                    CustomAgentInput {
                        name: "Bad".into(),
                        command: "x".into(),
                        args: vec![],
                        env: vec![("BAD NAME".into(), EnvValueInput::Set("v".into()))],
                        id: None,
                    }
                ))
                .await,
            Err(kyomi_core::Error::BadRequest(_))
        ),
        "invalid environment names are refused"
    );
}

#[tokio::test]
async fn a_shell_capture_failure_is_surfaced_and_discovery_uses_the_snapshot() {
    let root = tempfile::tempdir().expect("root");
    let shell = failing_shell(root.path());
    let empty = root.path().join("empty");
    std::fs::create_dir_all(&empty).expect("empty dir");
    let fixture = Fixture::new(&shell, &empty).await;

    let settings = fixture
        .host
        .settings()
        .await
        .expect("a failed capture still lists agents");
    let error = settings
        .shell_env_error
        .as_deref()
        .expect("capture error is surfaced, not hidden");
    assert!(
        error.contains("exited with") || error.contains("failing-login-shell"),
        "{error}"
    );
    assert!(
        settings.agents.iter().all(|agent| matches!(
            agent.status,
            LocalAgentStatus::NotFound { .. }
        )),
        "discovery falls back to the launch snapshot: {:?}",
        settings.agents
    );
    let json = serde_json::to_string(&settings).expect("serialize");
    assert!(json.contains("shell_env_error"), "{json}");
}

#[tokio::test]
async fn an_unreadable_config_file_is_an_error_with_its_path_and_is_not_replaced() {
    let root = tempfile::tempdir().expect("root");
    let shell = fake_shell(root.path(), &[]);
    let fixture = Fixture::new(&shell, Path::new("/nonexistent")).await;
    let config_path = fixture.root.join("acp").join("agents.json");
    std::fs::create_dir_all(config_path.parent().expect("parent")).expect("acp dir");
    let bad = "{ this is not json";
    std::fs::write(&config_path, bad).expect("write bad config");

    let error = fixture
        .host
        .settings()
        .await
        .expect_err("invalid configuration is an error");
    let message = error.user_message();
    assert!(
        message.contains(&config_path.to_string_lossy().into_owned()),
        "{message}"
    );
    assert!(
        message.contains("not a valid agents file"),
        "{message}"
    );
    assert!(
        fixture
            .host
            .update_settings(LocalAgentSettingsUpdate::Select(ChatBackend::LocalAgent(
                "opencode".into()
            )))
            .await
            .is_err()
    );
    assert_eq!(
        std::fs::read_to_string(&config_path).expect("read config"),
        bad,
        "an unreadable file is never replaced"
    );
}


#[tokio::test]
async fn selecting_an_uninstalled_agent_is_refused_by_the_host() {
    let shell_dir = tempfile::tempdir().expect("shell dir");
    let bin = shell_dir.path().join("empty-bin");
    std::fs::create_dir_all(&bin).expect("bin");
    let shell = fake_shell(
        shell_dir.path(),
        &[("PATH", bin.to_str().expect("utf8 path"))],
    );
    let fixture = Fixture::new(&shell, Path::new("/nonexistent")).await;
    let error = fixture
        .host
        .update_settings(LocalAgentSettingsUpdate::Select(ChatBackend::LocalAgent(
            "claude-code".into(),
        )))
        .await
        .expect_err("an uninstalled agent cannot be selected");
    assert!(
        error.user_message().contains("not installed"),
        "{}",
        error.user_message()
    );
    assert_eq!(
        fixture.host.settings().await.expect("settings").selected,
        ChatBackend::Kyomi,
        "the refused selection is not saved"
    );
}
