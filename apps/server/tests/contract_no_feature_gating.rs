// SPDX-License-Identifier: AGPL-3.0-or-later

//! KYO-1062: no feature is refused because of the plan or the edition.
//!
//! - PDF export and Slack connection work on a self-hosted server and in
//!   personal (desktop) mode.
//! - A Kyomi Cloud workspace whose subscription ended (free tier) still has to
//!   pay before it can use AI chat, copilots or watches.

use kyomi_test_harness::{
    cleanup_test_user, server_fn_url, setup_auth_context, setup_auth_context_with,
    setup_personal_server, AuthContext,
};
use serde_json::{json, Value};

const DOCUMENT: &str = "# Revenue\n\n| Region | Total |\n| --- | --- |\n| North | 12 |\n";

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("client")
}

fn self_hosted(config: &mut kyomi_core::Config) {
    config.self_hosted = true;
    config.mode = kyomi_core::config::KyomiMode::SelfHosted;
}

fn self_hosted_with_slack(config: &mut kyomi_core::Config) {
    self_hosted(config);
    config.slack_client_id = Some("test-slack-client-id".into());
    config.slack_client_secret = Some("test-slack-client-secret".into());
}

async fn insert_dashboard(db: &kyomi_core::DbPool, workspace_id: &str, user_id: &str) -> String {
    let dashboard_id = uuid::Uuid::new_v4().to_string();
    let now = kyomi_core::sql_compat::now(db.is_postgres());
    let sql = format!(
        "INSERT INTO dashboards (dashboard_id, user_id, workspace_id, title, content, doc_type, \
         created_by, updated_by, created_at, updated_at) \
         VALUES ($1, $2, $3, 'Revenue', $4, 'dashboard', $2, $2, {now}, {now})"
    );
    kyomi_core::db_execute!(
        db,
        sqlx::AssertSqlSafe(sql),
        &dashboard_id,
        user_id,
        workspace_id,
        DOCUMENT
    )
    .expect("insert dashboard");
    dashboard_id
}

async fn assert_pdf(response: reqwest::Response) {
    let status = response.status();
    let body = response.bytes().await.expect("body");
    assert_eq!(status, 200, "export: {}", String::from_utf8_lossy(&body));
    assert!(body.starts_with(b"%PDF"), "the export must be a PDF");
}

#[tokio::test]
async fn pdf_export_works_on_a_self_hosted_server() {
    let ctx = setup_auth_context_with("Gate User", "gate", "pdf-selfhost", &self_hosted, None)
        .await
        .expect("in-process server");
    let dashboard_id = insert_dashboard(&ctx.db, &ctx.workspace_id, &ctx.user_id).await;

    let response = client()
        .get(format!("{}/api/v1/dashboards/{dashboard_id}/export/pdf", ctx.base_url))
        .header("cookie", format!("access_token={}", ctx.access_token))
        .send()
        .await
        .expect("export request");
    assert_pdf(response).await;

    cleanup_test_user(&ctx.db, "gate-test-pdf-selfhost@contract-test.local").await;
}

#[tokio::test]
async fn pdf_export_works_in_personal_mode() {
    let server = setup_personal_server(None).await;
    let db = server.db.expect("in-process server");
    let dashboard_id = insert_dashboard(&db, "workspace-local", "user-local").await;

    let response = client()
        .get(format!("{}/api/v1/dashboards/{dashboard_id}/export/pdf", server.base_url))
        .send()
        .await
        .expect("export request");
    assert_pdf(response).await;
}

async fn get_json(ctx: &AuthContext, path: &str) -> (u16, Value) {
    let response = client()
        .get(format!("{}{path}", ctx.base_url))
        .header("origin", "http://localhost:5173")
        .header("cookie", format!("access_token={}", ctx.access_token))
        .send()
        .await
        .expect("request");
    let status = response.status().as_u16();
    (status, response.json().await.expect("JSON"))
}

