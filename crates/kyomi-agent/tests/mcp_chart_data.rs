// SPDX-License-Identifier: AGPL-3.0-or-later

//! `resolve_chart_data` on `mcp` sources (KYO-1039): the real resolver and
//! `call_mcp`, on SQLite and Postgres, with an injected transport standing for
//! the MCP server.

use std::sync::Arc;

use kyomi_agent::tools::QueryContext;
use kyomi_agent::tools::chart_data_resolver::{ChartDataError, resolve_chart_data};
use kyomi_auth::middleware::AuthUser;
use kyomi_mcp_test::{KEY, McpWorld, on_both_databases, structured};
use kyomi_types::mcp_connection::McpCredentialMode;
use serde_json::{Value, json};

fn context(world: &McpWorld, user: &AuthUser) -> QueryContext {
    let mut config = kyomi_core::Config::test_config();
    config.self_hosted = true;
    QueryContext {
        db: world.db.clone(),
        user_id: user.user_id.clone(),
        workspace_id: world.ws.clone(),
        encryption_key: Arc::new(KEY),
        config: Arc::new(config),
        connect_registry: None,
    }
}

async fn resolve(
    world: &McpWorld,
    user: &AuthUser,
    data: Value,
) -> Result<Value, ChartDataError> {
    let spec = json!({"type": "chart", "data": data, "visualize": {"type": "table"}});
    resolve_chart_data(&spec, &context(world, user), &world.authorizer)
        .await
        .map(|resolved| resolved["data"].clone())
}

fn source(connection: &str) -> Value {
    json!({"mcp": connection, "tool": "list_issues",
           "arguments": {"state": "open", "limit": 5},
           "result": {"format": "records", "path": "issues"}})
}

fn issues(count: usize) -> Value {
    let rows: Vec<Value> = (0..count)
        .map(|n| json!({"title": format!("issue {n}"), "points": n}))
        .collect();
    structured(json!({"issues": rows}))
}

async fn shared(world: &McpWorld) {
    let connection = world.connection("Tracker", McpCredentialMode::Shared).await;
    world.shared_token(&connection, "everyone").await;
}

/// The message of an `mcp` source's failure.
fn message(result: Result<Value, ChartDataError>) -> String {
    match result {
        Err(ChartDataError::Mcp { message, .. }) => message,
        other => panic!("expected an MCP failure, got {other:?}"),
    }
}

async fn a_single_source_becomes_inline_rows(world: McpWorld) {
    shared(&world).await;
    world.server.set_result("list_issues", issues(2));

    let data = resolve(&world, &world.a, source("tracker")).await.expect("resolved");
    assert_eq!(data["provider"], "inline");
    let rows = data["rows"].as_array().expect("rows");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1]["title"], "issue 1");
    assert_eq!(rows[1]["points"].as_f64(), Some(1.0));
    let call = &world.server.calls()[0];
    assert_eq!(call.params["name"], "list_issues");
    assert_eq!(call.params["arguments"], json!({"state": "open", "limit": 5}));
    assert_eq!(call.authorization.as_deref(), Some("Bearer everyone"));
    world.cleanup().await;
}

/// The official ClickHouse server sends a string as the text block and again,
/// wrapped, as `structuredContent`.
async fn a_wrapped_string_is_drawn_from_its_text(world: McpWorld) {
    shared(&world).await;
    let text = r#"{"issues":[{"title":"issue 0","points":0}]}"#;
    world.server.set_result(
        "list_issues",
        json!({"structuredContent": {"result": text},
               "content": [{"type": "text", "text": text}]}),
    );
    let data = resolve(&world, &world.a, source("tracker"))
        .await
        .expect("resolved");
    assert_eq!(data["rows"][0]["title"], "issue 0");
    world.cleanup().await;
}

/// ChartML writes a chart's own parameter defaults over each `"$id"` before
/// anything is fetched, and so does the server.
async fn a_charts_own_parameter_defaults_reach_the_tool(world: McpWorld) {
    shared(&world).await;
    world.server.set_result("list_issues", issues(1));
    let mut data = source("tracker");
    data["arguments"] = json!({"state": "$state", "limit": "$top", "note": "a $state"});
    let spec = json!({
        "type": "chart",
        "params": [
            {"id": "state", "type": "text", "label": "State", "default": "say \"open\""},
            {"id": "top", "type": "number", "label": "Top", "default": 5},
        ],
        "data": data,
        "visualize": {"type": "table"},
    });

    resolve_chart_data(&spec, &context(&world, &world.a), &world.authorizer)
        .await
        .expect("resolved");
    assert_eq!(
        world.server.calls()[0].params["arguments"],
        json!({"state": "say \"open\"", "limit": 5, "note": "a $state"})
    );
    world.cleanup().await;
}

