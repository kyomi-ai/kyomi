// SPDX-License-Identifier: AGPL-3.0-or-later

//! Contract tests for `POST /api/v1/mcp-data` (KYO-1038), on SQLite and
//! Postgres, with an injected transport standing for the MCP server.

use std::collections::HashMap;

use chartml_core::data::DataTable;
use kyomi_auth::middleware::AuthUser;
use kyomi_core::db_execute;
use kyomi_mcp_test::{KEY, McpWorld, on_both_databases, structured};
use kyomi_types::mcp_connection::McpCredentialMode;
use serde_json::{Value, json};

const JWT_SECRET: &str = "mcp-data-contract-secret";

async fn serve(world: &McpWorld) -> String {
    use base64::Engine as _;
    kyomi_test_harness::setup_server_with_mcp(
        world.db.clone(),
        world.authorizer.clone(),
        &|config| {
            config.encryption_key = base64::engine::general_purpose::URL_SAFE.encode(KEY);
            config.jwt_secret = JWT_SECRET.into();
        },
    )
    .await
    .base_url
}

fn cookie(user: &AuthUser) -> String {
    let mut claims = HashMap::new();
    claims.insert("user_id".to_string(), json!(user.user_id));
    claims.insert("email".to_string(), json!(user.email));
    claims.insert("workspace_id".to_string(), json!(user.workspace.workspace_id));
    claims.insert("workspace_roles".to_string(), json!(["workspace_user"]));
    let token = kyomi_auth::jwt::create_access_token_str(&user.user_id, JWT_SECRET, 60, claims)
        .expect("access token");
    format!("access_token={token}")
}

async fn post(base: &str, user: Option<&AuthUser>, body: &Value) -> reqwest::Response {
    let mut request = reqwest::Client::new()
        .post(format!("{base}/api/v1/mcp-data"))
        .header("origin", "http://localhost:5173")
        .json(body);
    if let Some(user) = user {
        request = request.header("cookie", cookie(user));
    }
    request.send().await.expect("request")
}

/// The request a `records` chart makes of the connection `connection`.
fn records(connection: &str) -> Value {
    json!({"connection": connection, "tool": "list_issues",
           "arguments": {"state": "open"}, "result": {"format": "records", "path": "results"}})
}

async fn table(response: reqwest::Response) -> DataTable {
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.headers()[reqwest::header::CONTENT_TYPE],
        "application/vnd.apache.arrow.stream"
    );
    let bytes = response.bytes().await.expect("body");
    DataTable::from_ipc_bytes(&bytes).expect("Arrow IPC")
}

/// The status and body of a refusal, which never carries an address or a token.
async fn refusal(response: reqwest::Response, status: u16, code: &str) -> Value {
    let got = response.status();
    let text = response.text().await.expect("body");
    assert_eq!(got, status, "{text}");
    for secret in ["mcp.example.com", "everyone", "token-of-a", "stale"] {
        assert!(!text.contains(secret), "{secret} in {text}");
    }
    let body: Value = serde_json::from_str(&text).expect("JSON");
    assert_eq!(body["code"], code, "{body}");
    body
}

fn issues() -> Value {
    structured(json!({"results": [
        {"title": "one", "points": 3},
        {"title": "two", "points": 5},
    ]}))
}

async fn shared(world: &McpWorld) {
    let connection = world.connection("Tracker", McpCredentialMode::Shared).await;
    world.shared_token(&connection, "everyone").await;
}

