// SPDX-License-Identifier: AGPL-3.0-or-later

//! What Kyomi asks an agent for when it creates a session, so that the agent
//! sends its thinking (KYO-1053). The built-in agents are the test agent behind
//! a script of the preset's command name.

use std::time::Duration;

use crate::host_support::{
    HostFixture, WAIT, fake_shell, prepare_run, wait_run_state, write_exec,
};
use kyomi_acp::env::UserEnv;
use kyomi_agent::local_agent::LocalAgentHost;
use serde_json::{Value, json};
use uuid::Uuid;

/// Runs one turn with `agent_id` for a user whose login shell exports
/// `user_vars`.
async fn session_start(agent_id: Option<&str>, user_vars: &[(&str, &str)]) -> Started {
    let temp = tempfile::tempdir().expect("tempdir");
    let bin = temp.path().join("bin");
    let records = temp.path().join("records");
    std::fs::create_dir_all(&records).expect("record dir");
    let env_dump = temp.path().join("env_dump");
    for command in ["claude-agent-acp", "opencode"] {
        write_exec(
            &bin.join(command),
            &format!(
                "#!/bin/sh\nACP_TEST_SCRIPT='[]' ACP_TEST_RECORD_DIR='{}' ACP_TEST_ENV_DUMP='{}' exec '{}'\n",
                records.display(),
                env_dump.display(),
                env!("CARGO_BIN_EXE_acp_test_agent")
            ),
        );
    }
    let home = temp.path().to_str().expect("utf8 path");
    let path = format!("{}:/usr/bin:/bin", bin.display());
    let mut vars = vec![("PATH", path.as_str()), ("HOME", home)];
    vars.extend_from_slice(user_vars);
    let shell = fake_shell(temp.path(), &vars);
    let fixture = HostFixture::new_with_env(UserEnv::from_pairs([
        ("SHELL", shell.to_string_lossy().into_owned()),
        ("HOME", home.to_string()),
        ("PATH", "/usr/bin:/bin".to_string()),
    ]))
    .await;
    let agent_id = match agent_id {
        Some(id) => id.to_string(),
        None => fixture.add_agent("Custom", json!([]), &[]),
    };
    let record_dir = if agent_id.starts_with("c-") {
        &fixture.record_dir
    } else {
        &records
    };

    let worker = fixture.start_worker();
    let session_id = Uuid::new_v4().to_string();
    let prepared = prepare_run(&fixture.db, &session_id, true, "Hello", &agent_id).await;
    assert_eq!(wait_run_state(&fixture.db, &prepared.run_id, WAIT).await, "completed");
    let request: Value = serde_json::from_str(
        &std::fs::read_to_string(record_dir.join("session_new.json")).expect("session/new record"),
    )
    .expect("session/new is JSON");

    let env = std::fs::read_to_string(&env_dump).unwrap_or_default();
    worker.stop().await;
    fixture.host.shutdown(Duration::from_secs(5)).await;
    Started {
        meta: request.get("_meta").cloned().unwrap_or(Value::Null),
        env,
    }
}

/// What the agent was started with and asked for.
struct Started {
    /// The `_meta` of its `session/new`.
    meta: Value,
    /// Its environment; written only by the built-in agents' script.
    env: String,
}

fn summary_request() -> Value {
    json!({"claudeCode": {"options": {"extraArgs": {"thinking-display": "summarized"}}}})
}

#[tokio::test]
async fn claude_code_is_asked_for_a_summary_of_its_thinking() {
    assert_eq!(session_start(Some("claude-code"), &[]).await.meta, summary_request());
}

#[tokio::test]
async fn a_users_thinking_budget_reaches_claude_code_and_the_summary_is_still_asked_for() {
    for value in ["0", "8000"] {
        let started = session_start(Some("claude-code"), &[("MAX_THINKING_TOKENS", value)]).await;
        assert_eq!(started.meta, summary_request(), "MAX_THINKING_TOKENS={value}");
        let line = format!("MAX_THINKING_TOKENS={value}");
        assert!(started.env.lines().any(|l| l == line), "{}", started.env);
    }
}

#[tokio::test]
async fn a_users_own_thinking_display_is_left_to_claude_code() {
    for value in ["omitted", "summarized"] {
        let vars = [("CLAUDE_CODE_THINKING_DISPLAY", value)];
        let started = session_start(Some("claude-code"), &vars).await;
        assert_eq!(started.meta, Value::Null, "CLAUDE_CODE_THINKING_DISPLAY={value}");
        let line = format!("CLAUDE_CODE_THINKING_DISPLAY={value}");
        assert!(started.env.lines().any(|l| l == line), "{}", started.env);
    }
}

#[tokio::test]
async fn other_agents_are_asked_for_nothing() {
    assert_eq!(session_start(Some("opencode"), &[]).await.meta, Value::Null);
    assert_eq!(session_start(None, &[]).await.meta, Value::Null);
}