async fn named_sources_resolve_beside_a_database_source(world: McpWorld) {
    shared(&world).await;
    world.warehouse().await;
    world.server.set_result("list_issues", issues(1));
    let data = json!({
        "issues": source("tracker"),
        "teams": {"datasource": "warehouse", "query": "SELECT 'Core' AS team, 3 AS size"},
        "mcp": source("tracker"),
        "fixed": {"provider": "inline", "rows": [{"n": 1}]},
    });

    let resolved = resolve(&world, &world.a, data).await.expect("resolved");
    for name in ["issues", "mcp"] {
        assert_eq!(resolved[name]["rows"][0]["title"], "issue 0", "{name}");
    }
    assert_eq!(resolved["teams"]["rows"][0]["team"], "Core");
    assert_eq!(resolved["fixed"]["rows"][0]["n"], 1);
    assert_eq!(world.server.calls().len(), 2);
    world.cleanup().await;
}

async fn each_private_caller_uses_their_own_sign_in(world: McpWorld) {
    let connection = world.connection("Mine", McpCredentialMode::Private).await;
    world.own_token(&connection, &world.a, "token-of-a").await;
    world.server.set_result("list_issues", issues(1));

    resolve(&world, &world.a, source("mine")).await.expect("resolved");
    assert_eq!(
        world.server.calls()[0].authorization.as_deref(),
        Some("Bearer token-of-a")
    );

    world.server.clear();
    assert_eq!(message(resolve(&world, &world.b, source("mine")).await), "Sign in to mine");
    assert!(world.server.seen().is_empty(), "nothing is sent for a signed-out user");
    world.cleanup().await;
}

async fn each_failure_is_the_message_the_browser_shows(world: McpWorld) {
    let shared_connection = world.connection("Tracker", McpCredentialMode::Shared).await;
    assert_eq!(
        message(resolve(&world, &world.a, source("tracker")).await),
        "An admin must sign in to tracker"
    );
    assert_eq!(
        message(resolve(&world, &world.a, source("nobody")).await),
        "No MCP connection named nobody"
    );
    world.shared_token(&shared_connection, "everyone").await;

    let mut call = source("tracker");
    call["tool"] = json!("missing");
    assert_eq!(
        message(resolve(&world, &world.a, call).await),
        "The server has no tool named missing"
    );

    world.server.set_error("list_issues", "boom");
    assert_eq!(
        message(resolve(&world, &world.a, source("tracker")).await),
        "The server answered with an error: boom"
    );

    let world_result = json!({"content": [{"type": "image", "data": ""}]});
    let other = McpWorld::sqlite().await;
    let connection = other.connection("Tracker", McpCredentialMode::Shared).await;
    other.shared_token(&connection, "everyone").await;
    other.server.set_result("list_issues", world_result);
    assert!(
        message(resolve(&other, &other.a, source("tracker")).await)
            .starts_with("The result is not tabular: ")
    );
    other.server.set_result("list_issues", structured(json!({"other": []})));
    let decode = message(resolve(&other, &other.a, source("tracker")).await);
    assert!(decode.contains("issues"), "{decode}");
    other.server.refuse_calls(500);
    assert_eq!(
        message(resolve(&other, &other.a, source("tracker")).await),
        "tracker answered with HTTP 500"
    );

    for (data, expected) in [
        (json!({"mcp": "tracker", "result": {"format": "records"}}), "requires `tool`"),
        (json!({"mcp": "tracker", "tool": "list_issues"}), "requires `result`"),
        (
            json!({"mcp": "tracker", "tool": "list_issues", "arguments": [1],
                   "result": {"format": "records"}}),
            "`arguments` must be an object",
        ),
    ] {
        let got = message(resolve(&other, &other.a, data).await);
        assert!(got.contains(expected), "{got}");
    }
    other.cleanup().await;
    world.cleanup().await;
}

