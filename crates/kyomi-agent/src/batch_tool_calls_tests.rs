// SPDX-License-Identifier: AGPL-3.0-or-later

//! A resumed batch watch run does not repeat MCP calls (KYO-1037): real watch
//! runs on SQLite and Postgres, interrupted and resumed, with a scripted batch
//! API and an injected MCP server whose received calls are counted.

use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;

use kyomi_mcp_test::{KEY, McpWorld};
use kyomi_types::mcp_connection::McpCredentialMode;
use serde_json::{Value, json};

use super::*;
use crate::test_support::{FakeHttpServer, RecordedRequest};
use crate::tools::AgentTool;
use crate::watch_execution::{RunKind, WatchRunEnv, execute_watch_with};

const VERDICT: &str = r#"{"should_alert": false, "reason": "all normal"}"#;
const RESTARTED: &str = "Kyomi restarted while this call was being made";

/// A batch API whose first answer calls `call_mcp_tool` once per state given,
/// and whose answer to tool results is the verdict.
struct BatchApi {
    server: FakeHttpServer,
    /// Batches numbered up to this value complete.
    complete_upto: Arc<AtomicUsize>,
    /// The messages of each request made to the model.
    requests: Arc<Mutex<Vec<Value>>>,
}

impl BatchApi {
    /// `first_batch_fails`: batch 1 reports failure, so the run asks again in
    /// realtime.
    async fn start(states: &[&str], first_batch_fails: bool) -> Self {
        let states: Vec<String> = states.iter().map(|s| s.to_string()).collect();
        let complete_upto = Arc::new(AtomicUsize::new(usize::MAX));
        let requests: Arc<Mutex<Vec<Value>>> = Arc::default();
        let batches: Arc<Mutex<Vec<(String, Value)>>> = Arc::default();
        let (upto, seen) = (complete_upto.clone(), requests.clone());
        let answer = move |body: &Value| {
            let messages = body["messages"].clone();
            let answered = messages.as_array().into_iter().flatten().any(|m| m["role"] == "tool");
            seen.lock().unwrap().push(messages);
            let calls: Vec<Value> = states
                .iter()
                .enumerate()
                .map(|(n, state)| {
                    let arguments = json!({"connection": "tracker", "tool": "list_issues", "arguments": {"state": state}});
                    json!({"id": format!("call_{n}"), "type": "function",
                           "function": {"name": "call_mcp_tool", "arguments": arguments.to_string()}})
                })
                .collect();
            let (message, finish) = if answered {
                (json!({"content": VERDICT}), "stop")
            } else {
                (json!({"content": null, "tool_calls": calls}), "tool_calls")
            };
            json!({"choices": [{"message": message, "finish_reason": finish}], "usage": {"prompt_tokens": 20, "completion_tokens": 9}})
        };
        let server = FakeHttpServer::start(move |req: &RecordedRequest| {
            let path = req.path.trim_start_matches("/openrouter.ai/api/v1");
            match (req.method.as_str(), path) {
                ("POST", "/batches") => {
                    let request = req.json()["requests"][0].clone();
                    let id = request["custom_id"].as_str().unwrap_or_default().to_string();
                    let reply = answer(&request["body"]);
                    let mut batches = batches.lock().unwrap();
                    batches.push((id, reply));
                    (202, json!({"id": format!("batch_{}", batches.len()), "status": "validating"}).to_string())
                }
                ("GET", p) if p.starts_with("/batches/batch_") => {
                    let n: usize = p.trim_start_matches("/batches/batch_").parse().unwrap_or(0);
                    let body = if first_batch_fails && n == 1 {
                        json!({"status": "failed", "error": {"message": "no"}})
                    } else if n <= upto.load(Ordering::SeqCst) {
                        let (id, reply) = batches.lock().unwrap()[n - 1].clone();
                        json!({"status": "completed", "results": [{"custom_id": id, "response": {"status_code": 200, "body": reply}, "error": null}]})
                    } else {
                        json!({"status": "in_progress"})
                    };
                    (200, body.to_string())
                }
                ("POST", "/chat/completions") => (200, answer(&req.json()).to_string()),
                _ => (404, "{}".into()),
            }
        })
        .await;
        Self { server, complete_upto, requests }
    }

