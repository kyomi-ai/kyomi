// SPDX-License-Identifier: AGPL-3.0-or-later

//! Databases and local receivers for the security tests.

use std::time::Duration;

use kyomi_core::{db_execute, db_fetch_scalar, DbPool};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::notifications::AdminNoticeRoute;
pub(super) use crate::test_mail::MailServer;

/// Run a test body against SQLite, and against a Postgres database of its own.
///
/// Its own database because these tests count rows across whole tables.
macro_rules! on_both_databases {
    ($body:ident) => {
        mod $body {
            #[tokio::test]
            async fn sqlite() {
                super::$body(kyomi_test_db::test_pool().await).await;
            }

            #[tokio::test]
            async fn postgres() {
                let name = concat!(module_path!(), "::postgres");
                if let Some(database) =
                    crate::security_tests::support::postgres_database(name).await
                {
                    super::$body(database.pool.clone()).await;
                    database.drop_database().await.expect("drop the test database");
                }
            }
        }
    };
}
pub(super) use on_both_databases;

pub(super) async fn postgres_database(
    test_name: &str,
) -> Option<kyomi_core::test_db::IsolatedTestDatabase> {
    let _ = kyomi_core::constants::load_with_fallback();
    // Says why the server cannot be used, or fails when CI requires it.
    crate::test_pg::postgres_test_pool_or_skip(test_name).await?;
    Some(
        kyomi_core::test_db::IsolatedTestDatabase::create()
            .await
            .expect("create a test database"),
    )
}

pub(super) async fn count(db: &DbPool, sql: &str) -> i64 {
    db_fetch_scalar!(db, i64, sqlx::AssertSqlSafe(sql.to_string())).expect("count")
}

pub(super) async fn execute(db: &DbPool, sql: &str) {
    db_execute!(db, sqlx::AssertSqlSafe(sql.to_string())).expect("execute");
}

/// Wait for a condition that a spawned task will make true.
pub(super) async fn wait_for_count(db: &DbPool, sql: &str, expected: i64) {
    let mut last = -1;
    for _ in 0..500 {
        last = count(db, sql).await;
        if last == expected {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("expected {expected} from `{sql}`, last saw {last}");
}

/// A Slack webhook receiver.
pub(super) struct Slack {
    server: MockServer,
}

impl Slack {
    pub async fn start() -> Self {
        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        Self { server }
    }

    pub fn url(&self) -> String {
        format!("{}/webhook", self.server.uri())
    }

    pub async fn messages(&self) -> Vec<String> {
        self.server
            .received_requests()
            .await
            .expect("recording is on")
            .iter()
            .map(|r| String::from_utf8_lossy(&r.body).into_owned())
            .collect()
    }
}

/// The route a server with this webhook would use; alerts are emailed to
/// `owner@example.com`.
pub(super) fn route(slack_url: Option<String>) -> AdminNoticeRoute {
    let mut config = kyomi_core::Config::test_config();
    config.slack_feedback_webhook_url = slack_url;
    config.support_email = "owner@example.com".to_string();
    config.support_email_set = true;
    AdminNoticeRoute::from_config(&config)
}
