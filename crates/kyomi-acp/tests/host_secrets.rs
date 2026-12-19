// SPDX-License-Identifier: AGPL-3.0-or-later

//! Secrets through the desktop wiring: the host constructed as `apps/desktop`
//! constructs it, after `Config::from_env` has run, spawns an agent whose
//! environment has none of Kyomi's secrets and logs neither agent variables nor
//! the chat binding token (KYO-1010 done-when 4).
//!
//! One test per binary because it mutates this process's environment.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use kyomi_acp::config::{ConfigStore, CustomAgentInput, EnvValueInput};
use kyomi_acp::host::{AcpLocalAgentHost, HostOptions};
use kyomi_acp::process::AgentSpawner;
use kyomi_agent::local_agent::{LocalAgentHost, LocalAgentTurn};
use kyomi_agent::thinking::AgentThinkingTrackerConfig;
use kyomi_auth::websocket::WebSocketManager;
use kyomi_core::Config;
use kyomi_test_db::{seed_membership, seed_user, seed_workspace, sqlite_pool, test_pool};
use serde_json::Value;

#[tokio::test]
async fn desktop_wiring_strips_secrets_and_host_never_logs_agent_env_or_token() {
    let temp = tempfile::tempdir().expect("tempdir");
    run_scenario("standalone", false, temp.path()).await;
    run_scenario("preset", true, temp.path()).await;
}

