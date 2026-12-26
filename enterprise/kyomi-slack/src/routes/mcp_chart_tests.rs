// SPDX-License-Identifier: LicenseRef-Alytic-Enterprise

//! `mcp` charts in Slack (KYO-1039): a watch alert and the reply of a Slack
//! run, posted to a stand-in for Slack on `127.0.0.1`, on SQLite and Postgres,
//! with an injected transport standing for the MCP server.

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::routing::{get, post};
use kyomi_auth::middleware::AuthUser;
use kyomi_core::platform::{AlertPayload, MessagingPlatform};
use kyomi_core::{WatchMode, db_execute};
use kyomi_mcp_test::{ISSUE_BARS, TOTAL_METRIC, WAREHOUSE_POINTS, chart_block, joined_to_teams, list_issues_source, totalled, KEY, McpWorld, on_both_databases, structured};
use kyomi_types::mcp_connection::McpCredentialMode;
use serde_json::{Value, json};

use super::{SlackContext, SlackReplyTarget, respond_to_slack_query};
use crate::client::SlackClient;
use crate::{SlackPlatform, SlackState};

#[derive(Default)]
struct Received {
    base: Mutex<String>,
    messages: Mutex<Vec<Value>>,
    uploads: Mutex<Vec<Vec<u8>>>,
}

/// A stand-in for the Slack Web API.
async fn slack() -> (Arc<Received>, SlackClient) {
    let received = Arc::new(Received::default());
    let app = Router::new()
        .route(
            "/api/conversations.info",
            get(async || axum::Json(json!({"ok": true,
                "channel": {"id": "C1", "name": "alerts", "is_member": true}}))),
        )
        .route(
            "/api/files.getUploadURLExternal",
            get(async |State(received): State<Arc<Received>>| {
                let base = received.base.lock().expect("base").clone();
                let n = received.uploads.lock().expect("uploads").len();
                axum::Json(json!({"ok": true, "upload_url": format!("{base}/upload"),
                                  "file_id": format!("F{n}")}))
            }),
        )
        .route(
            "/upload",
            post(async |State(received): State<Arc<Received>>, body: Bytes| {
                received.uploads.lock().expect("uploads").push(body.to_vec());
            }),
        )
        .route(
            "/api/files.completeUploadExternal",
            post(async |State(received): State<Arc<Received>>| {
                let n = received.uploads.lock().expect("uploads").len();
                axum::Json(json!({"ok": true, "files": [{"id": format!("F{}", n - 1)}]}))
            }),
        )
        .route(
            "/api/chat.postMessage",
            post(async |State(received): State<Arc<Received>>, axum::Json(body): axum::Json<Value>| {
                received.messages.lock().expect("messages").push(body);
                axum::Json(json!({"ok": true, "ts": "1.0", "channel": "C1"}))
            }),
        )
        .with_state(received.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("address"));
    *received.base.lock().expect("base") = base.clone();
    tokio::spawn(async move { axum::serve(listener, app).await });
    let client = SlackClient::for_stand_in(&base);
    (received, client)
}

fn config() -> kyomi_core::Config {
    let mut config = kyomi_core::Config::test_config();
    config.self_hosted = true;
    config
}

/// Install Slack in the world's workspace and link `user` to it.
async fn install(world: &McpWorld, users: &[&AuthUser]) {
    let token = kyomi_auth::encryption::encrypt_slack_token("xoxb-test", &KEY).expect("encrypt");
    let settings = json!({"team_id": format!("T-{}", world.ws), "bot_token": token});
    kyomi_core::platform::upsert_workspace_integration(
        &world.db,
        &world.ws,
        "slack",
        &settings,
        &users[0].user_id,
    )
    .await
    .expect("integration");
    for user in users {
        db_execute!(
            world.db,
            "INSERT INTO platform_user_links (id, workspace_id, user_id, platform_type, platform_user_id) \
             VALUES ($1, $2, $3, 'slack', $4)",
            format!("link-{}", user.user_id),
            &world.ws,
            &user.user_id,
            format!("U-{}", user.user_id)
        )
        .expect("link");
    }
}

