// SPDX-License-Identifier: AGPL-3.0-or-later

//! KYO-1083: a scheduled watch that fails gets one second try and, if that
//! fails too, one failure email per failing streak.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use kyomi_auth::email_service::EmailService;
use kyomi_auth::test_mail::{Mail, MailServer};
use kyomi_auth::watch_batch_service as batch_store;
use kyomi_auth::watch_service;
use kyomi_core::{Config, DbPool, WatchMode};
use serde_json::json;
use tokio_util::sync::CancellationToken;
use tracing::Level;

use super::*;
use crate::test_support::{
    FakeHttpServer, RecordedRequest, loaded_embedding, seed_user_and_workspace, test_pool,
};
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
            400,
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

async fn scheduler(db: &DbPool, config: Arc<Config>, email_service: EmailService) -> Arc<WatchScheduler> {
    Arc::new(WatchScheduler::new(WatchSchedulerDeps {
        db: db.clone(),
        kv: kyomi_core::kv_store_memory::InMemoryKVStore::new_pool(),
        encryption_key: Arc::new([7u8; 32]),
        embedding: loaded_embedding(),
        ws_manager: kyomi_auth::websocket::WebSocketManager::new(None, db.clone()),
        config,
        email_service,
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

async fn run_due(s: &Arc<WatchScheduler>, watch_id: &str) {
    s.poll_due_watches().await.expect("poll due watches");
    await_claim(s, watch_id).await;
}

async fn make_due(db: &DbPool, watch_id: &str) {
    sqlx::query("UPDATE watches SET next_run_at = $1 WHERE watch_id = $2")
        .bind(Utc::now() - chrono::Duration::seconds(1))
        .bind(watch_id)
        .execute(kyomi_test_db::sqlite_pool(db))
        .await
        .expect("make watch due");
}

async fn execute_direct(
    db: &DbPool,
    config: &Arc<Config>,
    mail: &MailServer,
    watch_id: &str,
    kind: RunKind,
) {
    let embedding = loaded_embedding();
    let embedding = embedding.wait_ready().await.expect("embedding");
    let kv = kyomi_core::kv_store_memory::InMemoryKVStore::new_pool();
    let ws_manager = kyomi_auth::websocket::WebSocketManager::new(None, db.clone());
    let key = Arc::new([7u8; 32]);
    let platforms = Arc::new(kyomi_core::platform::PlatformRegistry::new());
    let mcp = crate::test_support::test_mcp();
    let email_service = mail.service();
    execute_watch_with(
        WatchRunEnv {
            db,
            kv: &kv,
            encryption_key: &key,
            embedding,
            ws_manager: &ws_manager,
            app_config: config,
            email_service: &email_service,
            connect_registry: None,
            platforms: &platforms,
            mcp: &mcp,
        },
        watch_id,
        kind,
    )
    .await
    .expect("watch run");
}

async fn watch_state(db: &DbPool, watch_id: &str) -> (bool, bool, Option<DateTime<Utc>>) {
    sqlx::query_as(
        "SELECT retry_pending, failure_notified, next_run_at FROM watches WHERE watch_id = $1",
    )
    .bind(watch_id)
    .fetch_one(kyomi_test_db::sqlite_pool(db))
    .await
    .expect("watch state")
}

async fn executions(db: &DbPool, watch_id: &str) -> Vec<(i32, String, bool)> {
    sqlx::query_as(
        "SELECT id, status, is_retry FROM watch_executions WHERE watch_id = $1 ORDER BY id",
    )
    .bind(watch_id)
    .fetch_all(kyomi_test_db::sqlite_pool(db))
    .await
    .expect("executions")
}

async fn insert_running_execution(
    db: &DbPool,
    watch_id: &str,
    mode: WatchMode,
    is_scheduled: bool,
    is_retry: bool,
    started_at: DateTime<Utc>,
) -> i32 {
    let e = watch_service::create_execution(
        db,
        watch_id,
        "Daily Revenue",
        "ws-1",
        mode,
        "user-a",
        is_scheduled,
        is_retry,
    )
    .await
    .expect("create execution");
    sqlx::query("UPDATE watch_executions SET started_at = $1 WHERE id = $2")
        .bind(started_at)
        .bind(e.id)
        .execute(kyomi_test_db::sqlite_pool(db))
        .await
        .expect("age execution");
    e.id
}

fn decoded(mail: &Mail) -> String {
    mail.body.replace("=3D", "=")
}

fn messages_for<'a>(mail: &'a MailServer, kind: &str) -> Vec<Mail> {
    mail.messages()
        .into_iter()
        .filter(|m| decoded(m).contains(kind))
        .collect()
}

#[tokio::test]
async fn a_failed_scheduled_run_schedules_one_second_try_five_minutes_later() {
    let db = test_pool().await;
    seed_user_and_workspace(&db).await;
    let model = FakeModel::start(ModelReply::ProviderError).await;
    let mail = MailServer::start().await;
    let config = config(&model, false);
    let before = Utc::now();
    insert_watch(&db, "w1", "Daily Revenue", "report", "0 9 * * *", None, before - chrono::Duration::minutes(1)).await;
    let s = scheduler(&db, config, mail.service()).await;
    run_due(&s, "w1").await;

    let all = executions(&db, "w1").await;
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].1, "error");
    assert!(!all[0].2, "a first scheduled run is not a retry");

    let (retry_pending, failure_notified, next_run_at) = watch_state(&db, "w1").await;
    assert!(retry_pending, "the next run must be marked as the second try");
    assert!(!failure_notified, "a first failure does not email");
    assert!(mail.messages().is_empty(), "a first failure does not email");
    let delay = next_run_at.expect("next run") - Utc::now();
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
    let mail = MailServer::start().await;
    let config = config(&model, false);
    insert_watch(&db, "w1", "Daily Revenue", "report", "0 9 * * *", None, Utc::now() + chrono::Duration::minutes(10)).await;

    let logs = kyomi_test_tracing::capture_tracing();
    execute_direct(&db, &config, &mail, "w1", RunKind::Scheduled { is_retry: false }).await;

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
    let e = executions(&db, "w1").await;
    assert_eq!(e[0].1, "error");
    let error_message: Option<String> = sqlx::query_scalar("SELECT error_message FROM watch_executions WHERE id = $1")
        .bind(e[0].0)
        .fetch_one(kyomi_test_db::sqlite_pool(&db))
        .await
        .unwrap();
    assert_eq!(
        error_message.as_deref(),
        Some("The watch stopped because its data queries kept failing.")
    );
}

#[tokio::test]
async fn the_next_scheduled_run_is_the_second_try_when_it_comes_sooner() {
    let db = test_pool().await;
    seed_user_and_workspace(&db).await;
    let model = FakeModel::start(ModelReply::GuardFail).await;
    let mail = MailServer::start().await;
    let config = config(&model, false);
    insert_watch(&db, "w1", "Every Minute", "report", "* * * * *", None, Utc::now() - chrono::Duration::seconds(1)).await;
    let s = scheduler(&db, config, mail.service()).await;
    run_due(&s, "w1").await;

    let (retry_pending, _, next_run_at) = watch_state(&db, "w1").await;
    assert!(retry_pending);
    let next_run_at = next_run_at.expect("next run");
    assert!(
        next_run_at < Utc::now() + chrono::Duration::minutes(2),
        "the watch's own next run (every minute) must remain the second try, got {next_run_at}"
    );

    make_due(&db, "w1").await;
    run_due(&s, "w1").await;
    assert!(mail.messages().iter().any(|m| decoded(m).contains("Watch failed")));
    let all = executions(&db, "w1").await;
    assert_eq!(all.len(), 2);
    assert!(all[1].2, "the next scheduled run was claimed as the second try");
    let (retry_pending, failure_notified, _) = watch_state(&db, "w1").await;
    assert!(!retry_pending);
    assert!(failure_notified);
}

#[tokio::test]
async fn a_working_second_try_sends_the_normal_report_once_and_no_failure_email() {
    let db = test_pool().await;
    seed_user_and_workspace(&db).await;
    let model = FakeModel::start(ModelReply::GuardFail).await;
    let mail = MailServer::start().await;
    let config = config(&model, false);
    insert_watch(&db, "w1", "Daily Revenue", "report", "0 9 * * *", None, Utc::now() - chrono::Duration::seconds(1)).await;
    let s = scheduler(&db, config, mail.service()).await;
    run_due(&s, "w1").await;
    assert!(mail.messages().is_empty(), "first failure waits for the second try");

    model.set(ModelReply::Report);
    make_due(&db, "w1").await;
    run_due(&s, "w1").await;

    let all = executions(&db, "w1").await;
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].1, "error");
    assert_eq!(all[1].1, "success");
    assert!(all[1].2);
    let messages = mail.messages();
    assert_eq!(messages.len(), 1, "the normal report arrives once: {messages:?}");
    assert_eq!(messages[0].recipient, "a@test.local");
    assert!(decoded(&messages[0]).contains("Daily Revenue Report"));
    assert!(!decoded(&messages[0]).contains("Watch failed"));
    let (retry_pending, failure_notified, _) = watch_state(&db, "w1").await;
    assert!(!retry_pending);
    assert!(!failure_notified);
}