    /// The tool results the model was last given.
    fn tool_results(&self) -> Vec<String> {
        let requests = self.requests.lock().unwrap();
        requests
            .last()
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|m| m["role"] == "tool")
            .filter_map(|m| m["content"].as_str().map(str::to_string))
            .collect()
    }

    fn batches_submitted(&self) -> usize {
        self.server
            .requests()
            .iter()
            .filter(|r| r.method == "POST" && r.path.ends_with("/batches"))
            .count()
    }
}

/// A batch-mode watch of the world's user `a`, with a shared connection.
#[derive(Clone)]
struct Watch {
    db: DbPool,
    config: Arc<kyomi_core::Config>,
    mcp: Arc<kyomi_auth::mcp_connection_oauth::McpAuthorizer>,
    watch_id: String,
    ws: String,
    user: String,
}

impl Watch {
    async fn new(world: &McpWorld, api: &BatchApi, model: &str) -> Self {
        TEST_POLL_MS.store(5, Ordering::Relaxed);
        let connection = world.connection("Tracker", McpCredentialMode::Shared).await;
        world.shared_token(&connection, "everyone").await;
        let mut config = kyomi_core::Config::test_config();
        config.self_hosted = true;
        config.llm_provider = Some("openai".into());
        config.llm_api_key = Some("k".into());
        config.llm_model = Some(model.into());
        // OpenRouter is recognised by host name; a path segment stands in.
        config.llm_base_url = Some(format!("{}/openrouter.ai/api/v1", api.server.base_url));
        config.llm_watch.mode = Some(kyomi_core::watch_llm::WatchLlmMode::Batch);
        config.llm_watch.batch_window_minutes = Some(60);
        let watch_id = kyomi_auth::watch_service::create_watch(
            &world.db,
            &world.ws,
            &world.a.user_id,
            "Blocked work",
            "Alert when work is blocked.",
            "0 9 * * *",
            None,
            "alert",
            None,
            None,
            None,
            false,
        )
        .await
        .expect("create watch")
        .watch_id;
        // Far enough off that the run may wait on a batch.
        kyomi_core::db_execute!(
            world.db,
            "UPDATE watches SET next_run_at = $1 WHERE watch_id = $2",
            Utc::now() + chrono::Duration::hours(6),
            &watch_id
        )
        .expect("next run");
        Self {
            db: world.db.clone(),
            config: Arc::new(config),
            mcp: world.authorizer.clone(),
            watch_id,
            ws: world.ws.clone(),
            user: world.a.user_id.clone(),
        }
    }

    /// Start one normal scheduled attempt of the watch's run.
    async fn start_scheduled(&self) -> tokio::task::JoinHandle<()> {
        let execution = kyomi_auth::watch_service::create_execution(
            &self.db,
            &self.watch_id,
            "Blocked work",
            &self.ws,
            kyomi_core::WatchMode::Alert,
            &self.user,
            kyomi_auth::watch_service::ExecutionOrigin::scheduled_retry(false),
        )
        .await
        .expect("create scheduled execution");
        self.start(RunKind::ScheduledPrepared {
            execution_id: execution.id,
            is_retry: false,
        })
    }

    /// Start one attempt of the watch's run.
    fn start(&self, kind: RunKind) -> tokio::task::JoinHandle<()> {
        let watch = self.clone();
        tokio::spawn(async move {
            let embedding = crate::test_support::loaded_embedding();
            let embedding = embedding.wait_ready().await.expect("embedding");
            let email_service = kyomi_auth::email_service::EmailService::from_env();
            execute_watch_with(
                WatchRunEnv {
                    db: &watch.db,
                    kv: &kyomi_core::kv_store_memory::InMemoryKVStore::new_pool(),
                    encryption_key: &Arc::new(KEY),
                    embedding,
                    ws_manager: &kyomi_auth::websocket::WebSocketManager::new(None, watch.db.clone()),
                    app_config: &watch.config,
                    email_service: &email_service,
                    connect_registry: None,
                    platforms: &Arc::new(kyomi_core::platform::PlatformRegistry::new()),
                    mcp: &watch.mcp,
                },
                &watch.watch_id,
                kind,
            )
            .await
            .expect("watch run");
        })
    }

    async fn execution(&self) -> kyomi_core::models::WatchExecution {
        kyomi_auth::watch_service::get_executions(&self.db, &self.watch_id, &self.ws, &self.user, 10)
            .await
            .expect("executions")
            .remove(0)
    }