async fn each_result_format_is_returned_as_arrow(world: McpWorld) {
    shared(&world).await;
    let base = serve(&world).await;

    world.server.set_result("list_issues", issues());
    let got = table(post(&base, Some(&world.a), &records("tracker")).await).await;
    assert_eq!(got.num_rows(), 2);
    assert_eq!(got.get_string(1, "title").as_deref(), Some("two"));
    assert_eq!(got.get_f64(1, "points"), Some(5.0));
    let call = &world.server.calls()[0];
    assert_eq!(call.params["name"], "list_issues");
    assert_eq!(call.params["arguments"], json!({"state": "open"}));
    assert_eq!(call.authorization.as_deref(), Some("Bearer everyone"));

    // `arguments` may be left out.
    world.server.clear();
    world.server.set_result(
        "list_issues",
        json!({"content": [{"type": "text", "text": r#"{"columns":["day","n"],"rows":[["Mon",1]]}"#}]}),
    );
    let body = json!({"connection": "tracker", "tool": "list_issues", "result": {"format": "columns_rows"}});
    let got = table(post(&base, Some(&world.a), &body).await).await;
    assert_eq!(got.field_names(), ["day", "n"]);
    assert_eq!(world.server.calls()[0].params["arguments"], json!({}));

    world.server.set_result(
        "list_issues",
        json!({"content": [{"type": "text", "text": "day,n\nMon,1\nTue,2\n"}]}),
    );
    let body = json!({"connection": "tracker", "tool": "list_issues", "result": {"format": "csv"}});
    let got = table(post(&base, Some(&world.a), &body).await).await;
    assert_eq!(got.num_rows(), 2);
    world.cleanup().await;
}

/// The answer of the official ClickHouse server: a string, sent both as the
/// text block and wrapped as `structuredContent`.
async fn a_string_the_server_also_wraps_becomes_a_table(world: McpWorld) {
    shared(&world).await;
    let base = serve(&world).await;
    let text = r#"{"columns":["region","orders"],"rows":[["east",3],["west",5]]}"#;
    world.server.set_result(
        "list_issues",
        json!({"structuredContent": {"result": text},
               "content": [{"type": "text", "text": text}]}),
    );
    let body = json!({"connection": "tracker", "tool": "list_issues", "result": {"format": "columns_rows"}});
    let got = table(post(&base, Some(&world.a), &body).await).await;
    assert_eq!(got.field_names(), ["region", "orders"]);
    assert_eq!(got.get_f64(1, "orders"), Some(5.0));
    world.cleanup().await;
}

async fn the_route_authenticates_as_query_arrow_does(world: McpWorld) {
    shared(&world).await;
    let base = serve(&world).await;
    assert_eq!(post(&base, None, &records("tracker")).await.status(), 401);

    db_execute!(
        world.db,
        "UPDATE workspaces SET subscription_status = 'past_due' WHERE workspace_id = $1",
        &world.ws
    )
    .expect("lapse");
    assert_eq!(post(&base, Some(&world.a), &records("tracker")).await.status(), 402);
    assert!(world.server.seen().is_empty());
    world.cleanup().await;
}

async fn each_private_viewer_uses_their_own_sign_in(world: McpWorld) {
    let connection = world.connection("Mine", McpCredentialMode::Private).await;
    world.own_token(&connection, &world.a, "token-of-a").await;
    let base = serve(&world).await;
    world.server.set_result("list_issues", issues());

    table(post(&base, Some(&world.a), &records("mine")).await).await;
    assert_eq!(
        world.server.calls()[0].authorization.as_deref(),
        Some("Bearer token-of-a")
    );

    world.server.clear();
    let body = refusal(
        post(&base, Some(&world.b), &records("mine")).await,
        403,
        "not_signed_in",
    )
    .await;
    assert_eq!(body["error"], "Sign in to mine");
    assert_eq!(body["can_sign_in"], true);
    assert!(world.server.seen().is_empty(), "no one else's token is used");

    world.own_token(&connection, &world.b, "token-of-b").await;
    table(post(&base, Some(&world.b), &records("mine")).await).await;
    assert_eq!(
        world.server.calls()[0].authorization.as_deref(),
        Some("Bearer token-of-b")
    );
    world.cleanup().await;
}

async fn sign_in_errors_say_who_can_sign_in(world: McpWorld) {
    world.connection("Unset", McpCredentialMode::Shared).await;
    let shared = world.connection("Ours", McpCredentialMode::Shared).await;
    world.shared_token(&shared, "stale").await;
    let private = world.connection("Mine", McpCredentialMode::Private).await;
    world.own_token(&private, &world.a, "stale").await;
    let base = serve(&world).await;

    let body = refusal(
        post(&base, Some(&world.a), &records("unset")).await,
        403,
        "not_signed_in",
    )
    .await;
    assert_eq!(body["error"], "An admin must sign in to unset");
    assert_eq!(body.get("can_sign_in"), None);

    world.server.refuse_calls(401);
    let body = refusal(
        post(&base, Some(&world.a), &records("ours")).await,
        403,
        "needs_sign_in_again",
    )
    .await;
    assert_eq!(body["error"], "An admin must sign in to ours again");
    assert_eq!(body.get("can_sign_in"), None);
    let body = refusal(
        post(&base, Some(&world.a), &records("mine")).await,
        403,
        "needs_sign_in_again",
    )
    .await;
    assert_eq!(body["error"], "Sign in to mine again");
    assert_eq!(body["can_sign_in"], true);
    world.cleanup().await;
}

async fn every_other_failure_has_its_status_and_code(world: McpWorld) {
    shared(&world).await;
    world
        .connection_in_other_workspace("Theirs", McpCredentialMode::Shared)
        .await;
    let base = serve(&world).await;
    let send = async |body: Value| post(&base, Some(&world.a), &body).await;

    for slug in ["absent", "theirs"] {
        let body = refusal(send(records(slug)).await, 404, "connection_not_found").await;
        assert_eq!(body["error"], format!("No MCP connection named {slug}"));
    }

    let mut unknown = records("tracker");
    unknown["tool"] = json!("nope");
    let body = refusal(send(unknown).await, 422, "tool_not_found").await;
    assert_eq!(body["error"], "The server has no tool named nope");

    world.server.set_tools(vec![json!({"name": "list_issues", "inputSchema": {
        "type": "object",
        "properties": {"state": {"type": "string", "x-mcp-header": "State"}}
    }})]);
    let mut wrong = records("tracker");
    wrong["arguments"] = json!({"state": 1.5});
    let body = refusal(send(wrong).await, 422, "invalid_arguments").await;
    assert!(body["error"].as_str().unwrap_or_default().starts_with("The argument state "), "{body}");
    world.server.set_tools(vec![kyomi_mcp_test::list_issues_tool()]);

    world.server.set_result(
        "list_issues",
        json!({"isError": true, "content": [{"type": "text", "text": "<b>boom</b>"}]}),
    );
    let body = refusal(send(records("tracker")).await, 422, "remote_error").await;
    assert_eq!(body["error"], "The server answered with an error: <b>boom</b>");

    world.server.set_result("list_issues", json!({"content": []}));
    refusal(send(records("tracker")).await, 422, "not_tabular").await;

    world
        .server
        .set_result("list_issues", structured(json!({"results": 7})));
    let body = refusal(send(records("tracker")).await, 422, "decode_failed").await;
    assert!(body["error"].as_str().unwrap_or_default().contains("records"), "{body}");

    world.server.set_error("list_issues", "rpc boom");
    let body = refusal(send(records("tracker")).await, 422, "remote_error").await;
    assert_eq!(body["error"], "The server answered with an error: rpc boom");

    // A server that repeats the credential Kyomi sent it does not show it.
    world.server.set_error("list_issues", "rejected Bearer everyone");
    let body = refusal(send(records("tracker")).await, 422, "remote_error").await;
    assert_eq!(body["error"], "The server answered with an error: rejected Bearer [hidden]");
    world.server.clear_error("list_issues");
    world.server.set_result(
        "list_issues",
        json!({"isError": true, "content": [{"type": "text", "text": "rejected Bearer everyone"}]}),
    );
    let body = refusal(send(records("tracker")).await, 422, "remote_error").await;
    assert_eq!(body["error"], "The server answered with an error: rejected Bearer [hidden]");

    // Not 502 or 504: a proxy in front of Kyomi may replace the body of those.
    world.server.refuse_calls(500);
    let body = refusal(send(records("tracker")).await, 503, "unavailable").await;
    assert_eq!(body["error"], "tracker answered with HTTP 500");

    db_execute!(
        world.db,
        "UPDATE mcp_connection_credentials SET encrypted_secret = 'broken' WHERE connection_id IN (SELECT connection_id FROM mcp_connections WHERE workspace_id = $1)",
        &world.ws
    )
    .expect("break the secret");
    let body = refusal(send(records("tracker")).await, 500, "internal").await;
    assert_eq!(body["error"], "The MCP call failed inside Kyomi");
    world.cleanup().await;
}

on_both_databases!(
    each_result_format_is_returned_as_arrow,
    a_string_the_server_also_wraps_becomes_a_table,
    the_route_authenticates_as_query_arrow_does,
    each_private_viewer_uses_their_own_sign_in,
    sign_in_errors_say_who_can_sign_in,
    every_other_failure_has_its_status_and_code,
);