#[tokio::test]
async fn an_alert_watch_with_nothing_to_report_still_sends_nothing() {
    let db = test_pool().await;
    seed_user_and_workspace(&db).await;
    let model = FakeModel::start(ModelReply::NoAlert).await;
    let mail = MailServer::start().await;
    let config = config(&model, false);
    insert_watch(&db, "w1", "Daily Alert", "alert", "0 9 * * *", None, Utc::now() - chrono::Duration::seconds(1)).await;
    let s = scheduler(&db, config, mail.service()).await;
    run_due(&s, "w1").await;

    let all = executions(&db, "w1").await;
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].1, "no_alert");
    assert!(mail.messages().is_empty());
    let (retry_pending, failure_notified, _) = watch_state(&db, "w1").await;
    assert!(!retry_pending);
    assert!(!failure_notified);
}

#[tokio::test]
async fn two_failed_runs_send_one_failure_email_with_plain_reason_time_and_run_link() {
    let db = test_pool().await;
    seed_user_and_workspace(&db).await;
    let model = FakeModel::start(ModelReply::GuardFail).await;
    let mail = MailServer::start().await;
    let config = config(&model, false);
    insert_watch(
        &db,
        "w1",
        "Daily Revenue",
        "report",
        "0 9 * * *",
        Some("Australia/Sydney"),
        Utc::now() - chrono::Duration::seconds(1),
    )
    .await;
    let s = scheduler(&db, config, mail.service()).await;
    run_due(&s, "w1").await;
    assert!(mail.messages().is_empty());
    make_due(&db, "w1").await;
    run_due(&s, "w1").await;

    let messages = mail.messages();
    assert_eq!(messages.len(), 1, "one failure email: {messages:?}");
    assert_eq!(messages[0].recipient, "a@test.local");
    let body = decoded(&messages[0]);
    assert!(body.contains("Watch failed"), "{body}");
    assert!(body.contains("Daily Revenue"), "{body}");
    assert!(body.contains("Watch:</span> Daily Revenue"), "{body}");
    assert!(
        body.contains("Your watch \"Daily Revenue\" failed twice in a row, so there is no report for this run."),
        "{body}"
    );
    assert!(
        body.contains("Reason:</span> The watch stopped because its data queries kept failing."),
        "{body}"
    );
    assert!(!body.contains("watch failed:"), "the emoji is in the subject only");
    assert!(!body.contains("FAILED"), "there is no FAILED badge: {body}");
    assert!(!body.contains("I stopped after"), "{body}");
    assert!(!body.contains("missing"), "no raw tool result: {body}");

    let all = executions(&db, "w1").await;
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].1, "error");
    assert_eq!(all[1].1, "error");
    assert!(all[1].2);
    let second_started: DateTime<Utc> = sqlx::query_scalar("SELECT started_at FROM watch_executions WHERE id = $1")
        .bind(all[1].0)
        .fetch_one(kyomi_test_db::sqlite_pool(&db))
        .await
        .unwrap();
    let expected_time = watch_service::format_execution_time(second_started, Some("Australia/Sydney"));
    assert!(body.contains(&expected_time), "expected time {expected_time} in {body}");
    assert!(body.contains("Australia/Sydney"), "{body}");
    assert!(
        body.contains(&format!(
            "watch=w1&amp;run={}&amp;workspace=ws-1",
            all[1].0
        )),
        "run link in {body}"
    );
    assert!(body.contains("View Run in Kyomi"), "{body}");
    let (retry_pending, failure_notified, _) = watch_state(&db, "w1").await;
    assert!(!retry_pending, "no third try");
    assert!(failure_notified);
}

