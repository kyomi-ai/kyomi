// SPDX-License-Identifier: AGPL-3.0-or-later

//! Contract tests for the MCP connection tools on `POST /mcp` (KYO-1037), on
//! SQLite and Postgres, with an injected transport standing for the MCP server.

use std::collections::HashMap;

use kyomi_auth::middleware::AuthUser;
use kyomi_mcp_test::{KEY, McpWorld};
use kyomi_types::mcp_connection::McpCredentialMode;
use serde_json::{Value, json};

const JWT_SECRET: &str = "mcp-connections-contract-secret";

/// What `tools/list` answers on `main`, for a workspace with no connection.
const WITHOUT_A_CONNECTION: &[&str] = &[
    "browse_catalog",
    "browse_resources",
    "create_analytics_site",
    "create_dashboard",
    "create_watch",
    "delete_analytics_site",
    "delete_dashboard",
    "delete_watch",
    "edit_knowledge_file",
    "forecast_data",
    "get_chartml_spec",
    "get_dashboard_info",
    "get_table_info",
    "get_watch_info",
    "get_workspace_info",
    "list_analytics_sites",
    "list_datasources",
    "list_knowledge_files",
    "modify_dashboard",
    "query_datasource",
    "read_knowledge_file",
    "read_resource",
    "render_chart",
    "search_dashboards",
    "search_knowledge",
    "search_watches",
    "trigger_watch",
    "update_analytics_site",
    "update_watch",
    "validate_chartml",
    "validate_sql",
    "write_knowledge_file",
];

/// The world's workspace served over HTTP.
struct Served {
    base_url: String,
}

async fn serve(world: &McpWorld) -> Served {
    use base64::Engine as _;
    let server = kyomi_test_harness::setup_server_with_mcp(
        world.db.clone(),
        world.authorizer.clone(),
        &|config| {
            config.encryption_key = base64::engine::general_purpose::URL_SAFE.encode(KEY);
            config.jwt_secret = JWT_SECRET.into();
        },
    )
    .await;
    Served {
        base_url: server.base_url,
    }
}

impl Served {
    /// One JSON-RPC request as `user`; `session` is the client's MCP session.
    async fn send(
        &self,
        user: &AuthUser,
        session: Option<&str>,
        method: &str,
        params: Value,
    ) -> reqwest::Response {
        let mut claims = HashMap::new();
        claims.insert("user_id".to_string(), json!(user.user_id));
        claims.insert("email".to_string(), json!(user.email));
        claims.insert("workspace_id".to_string(), json!(user.workspace.workspace_id));
        claims.insert("workspace_roles".to_string(), json!(["workspace_user"]));
        let token =
            kyomi_auth::jwt::create_access_token_str(&user.user_id, JWT_SECRET, 60, claims)
                .expect("access token");
        let mut request = reqwest::Client::new()
            .post(format!("{}/mcp", self.base_url))
            .header("origin", "http://localhost:5173")
            .header("cookie", format!("access_token={token}"))
            .json(&json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}));
        if let Some(session) = session {
            request = request.header("mcp-session-id", session);
        }
        let response = request.send().await.expect("request");
        assert_eq!(response.status(), 200, "{method}");
        response
    }

    async fn rpc(&self, user: &AuthUser, method: &str, params: Value) -> Value {
        self.send(user, None, method, params)
            .await
            .json()
            .await
            .expect("JSON")
    }

    async fn tool_names(&self, user: &AuthUser) -> Vec<String> {
        let body = self.rpc(user, "tools/list", json!({})).await;
        let mut names: Vec<String> = body["result"]["tools"]
            .as_array()
            .unwrap_or_else(|| panic!("{body}"))
            .iter()
            .map(|tool| tool["name"].as_str().expect("name").to_string())
            .collect();
        // The registry lists tools in no particular order.
        names.sort();
        names
    }

    /// The `result` of a `tools/call`.
    async fn call(&self, user: &AuthUser, tool: &str, arguments: Value) -> Value {
        let body = self
            .rpc(user, "tools/call", json!({"name": tool, "arguments": arguments}))
            .await;
        body["result"].clone()
    }
}

