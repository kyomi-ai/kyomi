// SPDX-License-Identifier: AGPL-3.0-or-later

//! Kyomi's secrets never reach an agent; the user's own variables do.
//!
//! This test mutates the process environment, so it lives alone in its own test
//! binary (one test per file means no other thread reads the environment).
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use kyomi_acp::env::{AgentBaseEnv, BaseEnvSource, UserEnv};
use kyomi_acp::process::{AgentSpawner, SpawnRequest};
use tokio::io::AsyncReadExt;

/// Secrets Kyomi's own startup reads: the four the design names and a sample of the
/// rest, one from each family (OAuth, Stripe, Slack, LLM keys, web tools, SMTP, ...).
const SAMPLE: &[&str] = &[
    "DATABASE_URL",
    "JWT_SECRET_KEY",
    "ENCRYPTION_KEY",
    "WORKSPACE_SECRETS_KEY",
    "REDIS_URL",
    "CONNECT_JWT_PRIVATE_KEY",
    "VAPID_PRIVATE_KEY",
    "STRIPE_SECRET_KEY",
    "SLACK_BOT_TOKEN",
    "SLACK_FEEDBACK_WEBHOOK_URL",
    "GOOGLE_OAUTH_CLIENT_SECRET",
    "MICROSOFT_OAUTH_CLIENT_SECRET",
    "LLM_API_KEY",
    "LLM_WATCH_API_KEY",
    "WEB_SEARCH_API_KEY",
    "WEB_FETCH_API_KEY",
    "SMTP_PASSWORD",
    "SAMPLE_CLICKHOUSE_PASSWORD",
    "MCP_CONNECTION_OAUTH_CLIENTS_JSON",
    "TRAKKT_API_TOKEN",
];

async fn dump_environment(base: &AgentBaseEnv, agent_env: &[(String, String)], dir: &Path) -> String {
    let spawner = AgentSpawner::start(dir.join("work"), dir).expect("spawner");
    let mut agent = spawner
        .spawn(SpawnRequest {
            session_id: "chat-env",
            command: Path::new("/usr/bin/env"),
            args: &[],
            base_env: base,
            agent_env,
        })
        .await
        .expect("spawn");
    let (_stdin, mut stdout) = agent.take_stdio().expect("stdio");
    let mut dump = String::new();
    stdout.read_to_string(&mut dump).await.expect("read env");
    agent.finished().await;
    assert!(
        dump.lines()
            .any(|l| l == format!("KYOMI_ACP_SPAWN={}", agent.spawn_id())),
        "the marker is missing:\n{}",
        redacted(&dump)
    );
    dump
}

/// The environment dump with every value hidden, for failure messages that must not
/// print secrets.
fn redacted(dump: &str) -> String {
    dump.lines()
        .map(|l| l.split_once('=').map_or(l.to_string(), |(k, _)| format!("{k}=…")))
        .collect::<Vec<_>>()
        .join("\n")
}

fn assert_clean(label: &str, dump: &str) {
    let lines: Vec<&str> = dump.lines().collect();
    let has = |line: &str| lines.contains(&line);
    let has_name = |name: &str| lines.iter().any(|l| l.starts_with(&format!("{name}=")));
    // Kyomi's secrets: absent by name and by value, whether they came from the launch
    // snapshot, from the shell capture or from neither.
    for name in kyomi_core::env_vars::SECRET {
        assert!(!has_name(name), "{label}: {name} reached the agent:\n{}", redacted(dump));
    }
    assert!(!dump.contains("kyomi-secret"), "{label}: a secret value reached the agent");
    // The user's own variables, plus HOME and PATH, and the agent's configured ones.
    assert!(has("ANTHROPIC_API_KEY=user-key-123"), "{label}:\n{}", redacted(dump));
    assert!(has("HOME=/home/the-user"), "{label}:\n{}", redacted(dump));
    assert!(has("PATH=/usr/bin:/bin"), "{label}:\n{}", redacted(dump));
    assert!(has("MY_OWN_SETTING=kept"), "{label}:\n{}", redacted(dump));
    assert!(has("AGENT_OWN=from-config"), "{label}:\n{}", redacted(dump));
    // Anything set after the snapshot is absent, whatever its name.
    assert!(!has_name("SET_AFTER_SNAPSHOT"), "{label}:\n{}", redacted(dump));
}

#[tokio::test]
async fn pre_set_secrets_reach_neither_the_snapshot_path_nor_the_shell_capture_path() {
    // The environment Kyomi was launched with: a developer shell that exports Kyomi's
    // own secrets (so `Config::from_env` reads them from here) and the user's own.
    // SAFETY: this is the only test in this binary and it runs before any other
    // thread of this process reads the environment.
    unsafe {
        for name in SAMPLE {
            std::env::set_var(name, "kyomi-secret-launch");
        }
        std::env::set_var("ANTHROPIC_API_KEY", "user-key-123");
        std::env::set_var("HOME", "/home/the-user");
        std::env::set_var("PATH", "/usr/bin:/bin");
        std::env::set_var("MY_OWN_SETTING", "kept");
    }
    let dir = tempfile::tempdir().expect("tempdir");

    // A fake login shell that exports the same secrets, as a user's rc file could.
    let shell = dir.path().join("fake-login-shell");
    let mut script = String::from("#!/bin/sh\nprintf '");
    for name in SAMPLE {
        script.push_str(&format!("{name}=kyomi-secret-shell\\0"));
    }
    script.push_str(
        "ANTHROPIC_API_KEY=user-key-123\\0HOME=/home/the-user\\0PATH=/usr/bin:/bin\\0MY_OWN_SETTING=kept\\0'\n",
    );
    std::fs::write(&shell, script).expect("write shell");
    std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    // SAFETY: as above.
    unsafe { std::env::set_var("SHELL", &shell) };

    let snapshot = UserEnv::snapshot();
    // Set after the snapshot, as Kyomi's startup does; must not reach the agent either.
    // SAFETY: as above.
    unsafe {
        std::env::set_var("SET_AFTER_SNAPSHOT", "1");
        std::env::set_var("DATABASE_URL", "kyomi-secret-after-snapshot");
    }

    let agent_env = vec![("AGENT_OWN".to_string(), "from-config".to_string())];

    // Path 1: the snapshot is the base (Windows, or a failed capture).
    let from_snapshot = AgentBaseEnv::from_snapshot(&snapshot);
    assert_eq!(from_snapshot.source(), BaseEnvSource::Snapshot);
    let dump = dump_environment(&from_snapshot, &agent_env, &dir.path().join("a")).await;
    assert_clean("snapshot", &dump);

    // Path 2: the login-shell capture is the base. It runs with the snapshot, so the
    // fake shell sees the user's HOME, and what it prints is what the agent gets.
    let from_capture = AgentBaseEnv::resolve(&snapshot);
    assert!(from_capture.capture_error().is_none(), "{:?}", from_capture.capture_error());
    assert_eq!(from_capture.source(), BaseEnvSource::LoginShell);
    let dump = dump_environment(&from_capture, &agent_env, &dir.path().join("b")).await;
    assert_clean("login-shell capture", &dump);
}