#[tokio::test]
async fn an_alert_watch_failure_email_says_it_could_not_check() {
    let db = test_pool().await;
    seed_user_and_workspace(&db).await;
    let model = FakeModel::start(ModelReply::ProviderError).await;
    let mail = MailServer::start().await;
    let config = config(&model, false);
    insert_watch(&db, "w1", "Daily Alert", "alert", "0 9 * * *", None, Utc::now() - chrono::Duration::seconds(1)).await;
    let s = scheduler(&db, config, mail.service()).await;
    run_due(&s, "w1").await;
    make_due(&db, "w1").await;
    run_due(&s, "w1").await;

    let messages = mail.messages();
    assert_eq!(messages.len(), 1);
    let body = decoded(&messages[0]);
    assert!(
        body.contains("Your watch \"Daily Alert\" failed twice in a row, so it could not check for you."),
        "{body}"
    );
    assert!(
        body.contains("Reason:</span> The watch could not complete its run."),
        "{body}"
    );
}

#[tokio::test]
async fn failure_email_reason_never_leaks_internal_error_text_or_connection_details() {
    let db = test_pool().await;
    seed_user_and_workspace(&db).await;
    let model = FakeModel::start(ModelReply::ProviderError).await;
    let mail = MailServer::start().await;
    let config = config(&model, false);
    insert_watch(&db, "w1", "Daily Alert", "alert", "0 9 * * *", None, Utc::now() - chrono::Duration::seconds(1)).await;
    let s = scheduler(&db, config, mail.service()).await;
    run_due(&s, "w1").await;
    make_due(&db, "w1").await;
    run_due(&s, "w1").await;

    let body = decoded(&mail.messages().remove(0));
    for secret in ["postgres://", "secret", "10.0.0.5", "upstream", "5432", "user:"] {
        assert!(!body.contains(secret), "{secret} leaked into {body}");
    }
    assert!(body.contains("The watch could not complete its run."), "{body}");
}

