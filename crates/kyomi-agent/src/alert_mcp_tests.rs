// SPDX-License-Identifier: AGPL-3.0-or-later

//! `mcp` charts in alert emails (KYO-1039), sent to a local mail receiver, on
//! SQLite and Postgres, with an injected transport standing for the MCP server.

use std::sync::Arc;

use kyomi_auth::middleware::AuthUser;
use kyomi_auth::test_mail::{Mail, MailServer};
use kyomi_core::WatchMode;
use kyomi_mcp_test::{ISSUE_BARS, TOTAL_METRIC, WAREHOUSE_POINTS, chart_block, list_issues_source, totalled, KEY, McpWorld, on_both_databases, structured};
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
    chart_block(title, data, ISSUE_BARS)
}

fn mcp_chart(title: &str, connection: &str) -> String {
    chart(title, &list_issues_source(connection))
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

async fn a_metrics_whole_number_has_no_decimal_point(world: McpWorld) {
    let connection = world.connection("Tracker", McpCredentialMode::Shared).await;
    world.shared_token(&connection, "everyone").await;
    serve_issues(&world);
    let message = mcp_chart("Points", "tracker").replace(
        "type: bar\n  columns: title\n  rows: points",
        "type: metric\n  value: points",
    );

    let mail = send(&world, &world.a, &message).await;
    assert!(mail.body.contains(">3</"), "{}", mail.body);
    assert!(!mail.body.contains(">3.0</"), "{}", mail.body);
    world.cleanup().await;
}

/// One item of a ` ```chartml ` block holding a list of charts.
fn item(title: &str, data: &str) -> String {
    let data = data.replace('\n', "\n  ");
    let visualize = ISSUE_BARS.replace('\n', "\n  ");
    format!(
        "- type: chart\n  version: 1\n  title: {title}\n  data:\n  {data}\n  visualize:\n  {visualize}\n"
    )
}

/// The HTML and the images of the email of `message`.
async fn draw(world: &McpWorld, message: &str) -> (String, Vec<(String, Vec<u8>)>) {
    super::process_message_for_email(message, &context(world, &world.a), &world.authorizer).await
}

/// The pictures of an MCP chart are those of its rows written into the chart,
/// so the rows are in them, not an empty frame.
async fn an_mcp_chart_is_drawn_with_its_rows(world: McpWorld) {
    let connection = world.connection("Tracker", McpCredentialMode::Shared).await;
    world.shared_token(&connection, "everyone").await;
    serve_issues(&world);
    // The bytes only: each drawing gives its attachments their own names.
    let pictures = async |data: &str| {
        let (_, images) = draw(&world, &chart("Issues", data)).await;
        images.into_iter().map(|(_, png)| png).collect::<Vec<_>>()
    };

    let fetched = pictures(&list_issues_source("tracker")).await;
    let written = pictures("  rows: [{ title: one, points: 3 }]").await;
    let other = pictures("  rows: [{ title: two, points: 9 }]").await;
    assert_eq!(fetched.len(), 2, "light and dark");
    assert!(fetched == written, "the fetched rows are not what was drawn");
    assert!(fetched != other, "the pictures do not depend on the rows");
    world.cleanup().await;
}

/// A chart drawn from a source its own list defines still has it, beside an
/// MCP chart of the same list.
async fn a_lists_own_source_still_draws_its_chart(world: McpWorld) {
    let connection = world.connection("Tracker", McpCredentialMode::Shared).await;
    world.shared_token(&connection, "everyone").await;
    serve_issues(&world);
    let message = format!(
        "```chartml\n- type: source\n  version: 1\n  name: written\n  provider: inline\n  rows: [{{ title: one, points: 3 }}]\n\
         - type: chart\n  version: 1\n  title: Written\n  data: written\n  visualize:\n    type: bar\n    \
         columns: title\n    rows: points\n{}```\n",
        item("Fetched", &list_issues_source("tracker")),
    );

    let (html, images) = draw(&world, &message).await;
    assert_eq!(images.len(), 4, "light and dark of two charts: {html}");
    assert!(!html.contains("Chart available"), "{html}");
    world.cleanup().await;
}

async fn every_chart_of_a_list_is_drawn_in_order(world: McpWorld) {
    let connection = world.connection("Tracker", McpCredentialMode::Shared).await;
    world.shared_token(&connection, "everyone").await;
    world.connection("Mine", McpCredentialMode::Private).await;
    world.warehouse().await;
    serve_issues(&world);
    let message = format!(
        "```chartml\n{}{}{}```\n",
        item("First", &list_issues_source("mine")),
        item(
            "Second",
            "  datasource: warehouse\n  query: SELECT 'core' AS title, 2 AS points"
        ),
        item("Third", &list_issues_source("tracker")),
    );

    let (html, images) = draw(&world, &message).await;
    let at = |needle: &str| {
        html.find(needle)
            .unwrap_or_else(|| panic!("{needle}: {html}"))
    };
    assert!(at("Sign in to mine") < at("cid:chart_1_light"));
    assert!(at("cid:chart_1_light") < at("cid:chart_2_light"));
    assert!(!html.contains("Chart available"), "{html}");
    let ids: std::collections::HashSet<_> = images.iter().map(|(id, _)| id).collect();
    assert_eq!((images.len(), ids.len()), (4, 4), "light and dark of two charts");
    world.cleanup().await;
}

async fn the_chart_limit_counts_the_charts_of_a_list(world: McpWorld) {
    let connection = world.connection("Tracker", McpCredentialMode::Shared).await;
    world.shared_token(&connection, "everyone").await;
    serve_issues(&world);
    let source = list_issues_source("tracker");
    let list: String = (1..=4).map(|n| item(&format!("Chart {n}"), &source)).collect();
    let message = format!("```chartml\n{list}```\n\n{}", mcp_chart("Fifth", "tracker"));

    let (html, _) = draw(&world, &message).await;
    for drawn in 0..3 {
        assert!(html.contains(&format!("cid:chart_{drawn}_light")), "{html}");
    }
    assert!(!html.contains("cid:chart_3_"), "{html}");
    assert_eq!(html.matches("[Chart available - view in Kyomi]").count(), 2, "{html}");
    assert_eq!(world.server.calls().len(), 3);
    world.cleanup().await;
}

async fn a_calculated_metric_shows_its_result(world: McpWorld) {
    let connection = world.connection("Tracker", McpCredentialMode::Shared).await;
    world.shared_token(&connection, "everyone").await;
    world.warehouse().await;
    world.server.set_result(
        "list_issues",
        structured(json!({"issues": [{"title": "one", "points": 3}, {"title": "two", "points": 4}]})),
    );
    let message = chart_block("Served", &totalled(&list_issues_source("tracker")), TOTAL_METRIC)
        + &chart_block("Stored", &totalled(WAREHOUSE_POINTS), TOTAL_METRIC);

    let (html, _) = draw(&world, &message).await;
    assert!(html.contains(">7</") && html.contains(">30</"), "{html}");
    assert!(!html.contains("No data"), "{html}");
    world.cleanup().await;
}

on_both_databases!(
    a_shared_connections_chart_is_in_the_email,
    a_private_connection_uses_the_creators_sign_in,
    a_failed_mcp_chart_leaves_the_rest_of_the_email,
    a_servers_message_is_escaped,
    a_metrics_whole_number_has_no_decimal_point,
    every_chart_of_a_list_is_drawn_in_order,
    a_lists_own_source_still_draws_its_chart,
    the_chart_limit_counts_the_charts_of_a_list,
    a_calculated_metric_shows_its_result,
    an_mcp_chart_is_drawn_with_its_rows,
);
