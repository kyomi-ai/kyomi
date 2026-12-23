// SPDX-License-Identifier: AGPL-3.0-or-later

//! The MCP tools in agent runs: the real registry, run loop and services on
//! SQLite and Postgres, a scripted model and an injected MCP server.

use std::sync::Arc;

use kyomi_mcp_test::{KEY, McpWorld};
use kyomi_types::mcp_connection::McpCredentialMode;
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::execution::{AgentExecutionConfig, AgentExecutionEnv, execute_agent_chat};

/// A model that lists the connection's tools, calls one, then answers with the
/// last tool result it was given.
async fn model() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(|request: &wiremock::Request| {
            let body: Value = serde_json::from_slice(&request.body).expect("request JSON");
            let results: Vec<&str> = body["messages"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|m| m["role"] == "tool")
                .filter_map(|m| m["content"].as_str())
                .collect();
            let call = |name: &str, arguments: Value| {
                json!({
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": format!("call-{}", results.len()),
                        "type": "function",
                        "function": { "name": name, "arguments": arguments.to_string() }
                    }]
                })
            };
            let (message, finish) = match results.len() {
                0 => (call("list_mcp_tools", json!({"connection": "tracker"})), "tool_calls"),
                1 => (
                    call(
                        "call_mcp_tool",
                        json!({"connection": "tracker", "tool": "list_issues", "arguments": {"state": "blocked"}}),
                    ),
                    "tool_calls",
                ),
                _ => (
                    json!({"role": "assistant", "content": format!("The tracker said: {}", results[1])}),
                    "stop",
                ),
            };
            ResponseTemplate::new(200).set_body_json(json!({
                "model": "scripted",
                "choices": [{"message": message, "finish_reason": finish}],
                "usage": {"prompt_tokens": 10, "completion_tokens": 5},
            }))
        })
        .mount(&server)
        .await;
    server
}

fn app_config(model: &MockServer) -> Arc<kyomi_core::Config> {
    let mut config = kyomi_core::Config::test_config();
    config.self_hosted = true;
    config.llm_provider = Some("openai".into());
    config.llm_api_key = Some("test-key".into());
    config.llm_model = Some("scripted".into());
    config.llm_base_url = Some(model.uri());
    Arc::new(config)
}

/// The names each request to the model advertised, and the tool results it
/// carried.
async fn requests(model: &MockServer) -> Vec<(Vec<String>, Vec<String>)> {
    model
        .received_requests()
        .await
        .expect("recording")
        .iter()
        .map(|request| {
            let body: Value = serde_json::from_slice(&request.body).expect("request JSON");
            let mut names: Vec<String> = body["tools"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|t| t["function"]["name"].as_str().map(str::to_string))
                .collect();
            names.sort();
            let results = body["messages"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|m| m["role"] == "tool")
                .filter_map(|m| m["content"].as_str().map(str::to_string))
                .collect();
            (names, results)
        })
        .collect()
}

/// One kind of agent run, as the surface that starts it configures it.
struct RunKind {
    name: &'static str,
    context_type: &'static str,
    tools_subset: Option<Vec<String>>,
}

fn run_kinds() -> Vec<RunKind> {
    let copilot = |name, context_type| RunKind {
        name,
        context_type,
        tools_subset: Some(crate::copilot::tools_for_context(context_type)),
    };
    vec![
        RunKind { name: "chat", context_type: "chat", tools_subset: None },
        RunKind { name: "slack", context_type: "slack", tools_subset: None },
        copilot("copilot", "copilot"),
        copilot("dashboard copilot", "dashboard_copilot"),
        copilot("chart builder copilot", "chart_builder_copilot"),
        copilot("knowledge copilot", "knowledge_copilot"),
        copilot("watch copilot", "watch_copilot"),
        RunKind {
            name: "read-only dashboard copilot",
            context_type: "dashboard_copilot",
            tools_subset: Some(crate::copilot::dashboard_read_only_tools()),
        },
        RunKind {
            name: "watch run",
            context_type: "kyomi_watch",
            tools_subset: Some(
                crate::tools::WATCH_TOOLS.iter().map(|s| s.to_string()).collect(),
            ),
        },
    ]
}

/// Run `kind` as `user`, returning what the model was sent.
async fn run(world: &McpWorld, user: &str, kind: &RunKind) -> Vec<(Vec<String>, Vec<String>)> {
    let model = model().await;
    let config = app_config(&model);
    let session_id = uuid::Uuid::new_v4().to_string();
    kyomi_auth::chat_service::create_session_with_id(
        &world.db, user, &world.ws, &session_id, Some("t"), "chat", None,
    )
    .await
    .expect("session");
    let kv = kyomi_core::kv_store_memory::InMemoryKVStore::new_pool();
    let embedding = kyomi_embed::LazyEmbedding::new();
    let ws_manager = kyomi_auth::websocket::WebSocketManager::new(None, world.db.clone());
    let key = Arc::new(KEY);
    execute_agent_chat(
        AgentExecutionConfig {
            session_id,
            user_id: user.to_string(),
            workspace_id: world.ws.clone(),
            message: "what's blocked?".into(),
            context_type: kind.context_type.into(),
            tools_subset: kind.tools_subset.clone(),
            ..AgentExecutionConfig::default()
        },
        AgentExecutionEnv {
            db: &world.db,
            kv: &kv,
            encryption_key: &key,
            embedding: &embedding,
            ws_manager: &ws_manager,
            app_config: &config,
            connect_registry: None,
            platforms: Arc::new(kyomi_core::platform::PlatformRegistry::new()),
            mcp: world.authorizer.clone(),
        },
    )
    .await
    .unwrap_or_else(|e| panic!("{}: {e}", kind.name));
    requests(&model).await
}