#[tokio::test]
async fn a_failing_streak_sends_one_email_until_a_run_succeeds() {
    let db = test_pool().await;
    seed_user_and_workspace(&db).await;
    let model = FakeModel::start(ModelReply::GuardFail).await;
    let mail = MailServer::start().await;
    let config = config(&model, false);
    insert_watch(&db, "w1", "Daily Revenue", "report", "0 9 * * *", None, Utc::now() - chrono::Duration::seconds(1)).await;
    let s = scheduler(&db, config, mail.service()).await;

    // First failing streak: two failures -> one email.
    run_due(&s, "w1").await;
    make_due(&db, "w1").await;
    run_due(&s, "w1").await;
    assert_eq!(messages_for(&mail, "Watch failed").len(), 1);

    // Another pair of failed runs stays silent.
    make_due(&db, "w1").await;
    run_due(&s, "w1").await;
    make_due(&db, "w1").await;
    run_due(&s, "w1").await;
    assert_eq!(messages_for(&mail, "Watch failed").len(), 1);

    // A successful run ends the streak; the next pair emails once again.
    model.set(ModelReply::Report);
    make_due(&db, "w1").await;
    run_due(&s, "w1").await;
    let (_, failure_notified, _) = watch_state(&db, "w1").await;
    assert!(!failure_notified);
    assert_eq!(messages_for(&mail, "Daily Revenue Report").len(), 1);

    model.set(ModelReply::GuardFail);
    make_due(&db, "w1").await;
    run_due(&s, "w1").await;
    make_due(&db, "w1").await;
    run_due(&s, "w1").await;
    assert_eq!(messages_for(&mail, "Watch failed").len(), 2);
}

#[tokio::test]
async fn run_now_failure_does_not_retry_or_email_and_success_ends_the_streak() {
    let db = test_pool().await;
    seed_user_and_workspace(&db).await;
    let model = FakeModel::start(ModelReply::GuardFail).await;
    let mail = MailServer::start().await;
    let config = config(&model, false);
    insert_watch(&db, "w1", "Daily Alert", "alert", "0 9 * * *", None, Utc::now() - chrono::Duration::seconds(1)).await;
    let s = scheduler(&db, config.clone(), mail.service()).await;
    run_due(&s, "w1").await;
    make_due(&db, "w1").await;
    run_due(&s, "w1").await;
    assert_eq!(messages_for(&mail, "Watch failed").len(), 1);

    let (retry_pending, failure_notified, next_run_at) = watch_state(&db, "w1").await;
    assert!(!retry_pending);
    assert!(failure_notified);
    let before_manual = next_run_at;

    // Manual run fails: no retry, no email, streak memory unchanged.
    model.set(ModelReply::ProviderError);
    execute_direct(&db, &config, &mail, "w1", RunKind::Manual).await;
    let (retry_pending, failure_notified, next_run_at) = watch_state(&db, "w1").await;
    assert!(!retry_pending, "Run now does not schedule a second try");
    assert!(failure_notified);
    assert_eq!(next_run_at, before_manual);
    assert_eq!(messages_for(&mail, "Watch failed").len(), 1);

    // Manual success ends the failing streak.
    model.set(ModelReply::NoAlert);
    execute_direct(&db, &config, &mail, "w1", RunKind::Manual).await;
    let (_, failure_notified, _) = watch_state(&db, "w1").await;
    assert!(!failure_notified);

    // The next scheduled failure pair emails again.
    model.set(ModelReply::GuardFail);
    make_due(&db, "w1").await;
    run_due(&s, "w1").await;
    make_due(&db, "w1").await;
    run_due(&s, "w1").await;
    assert_eq!(messages_for(&mail, "Watch failed").len(), 2);
}