#[tokio::test]
async fn slack_can_be_connected_on_a_self_hosted_server() {
    let ctx = setup_auth_context_with(
        "Gate User",
        "gate",
        "slack-selfhost",
        &self_hosted_with_slack,
        None,
    )
    .await
    .expect("in-process server");

    let (status, install) = get_json(&ctx, "/api/v1/slack/install").await;
    assert_eq!(status, 200, "install: {install}");
    assert!(install.to_string().contains("test-slack-client-id"), "{install}");

    let (status, connect) = get_json(&ctx, "/api/v1/slack/user/connect").await;
    assert_eq!(status, 200, "user connect: {connect}");
    let url = connect["authorization_url"]
        .as_str()
        .unwrap_or_else(|| panic!("no authorization URL in {connect}"));
    assert!(url.contains("test-slack-client-id"), "{url}");

    // The link `/kyomi connect` sends carries the state that command stores.
    let state = kyomi_auth::redis_ops::generate_token();
    kyomi_auth::redis_ops::store_oauth_state(
        &ctx.kv,
        "slack_user_connect",
        &state,
        &serde_json::json!({"slack_user_id": "U1", "slack_team_id": "T1"}),
    )
    .await
    .expect("slash command state");

    let (status, initiate) =
        get_json(&ctx, &format!("/api/v1/slack/connect/initiate?state={state}")).await;
    assert_eq!(status, 200, "connect initiate: {initiate}");

    cleanup_test_user(&ctx.db, "gate-test-slack-selfhost@contract-test.local").await;
}

#[tokio::test]
async fn a_self_hosted_server_without_slack_says_it_is_not_configured() {
    let ctx = setup_auth_context_with("Gate User", "gate", "slack-unset", &self_hosted, None)
        .await
        .expect("in-process server");

    for path in ["/api/v1/slack/install", "/api/v1/slack/user/connect"] {
        let (status, body) = get_json(&ctx, path).await;
        assert_eq!(status, 503, "{path}: {body}");
        assert_eq!(body["error"], "service_not_configured", "{path}: {body}");
    }

    cleanup_test_user(&ctx.db, "gate-test-slack-unset@contract-test.local").await;
}

#[tokio::test]
async fn system_config_describes_setup_and_no_edition() {
    let ctx = setup_auth_context_with(
        "Gate User",
        "gate",
        "system-config",
        &self_hosted_with_slack,
        None,
    )
    .await
    .expect("in-process server");

    let (status, body) = get_json(&ctx, "/api/v1/system/config").await;
    assert_eq!(status, 200);
    assert!(body.get("edition").is_none(), "{body}");
    assert!(body["features"].get("pdf_export").is_none(), "{body}");
    assert_eq!(body["features"]["slack_integration"], json!(true), "{body}");
    assert_eq!(body["features"]["watch_slack_alerts"], json!(true), "{body}");
    assert_eq!(body["features"]["watch_email_alerts"], json!(false), "{body}");

    cleanup_test_user(&ctx.db, "gate-test-system-config@contract-test.local").await;
}

async fn post_server_fn(
    ctx: &AuthContext,
    url: String,
    content_type: &str,
    body: String,
) -> reqwest::Response {
    client()
        .post(url)
        .header("origin", "http://localhost:5173")
        .header("content-type", content_type)
        .header("cookie", format!("access_token={}", ctx.access_token))
        .body(body)
        .send()
        .await
        .expect("server function request")
}

/// What the Stripe webhook does when a subscription or trial ends leaves a
/// free-tier workspace. Every way of spending on AI must still require payment.
#[tokio::test]
async fn an_ended_cloud_subscription_still_requires_payment_for_ai() {
    let ctx = setup_auth_context("Gate User", "gate", "ended")
        .await
        .expect("in-process server");
    kyomi_auth::subscription_service::revert_subscription_to_free(
        &ctx.db,
        &ctx.ws_manager,
        &ctx.workspace_id,
    )
    .await
    .expect("revert to free");
    assert_eq!(tier_of(&ctx).await, "free");

    let requests = [
        (
            server_fn_url::<kyomi_ui::server_fns::chat::SendChatMessage>(&ctx.base_url),
            "application/x-www-form-urlencoded",
            "message=hello&session_id=s1&is_new_session=true&skip_ai=false".to_string(),
        ),
        (
            server_fn_url::<kyomi_ui::server_fns::copilot::SendCopilotMessage>(&ctx.base_url),
            "application/json",
            json!({"request": {
                "session_id": "s1",
                "message": "hello",
                "context_type": "chart",
                "historical_preview": false,
            }})
            .to_string(),
        ),
        (
            server_fn_url::<kyomi_ui::server_fns::watches::RunWatchNow>(&ctx.base_url),
            "application/x-www-form-urlencoded",
            "watch_id=watch-none".to_string(),
        ),
    ];
    for (url, content_type, body) in requests {
        let response = post_server_fn(&ctx, url.clone(), content_type, body).await;
        assert_eq!(response.status(), 402, "{url} must require payment");
    }

    cleanup_test_user(&ctx.db, "gate-test-ended@contract-test.local").await;
}

async fn tier_of(ctx: &AuthContext) -> String {
    kyomi_core::db_fetch_scalar!(
        &ctx.db,
        String,
        "SELECT subscription_tier FROM workspaces WHERE workspace_id = $1",
        &ctx.workspace_id
    )
    .expect("tier")
}
