// SPDX-License-Identifier: AGPL-3.0-or-later

//! `mcp` charts that the server draws for a request (KYO-1039): `render_chart`
//! through `/mcp` and the dashboard PDF export, on SQLite and Postgres, with an
//! injected transport standing for the MCP server.

use std::collections::HashMap;
use std::process::Command;
use std::sync::Arc;

use kyomi_agent::local_agent::LocalAgentHost;
use kyomi_auth::chartml_validation::QueryContext;
use kyomi_auth::dashboard_service::{CreateDashboardParams, create_dashboard_with_context};
use kyomi_auth::middleware::AuthUser;
use kyomi_core::config::SelfHostedEdition;
use kyomi_core::models::DocType;
use kyomi_mcp_test::{TOTAL_METRIC, WAREHOUSE_POINTS, chart_block, ISSUE_BARS, joined_to_teams, totalled, list_issues_source, KEY, McpWorld, on_both_databases, structured};
use kyomi_types::mcp_connection::McpCredentialMode;
use serde_json::{Value, json};

#[path = "support/chat_host.rs"]
mod chat_host;

use chat_host::{OneChatHost, TOKEN};

const JWT_SECRET: &str = "mcp-chart-outputs-contract-secret";

fn configure(config: &mut kyomi_core::Config) {
    use base64::Engine as _;
    config.encryption_key = base64::engine::general_purpose::URL_SAFE.encode(KEY);
    config.jwt_secret = JWT_SECRET.into();
    config.self_hosted = true;
    config.edition = SelfHostedEdition::Enterprise;
}

async fn serve(world: &McpWorld, host: Option<Arc<dyn LocalAgentHost>>) -> String {
    kyomi_test_harness::setup_server_with_mcp_and_local_agents(
        world.db.clone(),
        world.authorizer.clone(),
        &configure,
        host,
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

fn issues() -> Value {
    structured(json!({"issues": [
        {"title": "Alphaissue", "points": 3},
        {"title": "Betaissue", "points": 5},
    ]}))
}

fn table(title: &str, data: &str) -> String {
    chart_block(title, data, "  type: table")
}

/// A JSON-RPC request to Kyomi's `/mcp` as `user`.
fn mcp_request(base: &str, user: &AuthUser, body: Value) -> reqwest::RequestBuilder {
    reqwest::Client::new()
        .post(format!("{base}/mcp"))
        .header("origin", "http://localhost:5173")
        .header("cookie", cookie(user))
        .json(&body)
}

/// A JSON-RPC `render_chart` call of an `mcp` chart on `connection`.
async fn render_chart(
    base: &str,
    user: &AuthUser,
    binding: Option<&str>,
    connection: &str,
) -> Value {
    let yaml = format!(
        "type: chart\nversion: 1\ntitle: Issues\ndata:\n{}\nvisualize:\n  type: bar\n  \
         columns: title\n  rows: points\n",
        list_issues_source(connection)
    );
    let mut request = mcp_request(
        base,
        user,
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
               "params": {"name": "render_chart", "arguments": {"chartml": yaml}}}),
    );
    if let Some(binding) = binding {
        request = request.header("x-kyomi-chat-binding", binding);
    }
    let response = request.send().await.expect("request");
    assert_eq!(response.status(), 200);
    response.json().await.expect("JSON")
}

async fn render_chart_fetches_with_the_callers_sign_in_in_every_way_in(world: McpWorld) {
    let connection = world.connection("Mine", McpCredentialMode::Private).await;
    world.own_token(&connection, &world.a, "token-of-a").await;
    world.server.set_result("list_issues", issues());

    let mut hosts = Vec::new();
    for session_type in ["chat", "dashboard_copilot"] {
        let session_id = format!("{session_type}-{}", world.ws);
        kyomi_auth::chat_service::create_session_with_id(
            &world.db,
            &world.a.user_id,
            &world.ws,
            &session_id,
            None,
            session_type,
            None,
        )
        .await
        .expect("session");
        let host: Arc<dyn LocalAgentHost> = Arc::new(OneChatHost { session_id });
        hosts.push((serve(&world, Some(host)).await, Some(TOKEN)));
    }
    hosts.push((serve(&world, None).await, None));

    for (base, binding) in &hosts {
        world.server.clear();
        let body = render_chart(base, &world.a, *binding, "mine").await;
        assert_eq!(body["result"]["content"][0]["type"], "image", "{body}");
        let calls = world.server.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].authorization.as_deref(), Some("Bearer token-of-a"));

        world.server.clear();
        let body = render_chart(base, &world.b, None, "mine").await;
        let text = body["result"]["content"][0]["text"].as_str().expect("text");
        assert!(text.contains("\"Sign in to mine: "), "{body}");
        assert!(text.contains("/settings/mcp?open=mine\""), "{body}");
        assert!(world.server.seen().is_empty());
    }
    world.cleanup().await;
}