/// Deliver a watch alert created by `creator` and return the posted message.
async fn alert(world: &McpWorld, creator: &AuthUser, markdown: &str) -> (Value, Vec<Vec<u8>>) {
    let (received, client) = slack().await;
    let platform = SlackPlatform::new(
        client,
        world.db.clone(),
        Arc::new(config()),
        Arc::new(KEY),
        None,
        world.authorizer.clone(),
    );
    platform
        .send_alert(
            "C1",
            &AlertPayload {
                watch_name: "Weekly".into(),
                alert_title: "Open issues".into(),
                markdown: markdown.into(),
                charts: vec![],
                execution_id: 7,
                web_url: "https://app.kyomi.ai/inbox?alert=7".into(),
                mode: WatchMode::Alert,
                creator_user_id: creator.user_id.clone(),
                workspace_id: world.ws.clone(),
            },
        )
        .await
        .expect("delivered");
    posted(&received)
}

/// Post `response` as the reply of a Slack run of `user`.
async fn reply(world: &McpWorld, user: &AuthUser, response: &str) -> (Value, Vec<Vec<u8>>) {
    let (received, client) = slack().await;
    let db = world.db.clone();
    let state = SlackState {
        db: db.clone(),
        kv: kyomi_core::kv_store_memory::InMemoryKVStore::new_pool(),
        redis: None,
        config: Arc::new(config()),
        encryption_key: Arc::new(KEY),
        slack_client: client,
        ws_manager: kyomi_auth::websocket::WebSocketManager::new(None, db),
        embedding: kyomi_embed::LazyEmbedding::new(),
        connect_registry: kyomi_datasource_server::ConnectRegistry::new_local(),
        mcp: world.authorizer.clone(),
        platforms: Arc::new(kyomi_core::platform::PlatformRegistry::new()),
    };
    let ctx = SlackContext {
        workspace_id: world.ws.clone(),
        user_id: user.user_id.clone(),
        bot_token: "xoxb-test".into(),
    };
    let target = SlackReplyTarget {
        channel_id: "C1",
        thread_ts: "1.0",
        placeholder_ts: None,
        slack_user_id: "U1",
    };
    respond_to_slack_query(&state, Ok(response.into()), &ctx, &target, "session", "app_mention")
        .await;
    posted(&received)
}

fn posted(received: &Received) -> (Value, Vec<Vec<u8>>) {
    let messages = received.messages.lock().expect("messages").clone();
    assert_eq!(messages.len(), 1, "{messages:?}");
    (messages[0].clone(), received.uploads.lock().expect("uploads").clone())
}

fn chart(title: &str, data: &str) -> String {
    chart_block(title, data, ISSUE_BARS)
}

fn mcp_chart(title: &str, connection: &str) -> String {
    chart(title, &list_issues_source(connection))
}

fn serve_issues(world: &McpWorld) {
    world.server.set_result(
        "list_issues",
        structured(json!({"issues": [{"title": "one", "points": 3}]})),
    );
}

/// The message's blocks of `type`.
fn blocks<'a>(message: &'a Value, kind: &str) -> Vec<&'a Value> {
    message["blocks"]
        .as_array()
        .expect("blocks")
        .iter()
        .filter(|block| block["type"] == kind)
        .collect()
}

fn plain_texts(message: &Value) -> Vec<&str> {
    blocks(message, "section")
        .into_iter()
        .filter(|block| block["text"]["type"] == "plain_text")
        .filter_map(|block| block["text"]["text"].as_str())
        .collect()
}

