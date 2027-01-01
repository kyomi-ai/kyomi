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
use crate::test_support::{FakeHttpServer, RecordedRequest, loaded_embedding, seed_user_and_workspace};
use crate::watch_execution::{RunKind, WatchRunEnv, execute_watch_with};

#[derive(Clone, Copy, PartialEq, Eq)]
enum ModelReply {
    /// Provider HTTP 400 with internal-looking text in the body.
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
    kyomi_core::db_execute!(
        db,
        "INSERT INTO watches \
         (watch_id, workspace_id, created_by, name, prompt, schedule, timezone, mode, enabled, \
          alert_emails, alert_emails_enabled, next_run_at) \
         VALUES ($1, 'ws-1', 'user-a', $2, 'Check the revenue every day', $3, $4, $5, $6, \
                 'a@test.local', $7, $8)",
        watch_id,
        name,
        schedule,
        timezone,
        mode,
        true,
        true,
        next_run_at
    )
    .expect("insert watch");
}

async fn await_claim(s: &Arc<WatchScheduler>, watch_id: &str) {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(run) = s.active_executions.lock().await.remove(watch_id) {
            run.handle.await.expect("watch run task");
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
    kyomi_core::db_execute!(
        db,
        "UPDATE watches SET next_run_at = $1 WHERE watch_id = $2",
        Utc::now() - chrono::Duration::seconds(1),
        watch_id
    )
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
    kyomi_core::db_fetch_one!(
        db,
        (bool, bool, Option<DateTime<Utc>>),
        "SELECT retry_pending, failure_notified, next_run_at FROM watches WHERE watch_id = $1",
        watch_id
    )
    .expect("watch state")
}

async fn set_watch_last_success_at(db: &DbPool, watch_id: &str, at: DateTime<Utc>) {
    kyomi_core::db_execute!(
        db,
        "UPDATE watches SET last_run_at = $1, last_run_status = 'success' WHERE watch_id = $2",
        at,
        watch_id
    )
    .expect("set previous success");
}

async fn insert_completed_execution_with_response(
    db: &DbPool,
    watch_id: &str,
    status: &str,
    llm_mode: Option<&str>,
    agent_response: Option<&str>,
    at: DateTime<Utc>,
) {
    kyomi_core::db_execute!(
        db,
        "INSERT INTO watch_executions \
            (watch_id, watch_name, mode, workspace_id, created_by, status, \
             started_at, completed_at, alert_triggered, llm_mode, agent_response) \
         VALUES ($1, 'Daily Revenue', 'report', 'ws-1', 'user-a', $2, $3, $3, $4, $5, $6)",
        watch_id,
        status,
        at,
        false,
        llm_mode,
        agent_response
    )
    .expect("insert completed execution");
}

async fn insert_completed_execution(
    db: &DbPool,
    watch_id: &str,
    status: &str,
    llm_mode: Option<&str>,
    at: DateTime<Utc>,
) {
    insert_completed_execution_with_response(db, watch_id, status, llm_mode, None, at).await;
}

async fn record_newer_success(db: &DbPool, watch_id: &str, at: DateTime<Utc>) {
    insert_completed_execution(db, watch_id, "success", Some("realtime"), at).await;
    set_watch_last_success_at(db, watch_id, at).await;
}

async fn executions(db: &DbPool, watch_id: &str) -> Vec<(i32, String, bool)> {
    kyomi_core::db_fetch_all!(
        db,
        (i32, String, bool),
        "SELECT id, status, is_retry FROM watch_executions WHERE watch_id = $1 ORDER BY id",
        watch_id
    )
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
        watch_service::ExecutionOrigin { is_scheduled, is_retry },
    )
    .await
    .expect("create execution");
    kyomi_core::db_execute!(
        db,
        "UPDATE watch_executions SET started_at = $1 WHERE id = $2",
        started_at,
        e.id
    )
    .expect("age execution");
    e.id
}

fn decoded(mail: &Mail) -> String {
    mail.body.replace("=3D", "=")
}

fn messages_for(mail: &MailServer, kind: &str) -> Vec<Mail> {
    mail.messages()
        .into_iter()
        .filter(|m| decoded(m).contains(kind))
        .collect()
}

