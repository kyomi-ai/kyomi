// SPDX-License-Identifier: AGPL-3.0-or-later

//! KYO-1083: a scheduled watch that fails gets one second try and, if that
//! fails too, one failure email per failing streak.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use kyomi_core::{Config, DbPool};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use tracing::Level;

use super::*;
use crate::test_support::{FakeHttpServer, RecordedRequest, loaded_embedding, seed_user_and_workspace, test_pool};
use crate::watch_execution::{RunKind, WatchRunEnv, execute_watch_with};

#[derive(Clone, Copy, PartialEq, Eq)]
enum ModelReply {
    /// Provider HTTP 500 with internal-looking text in the body.
    ProviderError,
    /// Every answer asks for a query against a datasource that does not
    /// exist, so the tool failure guard stops the run.
    GuardFail,
    /// The watch completes with a report.
    Report,
    /// The watch completes and finds nothing to report.
    NoAlert,
}

fn model_answer(reply: ModelReply) -> (u16, String) {
    let usage = json!({"prompt_tokens": 10, "completion_tokens": 5});
    match reply {
        ModelReply::ProviderError => (
            500,
            json!({"error": {"message": "upstream failed for postgres://user:secret@10.0.0.5:5432/prod"}})
                .to_string(),
        ),
        ModelReply::GuardFail => {
            let tool_call = json!({
                "id": "call_1",
                "type": "function",
                "function": {
                    "name": "query_datasource",
                    "arguments": "{\"datasource\":\"missing\",\"sql_query\":\"SELECT 1\"}"
                }
            });
            (
                200,
                json!({
                    "choices": [{
                        "message": {"role": "assistant", "content": null, "tool_calls": [tool_call]},
                        "finish_reason": "tool_calls"
                    }],
                    "usage": usage
                })
                .to_string(),
            )
        }
        ModelReply::Report => (
            200,
            json!({
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": json!({
                            "should_alert": true,
                            "alert_title": "Daily Revenue Report",
                            "summary": "Revenue is steady.",
                            "alert_message": "Revenue is steady this morning."
                        }).to_string()
                    },
                    "finish_reason": "stop"
                }],
                "usage": usage
            })
            .to_string(),
        ),
        ModelReply::NoAlert => (
            200,
            json!({
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": "{\"should_alert\": false, \"reason\": \"all normal\"}"
                    },
                    "finish_reason": "stop"
                }],
                "usage": usage
            })
            .to_string(),
        ),
    }
}

struct FakeModel {
    server: FakeHttpServer,
    reply: Arc<Mutex<ModelReply>>,
}

impl FakeModel {
    async fn start(initial: ModelReply) -> Self {
        let reply = Arc::new(Mutex::new(initial));
        let current = reply.clone();
        let server = FakeHttpServer::start(move |req: &RecordedRequest| {
            if req.method == "POST" && req.path.ends_with("/chat/completions") {
                model_answer(*current.lock().unwrap())
            } else {
                (404, "{}".to_string())
            }
        })
        .await;
        Self { server, reply }
    }

    fn set(&self, reply: ModelReply) {
        *self.reply.lock().unwrap() = reply;
    }

    fn base_url(&self) -> String {
        self.server.base_url.clone()
    }
}

fn config(model: &FakeModel, self_hosted: bool) -> Arc<Config> {
    let mut c = Config::test_config();
    c.self_hosted = self_hosted;
    c.llm_provider = Some("openai".into());
    c.llm_api_key = Some("test-key".into());
    c.llm_model = Some("fake-model".into());
    c.llm_base_url = Some(model.base_url());
    Arc::new(c)
}

async fn scheduler(db: &DbPool, config: Arc<Config>) -> Arc<WatchScheduler> {
    Arc::new(WatchScheduler::new(WatchSchedulerDeps {
        db: db.clone(),
        kv: kyomi_core::kv_store_memory::InMemoryKVStore::new_pool(),
        encryption_key: Arc::new([7u8; 32]),
        embedding: loaded_embedding(),
        ws_manager: kyomi_auth::websocket::WebSocketManager::new(None, db.clone()),
        config,
        connect_registry: None,
        platforms: Arc::new(kyomi_core::platform::PlatformRegistry::new()),
        mcp: crate::test_support::test_mcp(),
        cancel: CancellationToken::new(),
    }))
}