/// The export of `dashboard_id` for `user`.
async fn export_pdf(
    base: &str,
    user: &AuthUser,
    dashboard_id: &str,
    parameters: Option<Value>,
) -> Vec<u8> {
    let mut request = reqwest::Client::new()
        .get(format!("{base}/api/v1/dashboards/{dashboard_id}/export/pdf"))
        .header("cookie", cookie(user));
    if let Some(parameters) = parameters {
        request = request.query(&[("parameters", parameters.to_string())]);
    }
    let response = request.send().await.expect("request");
    assert_eq!(response.status(), 200, "export");
    response.bytes().await.expect("PDF").to_vec()
}

/// The text `pdftotext` reads in the export of `dashboard_id` for `user`.
async fn export(base: &str, user: &AuthUser, dashboard_id: &str, parameters: Option<Value>) -> String {
    let pdf = export_pdf(base, user, dashboard_id, parameters).await;
    let path = std::env::temp_dir().join(format!("kyomi-mcp-export-{}.pdf", uuid::Uuid::new_v4()));
    std::fs::write(&path, &pdf).expect("write PDF");
    let out = Command::new("pdftotext")
        .arg(&path)
        .arg("-")
        .output()
        .expect("pdftotext not found — install poppler-utils");
    std::fs::remove_file(&path).expect("remove PDF");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// The pictures in the export of `dashboard_id` for `user`, in page order.
async fn pictures(base: &str, user: &AuthUser, dashboard_id: &str) -> Vec<Vec<u8>> {
    let pdf = export_pdf(base, user, dashboard_id, None).await;
    let dir = std::env::temp_dir().join(format!("kyomi-mcp-pictures-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir).expect("scratch directory");
    std::fs::write(dir.join("export.pdf"), &pdf).expect("write PDF");
    let out = Command::new("pdfimages")
        .args(["-png", "export.pdf", "picture"])
        .current_dir(&dir)
        .status()
        .expect("pdfimages not found — install poppler-utils");
    assert!(out.success());
    let mut paths: Vec<_> = std::fs::read_dir(&dir)
        .expect("pictures")
        .map(|entry| entry.expect("picture").path())
        .filter(|path| path.extension().is_some_and(|e| e == "png"))
        .collect();
    paths.sort();
    let pictures = paths
        .iter()
        .map(|path| std::fs::read(path).expect("picture"))
        .collect();
    std::fs::remove_dir_all(&dir).expect("remove scratch directory");
    pictures
}

async fn dashboard(world: &McpWorld, owner: &AuthUser, content: &str) -> String {
    let mut config = kyomi_core::Config::test_config();
    configure(&mut config);
    let context = QueryContext {
        db: world.db.clone(),
        user_id: owner.user_id.clone(),
        workspace_id: world.ws.clone(),
        encryption_key: Arc::new(KEY),
        config: Arc::new(config),
        connect_registry: None,
    };
    create_dashboard_with_context(CreateDashboardParams {
        db: &world.db,
        user_id: &owner.user_id,
        workspace_id: &world.ws,
        title: "Weekly",
        content,
        doc_type: DocType::Dashboard,
        embed: None,
        validation_context: Some(&context),
    })
    .await
    .expect("dashboard")
}

async fn a_pdf_has_the_database_chart_and_the_mcp_chart_of_its_requester(world: McpWorld) {
    let connection = world.connection("Mine", McpCredentialMode::Private).await;
    world.own_token(&connection, &world.a, "token-of-a").await;
    world.warehouse().await;
    world.server.set_result("list_issues", issues());
    let content = table("Teams", "  datasource: warehouse\n  query: SELECT 'Gammateam' AS team")
        + &table("Open issues", &list_issues_source("mine"))
        + "After the charts.\n";
    let base = serve(&world, None).await;

    let mine = dashboard(&world, &world.a, &content).await;
    let text = export(&base, &world.a, &mine, None).await;
    for expected in ["Gammateam", "Alphaissue", "Betaissue", "After the charts."] {
        assert!(text.contains(expected), "{expected}: {text}");
    }
    // Whole numbers print as the browser prints them.
    assert!(!text.contains("3.0") && !text.contains("5.0"), "{text}");
    assert_eq!(
        world.server.calls()[0].authorization.as_deref(),
        Some("Bearer token-of-a")
    );

    world.server.clear();
    let theirs = dashboard(&world, &world.b, &content).await;
    let text = export(&base, &world.b, &theirs, None).await;
    for expected in ["Gammateam", "Open issues", "Sign in to mine", "After the charts."] {
        assert!(text.contains(expected), "{expected}: {text}");
    }
    assert!(!text.contains("Alphaissue"), "{text}");
    assert!(world.server.seen().is_empty());
    world.cleanup().await;
}

/// The picture of an MCP chart is that of its rows written into the chart, so
/// the rows are in it, not an empty frame.
async fn a_pdf_draws_an_mcp_chart_with_its_rows(world: McpWorld) {
    let connection = world.connection("Tracker", McpCredentialMode::Shared).await;
    world.shared_token(&connection, "everyone").await;
    world.server.set_result("list_issues", issues());
    let base = serve(&world, None).await;
    let drawn = async |data: &str| {
        let content = chart_block("Issues", data, ISSUE_BARS);
        let id = dashboard(&world, &world.a, &content).await;
        pictures(&base, &world.a, &id).await
    };

    let fetched = drawn(&list_issues_source("tracker")).await;
    let written = drawn(
        "  provider: inline\n  rows: [{ title: Alphaissue, points: 3 }, { title: Betaissue, points: 5 }]",
    )
    .await;
    let other = drawn("  provider: inline\n  rows: [{ title: Alphaissue, points: 9 }]").await;
    assert!(!fetched.is_empty());
    assert!(fetched == written, "the fetched rows are not what was drawn");
    assert!(fetched != other, "the pictures do not depend on the rows");
    world.cleanup().await;
}

/// A server's message and a chart's title reach the page as written, however
/// much they look like Typst or markdown.
async fn a_pdf_shows_a_hostile_message_as_text(world: McpWorld) {
    let connection = world.connection("Tracker", McpCredentialMode::Shared).await;
    world.shared_token(&connection, "everyone").await;
    let message = "boom ] ) #panic() // \"quoted\" \\ <<<SLACK_CHART_0>>>\n\n# heading | a |";
    world.server.set_error("list_issues", message);
    let content = table("\"Odd ] ( title //\"", &list_issues_source("tracker")) + "After the charts.\n";
    let base = serve(&world, None).await;
    let id = dashboard(&world, &world.a, &content).await;

    let text = export(&base, &world.a, &id, None).await;
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    for expected in [
        "Odd ] ( title //",
        "boom ] ) #panic() //",
        "<<<SLACK_CHART_0>>>",
        "# heading | a |",
        "After the charts.",
    ] {
        assert!(flat.contains(expected), "{expected}: {flat}");
    }
    world.cleanup().await;
}

/// What the dashboard viewer sends, and what the browser would post for the
/// same YAML, reach the tool.
async fn a_pdf_sends_parameters_as_the_browser_does(world: McpWorld) {
    let connection = world.connection("Tracker", McpCredentialMode::Shared).await;
    world.shared_token(&connection, "everyone").await;
    world.warehouse().await;
    world.server.set_result("list_issues", issues());
    let params = "```chartml\ntype: params\nversion: 1\nname: filters\nparams:\n  \
                  - { id: state, type: text, label: State, default: open }\n  \
                  - { id: limit, type: number, label: Limit, default: 10 }\n  \
                  - { id: team, type: text, label: Team, default: Epsilonteam }\n```\n\n";
    let call = "tool: list_issues\n  arguments:\n    state: '{{state}}'\n    \
                text: \"{{limit}}\"\n    nested: { words: [\"a {{state}} b\"] }\n  \
                result: { format: records, path: issues }";
    let single = table("Single", &format!("  mcp: tracker\n  {call}"));
    let named_call = call.replace("\n  ", "\n    ");
    let named = table(
        "Named",
        &format!(
            "  issues:\n    mcp: tracker\n    {named_call}\n  teams:\n    datasource: warehouse\n    \
             query: \"SELECT 'x' AS title WHERE 1 / (CASE WHEN '{{{{team}}}}' = 'Epsilonteam' THEN 1 ELSE 0 END) = 1\""
        ),
    )
    .replace(
        "visualize:\n  type: table",
        "transform:\n  sql: SELECT title, 1 AS n FROM teams\nvisualize:\n  type: bar\n  columns: title\n  rows: n",
    );
    let content = format!("{params}{single}{named}");
    let base = serve(&world, None).await;
    let id = dashboard(&world, &world.a, &content).await;

    let sent = json!({"state": "closed", "limit": "25", "team": "Epsilonteam"});
    let text = export(&base, &world.a, &id, Some(sent)).await;

    let expected = json!({"state": "closed", "text": "25", "nested": {"words": ["a closed b"]}});
    let calls = world.server.calls();
    assert_eq!(calls.len(), 2);
    for call in &calls {
        assert_eq!(call.params["arguments"], expected);
    }
    // The joined database query divides by zero unless it took its value.
    assert!(!text.contains("Chart unavailable"), "{text}");
    world.cleanup().await;
}

/// A value that breaks the chart's YAML is that chart's failure: the tool is
/// not called with the placeholder.
async fn a_pdf_never_calls_a_tool_with_a_placeholder(world: McpWorld) {
    let connection = world.connection("Tracker", McpCredentialMode::Shared).await;
    world.shared_token(&connection, "everyone").await;
    world.server.set_result("list_issues", issues());
    let params = "```chartml\ntype: params\nversion: 1\nname: filters\nparams:\n  \
                  - { id: team, type: text, label: Team, default: core }\n```\n\n";
    let single = table(
        "Single",
        "  mcp: tracker\n  tool: list_issues\n  arguments:\n    team: '{{team}}'\n  \
         result: { format: records, path: issues }",
    );
    let content = format!("{params}{single}After the chart.\n");
    let base = serve(&world, None).await;
    let id = dashboard(&world, &world.a, &content).await;
    world.server.clear();

    let sent = json!({"team": "O'Brien"});
    let text = export(&base, &world.a, &id, Some(sent)).await;

    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    for expected in ["Single", "parameter values make its YAML invalid", "After the chart."] {
        assert!(flat.contains(expected), "{expected}: {flat}");
    }
    assert!(world.server.seen().is_empty());
    world.cleanup().await;
}

/// A JSON-RPC `render_chart` call by a client that draws charts itself.
async fn app_chart(base: &str, user: &AuthUser, data: &str) -> Value {
    let request = |body: Value| mcp_request(base, user, body);
    let apps = json!({"extensions": {"io.modelcontextprotocol/ui":
                      {"mimeTypes": ["text/html;profile=mcp-app"]}}});
    let session = request(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                                 "params": {"capabilities": apps}}))
    .send()
    .await
    .expect("initialize");
    let session = session.headers()["mcp-session-id"].clone();
    let yaml = format!(
        "type: chart\nversion: 1\ntitle: Issues\ndata:\n{data}\nvisualize:\n  type: table\n"
    );
    let response = request(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
                  "params": {"name": "render_chart", "arguments": {"chartml": yaml}}}))
    .header("mcp-session-id", session)
    .send()
    .await
    .expect("render_chart");
    let body: Value = response.json().await.expect("JSON");
    let spec = body["result"]["structuredContent"]["spec"].clone();
    assert!(spec.is_object(), "{body}");
    assert!(spec.get("transform").is_none(), "{spec}");
    spec["data"].clone()
}