async fn a_table_over_the_row_cap_is_too_large_and_not_cut(world: McpWorld) {
    shared(&world).await;
    world.server.set_result("list_issues", issues(5000));
    let data = resolve(&world, &world.a, source("tracker")).await.expect("at the cap");
    assert_eq!(data["rows"].as_array().map(Vec::len), Some(5000));

    world.server.set_result("list_issues", issues(5001));
    assert_eq!(
        message(resolve(&world, &world.a, source("tracker")).await),
        "The result has more than 5000 rows"
    );
    world.cleanup().await;
}

/// A database source keeps its own failure text, which callers do not show.
async fn a_database_failure_stays_a_database_failure(world: McpWorld) {
    shared(&world).await;
    let result = resolve(
        &world,
        &world.a,
        json!({"datasource": "nothing", "query": "SELECT 1"}),
    )
    .await;
    assert!(matches!(result, Err(ChartDataError::Database(_))), "{result:?}");
    world.cleanup().await;
}

/// A table that names no columns has them in the source's order, as in the
/// browser; one that names them, or calculates, is left as it came.
async fn an_unnamed_table_keeps_the_sources_column_order(world: McpWorld) {
    shared(&world).await;
    world.warehouse().await;
    world.server.set_result(
        "list_issues",
        structured(json!({"columns": ["zeta", "alpha"], "rows": [[1, 2]]})),
    );
    let mut tool = source("tracker");
    tool["result"] = json!({"format": "columns_rows"});
    let database = json!({"datasource": "warehouse", "query": "SELECT 1 AS zeta, 2 AS alpha"});
    let context = context(&world, &world.a);
    let visualize = async |spec: Value| {
        resolve_chart_data(&spec, &context, &world.authorizer)
            .await
            .expect("resolved")["visualize"]
            .clone()
    };

    for data in [
        json!({ "only": tool.clone() }),
        json!({ "only": database.clone() }),
        tool,
        database,
    ] {
        assert_eq!(
            visualize(json!({"data": data, "visualize": {"type": "table"}})).await["columns"],
            json!([{"field": "zeta"}, {"field": "alpha"}])
        );
        for unchanged in [
            json!({"data": data, "visualize": {"type": "table", "columns": ["alpha"]}}),
            json!({"data": data, "visualize": {"type": "bar"}}),
            json!({"data": data, "visualize": {"type": "table"},
                   "transform": {"sql": "SELECT * FROM source"}}),
        ] {
            assert_eq!(visualize(unchanged.clone()).await, unchanged["visualize"]);
        }
    }
    world.cleanup().await;
}

/// A table or metric of one source resolves the same whether or not the chart
/// names the source: the words, the whole numbers, and no name left for ChartML
/// to read a column holding a word as text.
async fn a_table_of_one_source_shows_nan_named_or_not(world: McpWorld) {
    world.warehouse().await;
    let database =
        json!({"datasource": "warehouse", "query": "SELECT 'NaN'::float8 AS v, 2::float8 AS n"});

    let unnamed = resolve(&world, &world.a, database.clone()).await.expect("unnamed");
    assert_eq!(unnamed["rows"], json!([{"v": "NaN", "n": 2}]));
    let named = resolve(&world, &world.a, json!({ "only": database.clone() })).await.expect("named");
    assert_eq!(named, unnamed);
    let metric = json!({"data": {"only": database}, "visualize": {"type": "metric", "value": "v"}});
    let metric = resolve_chart_data(&metric, &context(&world, &world.a), &world.authorizer)
        .await
        .expect("metric");
    assert_eq!(metric["data"], unnamed);
    world.cleanup().await;
}

on_both_databases!(
    a_table_of_one_source_shows_nan_named_or_not,
    an_unnamed_table_keeps_the_sources_column_order,
    a_charts_own_parameter_defaults_reach_the_tool,
    a_single_source_becomes_inline_rows,
    a_wrapped_string_is_drawn_from_its_text,
    named_sources_resolve_beside_a_database_source,
    each_private_caller_uses_their_own_sign_in,
    each_failure_is_the_message_the_browser_shows,
    a_table_over_the_row_cap_is_too_large_and_not_cut,
    a_database_failure_stays_a_database_failure,
);