#[tokio::test]
async fn a_restart_between_tries_keeps_the_retry_and_two_instances_run_it_once() {
    let db = test_pool().await;
    seed_user_and_workspace(&db).await;
    let model = FakeModel::start(ModelReply::GuardFail).await;
    let mail = MailServer::start().await;
    let config = config(&model, false);
    insert_watch(&db, "w1", "Daily Revenue", "report", "0 9 * * *", None, Utc::now() - chrono::Duration::seconds(1)).await;
    let first = scheduler(&db, config.clone(), mail.service()).await;
    run_due(&first, "w1").await;
    let (retry_pending, _, _) = watch_state(&db, "w1").await;
    assert!(retry_pending);
    drop(first);

    // A fresh server before the retry time does not run it early.
    let restarted = scheduler(&db, config.clone(), mail.service()).await;
    restarted.poll_due_watches().await.expect("poll");
    assert_eq!(executions(&db, "w1").await.len(), 1);

    // The restart happens after the retry time: missed-run catch-up keeps the
    // retry flag and re-dates the retry.
    let past = Utc::now() - chrono::Duration::seconds(5);
    sqlx::query("UPDATE watches SET next_run_at = $1 WHERE watch_id = 'w1'")
        .bind(past)
        .execute(kyomi_test_db::sqlite_pool(&db))
        .await
        .unwrap();
    restarted.check_missed_executions().await;
    let (retry_pending, _, next_run_at) = watch_state(&db, "w1").await;
    assert!(retry_pending, "catch-up must keep the second try marked");
    let next_run_at = next_run_at.expect("caught up run time");
    assert!(next_run_at > Utc::now() + chrono::Duration::seconds(25), "{next_run_at}");

    // Two instances race to claim the retry: only one runs it.
    make_due(&db, "w1").await;
    let a = scheduler(&db, config.clone(), mail.service()).await;
    let b = scheduler(&db, config, mail.service()).await;
    let (poll_a, poll_b) = tokio::join!(a.poll_due_watches(), b.poll_due_watches());
    poll_a.expect("poll a");
    poll_b.expect("poll b");
    let active = a.active_executions.lock().await.len() + b.active_executions.lock().await.len();
    assert_eq!(active, 1, "exactly one instance claims the second try");
    if let Some(handle) = a.active_executions.lock().await.remove("w1") {
        handle.await.expect("run");
    } else if let Some(handle) = b.active_executions.lock().await.remove("w1") {
        handle.await.expect("run");
    }
    let all = executions(&db, "w1").await;
    assert_eq!(all.len(), 2, "the retry ran exactly once");
    assert!(all[1].2, "the second execution is the retry");
    assert_eq!(messages_for(&mail, "Watch failed").len(), 1);
}

#[tokio::test]
async fn orphaned_scheduled_runs_schedule_a_retry_or_email_exactly_once() {
    let db = test_pool().await;
    seed_user_and_workspace(&db).await;
    let model = FakeModel::start(ModelReply::NoAlert).await;
    let mail = MailServer::start().await;
    let config = config(&model, false);
    insert_watch(&db, "w1", "Daily Revenue", "report", "0 9 * * *", None, Utc::now() + chrono::Duration::hours(2)).await;
    let old = Utc::now() - chrono::Duration::minutes(90);
    let first_try = insert_running_execution(&db, "w1", WatchMode::Report, true, false, old).await;
    let manual = insert_running_execution(&db, "w1", WatchMode::Report, false, false, old).await;

    let a = scheduler(&db, config.clone(), mail.service()).await;
    let b = scheduler(&db, config.clone(), mail.service()).await;
    tokio::join!(a.recover_orphaned_executions(), b.recover_orphaned_executions());

    for id in [first_try, manual] {
        let (status, completed): (String, Option<DateTime<Utc>>) =
            sqlx::query_as("SELECT status, completed_at FROM watch_executions WHERE id = $1")
                .bind(id)
                .fetch_one(kyomi_test_db::sqlite_pool(&db))
                .await
                .unwrap();
        assert_eq!(status, "error");
        assert!(completed.is_some());
    }
    let (retry_pending, failure_notified, next_run_at) = watch_state(&db, "w1").await;
    assert!(retry_pending, "an orphaned scheduled run gets a second try");
    assert!(!failure_notified);
    assert!(mail.messages().is_empty());
    let delay = next_run_at.expect("retry time") - Utc::now();
    assert!(delay > chrono::Duration::minutes(4) && delay <= chrono::Duration::minutes(5) + chrono::Duration::seconds(5));

    // The second try is itself orphaned: its failure emails once, even with
    // two instances recovering at once.
    sqlx::query("UPDATE watches SET retry_pending = 0 WHERE watch_id = 'w1'")
        .execute(kyomi_test_db::sqlite_pool(&db))
        .await
        .unwrap();
    let retry_orphan = insert_running_execution(&db, "w1", WatchMode::Report, true, true, old).await;
    let c = scheduler(&db, config.clone(), mail.service()).await;
    let d = scheduler(&db, config, mail.service()).await;
    tokio::join!(c.recover_orphaned_executions(), d.recover_orphaned_executions());
    let (status,): (String,) = sqlx::query_as("SELECT status FROM watch_executions WHERE id = $1")
        .bind(retry_orphan)
        .fetch_one(kyomi_test_db::sqlite_pool(&db))
        .await
        .unwrap();
    assert_eq!(status, "error");
    let messages = mail.messages();
    assert_eq!(messages.len(), 1);
    let body = decoded(&messages[0]);
    assert!(body.contains("The watch was interrupted before it finished."), "{body}");
    let (retry_pending, failure_notified, _) = watch_state(&db, "w1").await;
    assert!(!retry_pending);
    assert!(failure_notified);
}