/// A chart app is sent the rows a join or a calculation ends with.
async fn render_chart_gives_an_app_the_calculated_rows(world: McpWorld) {
    let connection = world.connection("Tracker", McpCredentialMode::Shared).await;
    world.shared_token(&connection, "everyone").await;
    world.warehouse().await;
    world.server.set_result("list_issues", issues());
    let base = serve(&world, None).await;
    let inline = |rows: Value| json!({"provider": "inline", "rows": rows});

    let source = list_issues_source("tracker");
    let data = app_chart(&base, &world.a, &totalled(&source)).await;
    assert_eq!(data, inline(json!([{"total": 8}])));
    let data = app_chart(&base, &world.a, &totalled(WAREHOUSE_POINTS)).await;
    assert_eq!(data, inline(json!([{"total": 30}])));
    let data = app_chart(&base, &world.a, &joined_to_teams(&source)).await;
    assert_eq!(
        data,
        inline(json!([{"title": "Alphaissue", "team": "Crimson"},
                      {"title": "Betaissue", "team": "Indigo"}]))
    );
    let data = app_chart(&base, &world.a, &joined_to_teams(WAREHOUSE_POINTS)).await;
    assert_eq!(
        data,
        inline(json!([{"title": "Deltaissue", "team": "Violet"},
                      {"title": "Gammaissue", "team": "Scarlet"}]))
    );
    world.cleanup().await;
}