async fn each_path_draws_the_chart_with_its_users_sign_in(world: McpWorld) {
    let shared = world.connection("Tracker", McpCredentialMode::Shared).await;
    world.shared_token(&shared, "everyone").await;
    let mine = world.connection("Mine", McpCredentialMode::Private).await;
    world.own_token(&mine, &world.a, "token-of-a").await;
    install(&world, &[&world.a, &world.b]).await;
    serve_issues(&world);

    for (connection, token) in [("tracker", "everyone"), ("mine", "token-of-a")] {
        let text = mcp_chart("Issues", connection);
        for sent in [alert(&world, &world.a, &text).await, reply(&world, &world.a, &text).await] {
            let (message, uploads) = sent;
            assert_eq!(blocks(&message, "image").len(), 1, "{message}");
            assert!(uploads[0].starts_with(b"\x89PNG"));
        }
        assert!(
            world.server.calls().iter().all(|call| call.authorization.as_deref()
                == Some(&format!("Bearer {token}"))),
        );
        world.server.clear();
    }

    let text = mcp_chart("Issues", "mine");
    for sent in [alert(&world, &world.b, &text).await, reply(&world, &world.b, &text).await] {
        let (message, uploads) = sent;
        assert_eq!(plain_texts(&message), ["Issues: Sign in to mine"], "{message}");
        assert!(uploads.is_empty());
    }
    assert!(world.server.seen().is_empty());
    world.cleanup().await;
}

async fn a_failed_mcp_chart_leaves_a_database_chart_beside_it(world: McpWorld) {
    world.connection("Mine", McpCredentialMode::Private).await;
    world.warehouse().await;
    install(&world, &[&world.a]).await;
    let text = format!(
        "Before.\n\n{}\nBetween.\n\n{}\nAfter.\n",
        mcp_chart("Issues", "mine"),
        chart(
            "Teams",
            "  datasource: warehouse\n  query: SELECT 'core' AS title, 2 AS points"
        ),
    );
    for sent in [alert(&world, &world.a, &text).await, reply(&world, &world.a, &text).await] {
        let (message, uploads) = sent;
        assert_eq!(plain_texts(&message), ["Issues: Sign in to mine"], "{message}");
        assert_eq!(blocks(&message, "image").len(), 1, "{message}");
        assert_eq!(uploads.len(), 1);
        let body = message.to_string();
        for expected in ["Before.", "Between.", "After."] {
            assert!(body.contains(expected), "{expected}: {body}");
        }
        assert!(!body.contains("view at Kyomi.ai"), "{body}");
    }
    world.cleanup().await;
}

/// A server's long message is one cut block, never read as markup, mentions or
/// the message's own markers, and pushes nothing else out.
async fn a_long_hostile_message_is_one_cut_block(world: McpWorld) {
    let connection = world.connection("Tracker", McpCredentialMode::Shared).await;
    world.shared_token(&connection, "everyone").await;
    world.warehouse().await;
    install(&world, &[&world.a]).await;
    let hostile = format!(
        "<!channel> <<<SLACK_CHART_1>>> <<<SLACK_DIVIDER>>> <<<SLACK_TABLE>>> {}",
        "é".repeat(10_000)
    );
    world.server.set_error("list_issues", &hostile);
    let text = format!(
        "{}\nAfter the failure.\n\n{}",
        mcp_chart("Issues", "tracker"),
        chart(
            "Teams",
            "  datasource: warehouse\n  query: SELECT 'core' AS title, 2 AS points"
        ),
    );

    let (message, _) = alert(&world, &world.a, &text).await;
    let shown = plain_texts(&message);
    assert_eq!(shown.len(), 1, "{message}");
    assert!(shown[0].starts_with("Issues: The server answered with an error: <!channel> <<<"));
    assert!(shown[0].ends_with("..."));
    assert!(shown[0].chars().count() <= crate::client::SLACK_MAX_BLOCK_TEXT_LENGTH);
    assert_eq!(blocks(&message, "image").len(), 1, "{message}");
    assert!(blocks(&message, "divider").is_empty(), "{message}");
    assert!(message.to_string().contains("After the failure."));
    let fallback = message["text"].as_str().expect("fallback");
    assert!(!fallback.contains("<!channel>") && !fallback.contains("é"), "{fallback}");
    world.cleanup().await;
}