#[tokio::test]
async fn a_reaped_overdue_batch_run_counts_as_a_failed_scheduled_run() {
    let db = test_pool().await;
    seed_user_and_workspace(&db).await;
    let model = FakeModel::start(ModelReply::NoAlert).await;
    let mail = MailServer::start().await;
    let config = config(&model, false);
    insert_watch(&db, "w1", "Daily Revenue", "report", "0 9 * * *", None, Utc::now() + chrono::Duration::hours(2)).await;
    let retry_execution = insert_running_execution(&db, "w1", WatchMode::Report, true, true, Utc::now() - chrono::Duration::hours(2)).await;
    let now = Utc::now();
    batch_store::record_run_llm(
        &db,
        retry_execution,
        &batch_store::RunLlm {
            provider: "anthropic",
            model: "claude-haiku-5-5",
            mode: "batch",
            deadline: Some(now - chrono::Duration::minutes(90)),
            fallback_reason: None,
            lease: None,
            workspace_billed: false,
        },
    )
    .await
    .unwrap();

    let s = scheduler(&db, config, mail.service()).await;
    s.recover_orphaned_executions().await;

    let (status,): (String,) = sqlx::query_as("SELECT status FROM watch_executions WHERE id = $1")
        .bind(retry_execution)
        .fetch_one(kyomi_test_db::sqlite_pool(&db))
        .await
        .unwrap();
    assert_eq!(status, "error");
    let messages = mail.messages();
    assert_eq!(messages.len(), 1);
    let body = decoded(&messages[0]);
    assert!(body.contains("The watch run took too long and was stopped."), "{body}");
    let (retry_pending, failure_notified, _) = watch_state(&db, "w1").await;
    assert!(!retry_pending);
    assert!(failure_notified);
}

#[tokio::test]
async fn a_graceful_shutdown_hands_a_batch_run_off_without_counting_it_as_failed() {
    let db = test_pool().await;
    seed_user_and_workspace(&db).await;
    let model = FakeModel::start(ModelReply::NoAlert).await;
    let mail = MailServer::start().await;
    let config = config(&model, false);
    insert_watch(&db, "w1", "Daily Revenue", "report", "0 9 * * *", None, Utc::now() + chrono::Duration::hours(2)).await;
    let execution = insert_running_execution(&db, "w1", WatchMode::Report, true, false, Utc::now()).await;
    let now = Utc::now();
    batch_store::record_run_llm(
        &db,
        execution,
        &batch_store::RunLlm {
            provider: "anthropic",
            model: "claude-haiku-5-5",
            mode: "batch",
            deadline: Some(now + chrono::Duration::hours(2)),
            fallback_reason: None,
            lease: Some((crate::batch_run::instance_id(), now + chrono::Duration::minutes(5))),
            workspace_billed: false,
        },
    )
    .await
    .unwrap();
    let s = scheduler(&db, config, mail.service()).await;
    let handle = tokio::spawn(async { std::future::pending::<()>().await });
    s.active_executions.lock().await.insert("w1".to_string(), handle);

    s.shutdown().await;

    let (status, completed): (String, Option<DateTime<Utc>>) =
        sqlx::query_as("SELECT status, completed_at FROM watch_executions WHERE id = $1")
            .bind(execution)
            .fetch_one(kyomi_test_db::sqlite_pool(&db))
            .await
            .unwrap();
    assert_eq!(status, "running", "the run waits for its lease to be resumed");
    assert!(completed.is_none());
    let (retry_pending, failure_notified, _) = watch_state(&db, "w1").await;
    assert!(!retry_pending);
    assert!(!failure_notified);
    assert!(mail.messages().is_empty());
}

async fn recover_two_failures(db: &DbPool, config: Arc<Config>, mail: &MailServer, watch_id: &str) {
    let old = Utc::now() - chrono::Duration::minutes(90);
    for is_retry in [false, true] {
        insert_running_execution(db, watch_id, WatchMode::Report, true, is_retry, old).await;
    }
    let s = scheduler(db, config, mail.service()).await;
    s.recover_orphaned_executions().await;
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT status FROM watch_executions WHERE is_scheduled = 1 ORDER BY id",
    )
    .fetch_all(kyomi_test_db::sqlite_pool(db))
    .await
    .unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|(status,)| status == "error"));
}