    /// Let the lease of an interrupted run lapse.
    async fn lapse(&self, execution_id: i32) {
        kyomi_core::db_execute!(
            self.db,
            "UPDATE watch_executions SET lease_expires_at = $1 WHERE id = $2",
            Utc::now() - chrono::Duration::seconds(1),
            execution_id
        )
        .expect("lapse the lease");
    }

    /// Resume the run and see it through.
    async fn resume(&self, execution_id: i32) {
        self.start(RunKind::Resume { execution_id }).await.expect("resumed run");
        let execution = self.execution().await;
        assert_eq!(execution.id, execution_id);
        assert_eq!(execution.status, kyomi_core::WatchExecutionStatus::NoAlert, "{execution:?}");
    }
}

async fn until(what: &str, check: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(60), async {
        while !check() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for: {what}"));
}

fn result(text: &str) -> Value {
    json!({"content": [{"type": "text", "text": text}]})
}

async fn a_stored_result_is_not_asked_for_again(world: McpWorld) {
    let api = BatchApi::start(&["blocked"], false).await;
    // The run gets as far as waiting on the batch that follows its tool call.
    api.complete_upto.store(1, Ordering::SeqCst);
    let watch = Watch::new(&world, &api, "scripted").await;
    let first = watch.start_scheduled().await;
    until("the second batch", || api.batches_submitted() == 2).await;
    first.abort();
    let _ = first.await;
    let id = watch.execution().await.id;
    watch.lapse(id).await;
    api.complete_upto.store(usize::MAX, Ordering::SeqCst);

    watch.resume(id).await;
    assert_eq!(world.server.calls().len(), 1);
    world.cleanup().await;
}

async fn parallel_calls_interrupted_mid_call_are_each_sent_once(world: McpWorld) {
    let api = BatchApi::start(&["blocked", "stuck"], false).await;
    let watch = Watch::new(&world, &api, "scripted").await;
    world.server.set_result("list_issues", result("first answer"));
    // The second call of the response is sent and never answered.
    world.server.hold_calls_after(1);
    let first = watch.start_scheduled().await;
    until("the second call", || world.server.calls().len() == 2).await;
    first.abort();
    let _ = first.await;
    let id = watch.execution().await.id;
    watch.lapse(id).await;
    world.server.set_result("list_issues", result("changed"));

    watch.resume(id).await;
    assert_eq!(world.server.calls().len(), 2);
    let results = api.tool_results();
    assert_eq!(results[0], "Result from tracker / list_issues:\nfirst answer");
    assert!(results[1].contains(RESTARTED), "{results:?}");
    world.cleanup().await;
}

async fn an_instance_that_takes_over_does_not_repeat_the_call(world: McpWorld) {
    let api = BatchApi::start(&["blocked"], false).await;
    let watch = Watch::new(&world, &api, "scripted").await;
    world.server.hold_calls_after(0);
    // The first driver stays alive, stuck in its call, as its lease lapses.
    let first = watch.start_scheduled().await;
    until("the call", || world.server.calls().len() == 1).await;
    let id = watch.execution().await.id;
    watch.lapse(id).await;

    watch.resume(id).await;
    assert_eq!(world.server.calls().len(), 1);
    assert!(api.tool_results()[0].contains(RESTARTED));
    first.abort();
    world.cleanup().await;
}

/// An interrupted run whose lease `the-new-owner` has taken over.
async fn a_run_taken_over(world: &McpWorld) -> i32 {
    let api = BatchApi::start(&["blocked"], false).await;
    api.complete_upto.store(0, Ordering::SeqCst);
    let watch = Watch::new(world, &api, "scripted").await;
    let first = watch.start_scheduled().await;
    until("the first batch", || api.batches_submitted() == 1).await;
    first.abort();
    let _ = first.await;
    let id = watch.execution().await.id;
    watch.lapse(id).await;
    assert!(
        store::take_over_lease(&world.db, id, "the-new-owner", lease_expiry(), Utc::now())
            .await
            .expect("take over")
    );
    id
}

fn journal(world: &McpWorld, execution_id: i32, owner: &str) -> BatchToolCalls {
    BatchToolCalls {
        db: world.db.clone(),
        encryption_key: Arc::new(KEY),
        execution_id,
        owner: owner.into(),
        lease_lost: Arc::default(),
        answered: Arc::new(Mutex::new(Some(0))),
    }
}

async fn a_displaced_instance_sends_nothing(world: McpWorld) {
    let id = a_run_taken_over(&world).await;
    let journal = journal(&world, id, "the-displaced-one");
    let outcome = journal
        .once(0, async { panic!("a displaced instance made the call") })
        .await;
    assert_eq!(outcome.domain, DomainOutcome::Rejected, "{outcome:?}");
    assert!(journal.lease_lost.load(Ordering::SeqCst));
    world.cleanup().await;
}

async fn an_unreadable_record_does_not_say_the_call_was_never_made(world: McpWorld) {
    let id = a_run_taken_over(&world).await;
    // An earlier attempt claimed the call; reading what it stored fails.
    kyomi_core::db_execute!(
        world.db,
        "INSERT INTO watch_batch_tool_calls (execution_id, call_index, tool_position, result_encrypted) \
         VALUES ($1, 0, 0, 'unreadable')",
        id
    )
    .expect("the earlier claim");
    let outcome = journal(&world, id, "the-new-owner")
        .once(0, async { panic!("the call was made again") })
        .await;
    assert_eq!(outcome.domain, DomainOutcome::Unknown, "{outcome:?}");
    assert!(outcome.text.contains("not known whether it was made before"), "{outcome:?}");
    world.cleanup().await;
}

async fn a_response_that_could_not_be_stored_leads_to_no_call(world: McpWorld) {
    // The failed batch is asked again in realtime, and that answer is not kept.
    let api = BatchApi::start(&["blocked"], true).await;
    let model = format!("unstorable-{}", world.ws);
    let watch = Watch::new(&world, &api, &model).await;
    let name = format!("no_keep_{}", model.replace('-', "_"));
    let create: &[String] = &if world.db.is_postgres() {
        vec![
            format!("CREATE FUNCTION {name}() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'disk full'; END $$"),
            format!("CREATE TRIGGER {name} BEFORE UPDATE ON watch_batch_calls FOR EACH ROW WHEN (NEW.response_encrypted IS NOT NULL AND NEW.model = '{model}') EXECUTE FUNCTION {name}()"),
        ]
    } else {
        vec![format!(
            "CREATE TRIGGER {name} BEFORE UPDATE ON watch_batch_calls WHEN NEW.response_encrypted IS NOT NULL BEGIN SELECT RAISE(ABORT, 'disk full'); END"
        )]
    };
    for statement in create {
        kyomi_core::db_execute!(world.db, sqlx::AssertSqlSafe(statement.clone())).expect("trigger");
    }

    watch.start_scheduled().await.await.expect("run");
    if world.db.is_postgres() {
        for statement in [
            format!("DROP TRIGGER {name} ON watch_batch_calls"),
            format!("DROP FUNCTION {name}()"),
        ] {
            kyomi_core::db_execute!(world.db, sqlx::AssertSqlSafe(statement)).expect("drop");
        }
    }
    assert!(world.server.calls().is_empty());
    let results = api.tool_results();
    assert!(results[0].contains("the call was not made"), "{results:?}");
    world.cleanup().await;
}

#[test]
fn only_calling_an_mcp_tool_acts_outside_kyomi() {
    assert!(crate::tools::mcp::CallMcpToolTool.acts_outside_kyomi());
    assert!(!crate::tools::mcp::ListMcpToolsTool.acts_outside_kyomi());
}

macro_rules! on_both_databases {
    ($body:ident) => {
        mod $body {
            #[tokio::test]
            async fn sqlite() {
                super::$body(super::McpWorld::sqlite().await).await;
            }
            #[tokio::test]
            async fn postgres() {
                if let Some(world) = super::McpWorld::postgres(stringify!($body)).await {
                    super::$body(world).await;
                }
            }
        }
    };
}

on_both_databases!(a_stored_result_is_not_asked_for_again);
on_both_databases!(parallel_calls_interrupted_mid_call_are_each_sent_once);
on_both_databases!(an_instance_that_takes_over_does_not_repeat_the_call);
on_both_databases!(a_displaced_instance_sends_nothing);
on_both_databases!(an_unreadable_record_does_not_say_the_call_was_never_made);
on_both_databases!(a_response_that_could_not_be_stored_leads_to_no_call);