async fn insert_watch(
    db: &DbPool,
    watch_id: &str,
    name: &str,
    mode: &str,
    schedule: &str,
    timezone: Option<&str>,
    next_run_at: DateTime<Utc>,
) {
    sqlx::query(
        "INSERT INTO watches \
         (watch_id, workspace_id, created_by, name, prompt, schedule, timezone, mode, enabled, \
          alert_emails, alert_emails_enabled, next_run_at) \
         VALUES ($1, 'ws-1', 'user-a', $2, 'Check the revenue every day', $3, $4, $5, 1, \
                 'a@test.local', 1, $6)",
    )
    .bind(watch_id)
    .bind(name)
    .bind(schedule)
    .bind(timezone)
    .bind(mode)
    .bind(next_run_at)
    .execute(kyomi_test_db::sqlite_pool(db))
    .await
    .expect("insert watch");
}

async fn wait_for_execution_count(db: &DbPool, expected: i64) {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM watch_executions")
                .fetch_one(kyomi_test_db::sqlite_pool(db))
                .await
                .unwrap();
            if count >= expected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("timed out waiting for watch execution");
}

async fn await_claim(s: &Arc<WatchScheduler>, watch_id: &str) {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(handle) = s.active_executions.lock().await.remove(watch_id) {
            handle.await.expect("watch run task");
            return;
        }
        assert!(std::time::Instant::now() < deadline, "watch was not claimed");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn a_failed_scheduled_run_schedules_one_second_try_five_minutes_later() {
    let db = test_pool().await;
    seed_user_and_workspace(&db).await;
    let model = FakeModel::start(ModelReply::ProviderError).await;
    let config = config(&model, false);
    let before = Utc::now();
    insert_watch(&db, "w1", "Daily Revenue", "report", "0 9 * * *", None, before - chrono::Duration::minutes(1)).await;
    let s = scheduler(&db, config).await;
    s.poll_due_watches().await.expect("poll");
    await_claim(&s, "w1").await;

    let (status,): (String,) = sqlx::query_as("SELECT status FROM watch_executions WHERE watch_id = 'w1'")
        .fetch_one(kyomi_test_db::sqlite_pool(&db))
        .await
        .unwrap();
    assert_eq!(status, "error");

    let (retry_pending, next_run_at): (bool, DateTime<Utc>) =
        sqlx::query_as("SELECT retry_pending, next_run_at FROM watches WHERE watch_id = 'w1'")
            .fetch_one(kyomi_test_db::sqlite_pool(&db))
            .await
            .expect("retry state columns exist");
    assert!(retry_pending, "the next run must be marked as the second try");
    let delay = next_run_at - Utc::now();
    assert!(
        delay > chrono::Duration::minutes(4) && delay <= chrono::Duration::minutes(5) + chrono::Duration::seconds(5),
        "second try should be about five minutes from now, got {delay}"
    );
}

#[tokio::test]
async fn a_guard_stopped_run_logs_that_the_watch_failed() {
    let db = test_pool().await;
    seed_user_and_workspace(&db).await;
    let model = FakeModel::start(ModelReply::GuardFail).await;
    let config = config(&model, false);
    insert_watch(&db, "w1", "Daily Revenue", "report", "0 9 * * *", None, Utc::now() + chrono::Duration::minutes(10)).await;
    let embedding = loaded_embedding();
    let embedding = embedding.wait_ready().await.expect("embedding");
    let kv = kyomi_core::kv_store_memory::InMemoryKVStore::new_pool();
    let ws_manager = kyomi_auth::websocket::WebSocketManager::new(None, db.clone());
    let key = Arc::new([7u8; 32]);
    let platforms = Arc::new(kyomi_core::platform::PlatformRegistry::new());
    let mcp = crate::test_support::test_mcp();

    let logs = kyomi_test_tracing::capture_tracing();
    execute_watch_with(
        WatchRunEnv {
            db: &db,
            kv: &kv,
            encryption_key: &key,
            embedding,
            ws_manager: &ws_manager,
            app_config: &config,
            connect_registry: None,
            platforms: &platforms,
            mcp: &mcp,
        },
        "w1",
        RunKind::Scheduled,
    )
    .await
    .expect("watch run returns Ok for a guard stop");

    assert!(
        logs.has_message_containing(Level::WARN, "Watch failed"),
        "a guard-stopped run must log that it failed: {:?}",
        logs.events()
    );
    assert!(
        !logs.has_message_containing(Level::INFO, "Watch completed with no alert"),
        "a failed run must not claim it completed with no alert: {:?}",
        logs.events()
    );
}
