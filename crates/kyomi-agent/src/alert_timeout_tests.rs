// SPDX-License-Identifier: AGPL-3.0-or-later

//! A silent mail server must not stop later watch alert recipients.

use std::sync::Arc;

use kyomi_auth::mcp_connection_oauth::McpAuthorizer;
use kyomi_auth::test_mail::MailServer;
use kyomi_core::{Config, DbPool, WatchMode};

use super::{AlertEmailParams, send_watch_alert_emails};
use crate::tools::QueryContext;

#[tokio::test]
async fn a_second_recipient_is_attempted_after_the_first_times_out() {
    let mail = MailServer::start_silent_once().await;
    let db = DbPool::connect("sqlite::memory:")
        .await
        .expect("in-memory database");
    let mut config = Config::test_config();
    config.self_hosted = true;
    let query_ctx = QueryContext {
        db,
        user_id: "user-1".into(),
        workspace_id: "ws-1".into(),
        encryption_key: Arc::new([0u8; 32]),
        config: Arc::new(config),
        connect_registry: None,
    };
    let mcp = McpAuthorizer::production(kyomi_core::datasource_registry::Deployment::SelfHosted)
        .expect("MCP transport");
    let service = mail.service();
    let mut task = tokio::spawn(async move {
        let watch_name = "Weekly".to_string();
        let alert_title = "Open issues".to_string();
        let message = "Plain alert body".to_string();
        let frontend_url = "https://app.kyomi.ai".to_string();
        let creator_email = "creator@test.local".to_string();
        let params = AlertEmailParams {
            watch_name: &watch_name,
            alert_title: &alert_title,
            message: &message,
            execution_id: 7,
            frontend_url: &frontend_url,
            creator_email: Some(&creator_email),
            mode: WatchMode::Alert,
        };
        send_watch_alert_emails(
            &service,
            &["first@test.local", "second@test.local"],
            &params,
            &query_ctx,
            &mcp,
        )
        .await
    });

    tokio::select! {
        () = mail.wait_for_silent_connection() => {}
        result = &mut task => panic!("watch alert send finished before connecting: {result:?}"),
    }
    tokio::time::pause();
    // Advance past the shared 60 second mail-send limit, then resume before
    // the second recipient's real TCP/TLS exchange.
    tokio::time::advance(std::time::Duration::from_secs(61)).await;
    tokio::time::resume();
    let sent = task.await.expect("watch alert send task");

    assert!(
        sent,
        "the second recipient must still be attempted and succeed after the first times out"
    );
    let messages = mail.messages();
    assert_eq!(messages.len(), 1, "only the second recipient is accepted");
    assert_eq!(messages[0].recipient, "second@test.local");
}
