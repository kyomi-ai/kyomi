// SPDX-License-Identifier: AGPL-3.0-or-later

//! KYO-1062: a self-hosted server with email configured sends watch alerts by
//! email.
//!
//! `deliver_watch_alert` builds its mailer from the `SMTP_*` environment, so
//! the delivery runs in a child process of this test binary with that
//! environment pointing at a local listener. The listener records what the
//! mailer says to it; the message itself is covered in `alert_mcp_tests`.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

use chrono::Utc;
use kyomi_core::platform::PlatformRegistry;
use kyomi_core::{Config, DbPool, WatchMode};

use super::deliver_watch_alert;

const CHILD: &str = "alert::alert_email_gate_tests::deliver_one_email_alert";

/// The child process: one watch alert with email enabled, on a self-hosted
/// server that has SMTP configured.
#[tokio::test]
#[ignore = "run as a child process by self_hosted_server_emails_watch_alerts"]
async fn deliver_one_email_alert() {
    let db = DbPool::connect("sqlite::memory:").await.expect("database");
    let mut config = Config::test_config();
    config.self_hosted = true;
    config.smtp_configured = true;
    let watch = kyomi_core::models::Watch {
        watch_id: "watch-1".into(),
        workspace_id: "ws-1".into(),
        created_by: "user-1".into(),
        name: "Revenue".into(),
        prompt: "Check revenue".into(),
        schedule: "0 9 * * *".into(),
        timezone: None,
        mode: WatchMode::Alert,
        datasource_hints: None,
        queries: None,
        alert_emails: Some("reader@test.local".into()),
        alert_emails_enabled: true,
        enabled: true,
        last_run_at: None,
        last_run_status: None,
        next_run_at: None,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };
    let ws_manager = kyomi_auth::websocket::WebSocketManager::new(None, db.clone());
    let mcp = kyomi_auth::mcp_connection_oauth::McpAuthorizer::production(
        kyomi_core::datasource_registry::Deployment::SelfHosted,
    )
    .expect("MCP transport");
    let email_service = kyomi_auth::email_service::EmailService::from_env();
    deliver_watch_alert(
        &db,
        &Arc::new([0u8; 32]),
        &ws_manager,
        &Arc::new(config),
        &email_service,
        None,
        &mcp,
        &Arc::new(PlatformRegistry::new()),
        &watch,
        1,
        "Revenue is down",
        "Revenue is down",
        "Revenue is down 15%.",
        WatchMode::Alert,
    )
    .await;
}

#[test]
fn self_hosted_server_emails_watch_alerts() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("address").port();
    let (sender, greeted) = mpsc::channel();
    std::thread::spawn(move || {
        for socket in listener.incoming() {
            let mut socket = socket.expect("connection");
            socket.write_all(b"220 localhost\r\n").expect("greeting");
            let mut line = String::new();
            BufReader::new(&socket).read_line(&mut line).expect("EHLO");
            let _ = sender.send(line);
        }
    });

    let status = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args([CHILD, "--exact", "--ignored"])
        .env("SMTP_HOST", "127.0.0.1")
        .env("SMTP_PORT", port.to_string())
        .env("SMTP_USER", "user")
        .env("SMTP_PASSWORD", "password")
        .status()
        .expect("child test");
    assert!(status.success(), "the child delivery failed");

    let line = greeted
        .recv_timeout(Duration::from_secs(5))
        .expect("the server never contacted the mail server");
    assert!(line.starts_with("EHLO"), "{line}");
}