#[tokio::test]
async fn a_disabled_watch_gets_no_second_try_or_email() {
    let db = test_pool().await;
    seed_user_and_workspace(&db).await;
    let model = FakeModel::start(ModelReply::GuardFail).await;
    let mail = MailServer::start().await;
    let config = config(&model, false);
    insert_watch(&db, "w1", "Disabled Watch", "report", "0 9 * * *", None, Utc::now() + chrono::Duration::hours(2)).await;
    sqlx::query("UPDATE watches SET enabled = 0 WHERE watch_id = 'w1'")
        .execute(kyomi_test_db::sqlite_pool(&db))
        .await
        .unwrap();
    recover_two_failures(&db, config, &mail, "w1").await;
    let (retry_pending, failure_notified, _) = watch_state(&db, "w1").await;
    assert!(!retry_pending);
    assert!(!failure_notified);
    assert!(mail.messages().is_empty());
}

#[tokio::test]
async fn a_deleted_watch_gets_no_second_try_or_email() {
    let db = test_pool().await;
    seed_user_and_workspace(&db).await;
    let model = FakeModel::start(ModelReply::GuardFail).await;
    let mail = MailServer::start().await;
    let config = config(&model, false);
    insert_watch(&db, "w1", "Deleted Watch", "report", "0 9 * * *", None, Utc::now() + chrono::Duration::hours(2)).await;
    let old = Utc::now() - chrono::Duration::minutes(90);
    insert_running_execution(&db, "w1", WatchMode::Report, true, false, old).await;
    insert_running_execution(&db, "w1", WatchMode::Report, true, true, old).await;
    sqlx::query("DELETE FROM watches WHERE watch_id = 'w1'")
        .execute(kyomi_test_db::sqlite_pool(&db))
        .await
        .unwrap();
    let s = scheduler(&db, config, mail.service()).await;
    s.recover_orphaned_executions().await;
    let rows: Vec<(String,)> = sqlx::query_as("SELECT status FROM watch_executions ORDER BY id")
        .fetch_all(kyomi_test_db::sqlite_pool(&db))
        .await
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|(status,)| status == "error"));
    assert!(mail.messages().is_empty());
}

#[tokio::test]
async fn a_lapsed_workspace_gets_no_second_try_or_email() {
    let db = test_pool().await;
    seed_user_and_workspace(&db).await;
    let model = FakeModel::start(ModelReply::GuardFail).await;
    let mail = MailServer::start().await;
    let config = config(&model, false);
    insert_watch(&db, "w1", "Lapsed Watch", "report", "0 9 * * *", None, Utc::now() + chrono::Duration::hours(2)).await;
    sqlx::query("UPDATE workspaces SET subscription_status = 'past_due' WHERE workspace_id = 'ws-1'")
        .execute(kyomi_test_db::sqlite_pool(&db))
        .await
        .unwrap();
    recover_two_failures(&db, config, &mail, "w1").await;
    let (retry_pending, failure_notified, _) = watch_state(&db, "w1").await;
    assert!(!retry_pending);
    assert!(!failure_notified);
    assert!(mail.messages().is_empty());
}

#[tokio::test]
async fn an_inactive_creator_gets_no_second_try_or_email() {
    let db = test_pool().await;
    seed_user_and_workspace(&db).await;
    let model = FakeModel::start(ModelReply::GuardFail).await;
    let mail = MailServer::start().await;
    let config = config(&model, false);
    insert_watch(&db, "w1", "Inactive Creator Watch", "report", "0 9 * * *", None, Utc::now() - chrono::Duration::seconds(1)).await;
    sqlx::query("UPDATE users SET active = 0 WHERE user_id = 'user-a'")
        .execute(kyomi_test_db::sqlite_pool(&db))
        .await
        .unwrap();

    let s = scheduler(&db, config.clone(), mail.service()).await;
    run_due(&s, "w1").await;
    let all = executions(&db, "w1").await;
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].1, "error");
    let (retry_pending, failure_notified, _) = watch_state(&db, "w1").await;
    assert!(!retry_pending);
    assert!(!failure_notified);
    assert!(mail.messages().is_empty());

    let old = Utc::now() - chrono::Duration::minutes(90);
    insert_running_execution(&db, "w1", WatchMode::Report, true, true, old).await;
    s.recover_orphaned_executions().await;
    assert!(mail.messages().is_empty());
}