async fn a_failed_scheduled_run_schedules_one_second_try_five_minutes_later(db: DbPool) {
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

async fn a_guard_stopped_run_logs_that_the_watch_failed(db: DbPool) {
    seed_user_and_workspace(&db).await;
    let model = FakeModel::start(ModelReply::GuardFail).await;
    let mail = MailServer::start().await;
    let config = config(&model, false);
    insert_watch(&db, "w1", "Daily Revenue", "report", "0 9 * * *", None, Utc::now() + chrono::Duration::minutes(10)).await;

    let execution = insert_running_execution(&db, "w1", WatchMode::Report, true, false, Utc::now()).await;
    let logs = kyomi_test_tracing::capture_tracing();
    execute_direct(
        &db,
        &config,
        &mail,
        "w1",
        RunKind::ScheduledPrepared { execution_id: execution, is_retry: false },
    )
    .await;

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
    let error_message: Option<String> = kyomi_core::db_fetch_scalar!(
        &db,
        Option<String>,
        "SELECT error_message FROM watch_executions WHERE id = $1",
        e[0].0
    )
    .unwrap();
    assert_eq!(
        error_message.as_deref(),
        Some("The watch stopped because its queries or tools kept failing.")
    );
}

async fn the_next_scheduled_run_is_the_second_try_when_it_comes_sooner(db: DbPool) {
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

async fn a_working_second_try_sends_the_normal_report_once_and_no_failure_email(db: DbPool) {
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

async fn an_alert_watch_with_nothing_to_report_still_sends_nothing(db: DbPool) {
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

async fn two_failed_runs_send_one_failure_email_with_plain_reason_time_and_run_link(db: DbPool) {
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
        body.contains("Reason:</span> The watch stopped because its queries or tools kept failing."),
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
    let second_started: DateTime<Utc> = kyomi_core::db_fetch_scalar!(
        &db,
        DateTime<Utc>,
        "SELECT started_at FROM watch_executions WHERE id = $1",
        all[1].0
    )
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

async fn an_alert_watch_failure_email_says_it_could_not_check(db: DbPool) {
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

async fn failure_email_reason_never_leaks_internal_error_text_or_connection_details(db: DbPool) {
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

async fn a_failing_streak_sends_one_email_until_a_run_succeeds(db: DbPool) {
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

async fn run_now_failure_does_not_retry_or_email_and_success_ends_the_streak(db: DbPool) {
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

async fn a_restart_between_tries_keeps_the_retry_and_two_instances_run_it_once(db: DbPool) {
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
    kyomi_core::db_execute!(
        &db,
        "UPDATE watches SET next_run_at = $1 WHERE watch_id = 'w1'",
        past
    )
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
    if let Some(run) = a.active_executions.lock().await.remove("w1") {
        run.handle.await.expect("run");
    } else if let Some(run) = b.active_executions.lock().await.remove("w1") {
        run.handle.await.expect("run");
    }
    let all = executions(&db, "w1").await;
    assert_eq!(all.len(), 2, "the retry ran exactly once");
    assert!(all[1].2, "the second execution is the retry");
    assert_eq!(messages_for(&mail, "Watch failed").len(), 1);
}

async fn orphaned_scheduled_runs_schedule_a_retry_or_email_exactly_once(db: DbPool) {
    seed_user_and_workspace(&db).await;
    let model = FakeModel::start(ModelReply::NoAlert).await;
    let mail = MailServer::start().await;
    let config = config(&model, false);
    insert_watch(&db, "w1", "Daily Revenue", "report", "0 9 * * *", None, Utc::now() + chrono::Duration::hours(2)).await;
    let old = Utc::now() - chrono::Duration::minutes(90);
    set_watch_last_success_at(&db, "w1", old - chrono::Duration::hours(1)).await;
    let manual = insert_running_execution(&db, "w1", WatchMode::Report, false, false, old).await;
    let first_try = insert_running_execution(&db, "w1", WatchMode::Report, true, false, old).await;

    let a = scheduler(&db, config.clone(), mail.service()).await;
    let b = scheduler(&db, config.clone(), mail.service()).await;
    tokio::join!(a.recover_orphaned_executions(), b.recover_orphaned_executions());

    for id in [first_try, manual] {
        let (status, completed): (String, Option<DateTime<Utc>>) = kyomi_core::db_fetch_one!(
            &db,
            (String, Option<DateTime<Utc>>),
            "SELECT status, completed_at FROM watch_executions WHERE id = $1",
            id
        )
        .unwrap();
        assert_eq!(status, "error");
        assert!(completed.is_some());
    }
    let last_status: Option<String> = kyomi_core::db_fetch_scalar!(
        &db,
        Option<String>,
        "SELECT last_run_status FROM watches WHERE watch_id = 'w1'"
    )
    .unwrap();
    assert_eq!(last_status.as_deref(), Some("error"), "orphan recovery updates the watch status");
    let (retry_pending, failure_notified, next_run_at) = watch_state(&db, "w1").await;
    assert!(retry_pending, "an orphaned scheduled run gets a second try");
    assert!(!failure_notified);
    assert!(mail.messages().is_empty());
    let delay = next_run_at.expect("retry time") - Utc::now();
    assert!(delay > chrono::Duration::minutes(4) && delay <= chrono::Duration::minutes(5) + chrono::Duration::seconds(5));

    // The second try is itself orphaned: its failure emails once, even with
    // two instances recovering at once. It started after the first failure's
    // recovery, so it is the watch's latest completed run.
    let retry_started = old + chrono::Duration::minutes(10);
    kyomi_core::db_execute!(
        &db,
        "UPDATE watches SET retry_pending = $1, last_run_at = $2 WHERE watch_id = 'w1'",
        false,
        retry_started - chrono::Duration::minutes(1)
    )
    .unwrap();
    let retry_orphan = insert_running_execution(&db, "w1", WatchMode::Report, true, true, retry_started).await;
    let c = scheduler(&db, config.clone(), mail.service()).await;
    let d = scheduler(&db, config, mail.service()).await;
    tokio::join!(c.recover_orphaned_executions(), d.recover_orphaned_executions());
    let (status,): (String,) = kyomi_core::db_fetch_one!(
        &db,
        (String,),
        "SELECT status FROM watch_executions WHERE id = $1",
        retry_orphan
    )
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

async fn a_reaped_overdue_batch_run_counts_as_a_failed_scheduled_run(db: DbPool) {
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

    let (status,): (String,) = kyomi_core::db_fetch_one!(
        &db,
        (String,),
        "SELECT status FROM watch_executions WHERE id = $1",
        retry_execution
    )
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

async fn a_graceful_shutdown_hands_a_batch_run_off_without_counting_it_as_failed(db: DbPool) {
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
    s.active_executions.lock().await.insert(
        "w1".to_string(),
        ActiveExecution { handle, execution_id: Some(execution) },
    );

    s.shutdown().await;

    let (status, completed): (String, Option<DateTime<Utc>>) = kyomi_core::db_fetch_one!(
        &db,
        (String, Option<DateTime<Utc>>),
        "SELECT status, completed_at FROM watch_executions WHERE id = $1",
        execution
    )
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
    let rows: Vec<(String,)> = kyomi_core::db_fetch_all!(
        db,
        (String,),
        "SELECT status FROM watch_executions WHERE is_scheduled = $1 ORDER BY id",
        true
    )
    .unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|(status,)| status == "error"));
}

async fn a_disabled_watch_gets_no_second_try_or_email(db: DbPool) {
    seed_user_and_workspace(&db).await;
    let model = FakeModel::start(ModelReply::GuardFail).await;
    let mail = MailServer::start().await;
    let config = config(&model, false);
    insert_watch(&db, "w1", "Disabled Watch", "report", "0 9 * * *", None, Utc::now() + chrono::Duration::hours(2)).await;
    kyomi_core::db_execute!(
        &db,
        "UPDATE watches SET enabled = $1 WHERE watch_id = 'w1'",
        false
    )
    .unwrap();
    recover_two_failures(&db, config, &mail, "w1").await;
    let (retry_pending, failure_notified, _) = watch_state(&db, "w1").await;
    assert!(!retry_pending);
    assert!(!failure_notified);
    assert!(mail.messages().is_empty());
}

async fn a_deleted_watch_gets_no_second_try_or_email(db: DbPool) {
    seed_user_and_workspace(&db).await;
    let model = FakeModel::start(ModelReply::GuardFail).await;
    let mail = MailServer::start().await;
    let config = config(&model, false);
    insert_watch(&db, "w1", "Deleted Watch", "report", "0 9 * * *", None, Utc::now() + chrono::Duration::hours(2)).await;
    let old = Utc::now() - chrono::Duration::minutes(90);
    insert_running_execution(&db, "w1", WatchMode::Report, true, false, old).await;
    insert_running_execution(&db, "w1", WatchMode::Report, true, true, old).await;
    kyomi_core::db_execute!(&db, "DELETE FROM watches WHERE watch_id = 'w1'").unwrap();
    let s = scheduler(&db, config, mail.service()).await;
    s.recover_orphaned_executions().await;
    let rows: Vec<(String,)> = kyomi_core::db_fetch_all!(
        &db,
        (String,),
        "SELECT status FROM watch_executions ORDER BY id"
    )
    .unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|(status,)| status == "error"));
    assert!(mail.messages().is_empty());
}

async fn a_lapsed_workspace_gets_no_second_try_or_email(db: DbPool) {
    seed_user_and_workspace(&db).await;
    let model = FakeModel::start(ModelReply::GuardFail).await;
    let mail = MailServer::start().await;
    let config = config(&model, false);
    insert_watch(&db, "w1", "Lapsed Watch", "report", "0 9 * * *", None, Utc::now() + chrono::Duration::hours(2)).await;
    kyomi_core::db_execute!(
        &db,
        "UPDATE workspaces SET subscription_status = 'past_due' WHERE workspace_id = 'ws-1'"
    )
    .unwrap();
    recover_two_failures(&db, config, &mail, "w1").await;
    let (retry_pending, failure_notified, _) = watch_state(&db, "w1").await;
    assert!(!retry_pending);
    assert!(!failure_notified);
    assert!(mail.messages().is_empty());
}

async fn an_inactive_creator_gets_no_second_try_or_email(db: DbPool) {
    seed_user_and_workspace(&db).await;
    let model = FakeModel::start(ModelReply::GuardFail).await;
    let mail = MailServer::start().await;
    let config = config(&model, false);
    insert_watch(&db, "w1", "Inactive Creator Watch", "report", "0 9 * * *", None, Utc::now() - chrono::Duration::seconds(1)).await;
    kyomi_core::db_execute!(
        &db,
        "UPDATE users SET active = $1 WHERE user_id = 'user-a'",
        false
    )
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

async fn editing_schedule_timezone_or_enabled_clears_a_pending_second_try(db: DbPool) {
    seed_user_and_workspace(&db).await;
    insert_watch(&db, "w1", "Daily Revenue", "report", "0 9 * * *", None, Utc::now() + chrono::Duration::hours(2)).await;

    // The UI resends the unchanged schedule on a name-only save; that must
    // keep the pending second try and its time.
    kyomi_core::db_execute!(
        &db,
        "UPDATE watches SET retry_pending = $1 WHERE watch_id = 'w1'",
        true
    )
    .unwrap();
    let (_, _, before_next) = watch_state(&db, "w1").await;
    watch_service::update_watch(
        &db,
        "w1",
        "ws-1",
        "user-a",
        &watch_service::WatchUpdate {
            name: Some("Renamed Revenue".into()),
            schedule: Some("0 9 * * *".into()),
            timezone: Some("UTC".into()),
            enabled: Some(true),
            ..Default::default()
        },
    )
    .await
    .expect("name edit");
    let (retry_pending, _, after_next) = watch_state(&db, "w1").await;
    assert!(retry_pending, "an unrelated edit keeps the pending second try");
    assert_eq!(after_next, before_next, "an unrelated edit keeps the retry time");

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
        kyomi_core::db_execute!(
            &db,
            "UPDATE watches SET retry_pending = $1 WHERE watch_id = 'w1'",
            true
        )
        .unwrap();
        watch_service::update_watch(&db, "w1", "ws-1", "user-a", &update)
            .await
            .expect("update watch");
        let (retry_pending, _, _) = watch_state(&db, "w1").await;
        assert!(!retry_pending, "editing the watch must clear a pending second try");
    }
}

async fn a_scheduled_batch_failure_gets_the_same_second_try_and_failure_email(db: DbPool) {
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

async fn no_email_setup_still_records_the_failure_and_changes_nothing_else(db: DbPool) {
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


async fn a_successful_run_now_cancels_a_pending_second_try(db: DbPool) {
    seed_user_and_workspace(&db).await;
    let model = FakeModel::start(ModelReply::GuardFail).await;
    let mail = MailServer::start().await;
    let config = config(&model, false);
    insert_watch(&db, "w1", "Daily Revenue", "report", "0 0 1 1 *", None, Utc::now() - chrono::Duration::seconds(1)).await;
    let s = scheduler(&db, config.clone(), mail.service()).await;
    run_due(&s, "w1").await;
    let (retry_pending, _, retry_at) = watch_state(&db, "w1").await;
    assert!(retry_pending);
    assert!(retry_at.unwrap() < Utc::now() + chrono::Duration::minutes(10));

    model.set(ModelReply::Report);
    execute_direct(&db, &config, &mail, "w1", RunKind::Manual).await;

    let all = executions(&db, "w1").await;
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].1, "error");
    assert_eq!(all[1].1, "success");
    let (retry_pending, failure_notified, next_run_at) = watch_state(&db, "w1").await;
    assert!(!retry_pending, "a successful Run now cancels the pending second try");
    assert!(!failure_notified);
    assert!(
        next_run_at.unwrap() > Utc::now() + chrono::Duration::hours(1),
        "the normal next scheduled run is restored instead of the 5-minute retry slot"
    );
    assert_eq!(mail.messages().len(), 1, "the manual run sends its report once");

    s.poll_due_watches().await.expect("poll");
    assert_eq!(executions(&db, "w1").await.len(), 2, "no extra retry run follows");
    assert_eq!(mail.messages().len(), 1);
}

async fn a_llm_not_configured_skip_does_not_clear_the_failure_email_latch(db: DbPool) {
    seed_user_and_workspace(&db).await;
    let mail = MailServer::start().await;
    let mut cfg = Config::test_config();
    cfg.self_hosted = false;
    // test_config sets the legacy Anthropic key, which also makes
    // llm_configured() true; clear it so this exercises the skip path.
    cfg.anthropic_api_key = None;
    cfg.llm_provider = None;
    cfg.llm_api_key = None;
    cfg.llm_model = None;
    cfg.llm_base_url = None;
    let config = Arc::new(cfg);
    insert_watch(&db, "w1", "Daily Revenue", "report", "0 9 * * *", None, Utc::now() - chrono::Duration::seconds(1)).await;
    kyomi_core::db_execute!(
        &db,
        "UPDATE watches SET failure_notified = $1 WHERE watch_id = 'w1'",
        true
    )
    .unwrap();
    let s = scheduler(&db, config, mail.service()).await;
    run_due(&s, "w1").await;

    let all = executions(&db, "w1").await;
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].1, "no_alert");
    let (retry_pending, failure_notified, _) = watch_state(&db, "w1").await;
    assert!(!retry_pending);
    assert!(failure_notified, "a skipped run is not a successful check");
    assert!(mail.messages().is_empty());

    // A later due poll must not clear the latch from the skip's `no_alert`
    // outcome. An unfinished batch run holds the claim so only the stale-latch
    // cleanup runs.
    let pending = insert_running_execution(&db, "w1", WatchMode::Report, true, false, Utc::now()).await;
    batch_store::record_run_llm(
        &db,
        pending,
        &batch_store::RunLlm {
            provider: "anthropic",
            model: "claude-haiku-5-5",
            mode: "batch",
            deadline: Some(Utc::now() + chrono::Duration::hours(2)),
            fallback_reason: None,
            lease: None,
            workspace_billed: false,
        },
    )
    .await
    .unwrap();
    make_due(&db, "w1").await;
    s.poll_due_watches().await.expect("poll");
    let (_, failure_notified, _) = watch_state(&db, "w1").await;
    assert!(failure_notified, "a later poll must not treat an LLM skip as a successful check");
    assert_eq!(executions(&db, "w1").await.len(), 2, "the held due occurrence did not start another run");
}

async fn a_shutdown_timeout_counts_aborted_runs_as_failed_scheduled_runs(db: DbPool) {
    seed_user_and_workspace(&db).await;
    let model = FakeModel::start(ModelReply::NoAlert).await;
    let mail = MailServer::start().await;
    let config = config(&model, false);
    insert_watch(&db, "w1", "Daily Revenue", "report", "0 9 * * *", None, Utc::now() + chrono::Duration::hours(2)).await;
    set_watch_last_success_at(&db, "w1", Utc::now() - chrono::Duration::hours(1)).await;
    let first = insert_running_execution(&db, "w1", WatchMode::Report, true, false, Utc::now()).await;
    let other_pod = insert_running_execution(&db, "w1", WatchMode::Report, true, false, Utc::now()).await;
    let s = scheduler(&db, config, mail.service()).await;
    let handle = tokio::spawn(async { std::future::pending::<()>().await });
    s.active_executions.lock().await.insert(
        "w1".to_string(),
        ActiveExecution { handle, execution_id: Some(first) },
    );
    s.shutdown_with_timeout(Duration::from_millis(1)).await;

    let (status,): (String,) = kyomi_core::db_fetch_one!(
        &db,
        (String,),
        "SELECT status FROM watch_executions WHERE id = $1",
        first
    )
    .unwrap();
    assert_eq!(status, "error", "the aborted scheduled run must be marked failed");
    let (other_status,): (String,) = kyomi_core::db_fetch_one!(
        &db,
        (String,),
        "SELECT status FROM watch_executions WHERE id = $1",
        other_pod
    )
    .unwrap();
    assert_eq!(other_status, "running", "another pod's live execution for this watch is untouched");
    let last_status: Option<String> = kyomi_core::db_fetch_scalar!(
        &db,
        Option<String>,
        "SELECT last_run_status FROM watches WHERE watch_id = 'w1'"
    )
    .unwrap();
    assert_eq!(last_status.as_deref(), Some("error"), "the watch shows the failed run, not the old success");
    let (retry_pending, failure_notified, next_run_at) = watch_state(&db, "w1").await;
    assert!(retry_pending, "the aborted scheduled run gets a second try");
    assert!(!failure_notified);
    assert!(mail.messages().is_empty());
    let delay = next_run_at.unwrap() - Utc::now();
    assert!(delay > chrono::Duration::minutes(4) && delay <= chrono::Duration::minutes(5) + chrono::Duration::seconds(5));

    // A retry aborted by shutdown emails the creator instead of scheduling a third try.
    let retry_started = Utc::now();
    kyomi_core::db_execute!(
        &db,
        "UPDATE watches SET retry_pending = $1, last_run_at = $2 WHERE watch_id = 'w1'",
        false,
        retry_started - chrono::Duration::minutes(1)
    )
    .unwrap();
    let retry = insert_running_execution(&db, "w1", WatchMode::Report, true, true, retry_started).await;
    let handle = tokio::spawn(async { std::future::pending::<()>().await });
    s.active_executions.lock().await.insert(
        "w1".to_string(),
        ActiveExecution { handle, execution_id: Some(retry) },
    );
    s.shutdown_with_timeout(Duration::from_millis(1)).await;

    let (status,): (String,) = kyomi_core::db_fetch_one!(
        &db,
        (String,),
        "SELECT status FROM watch_executions WHERE id = $1",
        retry
    )
    .unwrap();
    assert_eq!(status, "error");
    let (other_status,): (String,) = kyomi_core::db_fetch_one!(
        &db,
        (String,),
        "SELECT status FROM watch_executions WHERE id = $1",
        other_pod
    )
    .unwrap();
    assert_eq!(other_status, "running");
    let messages = mail.messages();
    assert_eq!(messages.len(), 1);
    assert!(decoded(&messages[0]).contains("The watch was interrupted before it finished."));
    let (retry_pending, failure_notified, _) = watch_state(&db, "w1").await;
    assert!(!retry_pending);
    assert!(failure_notified);
}

async fn a_shutdown_abort_older_than_a_success_does_not_overwrite_it(db: DbPool) {
    seed_user_and_workspace(&db).await;
    let model = FakeModel::start(ModelReply::NoAlert).await;
    let mail = MailServer::start().await;
    let config = config(&model, false);
    insert_watch(&db, "w1", "Daily Revenue", "report", "0 9 * * *", None, Utc::now() + chrono::Duration::hours(2)).await;
    let old = Utc::now() - chrono::Duration::minutes(90);
    let aborted = insert_running_execution(&db, "w1", WatchMode::Report, true, false, old).await;
    record_newer_success(&db, "w1", Utc::now()).await;
    let s = scheduler(&db, config, mail.service()).await;
    let handle = tokio::spawn(async { std::future::pending::<()>().await });
    s.active_executions.lock().await.insert(
        "w1".to_string(),
        ActiveExecution { handle, execution_id: Some(aborted) },
    );
    s.shutdown_with_timeout(Duration::from_millis(1)).await;

    let (status,): (String,) = kyomi_core::db_fetch_one!(
        &db,
        (String,),
        "SELECT status FROM watch_executions WHERE id = $1",
        aborted
    )
    .unwrap();
    assert_eq!(status, "error");
    let last_status: Option<String> = kyomi_core::db_fetch_scalar!(
        &db,
        Option<String>,
        "SELECT last_run_status FROM watches WHERE watch_id = 'w1'"
    )
    .unwrap();
    assert_eq!(last_status.as_deref(), Some("success"), "the newer success stays the watch's last run");
    let (retry_pending, failure_notified, _) = watch_state(&db, "w1").await;
    assert!(!retry_pending);
    assert!(!failure_notified);
    assert!(mail.messages().is_empty());
}

async fn an_orphaned_first_failure_after_prior_success_runs_its_retry_as_a_retry(db: DbPool) {
    seed_user_and_workspace(&db).await;
    let model = FakeModel::start(ModelReply::NoAlert).await;
    let mail = MailServer::start().await;
    let config = config(&model, false);
    insert_watch(&db, "w1", "Daily Revenue", "report", "0 9 * * *", None, Utc::now() + chrono::Duration::hours(2)).await;
    let old = Utc::now() - chrono::Duration::minutes(90);
    record_newer_success(&db, "w1", old - chrono::Duration::hours(1)).await;
    insert_running_execution(&db, "w1", WatchMode::Report, true, false, old).await;
    let s = scheduler(&db, config, mail.service()).await;
    s.recover_orphaned_executions().await;

    let last_status: Option<String> = kyomi_core::db_fetch_scalar!(
        &db,
        Option<String>,
        "SELECT last_run_status FROM watches WHERE watch_id = 'w1'"
    )
    .unwrap();
    assert_eq!(last_status.as_deref(), Some("error"));
    let (retry_pending, _, _) = watch_state(&db, "w1").await;
    assert!(retry_pending);

    model.set(ModelReply::GuardFail);
    make_due(&db, "w1").await;
    run_due(&s, "w1").await;
    let all = executions(&db, "w1").await;
    assert_eq!(all.len(), 3, "prior success, orphaned first try, then retry");
    assert!(all.last().unwrap().2, "the orphan's retry runs as a retry, not a first failure");
    let messages = mail.messages();
    assert_eq!(messages.len(), 1, "the failed second try emails the creator");
    assert!(decoded(&messages[0]).contains("Watch failed"));
    let (retry_pending, failure_notified, _) = watch_state(&db, "w1").await;
    assert!(!retry_pending, "no third try");
    assert!(failure_notified);
}

async fn a_skipped_manual_run_does_not_cancel_a_pending_second_try(db: DbPool) {
    seed_user_and_workspace(&db).await;
    let mail = MailServer::start().await;
    let mut cfg = Config::test_config();
    cfg.self_hosted = false;
    // test_config sets the legacy Anthropic key, which also makes
    // llm_configured() true; clear it so this exercises the skip path.
    cfg.anthropic_api_key = None;
    cfg.llm_provider = None;
    cfg.llm_api_key = None;
    cfg.llm_model = None;
    cfg.llm_base_url = None;
    let config = Arc::new(cfg);
    insert_watch(&db, "w1", "Daily Revenue", "report", "0 9 * * *", None, Utc::now() + chrono::Duration::minutes(5)).await;
    kyomi_core::db_execute!(
        &db,
        "UPDATE watches SET retry_pending = $1, last_run_status = 'error' WHERE watch_id = 'w1'",
        true
    )
    .unwrap();
    let s = scheduler(&db, config.clone(), mail.service()).await;

    execute_direct(&db, &config, &mail, "w1", RunKind::Manual).await;
    let (retry_pending, _, _) = watch_state(&db, "w1").await;
    assert!(retry_pending, "a manual skip must not cancel the pending second try");
    let all = executions(&db, "w1").await;
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].1, "no_alert");
    assert!(!all[0].2, "the manual run is not the retry");

    make_due(&db, "w1").await;
    run_due(&s, "w1").await;
    let all = executions(&db, "w1").await;
    assert_eq!(all.len(), 2);
    assert!(all[1].2, "the pending second try still runs as a retry after a skipped manual run");
}

async fn older_interrupted_runs_do_not_overwrite_a_newer_success(db: DbPool) {
    seed_user_and_workspace(&db).await;
    let model = FakeModel::start(ModelReply::NoAlert).await;
    let mail = MailServer::start().await;
    let config = config(&model, false);
    insert_watch(&db, "w1", "Daily Revenue", "report", "0 9 * * *", None, Utc::now() + chrono::Duration::hours(2)).await;

    let old = Utc::now() - chrono::Duration::minutes(90);
    let orphan = insert_running_execution(&db, "w1", WatchMode::Report, true, false, old).await;
    let batch_old = Utc::now() - chrono::Duration::hours(3);
    let reaped = insert_running_execution(&db, "w1", WatchMode::Report, true, false, batch_old).await;
    let now = Utc::now();
    batch_store::record_run_llm(
        &db,
        reaped,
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
    record_newer_success(&db, "w1", now).await;

    let s = scheduler(&db, config, mail.service()).await;
    s.recover_orphaned_executions().await;

    for id in [orphan, reaped] {
        let (status,): (String,) = kyomi_core::db_fetch_one!(
            &db,
            (String,),
            "SELECT status FROM watch_executions WHERE id = $1",
            id
        )
        .unwrap();
        assert_eq!(status, "error");
    }
    let last_status: Option<String> = kyomi_core::db_fetch_scalar!(
        &db,
        Option<String>,
        "SELECT last_run_status FROM watches WHERE watch_id = 'w1'"
    )
    .unwrap();
    assert_eq!(last_status.as_deref(), Some("success"), "older failures must not hide the newer success");
    let (retry_pending, failure_notified, _) = watch_state(&db, "w1").await;
    assert!(!retry_pending, "no retry for a failure older than a success");
    assert!(!failure_notified);
    assert!(mail.messages().is_empty());
}

async fn a_newer_failed_or_skipped_manual_run_does_not_suppress_a_scheduled_failure(db: DbPool) {
    seed_user_and_workspace(&db).await;
    let model = FakeModel::start(ModelReply::NoAlert).await;
    let mail = MailServer::start().await;
    let config = config(&model, false);
    insert_watch(&db, "w1", "Daily Revenue", "report", "0 9 * * *", None, Utc::now() + chrono::Duration::hours(2)).await;
    insert_watch(&db, "w2", "Daily Revenue", "report", "0 9 * * *", None, Utc::now() + chrono::Duration::hours(2)).await;
    let old = Utc::now() - chrono::Duration::minutes(90);
    insert_running_execution(&db, "w1", WatchMode::Report, true, false, old).await;
    insert_running_execution(&db, "w2", WatchMode::Report, true, false, old).await;
    let now = Utc::now();
    insert_completed_execution(&db, "w1", "error", Some("realtime"), now).await;
    insert_completed_execution_with_response(
        &db,
        "w2",
        "no_alert",
        Some("batch"),
        Some(watch_service::LLM_NOT_CONFIGURED_SKIP_REASON),
        now,
    )
    .await;
    kyomi_core::db_execute!(
        &db,
        "UPDATE watches SET last_run_at = $1, last_run_status = 'error' WHERE watch_id = 'w1'",
        now
    )
    .unwrap();
    kyomi_core::db_execute!(
        &db,
        "UPDATE watches SET last_run_at = $1, last_run_status = 'no_alert' WHERE watch_id = 'w2'",
        now
    )
    .unwrap();

    let s = scheduler(&db, config, mail.service()).await;
    s.recover_orphaned_executions().await;

    for watch_id in ["w1", "w2"] {
        let last_status: Option<String> = kyomi_core::db_fetch_scalar!(
            &db,
            Option<String>,
            "SELECT last_run_status FROM watches WHERE watch_id = $1",
            watch_id
        )
        .unwrap();
        assert_eq!(last_status.as_deref(), Some("error"), "{watch_id} shows the failed scheduled run");
        let (retry_pending, failure_notified, next_run_at) = watch_state(&db, watch_id).await;
        assert!(retry_pending, "{watch_id} still gets its second try after a newer non-success");
        assert!(!failure_notified);
        let delay = next_run_at.expect("retry time") - Utc::now();
        assert!(delay > chrono::Duration::minutes(4) && delay <= chrono::Duration::minutes(5) + chrono::Duration::seconds(5));
    }
    assert!(mail.messages().is_empty());
}

async fn an_old_pods_real_no_alert_success_clears_stale_retry_and_latch(db: DbPool) {
    seed_user_and_workspace(&db).await;
    let model = FakeModel::start(ModelReply::NoAlert).await;
    let mail = MailServer::start().await;
    let config = config(&model, false);
    let now = Utc::now();
    let old = now - chrono::Duration::minutes(90);
    insert_watch(&db, "w1", "Daily Revenue", "report", "0 0 31 12 *", None, now - chrono::Duration::seconds(1)).await;
    // An older orphan is recovered after the no-alert success completed, so
    // its error row has a later completed_at than the success row.
    insert_running_execution(&db, "w1", WatchMode::Report, true, false, old).await;
    let success_at = now - chrono::Duration::minutes(10);
    insert_completed_execution(&db, "w1", "no_alert", Some("realtime"), success_at).await;
    kyomi_core::db_execute!(
        &db,
        "UPDATE watches SET last_run_at = $1, last_run_status = 'no_alert', \
             retry_pending = $2, failure_notified = $3 WHERE watch_id = 'w1'",
        success_at,
        true,
        true
    )
    .unwrap();
    let s = scheduler(&db, config, mail.service()).await;
    s.recover_orphaned_executions().await;
    let last_status: Option<String> = kyomi_core::db_fetch_scalar!(
        &db,
        Option<String>,
        "SELECT last_run_status FROM watches WHERE watch_id = 'w1'"
    )
    .unwrap();
    assert_eq!(last_status.as_deref(), Some("no_alert"), "the older orphan does not overwrite the newer success");

    let before = executions(&db, "w1").await.len();
    s.poll_due_watches().await.expect("poll");

    let active = s.active_executions.lock().await.len();
    assert_eq!(active, 0, "a stale retry after a real no-alert success is cancelled, not run");
    assert_eq!(executions(&db, "w1").await.len(), before, "no extra execution was created");
    let (retry_pending, failure_notified, next_run_at) = watch_state(&db, "w1").await;
    assert!(!retry_pending, "the stale pending second try is cleared");
    assert!(!failure_notified, "the old pod's successful no-alert run ends the streak");
    assert!(next_run_at.expect("normal next run") > Utc::now());
    assert!(mail.messages().is_empty());
}

async fn reaped_retry_and_older_orphaned_first_try_are_processed_chronologically(db: DbPool) {
    seed_user_and_workspace(&db).await;
    let model = FakeModel::start(ModelReply::NoAlert).await;
    let mail = MailServer::start().await;
    let config = config(&model, false);
    insert_watch(&db, "w1", "Daily Revenue", "report", "0 0 29 2 *", None, Utc::now() + chrono::Duration::hours(2)).await;
    let now = Utc::now();
    let first_started = now - chrono::Duration::hours(4);
    let retry_started = now - chrono::Duration::hours(3);
    insert_running_execution(&db, "w1", WatchMode::Report, true, false, first_started).await;
    let retry = insert_running_execution(&db, "w1", WatchMode::Report, true, true, retry_started).await;
    batch_store::record_run_llm(
        &db,
        retry,
        &batch_store::RunLlm {
            provider: "anthropic",
            model: "claude-haiku-5-5",
            mode: "batch",
            deadline: Some(now - chrono::Duration::hours(2)),
            fallback_reason: None,
            lease: None,
            workspace_billed: false,
        },
    )
    .await
    .unwrap();

    let s = scheduler(&db, config, mail.service()).await;
    s.recover_orphaned_executions().await;

    let rows: Vec<(String,)> = kyomi_core::db_fetch_all!(
        &db,
        (String,),
        "SELECT status FROM watch_executions WHERE watch_id = 'w1' ORDER BY id"
    )
    .unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|(status,)| status == "error"));
    let messages = mail.messages();
    assert_eq!(messages.len(), 1, "the terminal retry emails once: {messages:?}");
    assert!(decoded(&messages[0]).contains("Watch failed"));
    let (retry_pending, failure_notified, next_run_at) = watch_state(&db, "w1").await;
    assert!(!retry_pending, "the older first try must not queue a third try after the retry emailed");
    assert!(failure_notified);
    assert!(
        next_run_at.expect("normal next run") > Utc::now() + chrono::Duration::days(1),
        "the normal annual schedule is restored"
    );
}

async fn a_newer_success_with_database_now_timestamp_is_detected(db: DbPool) {
    seed_user_and_workspace(&db).await;
    let model = FakeModel::start(ModelReply::NoAlert).await;
    let mail = MailServer::start().await;
    let config = config(&model, false);
    insert_watch(&db, "w1", "Daily Revenue", "report", "0 9 * * *", None, Utc::now() + chrono::Duration::hours(2)).await;
    let old = Utc::now() - chrono::Duration::minutes(90);
    insert_running_execution(&db, "w1", WatchMode::Report, true, false, old).await;
    let now_expr = if db.is_postgres() { "NOW()" } else { "datetime('now')" };
    let sql = format!(
        "INSERT INTO watch_executions \
            (watch_id, watch_name, mode, workspace_id, created_by, status, \
             started_at, completed_at, alert_triggered, llm_mode) \
         VALUES ('w1', 'Daily Revenue', 'report', 'ws-1', 'user-a', 'success', \
                 {now_expr}, {now_expr}, $1, 'realtime')"
    );
    kyomi_core::db_execute!(&db, sqlx::AssertSqlSafe(sql), false).unwrap();
    set_watch_last_success_at(&db, "w1", Utc::now()).await;

    let s = scheduler(&db, config, mail.service()).await;
    s.recover_orphaned_executions().await;

    let last_status: Option<String> = kyomi_core::db_fetch_scalar!(
        &db,
        Option<String>,
        "SELECT last_run_status FROM watches WHERE watch_id = 'w1'"
    )
    .unwrap();
    assert_eq!(last_status.as_deref(), Some("success"), "the database-now success must count as newer");
    let (retry_pending, failure_notified, _) = watch_state(&db, "w1").await;
    assert!(!retry_pending);
    assert!(!failure_notified);
    assert!(mail.messages().is_empty());
}

async fn recovering_both_tries_of_a_crash_emails_once_and_restores_normal_next_run(db: DbPool) {
    seed_user_and_workspace(&db).await;
    let model = FakeModel::start(ModelReply::NoAlert).await;
    let mail = MailServer::start().await;
    let config = config(&model, false);
    insert_watch(&db, "w1", "Daily Revenue", "report", "0 0 29 2 *", None, Utc::now() + chrono::Duration::hours(2)).await;
    let old = Utc::now() - chrono::Duration::minutes(90);
    insert_running_execution(&db, "w1", WatchMode::Report, true, false, old).await;
    insert_running_execution(&db, "w1", WatchMode::Report, true, true, old + chrono::Duration::minutes(5)).await;
    let s = scheduler(&db, config, mail.service()).await;
    s.recover_orphaned_executions().await;

    let messages = mail.messages();
    assert_eq!(messages.len(), 1, "the failed second try emails once: {messages:?}");
    assert!(decoded(&messages[0]).contains("Watch failed"));
    let (retry_pending, failure_notified, next_run_at) = watch_state(&db, "w1").await;
    assert!(!retry_pending, "a failed second try is terminal");
    assert!(failure_notified);
    assert!(
        next_run_at.expect("normal next run") > Utc::now() + chrono::Duration::days(1),
        "the retry-pulled next run is restored to the normal annual schedule"
    );
}

async fn a_spawned_scheduled_run_records_its_execution_id_for_shutdown_ownership(db: DbPool) {
    seed_user_and_workspace(&db).await;
    let model = FakeModel::start(ModelReply::NoAlert).await;
    let mail = MailServer::start().await;
    let config = config(&model, false);
    insert_watch(&db, "w1", "Daily Revenue", "report", "0 9 * * *", None, Utc::now() + chrono::Duration::hours(2)).await;
    let claimed = insert_running_execution(&db, "w1", WatchMode::Report, true, false, Utc::now()).await;
    let s = scheduler(&db, config, mail.service()).await;

    s.spawn_watch_run(
        "w1",
        RunKind::ScheduledPrepared { execution_id: claimed, is_retry: false },
    )
    .await;

    let tracked = {
        let active = s.active_executions.lock().await;
        let run = active.get("w1").expect("spawn_watch_run tracks the claimed run");
        assert_eq!(run.execution_id, Some(claimed), "the tracked run owns the claimed execution row");
        run.execution_id
    };
    assert!(tracked.is_some());
    if let Some(run) = s.active_executions.lock().await.remove("w1") {
        run.handle.abort();
    }
}

async fn an_old_pod_success_is_not_treated_as_a_second_try_and_sends_no_duplicate_report(db: DbPool) {
    seed_user_and_workspace(&db).await;
    let model = FakeModel::start(ModelReply::GuardFail).await;
    let mail = MailServer::start().await;
    let config = config(&model, false);
    insert_watch(&db, "w1", "Daily Revenue", "report", "0 0 1 1 *", None, Utc::now() - chrono::Duration::seconds(1)).await;
    let s = scheduler(&db, config.clone(), mail.service()).await;
    run_due(&s, "w1").await;
    let (retry_pending, _, retry_at) = watch_state(&db, "w1").await;
    assert!(retry_pending);
    let retry_at = retry_at.unwrap();
    kyomi_core::db_execute!(
        &db,
        "UPDATE watches SET failure_notified = $1 WHERE watch_id = 'w1'",
        true
    )
    .unwrap();

    // The old binary claimed the retry without touching retry_pending and
    // inserted its execution without the new columns (defaults false), then
    // succeeded. Simulate its CAS, its success row, and its watch status.
    kyomi_core::db_execute!(
        &db,
        "UPDATE watches SET next_run_at = $1 WHERE watch_id = 'w1' AND next_run_at = $2",
        Utc::now() + chrono::Duration::days(1),
        retry_at
    )
    .unwrap();
    let old_success_id: i32 = kyomi_core::db_fetch_scalar!(
        &db,
        i32,
        "INSERT INTO watch_executions \
            (watch_id, watch_name, mode, workspace_id, created_by, status, started_at, completed_at, alert_triggered) \
         VALUES ('w1', 'Daily Revenue', 'report', 'ws-1', 'user-a', 'success', $1, $2, $3) \
         RETURNING id",
        Utc::now(),
        Utc::now(),
        false
    )
    .unwrap();
    watch_service::update_watch_run_status(&db, "w1", "success", None).await.unwrap();
    let before = executions(&db, "w1").await.len();

    // The next scheduled occurrence is now due; the stale pending retry must
    // be cancelled (normal next run is tomorrow), not executed as a second
    // try or delivered again.
    make_due(&db, "w1").await;
    s.poll_due_watches().await.expect("poll");
    assert!(s.active_executions.lock().await.is_empty(), "no extra run is spawned");
    assert_eq!(executions(&db, "w1").await.len(), before);
    assert_eq!(mail.messages().len(), 0);
    let (retry_pending, failure_notified, next_run_at) = watch_state(&db, "w1").await;
    assert!(!retry_pending, "the stale retry flag is cleared");
    assert!(!failure_notified, "the old server's success ends the failing streak");
    assert!(next_run_at.unwrap() > Utc::now() + chrono::Duration::hours(1));

    // The following normal scheduled failure is a first failure, not a
    // second try: it schedules a retry and sends no failure email.
    make_due(&db, "w1").await;
    run_due(&s, "w1").await;
    let all = executions(&db, "w1").await;
    assert_eq!(all.len(), before + 1);
    assert_eq!(all.last().unwrap().1, "error");
    assert!(!all.last().unwrap().2, "a normal scheduled run is not a retry");
    assert!(old_success_id > 0);
    let (retry_pending, failure_notified, _) = watch_state(&db, "w1").await;
    assert!(retry_pending);
    assert!(!failure_notified);
    assert!(mail.messages().is_empty());

    // Its second failure is a new streak after the old server's success, so
    // it emails once (the latch was cleared, not stuck from before).
    make_due(&db, "w1").await;
    run_due(&s, "w1").await;
    let messages = mail.messages();
    assert_eq!(messages.len(), 1, "the new failing streak emails once: {messages:?}");
    assert!(decoded(&messages[0]).contains("Watch failed"));
    let (retry_pending, failure_notified, _) = watch_state(&db, "w1").await;
    assert!(!retry_pending);
    assert!(failure_notified);
}

async fn only_the_watch_owner_can_open_a_run_link(db: DbPool) {
    seed_user_and_workspace(&db).await;
    insert_watch(&db, "w1", "Daily Revenue", "report", "0 9 * * *", None, Utc::now() + chrono::Duration::hours(2)).await;
    let execution = insert_running_execution(&db, "w1", WatchMode::Report, true, false, Utc::now()).await;

    let owner = watch_service::get_execution_by_id(&db, "w1", execution, "ws-1", "user-a")
        .await
        .expect("owner lookup");
    assert!(owner.is_some());
    let member = watch_service::get_execution_by_id(&db, "w1", execution, "ws-1", "user-b")
        .await
        .expect("member lookup");
    assert!(member.is_none(), "a workspace member who cannot see the watch cannot open its run");
    let other_workspace = watch_service::get_execution_by_id(&db, "w1", execution, "ws-2", "user-a")
        .await
        .expect("other workspace lookup");
    assert!(other_workspace.is_none());
    let direct = watch_service::get_execution_by_id_only(&db, execution, "ws-1", "user-b")
        .await
        .expect("none-owner execution lookup");
    assert!(direct.is_none(), "the owner-scoped execution lookup denies non-owners");
}

async fn a_claim_creates_the_execution_record_atomically_and_once(db: DbPool) {
    seed_user_and_workspace(&db).await;
    let next_run_at = Utc::now() - chrono::Duration::seconds(1);
    let later = Utc::now() + chrono::Duration::hours(2);
    insert_watch(&db, "w1", "Daily Revenue", "report", "0 9 * * *", None, next_run_at).await;

    let first = watch_service::claim_due_watch_run(&db, "w1", next_run_at, false, later, false)
        .await
        .expect("claim")
        .expect("first claimant wins");
    let second = watch_service::claim_due_watch_run(&db, "w1", next_run_at, false, later, false)
        .await
        .expect("second claim");
    assert!(second.is_none(), "the same occurrence is claimed once");

    let rows: Vec<(i32, String, bool, bool)> = kyomi_core::db_fetch_all!(
        &db,
        (i32, String, bool, bool),
        "SELECT id, status, is_scheduled, is_retry FROM watch_executions WHERE watch_id = 'w1'"
    )
    .unwrap();
    assert_eq!(rows, vec![(first.execution_id, "running".to_string(), true, false)]);
}

// The workspace harness crate depends on kyomi-agent (so it cannot be a dev
// dependency here); use kyomi-core's per-test isolated Postgres database
// directly. The SQLite arm gets a fresh migrated in-memory database too.
macro_rules! on_both_databases {
    ($($name:ident),* $(,)?) => {
        mod sqlite {
            $(
                #[tokio::test]
                async fn $name() {
                    let _ = kyomi_core::constants::load_with_fallback();
                    let db = kyomi_core::DbPool::connect("sqlite::memory:")
                        .await
                        .expect("in-memory SQLite");
                    super::$name(db).await;
                }
            )*
        }
        mod postgres {
            $(
                #[tokio::test]
                async fn $name() {
                    let _ = kyomi_core::constants::load_with_fallback();
                    match kyomi_core::test_db::IsolatedTestDatabase::create().await {
                        Ok(database) => {
                            let db = database.pool.clone();
                            super::$name(db).await;
                            database.drop_database().await.expect("drop the test database");
                        }
                        Err(e) => {
                            if kyomi_core::env_vars::var(kyomi_core::env_name!("KYOMI_REQUIRE_POSTGRES_TESTS")).as_deref()
                                == Ok("1")
                            {
                                panic!("{}: Postgres unavailable: {e}", stringify!($name));
                            }
                            eprintln!("SKIP: {} — Postgres unavailable: {e}", stringify!($name));
                        }
                    }
                }
            )*
        }
    };
}

on_both_databases!(
    a_failed_scheduled_run_schedules_one_second_try_five_minutes_later,
    a_guard_stopped_run_logs_that_the_watch_failed,
    the_next_scheduled_run_is_the_second_try_when_it_comes_sooner,
    a_working_second_try_sends_the_normal_report_once_and_no_failure_email,
    an_alert_watch_with_nothing_to_report_still_sends_nothing,
    two_failed_runs_send_one_failure_email_with_plain_reason_time_and_run_link,
    an_alert_watch_failure_email_says_it_could_not_check,
    failure_email_reason_never_leaks_internal_error_text_or_connection_details,
    a_failing_streak_sends_one_email_until_a_run_succeeds,
    run_now_failure_does_not_retry_or_email_and_success_ends_the_streak,
    a_restart_between_tries_keeps_the_retry_and_two_instances_run_it_once,
    orphaned_scheduled_runs_schedule_a_retry_or_email_exactly_once,
    a_reaped_overdue_batch_run_counts_as_a_failed_scheduled_run,
    a_graceful_shutdown_hands_a_batch_run_off_without_counting_it_as_failed,
    a_disabled_watch_gets_no_second_try_or_email,
    a_deleted_watch_gets_no_second_try_or_email,
    a_lapsed_workspace_gets_no_second_try_or_email,
    an_inactive_creator_gets_no_second_try_or_email,
    editing_schedule_timezone_or_enabled_clears_a_pending_second_try,
    a_scheduled_batch_failure_gets_the_same_second_try_and_failure_email,
    no_email_setup_still_records_the_failure_and_changes_nothing_else,
    a_successful_run_now_cancels_a_pending_second_try,
    a_llm_not_configured_skip_does_not_clear_the_failure_email_latch,
    a_skipped_manual_run_does_not_cancel_a_pending_second_try,
    older_interrupted_runs_do_not_overwrite_a_newer_success,
    a_shutdown_timeout_counts_aborted_runs_as_failed_scheduled_runs,
    a_newer_failed_or_skipped_manual_run_does_not_suppress_a_scheduled_failure,
    an_old_pods_real_no_alert_success_clears_stale_retry_and_latch,
    reaped_retry_and_older_orphaned_first_try_are_processed_chronologically,
    a_newer_success_with_database_now_timestamp_is_detected,
    recovering_both_tries_of_a_crash_emails_once_and_restores_normal_next_run,
    a_spawned_scheduled_run_records_its_execution_id_for_shutdown_ownership,
    a_shutdown_abort_older_than_a_success_does_not_overwrite_it,
    an_old_pod_success_is_not_treated_as_a_second_try_and_sends_no_duplicate_report,
    only_the_watch_owner_can_open_a_run_link,
    a_claim_creates_the_execution_record_atomically_and_once,
    an_orphaned_first_failure_after_prior_success_runs_its_retry_as_a_retry,
);