/// The tables and metrics of an export show what a join or a calculation ends
/// with, not the rows it starts from.
async fn a_pdf_shows_calculated_values(world: McpWorld) {
    let connection = world.connection("Tracker", McpCredentialMode::Shared).await;
    world.shared_token(&connection, "everyone").await;
    world.warehouse().await;
    world.server.set_result("list_issues", issues());
    let source = list_issues_source("tracker");
    let content = chart_block("Served total", &totalled(&source), TOTAL_METRIC)
        + &chart_block("Stored total", &totalled(WAREHOUSE_POINTS), TOTAL_METRIC)
        + &table("Served teams", &joined_to_teams(&source))
        + &table("Stored teams", &joined_to_teams(WAREHOUSE_POINTS));
    let base = serve(&world, None).await;
    let id = dashboard(&world, &world.a, &content).await;

    let text = export(&base, &world.a, &id, None).await;
    let words: Vec<_> = text.split_whitespace().collect();
    for expected in [
        "8", "30", "Crimson", "Indigo", "Scarlet", "Violet", "Alphaissue", "Deltaissue",
    ] {
        assert!(words.contains(&expected), "{expected}: {text}");
    }
    assert!(!text.contains("No data") && !text.contains("8.0"), "{text}");
    assert!(!text.contains("30.0"), "{text}");
    world.cleanup().await;
}