fn mcp_names(advertised: &[String]) -> Vec<&str> {
    advertised
        .iter()
        .map(String::as_str)
        .filter(|n| MCP_TOOL_NAMES.contains(n))
        .collect()
}

async fn a_workspace_with(world: &McpWorld, mode: McpCredentialMode) -> String {
    let connection = world.connection("Tracker", mode).await;
    match mode {
        McpCredentialMode::Shared => world.shared_token(&connection, "everyone").await,
        McpCredentialMode::Private => world.own_token(&connection, &world.a, "token-of-a").await,
    }
    connection.slug
}

async fn every_run_kind_advertises_lists_and_calls(world: McpWorld) {
    a_workspace_with(&world, McpCredentialMode::Shared).await;
    world.server.set_result(
        "list_issues",
        json!({"structuredContent": {"results": [{"id": "BUG-11"}]}, "content": []}),
    );
    for kind in run_kinds() {
        world.server.clear();
        let requests = run(&world, &world.a.user_id, &kind).await;
        assert_eq!(requests.len(), 3, "{}", kind.name);
        for (advertised, _) in &requests {
            assert_eq!(mcp_names(advertised), ["call_mcp_tool", "list_mcp_tools"], "{}", kind.name);
        }
        let listed: Value = serde_json::from_str(&requests[1].1[0])
            .unwrap_or_else(|e| panic!("{}: {e}: {}", kind.name, requests[1].1[0]));
        assert_eq!(listed["tools"][0]["name"], "list_issues", "{}", kind.name);
        assert_eq!(
            requests[2].1[1],
            "Result from tracker / list_issues:\n{\"results\":[{\"id\":\"BUG-11\"}]}",
            "{}",
            kind.name
        );
        let calls = world.server.calls();
        assert_eq!(calls.len(), 1, "{}", kind.name);
        assert_eq!(calls[0].params["arguments"], json!({"state": "blocked"}), "{}", kind.name);
        assert_eq!(calls[0].authorization.as_deref(), Some("Bearer everyone"), "{}", kind.name);
    }
    world.cleanup().await;
}

async fn private_mode_calls_only_as_the_signed_in_user(world: McpWorld) {
    a_workspace_with(&world, McpCredentialMode::Private).await;
    for kind in run_kinds() {
        world.server.clear();
        let signed_in = run(&world, &world.a.user_id, &kind).await;
        assert_eq!(
            signed_in[2].1[1], "Result from tracker / list_issues:\nok",
            "{}", kind.name
        );
        assert_eq!(world.server.calls()[0].authorization.as_deref(), Some("Bearer token-of-a"));

        world.server.clear();
        let other = run(&world, &world.b.user_id, &kind).await;
        assert_eq!(other[1].1[0], "Sign in to tracker", "{}", kind.name);
        assert_eq!(other[2].1[1], "Sign in to tracker", "{}", kind.name);
        assert!(world.server.seen().is_empty(), "{}: nothing may be sent", kind.name);
    }
    world.cleanup().await;
}

/// Every run kind's tools in a workspace with no connection, as on `main`
/// before the MCP tools existed.
fn tools_without_a_connection(kind: &str) -> &'static str {
    match kind {
        "chat" | "slack" => {
            "browse_catalog browse_resources create_dashboard create_watch delete_dashboard \
             delete_watch edit_knowledge_file forecast_data get_chartml_spec get_dashboard_info \
             get_table_info get_watch_info get_workspace_info list_datasources \
             list_knowledge_files modify_dashboard query_datasource read_knowledge_file \
             read_resource search_dashboards search_knowledge search_watches trigger_watch \
             update_watch validate_chartml validate_sql write_knowledge_file"
        }
        "copilot" | "dashboard copilot" => {
            "get_chartml_spec get_dashboard_info get_table_info list_datasources modify_dashboard \
             query_datasource search_knowledge"
        }
        "chart builder copilot" => {
            "get_chartml_spec get_table_info list_datasources query_datasource search_knowledge \
             update_chart"
        }
        "knowledge copilot" => {
            "edit_knowledge_file get_table_info list_datasources query_datasource \
             read_knowledge_file search_knowledge write_knowledge_file"
        }
        "watch copilot" => {
            "delete_watch get_table_info list_datasources query_datasource search_knowledge \
             search_watches update_watch_draft"
        }
        "read-only dashboard copilot" => {
            "get_chartml_spec get_dashboard_info get_table_info list_datasources query_datasource \
             search_knowledge"
        }
        "watch run" => {
            "browse_catalog forecast_data get_table_info list_datasources list_knowledge_files \
             query_datasource read_knowledge_file search_knowledge validate_chartml"
        }
        other => panic!("unknown run kind {other}"),
    }
}

async fn without_a_connection_every_tool_list_is_unchanged(world: McpWorld) {
    // A connection of another workspace gives this one nothing.
    world
        .connection_in_other_workspace("Elsewhere", McpCredentialMode::Shared)
        .await;
    for kind in run_kinds() {
        let requests = run(&world, &world.a.user_id, &kind).await;
        assert_eq!(requests[0].0.join(" "), tools_without_a_connection(kind.name), "{}", kind.name);
    }
    world.cleanup().await;
}

macro_rules! on_both_databases {
    ($body:ident) => {
        mod $body {
            #[tokio::test]
            async fn sqlite() {
                super::$body(super::McpWorld::sqlite().await).await;
            }
            #[tokio::test]
            async fn postgres() {
                if let Some(world) = super::McpWorld::postgres(stringify!($body)).await {
                    super::$body(world).await;
                }
            }
        }
    };
}

on_both_databases!(every_run_kind_advertises_lists_and_calls);
on_both_databases!(private_mode_calls_only_as_the_signed_in_user);
on_both_databases!(without_a_connection_every_tool_list_is_unchanged);
