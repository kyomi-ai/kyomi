// SPDX-License-Identifier: AGPL-3.0-or-later

//! `mcp` charts in alert emails (KYO-1039), sent to a local mail receiver, on
//! SQLite and Postgres, with an injected transport standing for the MCP server.

use std::sync::Arc;

use kyomi_auth::middleware::AuthUser;
use kyomi_auth::test_mail::{Mail, MailServer};
use kyomi_core::WatchMode;
use kyomi_mcp_test::{KEY, McpWorld, on_both_databases, structured};
use kyomi_types::mcp_connection::McpCredentialMode;
use serde_json::json;

use super::{AlertEmailParams, send_watch_alert_emails};
use crate::tools::QueryContext;

/// The context `deliver_watch_alert` builds: it acts as the watch's creator.
fn context(world: &McpWorld, creator: &AuthUser) -> QueryContext {
    let mut config = kyomi_core::Config::test_config();
    config.self_hosted = true;
    QueryContext {
        db: world.db.clone(),
        user_id: creator.user_id.clone(),
        workspace_id: world.ws.clone(),
        encryption_key: Arc::new(KEY),
        config: Arc::new(config),
        connect_registry: None,
    }
}

fn chart(title: &str, data: &str) -> String {
    format!(
        "```chartml\ntype: chart\nversion: 1\ntitle: {title}\ndata:\n{data}\n\
         visualize:\n  type: bar\n  columns: title\n  rows: points\n```\n"
    )
}

fn mcp_chart(title: &str, connection: &str) -> String {
    chart(
        title,
        &format!(
            "  mcp: {connection}\n  tool: list_issues\n  result: {{ format: records, path: issues }}"
        ),
    )
}

/// The raw message the receiver accepted for one alert.
async fn send(world: &McpWorld, creator: &AuthUser, message: &str) -> Mail {
    let mail = MailServer::start().await;
    let params = AlertEmailParams {
        watch_name: "Weekly",
        alert_title: "Open issues",
        message,
        execution_id: 7,
        frontend_url: "https://app.kyomi.ai",
        creator_email: Some("creator@test.local"),
        mode: WatchMode::Report,
    };
    let sent = send_watch_alert_emails(
        &mail.service(),
        &["reader@test.local"],
        &params,
        &context(world, creator),
        &world.authorizer,
    )
    .await;
    assert!(sent);
    let mut messages = mail.messages();
    assert_eq!(messages.len(), 1);
    if let Ok(keep) = std::env::var("KYOMI_MCP_EVIDENCE_DIR") {
        let id = uuid::Uuid::new_v4().simple();
        std::fs::write(format!("{keep}/alert-{id}.eml"), &messages[0].body).expect("keep mail");
    }
    messages.remove(0)
}

fn serve_issues(world: &McpWorld) {
    world.server.set_result(
        "list_issues",
        structured(json!({"issues": [{"title": "one", "points": 3}]})),
    );
}

/// Whether a chart's picture is shown and attached. The message always carries
/// the Kyomi logo, so any image would not do.
fn has_chart_images(mail: &Mail) -> bool {
    mail.body.contains("cid:chart_") && mail.body.contains("<chart_")
}

async fn a_shared_connections_chart_is_in_the_email(world: McpWorld) {
    let connection = world.connection("Tracker", McpCredentialMode::Shared).await;
    world.shared_token(&connection, "everyone").await;
    serve_issues(&world);

    let mail = send(&world, &world.a, &mcp_chart("Issues", "tracker")).await;
    assert!(has_chart_images(&mail), "{}", mail.body);
    assert_eq!(
        world.server.calls()[0].authorization.as_deref(),
        Some("Bearer everyone")
    );
    world.cleanup().await;
}

async fn a_private_connection_uses_the_creators_sign_in(world: McpWorld) {
    let connection = world.connection("Mine", McpCredentialMode::Private).await;
    world.own_token(&connection, &world.a, "token-of-a").await;
    serve_issues(&world);

    let mail = send(&world, &world.a, &mcp_chart("Issues", "mine")).await;
    assert!(has_chart_images(&mail), "{}", mail.body);
    assert_eq!(
        world.server.calls()[0].authorization.as_deref(),
        Some("Bearer token-of-a")
    );

    world.server.clear();
    let mail = send(&world, &world.b, &mcp_chart("Issues", "mine")).await;
    assert!(mail.body.contains("Sign in to mine"), "{}", mail.body);
    assert!(!has_chart_images(&mail));
    assert!(world.server.seen().is_empty());
    world.cleanup().await;
}

/// The failed chart has its message in its place; the database chart and the
/// text around it are still there.
async fn a_failed_mcp_chart_leaves_the_rest_of_the_email(world: McpWorld) {
    world.connection("Mine", McpCredentialMode::Private).await;
    world.warehouse().await;
    let message = format!(
        "Before.\n\n{}\nBetween.\n\n{}\nAfter.\n",
        mcp_chart("Issues <b>", "mine"),
        chart(
            "Teams",
            "  datasource: warehouse\n  query: SELECT 'core' AS title, 2 AS points"
        ),
    );

    let mail = send(&world, &world.a, &message).await;
    for expected in ["Before.", "Between.", "After.", "Sign in to mine", "Issues &lt;b&gt;"] {
        assert!(mail.body.contains(expected), "{expected}: {}", mail.body);
    }
    assert!(has_chart_images(&mail), "the database chart: {}", mail.body);
    assert!(!mail.body.contains("Chart available"));
    world.cleanup().await;
}

async fn a_servers_message_is_escaped(world: McpWorld) {
    let connection = world.connection("Tracker", McpCredentialMode::Shared).await;
    world.shared_token(&connection, "everyone").await;
    world
        .server
        .set_error("list_issues", "<script>alert(1)</script> & more");

    let mail = send(&world, &world.a, &mcp_chart("Issues", "tracker")).await;
    assert!(mail.body.contains("&lt;script&gt;alert(1)&lt;/script&gt; &amp; more"), "{}", mail.body);
    assert!(!mail.body.contains("<script>"));
    world.cleanup().await;
}

on_both_databases!(
    a_shared_connections_chart_is_in_the_email,
    a_private_connection_uses_the_creators_sign_in,
    a_failed_mcp_chart_leaves_the_rest_of_the_email,
    a_servers_message_is_escaped,
);