#[tokio::test]
async fn editing_schedule_timezone_or_enabled_clears_a_pending_second_try() {
    let db = test_pool().await;
    seed_user_and_workspace(&db).await;
    insert_watch(&db, "w1", "Daily Revenue", "report", "0 9 * * *", None, Utc::now() + chrono::Duration::hours(2)).await;
    let updates = [
        watch_service::WatchUpdate {
            schedule: Some("30 9 * * *".into()),
            ..Default::default()
        },
        watch_service::WatchUpdate {
            timezone: Some("Australia/Sydney".into()),
            ..Default::default()
        },
        watch_service::WatchUpdate {
            enabled: Some(false),
            ..Default::default()
        },
        watch_service::WatchUpdate {
            enabled: Some(true),
            ..Default::default()
        },
    ];
    for update in updates {
        sqlx::query("UPDATE watches SET retry_pending = 1 WHERE watch_id = 'w1'")
            .execute(kyomi_test_db::sqlite_pool(&db))
            .await
            .unwrap();
        watch_service::update_watch(&db, "w1", "ws-1", "user-a", &update)
            .await
            .expect("update watch");
        let (retry_pending, _, _) = watch_state(&db, "w1").await;
        assert!(!retry_pending, "editing the watch must clear a pending second try");
    }
}

#[tokio::test]
async fn a_scheduled_batch_failure_gets_the_same_second_try_and_failure_email() {
    let db = test_pool().await;
    seed_user_and_workspace(&db).await;
    let mail = MailServer::start().await;
    let batch = FakeHttpServer::start(|req: &RecordedRequest| {
        let path = req.path.trim_start_matches("/openrouter.ai/api/v1");
        match (req.method.as_str(), path) {
            ("POST", "/batches") => (202, json!({"id": "batch_1", "status": "validating"}).to_string()),
            ("GET", "/batches/batch_1") => (
                200,
                json!({"status": "failed", "error": {"message": "no batch variant for this model"}}).to_string(),
            ),
            _ => (404, "{}".to_string()),
        }
    })
    .await;
    let mut cfg = Config::test_config();
    cfg.llm_provider = Some("openai".into());
    cfg.llm_api_key = Some("test-key".into());
    cfg.llm_model = Some("anthropic/claude-haiku-5.5".into());
    cfg.llm_base_url = Some(format!("{}/openrouter.ai/api/v1", batch.base_url));
    cfg.llm_watch.mode = Some(kyomi_core::watch_llm::WatchLlmMode::Batch);
    cfg.llm_watch.batch_window_minutes = Some(60);
    cfg.llm_watch.batch_failure = Some(kyomi_core::watch_llm::BatchFailurePolicy::Error);
    let config = Arc::new(cfg);

    insert_watch(&db, "w1", "Daily Revenue", "report", "0 9 * * *", None, Utc::now() - chrono::Duration::seconds(1)).await;
    let s = scheduler(&db, config, mail.service()).await;
    run_due(&s, "w1").await;

    let all = executions(&db, "w1").await;
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].1, "error");
    let (retry_pending, failure_notified, _) = watch_state(&db, "w1").await;
    assert!(retry_pending);
    assert!(!failure_notified);
    assert!(mail.messages().is_empty());

    make_due(&db, "w1").await;
    run_due(&s, "w1").await;
    let all = executions(&db, "w1").await;
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].1, "error");
    assert_eq!(all[1].1, "error");
    assert!(all[1].2);
    let messages = mail.messages();
    assert_eq!(messages.len(), 1);
    assert!(decoded(&messages[0]).contains("Watch failed"));
    let (retry_pending, failure_notified, _) = watch_state(&db, "w1").await;
    assert!(!retry_pending);
    assert!(failure_notified);
}

#[tokio::test]
async fn no_email_setup_still_records_the_failure_and_changes_nothing_else() {
    let db = test_pool().await;
    seed_user_and_workspace(&db).await;
    let model = FakeModel::start(ModelReply::GuardFail).await;
    let mail = MailServer::start().await;
    let mut cfg = Config::test_config();
    cfg.self_hosted = true;
    cfg.smtp_configured = false;
    cfg.llm_provider = Some("openai".into());
    cfg.llm_api_key = Some("test-key".into());
    cfg.llm_model = Some("fake-model".into());
    cfg.llm_base_url = Some(model.base_url());
    let config = Arc::new(cfg);
    insert_watch(&db, "w1", "Daily Revenue", "report", "0 9 * * *", None, Utc::now() - chrono::Duration::seconds(1)).await;
    let s = scheduler(&db, config, mail.service()).await;
    run_due(&s, "w1").await;
    make_due(&db, "w1").await;
    run_due(&s, "w1").await;

    let all = executions(&db, "w1").await;
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].1, "error");
    assert_eq!(all[1].1, "error");
    let (retry_pending, failure_notified, _) = watch_state(&db, "w1").await;
    assert!(!retry_pending);
    assert!(!failure_notified, "no email was sent, so nothing is marked notified");
    assert!(mail.messages().is_empty());
}
