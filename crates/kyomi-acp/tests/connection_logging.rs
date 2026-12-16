// SPDX-License-Identifier: AGPL-3.0-or-later

//! The logging rule (design §3.5): protocol tracing logs method names and request ids
//! only. Never `session/new` parameters, the MCP server entries (the chat binding token
//! rides in their `env`), the agent's environment or prompt content.
//!
//! The capture records every event of every level on this thread. The test runtime is
//! single-threaded, so the connection's driver task and the SDK's own tracing are on it
//! too.
#![cfg(unix)]

mod acp_agent;

use acp_agent::{Harness, stop_and_check};
use kyomi_acp::connection::AcpConnection;
use kyomi_acp::connection::schema::{
    ContentBlock, EnvVariable, McpServer, McpServerStdio, TextContent,
};
use kyomi_test_tracing::capture_tracing;
use serde_json::json;
use tracing::Level;

const BINDING_TOKEN: &str = "binding-token-7f3a9c1e5b2d";
const MCP_NAME: &str = "kyomi-entry-name-4411";
const MCP_COMMAND: &str = "/opt/marker-command-5522/bridge";
const MCP_ARG: &str = "--marker-arg-6633";
const CWD_MARKER: &str = "cwd-marker-7744";
const AGENT_ENV_VALUE: &str = "agent-env-secret-8855";
const PROMPT_TEXT: &str = "prompt-marker-9966";
const FS_PATH: &str = "/marker-path-1177/secret.txt";

#[tokio::test]
async fn the_connection_logs_method_names_and_never_parameters_env_or_prompts() {
    let logs = capture_tracing();
    let harness = Harness::new();
    let mut process = harness
        .test_agent(
            "chat-1",
            &json!([
                { "op": "read_file", "path": FS_PATH },
                { "op": "chunk", "text": "ok" }
            ]),
            &[("ACP_TEST_AGENT_API_KEY", AGENT_ENV_VALUE)],
        )
        .await;
    let mut connection = AcpConnection::start(&mut process)
        .await
        .expect("the handshake succeeds");
    let _updates = connection.take_updates();

    let cwd = harness.root.join(CWD_MARKER);
    let entry = McpServer::Stdio(
        McpServerStdio::new(MCP_NAME, MCP_COMMAND)
            .args(vec![MCP_ARG.to_string()])
            .env(vec![EnvVariable::new("KYOMI_BINDING", BINDING_TOKEN)]),
    );
    let session = connection
        .new_session(&cwd, vec![entry])
        .await
        .expect("session/new")
        .session_id;
    connection
        .prompt(
            &session,
            vec![ContentBlock::Text(TextContent::new(PROMPT_TEXT))],
        )
        .await
        .expect("prompt");

    connection.close().await;
    stop_and_check(process).await;

    // The capture is not vacuous: the method names are there.
    let events = logs.events();
    for method in ["initialize", "session/new", "session/prompt"] {
        assert!(
            events.iter().any(|(_, line)| line.contains(method)),
            "no event names {method}: {events:#?}"
        );
    }
    // The unsupported client request was logged at warn with its method name and nothing
    // of its parameters.
    let warnings = logs.events_at(Level::WARN);
    assert!(
        warnings.iter().any(|(_, line)| line.contains("fs/read_text_file")),
        "no warning names fs/read_text_file: {warnings:#?}"
    );

    for secret in [
        BINDING_TOKEN,
        MCP_NAME,
        MCP_COMMAND,
        MCP_ARG,
        CWD_MARKER,
        AGENT_ENV_VALUE,
        PROMPT_TEXT,
        FS_PATH,
        "KYOMI_BINDING",
    ] {
        let leaks: Vec<_> = events.iter().filter(|(_, line)| line.contains(secret)).collect();
        assert!(leaks.is_empty(), "{secret:?} was logged: {leaks:#?}");
    }
}