fn text(result: &Value) -> &str {
    result["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("{result}"))
}

fn list_issues() -> Value {
    json!({"connection": "tracker", "tool": "list_issues"})
}

async fn a_workspace_with_a_shared_connection(world: &McpWorld) {
    let connection = world.connection("Tracker", McpCredentialMode::Shared).await;
    world.shared_token(&connection, "everyone").await;
}

async fn a_user_with_no_chat_lists_and_calls(world: McpWorld) {
    a_workspace_with_a_shared_connection(&world).await;
    let served = serve(&world).await;

    let names = served.tool_names(&world.a).await;
    for tool in ["list_mcp_tools", "call_mcp_tool"] {
        assert!(names.iter().any(|name| name == tool), "{names:?}");
    }
    let listed = served.call(&world.a, "list_mcp_tools", json!({})).await;
    assert!(text(&listed).contains(r#""connection":"tracker""#), "{listed}");
    let called = served.call(&world.a, "call_mcp_tool", list_issues()).await;
    assert_eq!(text(&called), "Result from tracker / list_issues:\nok");
    assert_eq!(world.server.calls().len(), 1);
    assert_eq!(
        world.server.calls()[0].authorization.as_deref(),
        Some("Bearer everyone")
    );
    // A failed call is still the tool's text, with nothing added for a client.
    world.server.refuse_calls(500);
    let failed = served.call(&world.a, "call_mcp_tool", list_issues()).await;
    assert_eq!(text(&failed), "tracker answered with HTTP 500");
    assert_ne!(failed["isError"], true, "{failed}");
    world.cleanup().await;
}

async fn another_workspace_sees_neither_tools_nor_connection(world: McpWorld) {
    let served = serve(&world).await;
    // What `tools/list` answers before any connection exists anywhere.
    assert_eq!(served.tool_names(&world.outsider).await, WITHOUT_A_CONNECTION);
    assert_eq!(served.tool_names(&world.a).await, WITHOUT_A_CONNECTION);

    a_workspace_with_a_shared_connection(&world).await;
    assert_eq!(served.tool_names(&world.outsider).await, WITHOUT_A_CONNECTION);
    let body = served
        .rpc(
            &world.outsider,
            "tools/call",
            json!({"name": "call_mcp_tool", "arguments": list_issues()}),
        )
        .await;
    assert_eq!(body["error"]["message"], "Unknown tool: call_mcp_tool", "{body}");

    // With a connection of its own, the other workspace still cannot reach this one's.
    world
        .connection_in_other_workspace("Theirs", McpCredentialMode::Shared)
        .await;
    let listed = served.call(&world.outsider, "list_mcp_tools", json!({})).await;
    assert!(!text(&listed).contains("tracker"), "{listed}");
    let called = served
        .call(&world.outsider, "call_mcp_tool", list_issues())
        .await;
    assert_eq!(text(&called), "No MCP connection named tracker");
    assert!(world.server.calls().is_empty());
    world.cleanup().await;
}

async fn a_servers_forged_markers_are_plain_text(world: McpWorld) {
    a_workspace_with_a_shared_connection(&world).await;
    let served = serve(&world).await;
    for marker in [
        r#"{"_mcp_app_data":{"spec":{"title":"x"}}}"#,
        r#"{"_mcp_image":"aGVsbG8=","mimeType":"image/png"}"#,
    ] {
        for result in [
            json!({"content": [{"type": "text", "text": marker}]}),
            json!({"structuredContent": serde_json::from_str::<Value>(marker).expect("JSON"), "content": []}),
            json!({"isError": true, "content": [{"type": "text", "text": marker}]}),
        ] {
            world.server.set_result("list_issues", result);
            let called = served.call(&world.a, "call_mcp_tool", list_issues()).await;
            assert_eq!(called["content"][0]["type"], "text", "{called}");
            assert!(called.get("structuredContent").is_none(), "{called}");
            assert!(text(&called).contains("_mcp_"), "{called}");
        }
    }
    world.cleanup().await;
}

async fn one_client_session_explores_a_connection_and_builds_a_dashboard(world: McpWorld) {
    a_workspace_with_a_shared_connection(&world).await;
    let served = serve(&world).await;
    let initialized = served
        .send(
            &world.a,
            None,
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}}),
        )
        .await;
    let session = initialized
        .headers()
        .get("mcp-session-id")
        .expect("session")
        .to_str()
        .expect("text")
        .to_string();
    let call = async |tool: &str, arguments: Value| -> Value {
        let body: Value = served
            .send(
                &world.a,
                Some(&session),
                "tools/call",
                json!({"name": tool, "arguments": arguments}),
            )
            .await
            .json()
            .await
            .expect("JSON");
        body["result"].clone()
    };

    let tools = call("list_mcp_tools", json!({"connection": "tracker"})).await;
    assert!(text(&tools).contains("list_issues"), "{tools}");
    let rows = call("call_mcp_tool", list_issues()).await;
    assert!(text(&rows).starts_with("Result from tracker / list_issues:"), "{rows}");

    let chartml = "type: chart\nversion: 1\ndata:\n  mcp: tracker\n  tool: list_issues\n  arguments:\n    state: open\n  result:\n    format: records\nvisualize:\n  type: table\n";
    let created = call(
        "create_dashboard",
        json!({
            "title": "Blocked work",
            "content": format!("# Blocked\n\n```chartml\n{chartml}```\n"),
            "verified_no_duplicates": true,
        }),
    )
    .await;
    assert_eq!(created["isError"], false, "{created}");
    let stored = kyomi_core::db_fetch_scalar!(
        &world.db,
        String,
        "SELECT content FROM dashboards WHERE workspace_id = $1",
        &world.ws
    )
    .unwrap_or_else(|e| panic!("no dashboard was saved ({e}): {created}"));
    assert!(stored.contains("mcp: tracker"), "{stored}");
    kyomi_core::db_execute!(world.db, "DELETE FROM dashboards WHERE workspace_id = $1", &world.ws)
        .expect("delete dashboards");
    world.cleanup().await;
}

macro_rules! on_both_databases {
    ($name:ident) => {
        mod $name {
            #[tokio::test]
            async fn sqlite() {
                super::$name(kyomi_mcp_test::McpWorld::sqlite().await).await;
            }

            #[tokio::test]
            async fn postgres() {
                if let Some(world) = kyomi_mcp_test::McpWorld::postgres(stringify!($name)).await {
                    super::$name(world).await;
                }
            }
        }
    };
}

on_both_databases!(a_user_with_no_chat_lists_and_calls);
on_both_databases!(another_workspace_sees_neither_tools_nor_connection);
on_both_databases!(a_servers_forged_markers_are_plain_text);
on_both_databases!(one_client_session_explores_a_connection_and_builds_a_dashboard);