/// A calculation that cannot run is that chart's alone, and no rows are still
/// "No data".
async fn a_pdf_keeps_the_rest_when_a_calculation_fails(world: McpWorld) {
    world.warehouse().await;
    let broken = format!("{WAREHOUSE_POINTS}\ntransform:\n  sql: SELECT absent FROM source");
    let none = "  datasource: warehouse\n  query: SELECT 'x' AS title, 1 AS points WHERE false";
    let content = chart_block("Broken", &broken, "  type: table")
        + &chart_block("Nothing", &totalled(none), TOTAL_METRIC)
        + &chart_block("Stored total", &totalled(WAREHOUSE_POINTS), TOTAL_METRIC);
    let base = serve(&world, None).await;
    let id = dashboard(&world, &world.a, &content).await;

    let text = export(&base, &world.a, &id, None).await;
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    for expected in ["Chart unavailable: Broken", "No data", "30"] {
        assert!(flat.contains(expected), "{expected}: {flat}");
    }
    assert!(!flat.contains("Gammaissue"), "no uncalculated rows: {flat}");
    world.cleanup().await;
}

on_both_databases!(
    render_chart_fetches_with_the_callers_sign_in_in_every_way_in,
    a_pdf_has_the_database_chart_and_the_mcp_chart_of_its_requester,
    a_pdf_shows_a_hostile_message_as_text,
    a_pdf_sends_parameters_as_the_browser_does,
    a_pdf_never_calls_a_tool_with_a_placeholder,
    render_chart_gives_an_app_the_calculated_rows,
    a_pdf_shows_calculated_values,
    a_pdf_keeps_the_rest_when_a_calculation_fails,
    a_pdf_draws_an_mcp_chart_with_its_rows,
);