async fn run_scenario(label: &str, pre_set: bool, root: &Path) {
    // Clean process environment for this scenario's launch snapshot.
    // SAFETY: the test runs alone in its own binary and before any other thread
    // reads the environment.
    unsafe {
        for name in kyomi_core::env_vars::SECRET {
            std::env::remove_var(name);
        }
        for name in [
            "KYOMI_MODE",
            "PORT",
            "FRONTEND_URL",
            "BASE_URL",
            "ENABLE_SCHEDULERS",
            "DATA_DIR",
            "SHELL",
            "SHELL_USER_MARKER",
        ] {
            std::env::remove_var(name);
        }
    }
    let data_dir = root.join(format!("{label}-data"));
    let work_root = root.join(format!("{label}-work"));
    let record_dir = root.join(format!("{label}-records"));
    let dump_path = root.join(format!("{label}-env.txt"));
    std::fs::create_dir_all(&record_dir).expect("record dir");

    // A fake login shell that exports the user's variables and, in the pre-set
    // case, Kyomi's secrets as if the user's rc file exported them.
    let shell = root.join(format!("{label}-shell"));
    let mut script = String::from("#!/bin/sh\nprintf '");
    if pre_set {
        for name in kyomi_core::env_vars::SECRET {
            script.push_str(&format!("{name}=kyomi-secret-shell\\0"));
        }
    }
    script.push_str(
        "ANTHROPIC_API_KEY=user-key-123\\0HOME=/home/the-user\\0PATH=/usr/bin:/bin\\0\
         MY_OWN_SETTING=kept\\0SHELL_USER_MARKER=capture-value\\0'\n",
    );
    std::fs::write(&shell, script).expect("write fake shell");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }

    // The social environment Kyomi was launched with.
    // SAFETY: as above.
    unsafe {
        std::env::set_var("SHELL", &shell);
        std::env::set_var("HOME", "/home/the-user");
        std::env::set_var("PATH", "/usr/bin:/bin");
        std::env::set_var("ANTHROPIC_API_KEY", "user-key-123");
        std::env::set_var("MY_OWN_SETTING", "kept");
        std::env::set_var("SHELL_USER_MARKER", "snapshot-value");
        if pre_set {
            std::env::set_var(
                "DATABASE_URL",
                format!("sqlite://{}/preset.db?mode=rwc", data_dir.display()),
            );
            std::env::set_var("JWT_SECRET_KEY", "kyomi-secret-preset-jwt");
            std::env::set_var("ENCRYPTION_KEY", "dGVzdC1hZXMta2V5LWZvci11bml0LXRlc3RzISEhISE=");
        }
    }

    // `main()` takes the snapshot as its first statement, before any `set_var`.
    let snapshot = kyomi_acp::UserEnv::snapshot();

    // What the desktop's personal mode sets before `Config::from_env`.
    // SAFETY: as above.
    unsafe {
        std::env::set_var("KYOMI_MODE", "personal");
        std::env::set_var("PORT", "3210");
        std::env::set_var("FRONTEND_URL", "http://localhost:3210");
        std::env::set_var("BASE_URL", "http://localhost:3210");
        std::env::set_var("ENABLE_SCHEDULERS", "true");
        std::env::set_var("DATA_DIR", &data_dir);
    }
    let config = Config::from_env();
    let encryption_key = kyomi_auth::encryption::derive_key(&config.encryption_key)
        .expect("derived encryption key");
    let db = test_pool().await;
    let sq = sqlite_pool(&db);
    seed_user(sq, "user-a", "a@test.local").await;
    seed_workspace(sq, "ws-1", "user-a").await;
    seed_membership(sq, "ws-1", "user-a", "workspace_admin", true).await;
    let ws_manager = WebSocketManager::new(None, db.clone());
    let spawner = AgentSpawner::start(work_root, &data_dir).expect("spawner");
    let logs = kyomi_test_tracing::capture_tracing();
    let host = AcpLocalAgentHost::new(HostOptions {
        data_dir: data_dir.clone(),
        encryption_key,
        port: config.port,
        db: db.clone(),
        ws_manager: ws_manager.clone(),
        user_env: snapshot,
        spawner,
        bridge_program: PathBuf::from(env!("CARGO_BIN_EXE_kyomi_bridge_fixture")),
    });
    let store = ConfigStore::new(&data_dir, encryption_key);
    let agent_id = store
        .add_custom(CustomAgentInput {
            name: "Test Agent".to_string(),
            command: env!("CARGO_BIN_EXE_acp_test_agent").to_string(),
            args: Vec::new(),
            env: vec![
                (
                    "ACP_TEST_SCRIPT".to_string(),
                    EnvValueInput::Set("[]".to_string()),
                ),
                (
                    "ACP_TEST_ENV_DUMP".to_string(),
                    EnvValueInput::Set(dump_path.to_string_lossy().into_owned()),
                ),
                (
                    "ACP_TEST_RECORD_DIR".to_string(),
                    EnvValueInput::Set(record_dir.to_string_lossy().into_owned()),
                ),
                (
                    "AGENT_CONFIG_KEY".to_string(),
                    EnvValueInput::Set("agent-own-value".to_string()),
                ),
            ],
        })
        .expect("add custom agent");
    let session_id = uuid::Uuid::new_v4().to_string();
    let assistant_message_id = uuid::Uuid::new_v4().to_string();
    let turn = LocalAgentTurn {
        session_id: session_id.clone(),
        run_id: uuid::Uuid::new_v4().to_string(),
        assistant_message_id: assistant_message_id.clone(),
        user_id: "user-a".to_string(),
        workspace_id: "ws-1".to_string(),
        agent_id,
        user_text: "hello".to_string(),
        cancel: tokio_util::sync::CancellationToken::new(),
        tracker: AgentThinkingTrackerConfig {
            workspace_id: "ws-1".to_string(),
            session_id: session_id.clone(),
            user_id: "user-a".to_string(),
            message_id: assistant_message_id,
            ws_manager: ws_manager.clone(),
            workspace_user_ids: None,
            context_type: Some("chat".to_string()),
            context_window: 0,
            incremental_flush: None,
        },
    };
    host.run_turn(turn).await.expect("turn completes");
    let token = recorded_token(&record_dir);
    let events = logs.events();
    drop(logs);

    assert!(
        events
            .iter()
            .any(|(_, line)| line.contains("session/new")),
        "{label}: log capture must see the host's connection events"
    );
    for needle in [
        token.as_str(),
        "user-key-123",
        "agent-own-value",
        "kyomi-secret-preset",
        "kyomi-secret-shell",
        "kyomi-secret",
    ] {
        let leaks: Vec<_> = events
            .iter()
            .filter(|(_, line)| line.contains(needle))
            .collect();
        assert!(leaks.is_empty(), "{label}: {needle:?} was logged: {leaks:#?}");
    }

    let dump = std::fs::read_to_string(&dump_path).expect("agent environment dump");
    let lines: Vec<&str> = dump.lines().collect();
    let has_name = |name: &str| lines.iter().any(|line| line.starts_with(&format!("{name}=")));
    for name in kyomi_core::env_vars::SECRET {
        assert!(
            !has_name(name),
            "{label}: {name} reached the agent:\n{}",
            lines
                .iter()
                .map(|line| line.split('=').next().unwrap_or(line))
                .collect::<Vec<_>>()
                .join("\n")
        );
    }
    assert!(
        !lines.iter().any(|line| {
            line.split('=')
                .next()
                .is_some_and(|name| name.contains("SECRET"))
        }),
        "{label}: a SECRET-named variable reached the agent"
    );
    assert!(!dump.contains("kyomi-secret"), "{label}: a Kyomi secret value reached the agent");
    assert!(lines.contains(&"ANTHROPIC_API_KEY=user-key-123"), "{label}: user's key missing");
    assert!(lines.contains(&"MY_OWN_SETTING=kept"), "{label}: user's setting missing");
    assert!(lines.contains(&"AGENT_CONFIG_KEY=agent-own-value"), "{label}: agent env missing");
    assert!(
        lines.contains(&"SHELL_USER_MARKER=capture-value"),
        "{label}: the login-shell capture was not the base environment"
    );

    host.shutdown(Duration::from_secs(5)).await;
}

fn recorded_token(record_dir: &Path) -> String {
    let text = std::fs::read_to_string(record_dir.join("session_new.json"))
        .expect("session_new.json recorded");
    let value: Value = serde_json::from_str(&text).expect("session_new json");
    value["mcpServers"]
        .as_array()
        .and_then(|servers| servers.first())
        .and_then(|server| server["env"].as_array())
        .and_then(|env| {
            env.iter().find_map(|entry| {
                (entry["name"] == "KYOMI_CHAT_BINDING")
                    .then(|| entry["value"].as_str().map(str::to_string))
                    .flatten()
            })
        })
        .expect("binding token in session/new")
}