/// A metric's value is another server's text in a `mrkdwn` block, so it is
/// shown as written and notifies nobody.
async fn a_metrics_text_is_never_markup(world: McpWorld) {
    let connection = world.connection("Tracker", McpCredentialMode::Shared).await;
    world.shared_token(&connection, "everyone").await;
    install(&world, &[&world.a]).await;
    world.server.set_result(
        "list_issues",
        structured(json!({"issues": [{"title": "<!channel> & <@U1>"}]})),
    );
    let markdown = chart_block(
        "Latest",
        &list_issues_source("tracker"),
        "  type: metric\n  value: title",
    );

    for (message, _) in [
        alert(&world, &world.a, &markdown).await,
        reply(&world, &world.a, &markdown).await,
    ] {
        let blocks = message["blocks"].to_string();
        assert!(blocks.contains("&lt;!channel&gt; &amp; &lt;@U1&gt;"), "{blocks}");
        assert!(!blocks.contains("<!") && !blocks.contains("<@"), "{blocks}");
    }
    world.cleanup().await;
}

async fn a_tables_whole_number_has_no_decimal_point(world: McpWorld) {
    let connection = world.connection("Tracker", McpCredentialMode::Shared).await;
    world.shared_token(&connection, "everyone").await;
    install(&world, &[&world.a]).await;
    serve_issues(&world);
    let markdown = mcp_chart("Issues", "tracker").replace(
        "type: bar\n  columns: title\n  rows: points",
        "type: table",
    );

    let (message, _) = reply(&world, &world.a, &markdown).await;
    let blocks = message["blocks"].to_string();
    assert!(blocks.contains("one"), "{blocks}");
    assert!(!blocks.contains("3.0"), "{blocks}");
    world.cleanup().await;
}

async fn a_slack_table_and_metric_show_calculated_values(world: McpWorld) {
    let connection = world.connection("Tracker", McpCredentialMode::Shared).await;
    world.shared_token(&connection, "everyone").await;
    install(&world, &[&world.a]).await;
    world.warehouse().await;
    world.server.set_result(
        "list_issues",
        structured(json!({"issues": [{"title": "Alphaissue", "points": 3},
                                     {"title": "Betaissue", "points": 4}]})),
    );
    let source = list_issues_source("tracker");
    // Slack draws two charts of a message.
    let metrics = chart_block("Served total", &totalled(&source), TOTAL_METRIC)
        + &chart_block("Stored total", &totalled(WAREHOUSE_POINTS), TOTAL_METRIC);
    let tables = chart_block("Served teams", &joined_to_teams(&source), "  type: table")
        + &chart_block("Stored teams", &joined_to_teams(WAREHOUSE_POINTS), "  type: table");

    for (markdown, values) in [
        (metrics, vec!["*7*", "*30*"]),
        (tables, vec!["Crimson", "Indigo", "Scarlet", "Violet"]),
    ] {
        for (message, _) in [
            alert(&world, &world.a, &markdown).await,
            reply(&world, &world.a, &markdown).await,
        ] {
            let blocks = message["blocks"].to_string();
            for expected in &values {
                assert!(blocks.contains(expected), "{expected}: {blocks}");
            }
            assert!(!blocks.contains("No data") && !blocks.contains("30.0"), "{blocks}");
        }
    }
    world.cleanup().await;
}

on_both_databases!(
    each_path_draws_the_chart_with_its_users_sign_in,
    a_failed_mcp_chart_leaves_a_database_chart_beside_it,
    a_long_hostile_message_is_one_cut_block,
    a_tables_whole_number_has_no_decimal_point,
    a_slack_table_and_metric_show_calculated_values,
    a_metrics_text_is_never_markup,
);
