// SPDX-License-Identifier: AGPL-3.0-or-later

//! Kyomi's secrets never reach an agent; the user's own variables do.
//!
//! This test mutates the process environment, so it lives alone in its own test
//! binary (one test per file means no other thread reads the environment).
#![cfg(unix)]

use std::path::Path;

use kyomi_acp::env::{AgentBaseEnv, UserEnv};
use kyomi_acp::process::{AgentSpawner, SpawnRequest};
use tokio::io::AsyncReadExt;

#[tokio::test]
async fn an_agent_sees_the_users_variables_but_not_kyomis_own() {
    // The environment the user launched Kyomi with, as `main()` takes it first.
    // SAFETY: this is the only test in this binary and it runs before any other
    // thread of this process reads the environment.
    unsafe {
        std::env::set_var("ANTHROPIC_API_KEY", "user-key-123");
        std::env::set_var("HOME", "/home/the-user");
        std::env::set_var("PATH", "/usr/bin:/bin");
    }
    let snapshot = UserEnv::snapshot();

    // Kyomi's startup then sets its own secrets (the standalone-config path).
    // SAFETY: as above.
    unsafe {
        std::env::set_var("ENCRYPTION_KEY", "kyomi-encryption-key");
        std::env::set_var("JWT_SECRET_KEY", "kyomi-jwt-secret");
        std::env::set_var("DATABASE_URL", "postgres://kyomi:pw@localhost/kyomi");
        std::env::set_var("SET_AFTER_SNAPSHOT", "1");
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let spawner = AgentSpawner::start(dir.path().join("work"), dir.path()).expect("spawner");
    let base_env = AgentBaseEnv::from_snapshot(&snapshot);
    let agent_env = vec![("AGENT_OWN".to_string(), "from-config".to_string())];
    let mut agent = spawner
        .spawn(SpawnRequest {
            session_id: "chat-env",
            command: Path::new("/usr/bin/env"),
            args: &[],
            base_env: &base_env,
            agent_env: &agent_env,
        })
        .await
        .expect("spawn");
    let (_stdin, mut stdout) = agent.take_stdio().expect("stdio");
    let mut dump = String::new();
    stdout.read_to_string(&mut dump).await.expect("read env");
    agent.finished().await;

    let lines: Vec<&str> = dump.lines().collect();
    let has = |line: &str| lines.contains(&line);
    let has_name = |name: &str| lines.iter().any(|l| l.starts_with(&format!("{name}=")));

    // Kyomi's secrets: absent, by name and by value.
    for name in ["ENCRYPTION_KEY", "JWT_SECRET_KEY", "DATABASE_URL"] {
        assert!(!has_name(name), "{name} reached the agent:\n{dump}");
    }
    for secret in ["kyomi-encryption-key", "kyomi-jwt-secret", "postgres://"] {
        assert!(!dump.contains(secret), "{secret} reached the agent");
    }
    // The user's own variables, plus HOME and PATH, are present.
    assert!(has("ANTHROPIC_API_KEY=user-key-123"), "{dump}");
    assert!(has("HOME=/home/the-user"), "{dump}");
    assert!(has("PATH=/usr/bin:/bin"), "{dump}");
    // The agent's configured variables and the marker are present.
    assert!(has("AGENT_OWN=from-config"), "{dump}");
    assert!(
        lines.iter().any(|l| *l == format!("KYOMI_ACP_SPAWN={}", agent.spawn_id())),
        "{dump}"
    );
    // Anything set after the snapshot is absent, whatever its name.
    assert!(!has_name("SET_AFTER_SNAPSHOT"), "{dump}");
}
