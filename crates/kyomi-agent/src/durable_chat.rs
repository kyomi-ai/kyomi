// SPDX-License-Identifier: AGPL-3.0-or-later

//! Database-discovered web chat execution. Local tasks are execution aids; acceptance,
//! ownership, cancellation and terminal outcomes remain in the shared database.
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use agent_runtime::{ConversationId, Payload, PublicPayload, RunId, RunState};
use kyomi_auth::conversation_events::{ConversationStore, QueuedRun, discover_queue};
use kyomi_auth::websocket::WebSocketManager;
use kyomi_core::{DbPool, KVPool};
use kyomi_embed::LazyEmbedding;
use tokio_util::sync::CancellationToken;

use crate::adapter::DurableRun;
use crate::{
    AgentExecutionConfig, AgentExecutionEnv, AssistantMessagePersistence, UserMessagePersistence,
};

const LEASE_MS: i64 = 30_000;
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
const MAX_ACTIVE: usize = 32;

#[derive(Clone)]
pub struct DurableChatWorker {
    pub db: DbPool,
    pub kv: KVPool,
    pub encryption_key: Arc<[u8; 32]>,
    pub embedding: LazyEmbedding,
    pub ws_manager: WebSocketManager,
    pub app_config: Arc<kyomi_core::Config>,
    pub connect_registry: Option<kyomi_datasource_server::ConnectRegistry>,
    /// Desktop-only host of local coding agents; `None` in every build until a
    /// later sub-issue dispatches turns to it.
    pub local_agents: Option<Arc<dyn crate::local_agent::LocalAgentHost>>,
    pub platforms: Arc<kyomi_core::platform::PlatformRegistry>,
    pub owner: String,
    pub shutdown: CancellationToken,
}

impl DurableChatWorker {
    /// Scan independently of request handlers, including after a crash between submit
    /// and dispatch. Bound concurrent claims; each conversation is serialized by SQL.
    pub fn start(mut self) -> tokio::task::JoinHandle<()> {
        self.owner = format!("{}:{}", self.owner, uuid::Uuid::new_v4());
        tokio::spawn(async move {
            let mut tasks = tokio::task::JoinSet::new();
            let mut active = HashSet::new();
            let mut scan = tokio::time::interval(Duration::from_secs(1));
            loop {
                tokio::select! {
                    _ = self.shutdown.cancelled() => break,
                    Some(result) = tasks.join_next(), if !tasks.is_empty() => {
                        match result {
                            Ok(id) => { active.remove(&id); }
                            Err(error) => {
                                active.clear();
                                tracing::error!(%error, "Durable chat task panicked; lease reconciliation will interrupt it");
                            }
                        }
                    }
                    _ = scan.tick() => {
                        let rows = match discover_queue(&self.db, agent_runtime::MAX_REPLAY_EVENTS).await {
                            Ok(rows) => rows,
                            Err(error) => {
                                tracing::error!(%error, "Durable chat discovery failed; accepted jobs remain queued");
                                continue;
                            }
                        };
                        for queued in rows {
                            if tasks.len() >= MAX_ACTIVE { break; }
                            if !active.insert(queued.run_id.clone()) { continue; }
                            let worker = self.clone();
                            tasks.spawn(async move {
                                let id = queued.run_id.clone();
                                if let Err(error) = worker.execute(queued).await {
                                    tracing::error!(run_id = %id, %error, "Durable chat execution stopped");
                                }
                                id
                            });
                        }
                    }
                }
            }
            // Do not finalize shutdown as a model error. Dropping awaits releases local
            // resources; the expiring durable lease produces an interrupted outcome.
            tasks.abort_all();
            while tasks.join_next().await.is_some() {}
        })
    }

    async fn execute(&self, queued: QueuedRun) -> kyomi_core::Result<()> {
        let conversation = ConversationId(queued.conversation_id);
        let run_id = RunId(queued.run_id);
        let store = ConversationStore::new(
            &self.db,
            &self.encryption_key,
            &queued.actor_id,
            &queued.workspace_id,
        );
        let unavailable = |error: kyomi_auth::conversation_events::EventStoreError| {
            kyomi_core::Error::ServiceUnavailable(error.to_string())
        };
        if queued.expired {
            store
                .expire(&conversation, &run_id, now())
                .await
                .map_err(unavailable)?;
            return Ok(());
        }
        let claimed = match store
            .claim(&conversation, &run_id, &self.owner, now(), LEASE_MS)
            .await
        {
            Ok(claimed) => claimed,
            // Another scanner may have claimed this row or its preceding turn.
            Err(kyomi_auth::conversation_events::EventStoreError::Lifecycle(
                agent_runtime::LifecycleError::NotClaimable
                | agent_runtime::LifecycleError::ConversationBusy,
            )) => return Ok(()),
            Err(error) => return Err(unavailable(error)),
        };
        let lease = claimed
            .snapshot
            .lease
            .ok_or_else(|| kyomi_core::Error::Internal("Claim returned no lease".into()))?;
        let cancel = CancellationToken::new();
        let claimed_context = Arc::new(claimed.context);
        let submitted = &claimed.submission;
        let Payload::Public(PublicPayload::Submitted { message_id, text }) =
            &submitted.submitted.payload
        else {
            return Err(kyomi_core::Error::Internal(
                "Invalid stored submission".into(),
            ));
        };
        // Shared with the run so its usage ledger outlives a dropped execution future.
        let usage_slot = crate::usage_ledger::BillingSlot::default();
        let execution = async {
            let membership = kyomi_auth::user_service::get_workspace_user(
                &self.db,
                &queued.workspace_id,
                &queued.actor_id,
            )
            .await?
            .ok_or_else(|| {
                kyomi_core::Error::Forbidden("Workspace membership is no longer active".into())
            })?;
            let config = AgentExecutionConfig {
                is_shared_conversation: claimed_context.shared,
                session_id: conversation.0.clone(),
                user_id: queued.actor_id.clone(),
                workspace_id: queued.workspace_id.clone(),
                message: submitted
                    .submitted
                    .detail
                    .clone()
                    .unwrap_or_else(|| text.preview.clone()),
                model_name: submitted
                    .context
                    .get("model_name")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                workspace_roles: vec![membership.role],
                user_display_name: submitted
                    .context
                    .get("user_display_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or(&queued.actor_id)
                    .to_string(),
                current_time_user_tz: submitted
                    .context
                    .get("current_time_user_tz")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                message_source: Some(submitted.actor.source.clone()),
                cancel_token: cancel.clone(),
                max_iterations: 50,
                max_tokens: 8192,
                user_message_persistence: UserMessagePersistence::CallerPersisted(
                    message_id.0.clone(),
                ),
                assistant_message_persistence: AssistantMessagePersistence::Durable {
                    message_id: submitted.assistant_message_id.0.clone(),
                    run: DurableRun {
                        conversation_id: conversation.clone(),
                        run_id: run_id.clone(),
                        lease: lease.clone(),
                        context: claimed_context.clone(),
                        billing: usage_slot.clone(),
                    },
                },
                ..AgentExecutionConfig::default()
            };
            crate::execute_agent_chat(
                config,
                AgentExecutionEnv {
                    db: &self.db,
                    kv: &self.kv,
                    encryption_key: &self.encryption_key,
                    embedding: &self.embedding,
                    ws_manager: &self.ws_manager,
                    app_config: &self.app_config,
                    connect_registry: self.connect_registry.clone(),
                    platforms: self.platforms.clone(),
                },
            )
            .await
        };
        let owned = DurableRun {
            conversation_id: conversation.clone(),
            run_id: run_id.clone(),
            lease: lease.clone(),
            context: claimed_context.clone(),
            billing: usage_slot.clone(),
        };
        let driven = drive_execution(
            &store,
            &owned,
            &cancel,
            execution,
            LeaseTiming {
                ttl_ms: LEASE_MS,
                heartbeat: HEARTBEAT_INTERVAL,
            },
        )
        .await;
        // Bill whatever the run paid for but never billed (execution dropped on a user cancel
        // seen through the heartbeat, ended in an error after a paid call, or abandoned on a
        // heartbeat failure) *before* the run is finished: the fenced write is only valid
        // while the run is still `Running`. On a heartbeat failure the last known lease is the
        // best we have; a refused write is logged, never silent.
        settle_run_billing(&owned, &driven, &self.encryption_key).await.ok();
        let (result, lease) = driven?;
        let (state, content, metadata, model, usage) = match result {
            Ok(result) => {
                let (state, content) = terminal_outcome(&result.status, &result.response_text);
                let content = content.to_string();
                let metadata = serde_json::json!({"model": result.model, "thinking_events": result.thinking_events, "token_usage": result.token_usage, "component": "custom_agent", "error": result.error});
                (
                    state,
                    content,
                    Some(metadata),
                    result.model,
                    result.token_usage,
                )
            }
            Err(error) => (
                RunState::Failed,
                format!("Error: {}", error.user_message()),
                None,
                None,
                None,
            ),
        };
        let terminal = store
            .finish_with_metadata(
                &conversation,
                &run_id,
                &lease,
                now(),
                (state, &content),
                metadata.as_ref(),
            )
            .await
            .map_err(unavailable)?;
        // Cancellation and completion may race; the committed winner determines delivery.
        if terminal.state == RunState::Cancelled {
            kyomi_auth::websocket::helpers::send_request_cancelled(
                self.ws_manager.for_workspace(&queued.workspace_id),
                &queued.actor_id,
                conversation.as_str(),
                terminal.assistant_message_id.as_str(),
                Some("chat"),
            )
            .await;
        } else {
            crate::deliver_response(
                &self.ws_manager,
                &queued.actor_id,
                conversation.as_str(),
                terminal.assistant_message_id.as_str(),
                &content,
                model.as_deref().unwrap_or("unknown"),
                usage,
                "chat",
                &queued.workspace_id,
                None,
            )
            .await;
            if kyomi_auth::chat_service::get_session(&self.db, conversation.as_str())
                .await?
                .is_some_and(|session| session.shared)
            {
                kyomi_auth::websocket::helpers::send_shared_chat_message(
                    &self.ws_manager,
                    &queued.workspace_id,
                    conversation.as_str(),
                    terminal.assistant_message_id.as_str(),
                    "assistant",
                    &content,
                    &chrono::Utc::now().to_rfc3339(),
                    None,
                    None,
                    None,
                )
                .await;
            }
        }
        Ok(())
    }
}

/// The shared database chooses cancellation. Legacy executor text matching may
/// classify an upstream error as cancelled, so it cannot set durable authority.
pub(crate) fn terminal_outcome<'a>(status: &str, response: &'a str) -> (RunState, &'a str) {
    match status {
        "completed" => (RunState::Completed, response),
        "cancelled" => (
            RunState::Failed,
            "Execution stopped before completing a response.",
        ),
        _ => (RunState::Failed, response),
    }
}

/// Bill a durable run's unbilled calls before the run is finished, whatever way
/// `drive_execution` ended: with the lease it returned, or on a heartbeat failure the last
/// lease we held. A refused write keeps the calls and is logged (and logged again with the
/// totals if the slot is then dropped unbilled); the result tells the caller (and tests)
/// whether the write happened.
async fn settle_run_billing<T>(
    owned: &DurableRun,
    driven: &kyomi_core::Result<(kyomi_core::Result<T>, agent_runtime::Lease)>,
    key: &[u8; 32],
) -> kyomi_core::Result<()> {
    let lease = driven.as_ref().map_or_else(|_| owned.lease.clone(), |(_, lease)| lease.clone());
    let current = DurableRun { lease, ..owned.clone() };
    let billed = owned.billing.bill_remaining(&current, key).await;
    if let Err(e) = &billed {
        tracing::error!(error = %e, run_id = %owned.run_id.as_str(), "BILLING ROW LOST: failed to bill a durable run's remaining usage");
    }
    billed
}

fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

struct LeaseTiming {
    ttl_ms: i64,
    heartbeat: Duration,
}

/// Drive ownership checks alongside the executor, rather than from its iteration
/// boundaries: a single pending provider or tool await must not let the lease expire.
async fn drive_execution<F, T>(
    store: &ConversationStore<'_>,
    owned: &DurableRun,
    cancel: &CancellationToken,
    execution: F,
    timing: LeaseTiming,
) -> kyomi_core::Result<(kyomi_core::Result<T>, agent_runtime::Lease)>
where
    F: std::future::Future<Output = kyomi_core::Result<T>>,
{
    tokio::pin!(execution);
    let mut lease = owned.lease.clone();
    let mut heartbeat = tokio::time::interval(timing.heartbeat);
    loop {
        // Poll execution while waiting for the timer and while renewing SQL.
        // The executor may hold the only SQLite connection; it must keep
        // progressing until renewal can acquire it.
        tokio::select! {
            result = &mut execution => return Ok((result, lease)),
            _ = heartbeat.tick() => {},
        }
        let (renewed, execution_result) = {
            let renewal = store.heartbeat(
                &owned.conversation_id,
                &owned.run_id,
                &lease,
                now(),
                timing.ttl_ms,
            );
            tokio::pin!(renewal);
            let mut execution_result = None;
            let renewed = tokio::select! {
                result = &mut execution => {
                    execution_result = Some(result);
                    // Complete an already-started transaction before finalization.
                    // Dropping it mid-SQL can leave SQLite's queued rollback racing
                    // the next transaction on the same connection.
                    renewal.await
                },
                renewed = &mut renewal => renewed,
            };
            (renewed, execution_result)
        };
        let snapshot = match renewed {
            Ok(snapshot) => snapshot,
            Err(error) => {
                cancel.cancel();
                return Err(kyomi_core::Error::ServiceUnavailable(error.to_string()));
            }
        };
        lease = snapshot
            .lease
            .ok_or_else(|| kyomi_core::Error::Internal("Heartbeat returned no lease".into()))?;
        if snapshot.cancellation_requested {
            cancel.cancel();
            // Drop even pre-loop awaits (such as embedding initialization)
            // that do not observe the agent's local cancellation token.
            return Ok((
                Err(kyomi_core::Error::BadRequest("Request cancelled".into())),
                lease,
            ));
        }
        if let Some(result) = execution_result {
            return Ok((result, lease));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn submitted(db: &DbPool, key: &[u8; 32]) -> (ConversationId, RunId) {
        let conversation = uuid::Uuid::new_v4().to_string();
        let accepted = kyomi_auth::chat_service::prepare_chat_dispatch(
            kyomi_auth::chat_service::ChatDispatchParams {
                db,
                encryption_key: key,
                ws_manager: None,
                user_id: "user-a",
                workspace_id: "ws-1",
                user_display_name: "Test",
                session_id: &conversation,
                is_new_session: true,
                message: "hello",
                current_time_user_tz: None,
                message_source: Some("web"),
                skip_ai: false,
                client_msg_id: Some("heartbeat-request"),
                owner_instance: "test",
                execution_context: None,
            },
        )
        .await
        .expect("submit");
        let kyomi_auth::chat_service::ChatDispatchOutcome::Ready { run_id, .. } = accepted else {
            panic!("ready");
        };
        let conversation_id = ConversationId(conversation);
        let run_id = RunId(run_id);
        (conversation_id, run_id)
    }

    async fn claimed(db: &DbPool, key: &[u8; 32]) -> DurableRun {
        let (conversation_id, run_id) = submitted(db, key).await;
        let result = ConversationStore::new(db, key, "user-a", "ws-1")
            .claim(&conversation_id, &run_id, "worker", now(), 1_000)
            .await
            .expect("claim");
        DurableRun {
            conversation_id,
            run_id,
            lease: result.snapshot.lease.expect("lease"),
            context: Arc::new(result.context),
            billing: Default::default(),
        }
    }

    #[tokio::test]
    async fn startup_worker_discovers_accepted_work_and_cancels_a_preloop_await() {
        let db = crate::test_support::test_pool().await;
        crate::test_support::seed_user_and_workspace(&db).await;
        let key = Arc::new([7u8; 32]);
        let (conversation, run) = submitted(&db, &key).await;
        let discovered = discover_queue(&db, agent_runtime::MAX_REPLAY_EVENTS)
            .await
            .expect("discover accepted queue");
        assert_eq!(discovered.len(), 1);
        assert!(
            !discovered[0].expired,
            "active accepted initiator remains claimable"
        );
        // No HTTP task exists: only the committed database queue remains.
        let context = crate::test_support::build_ctx(db.clone());
        let shutdown = CancellationToken::new();
        let worker = DurableChatWorker {
            db: db.clone(),
            kv: context.kv,
            encryption_key: key.clone(),
            // An intentionally unloaded embedding blocks before any provider/network
            // call, exercising cancellation before the legacy agent loop starts.
            embedding: context.embedding,
            ws_manager: context.ws_manager,
            app_config: context.config,
            connect_registry: None,
            local_agents: None,
            platforms: context.platforms,
            owner: "restarted-process".into(),
            shutdown: shutdown.clone(),
        }
        .start();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let state = kyomi_core::db_fetch_scalar!(
                    &db,
                    String,
                    "SELECT state FROM conversation_runs WHERE run_id=$1",
                    run.as_str()
                )
                .expect("run state");
                if state == "running" {
                    break;
                }
                if state != "queued" {
                    let messages = kyomi_auth::chat_service::get_session_messages(
                        &db,
                        &key,
                        conversation.as_str(),
                        100,
                    )
                    .await
                    .expect("diagnose early terminal result");
                    panic!("accepted job terminated before pre-loop await: {state}: {messages:?}");
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("startup scanner discovers accepted queue");
        ConversationStore::new(&db, &key, "user-a", "ws-1")
            .cancel(&conversation, &run, now())
            .await
            .expect("another replica cancels by durable run id");
        tokio::time::timeout(Duration::from_secs(6), async {
            loop {
                let state = kyomi_core::db_fetch_scalar!(
                    &db,
                    String,
                    "SELECT state FROM conversation_runs WHERE run_id=$1",
                    run.as_str()
                )
                .expect("run state");
                if state == "cancelled" {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("durable cancellation stops embedding wait without a loaded model");
        shutdown.cancel();
        worker.await.expect("worker shutdown completes");
        let messages =
            kyomi_auth::chat_service::get_session_messages(&db, &key, conversation.as_str(), 100)
                .await
                .expect("terminal projection");
        let assistants = messages
            .iter()
            .filter(|message| message.message_type == "assistant")
            .collect::<Vec<_>>();
        assert_eq!(assistants.len(), 1);
        assert_eq!(assistants[0].status, "cancelled");
    }

    /// A durable run cancelled through the DB heartbeat has its execution future dropped
    /// with paid model calls unbilled. The worker bills them before it finishes the run
    /// (the fenced write is only valid while the run is `Running`); billed after the run
    /// is terminal the write is refused and the calls are kept, which is why the order
    /// matters (KYO-974).
    #[tokio::test]
    async fn a_run_cancelled_through_the_heartbeat_is_billed_before_it_is_finished() {
        use crate::usage_ledger::{OwnedBilling, UsageLedger};
        let db = crate::test_support::test_pool().await;
        crate::test_support::seed_user_and_workspace(&db).await;
        let key = [7u8; 32];
        let owned = claimed(&db, &key).await;
        let store = ConversationStore::new(&db, &key, "user-a", "ws-1");
        let billing_for = |model: &str| OwnedBilling {
            db: db.clone(),
            encryption_key: key,
            user_id: "user-a".into(),
            workspace_id: "ws-1".into(),
            session_id: Some(owned.conversation_id.as_str().to_string()),
            component: "custom_agent".into(),
            provider: "anthropic".into(),
            model: model.into(),
            is_byok: false,
            durable: None,
        };
        let paid_call = |ledger: &UsageLedger| {
            let body = serde_json::json!({
                "content": [{"type": "text", "text": "ok"}], "stop_reason": "end_turn",
                "usage": {"input_tokens": 1000, "output_tokens": 100,
                          "cache_creation_input_tokens": 2000, "cache_read_input_tokens": 50000}
            });
            let response = crate::anthropic::AnthropicClient::parse_response("claude-sonnet-5-5", &body, None).unwrap();
            ledger.record("claude-sonnet-5-5", &response);
        };

        // The run paid for a call, registered its ledger, and blocks (e.g. in a tool call).
        let ledger = UsageLedger::default();
        paid_call(&ledger);
        owned.billing.register(ledger.clone(), billing_for("claude-sonnet-5-5"));
        store.cancel(&owned.conversation_id, &owned.run_id, now()).await.expect("user cancels");
        let cancel = CancellationToken::new();
        let (result, lease) = drive_execution(
            &store,
            &owned,
            &cancel,
            std::future::pending::<kyomi_core::Result<()>>(),
            LeaseTiming { ttl_ms: 30_000, heartbeat: Duration::from_millis(10) },
        )
        .await
        .expect("drive");
        assert!(result.is_err(), "the execution was dropped on cancellation");
        assert!(!ledger.is_empty(), "its paid call was never billed by the run itself");

        // The worker bills the remainder before finishing the run.
        let current = DurableRun { lease: lease.clone(), ..owned.clone() };
        owned.billing.bill_remaining(&current, &key).await.expect("billed under the live lease");
        async fn rows(db: &DbPool, run: &str) -> i64 {
            kyomi_core::db_fetch_scalar!(
                db, i64, "SELECT COUNT(*) FROM api_usage_log WHERE request_id=$1", run
            ).expect("count")
        }
        assert_eq!(rows(&db, owned.run_id.as_str()).await, 1, "exactly one fenced row, keyed by run id");
        let (cost, cache_read): (f64, i32) = kyomi_core::db_fetch_one!(
            &db, (f64, i32),
            "SELECT cost_estimate, cache_read_input_tokens FROM api_usage_log WHERE request_id=$1",
            owned.run_id.as_str()
        ).expect("row");
        // 1000*$2 + 100*$10 + 2000*$2.5 + 50000*$0.1 = $0.013, x1.1.
        assert!((cost - 0.013 * 1.1).abs() < 1e-9, "priced: {cost}");
        assert_eq!(cache_read, 50_000);

        // Now the run is finished; nothing is left, so billing again adds no row.
        store
            .finish_with_metadata(&owned.conversation_id, &owned.run_id, &lease, now(), (RunState::Failed, "stopped"), None)
            .await
            .expect("finish");
        owned.billing.bill_remaining(&current, &key).await.expect("nothing left");
        assert_eq!(rows(&db, owned.run_id.as_str()).await, 1);

        // Ordering matters: calls billed only after the run is terminal are refused by the
        // fence, and kept (not lost) so the failure is visible and retryable.
        let late = UsageLedger::default();
        paid_call(&late);
        owned.billing.register(late.clone(), billing_for("claude-sonnet-5-5"));
        assert!(owned.billing.bill_remaining(&current, &key).await.is_err(), "terminal run: stale fence");
        assert!(!late.is_empty(), "the refused calls are kept, not dropped");
        assert_eq!(rows(&db, owned.run_id.as_str()).await, 1);
    }

    /// A heartbeat failure (here: the run is already terminal, so renewal is refused) makes
    /// `drive_execution` return an error. The worker still tries to bill what the run paid for
    /// and, when the fence refuses, keeps the calls and logs instead of dropping them silently.
    #[tokio::test]
    async fn a_heartbeat_failure_still_attempts_to_bill_and_keeps_refused_calls() {
        use crate::usage_ledger::{OwnedBilling, UsageLedger};
        let db = crate::test_support::test_pool().await;
        crate::test_support::seed_user_and_workspace(&db).await;
        let key = [7u8; 32];
        let owned = claimed(&db, &key).await;
        let store = ConversationStore::new(&db, &key, "user-a", "ws-1");
        let body = serde_json::json!({"content": [], "stop_reason": "end_turn", "usage": {"input_tokens": 1000, "output_tokens": 100}});
        let response = crate::anthropic::AnthropicClient::parse_response("claude-sonnet-5-5", &body, None).unwrap();
        let ledger = UsageLedger::default();
        ledger.record("claude-sonnet-5-5", &response);
        owned.billing.register(
            ledger.clone(),
            OwnedBilling {
                db: db.clone(), encryption_key: [0u8; 32], user_id: "user-a".into(), workspace_id: "ws-1".into(),
                session_id: None, component: "custom_agent".into(), provider: "anthropic".into(),
                model: "claude-sonnet-5-5".into(), is_byok: false, durable: None,
            },
        );
        // The run becomes terminal under the worker, so its next heartbeat is refused.
        store
            .finish_with_metadata(&owned.conversation_id, &owned.run_id, &owned.lease, now(), (RunState::Failed, "gone"), None)
            .await
            .expect("finish");
        let cancel = CancellationToken::new();
        let driven = drive_execution(
            &store, &owned, &cancel,
            std::future::pending::<kyomi_core::Result<()>>(),
            LeaseTiming { ttl_ms: 30_000, heartbeat: Duration::from_millis(10) },
        )
        .await;
        assert!(driven.is_err(), "a refused heartbeat abandons the execution");

        // The worker's own post-drive step: it must ATTEMPT to bill (the fence refuses a
        // terminal run, so an attempt is observable as an error) and keep the refused calls.
        let attempted = settle_run_billing(&owned, &driven, &key).await;
        assert!(attempted.is_err(), "billing was attempted and refused by the fence");
        assert!(!ledger.is_empty(), "the refused calls are kept");
    }

    /// The same heartbeat-failure path on a run that is still live (a transient DB error
    /// rather than a lost run): the worker bills under the last known lease and the row lands.
    #[tokio::test]
    async fn a_heartbeat_failure_on_a_live_run_still_bills_under_the_last_lease() {
        use crate::usage_ledger::{OwnedBilling, UsageLedger};
        let db = crate::test_support::test_pool().await;
        crate::test_support::seed_user_and_workspace(&db).await;
        let key = [7u8; 32];
        let owned = claimed(&db, &key).await;
        let body = serde_json::json!({"content": [], "stop_reason": "end_turn", "usage": {"input_tokens": 1000, "output_tokens": 100}});
        let response = crate::anthropic::AnthropicClient::parse_response("claude-sonnet-5-5", &body, None).unwrap();
        let ledger = UsageLedger::default();
        ledger.record("claude-sonnet-5-5", &response);
        owned.billing.register(
            ledger.clone(),
            OwnedBilling {
                db: db.clone(), encryption_key: [0u8; 32], user_id: "user-a".into(), workspace_id: "ws-1".into(),
                session_id: None, component: "custom_agent".into(), provider: "anthropic".into(),
                model: "claude-sonnet-5-5".into(), is_byok: false, durable: None,
            },
        );
        let driven: kyomi_core::Result<(kyomi_core::Result<()>, agent_runtime::Lease)> =
            Err(kyomi_core::Error::ServiceUnavailable("heartbeat store unavailable".into()));
        settle_run_billing(&owned, &driven, &key).await.expect("billed under the last known lease");
        let rows: i64 = kyomi_core::db_fetch_scalar!(
            &db, i64, "SELECT COUNT(*) FROM api_usage_log WHERE request_id=$1", owned.run_id.as_str()
        ).expect("count");
        assert_eq!(rows, 1);
        assert!(ledger.is_empty());
    }

    /// A durable run's slot dropped with unbilled calls (panic, shutdown abort) logs the loss.
    #[tokio::test]
    async fn a_dropped_billing_slot_with_unbilled_calls_logs_the_loss() {
        use crate::usage_ledger::{BillingSlot, OwnedBilling, UsageLedger};
        let capture = kyomi_test_tracing::capture_tracing();
        let db = crate::test_support::test_pool().await;
        let body = serde_json::json!({"content": [], "stop_reason": "end_turn", "usage": {"input_tokens": 10, "output_tokens": 5}});
        let response = crate::anthropic::AnthropicClient::parse_response("claude-sonnet-5-5", &body, None).unwrap();
        let ledger = UsageLedger::default();
        ledger.record("claude-sonnet-5-5", &response);
        let slot = BillingSlot::default();
        slot.register(
            ledger,
            OwnedBilling {
                db, encryption_key: [0u8; 32], user_id: "user-a".into(), workspace_id: "ws-1".into(),
                session_id: None, component: "custom_agent".into(), provider: "anthropic".into(),
                model: "claude-sonnet-5-5".into(), is_byok: false, durable: None,
            },
        );
        drop(slot);
        assert!(capture.has_error_containing("BILLING ROW LOST"), "{:?}", capture.events());
    }

    #[tokio::test]
    async fn completion_drains_an_in_flight_heartbeat_before_finalization() {
        let db = crate::test_support::test_pool().await;
        crate::test_support::seed_user_and_workspace(&db).await;
        let key = [7u8; 32];
        let owned = claimed(&db, &key).await;
        let store = ConversationStore::new(&db, &key, "user-a", "ws-1");
        let DbPool::Sqlite(pool) = &db else {
            panic!("SQLite fixture");
        };
        // claim() returns its connection asynchronously. Wait for that return
        // before observing the heartbeat's idle-to-busy transition, otherwise
        // the executor can mistake fixture cleanup for an in-flight renewal.
        tokio::time::timeout(Duration::from_secs(2), async {
            while pool.num_idle() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("claim connection returned before heartbeat observation");
        let execution = async {
            tokio::time::timeout(Duration::from_secs(2), async {
                // The executor completes precisely while renewal owns the sole
                // connection, instead of relying on a sleep to hit the race.
                loop {
                    if pool.num_idle() == 0 {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("heartbeat acquired the SQLite connection");
            Ok("complete")
        };
        let (result, lease) = drive_execution(
            &store,
            &owned,
            &CancellationToken::new(),
            execution,
            LeaseTiming {
                ttl_ms: 2_000,
                heartbeat: Duration::from_secs(10),
            },
        )
        .await
        .expect("completion drains renewal");
        assert_eq!(result.unwrap(), "complete");
        assert!(
            lease.expires_at > owned.lease.expires_at,
            "in-flight renewal was discarded"
        );
        store
            .finish(
                &owned.conversation_id,
                &owned.run_id,
                &lease,
                now(),
                RunState::Completed,
                "complete",
            )
            .await
            .expect("finalization follows the completed heartbeat transaction");
    }

    #[tokio::test]
    async fn heartbeat_remains_live_during_one_long_executor_await() {
        let db = crate::test_support::test_pool().await;
        crate::test_support::seed_user_and_workspace(&db).await;
        let key = [7u8; 32];
        let owned = claimed(&db, &key).await;
        let store = ConversationStore::new(&db, &key, "user-a", "ws-1");
        let original_expiry = owned.lease.expires_at;
        let (result, lease) = drive_execution(
            &store,
            &owned,
            &CancellationToken::new(),
            async {
                tokio::time::sleep(Duration::from_millis(1_100)).await;
                Ok("complete")
            },
            LeaseTiming {
                ttl_ms: 1_000,
                heartbeat: Duration::from_millis(10),
            },
        )
        .await
        .expect("heartbeat survives a provider wait longer than original lease");
        assert_eq!(result.expect("executor result"), "complete");
        assert!(lease.expires_at > original_expiry);
        store
            .finish(
                &owned.conversation_id,
                &owned.run_id,
                &lease,
                now(),
                RunState::Completed,
                "complete",
            )
            .await
            .expect("current owner can finalize");
    }

    #[tokio::test]
    async fn lost_ownership_stops_a_pending_executor_before_it_can_finish() {
        let db = crate::test_support::test_pool().await;
        crate::test_support::seed_user_and_workspace(&db).await;
        let key = [7u8; 32];
        let owned = claimed(&db, &key).await;
        let store = ConversationStore::new(&db, &key, "user-a", "ws-1");
        store
            .expire(
                &owned.conversation_id,
                &owned.run_id,
                owned.lease.expires_at,
            )
            .await
            .expect("replacement recovery expires lease");
        let cancel = CancellationToken::new();
        let execution = std::future::pending::<kyomi_core::Result<()>>();
        assert!(
            drive_execution(
                &store,
                &owned,
                &cancel,
                execution,
                LeaseTiming {
                    ttl_ms: 1_000,
                    heartbeat: Duration::from_millis(10),
                }
            )
            .await
            .is_err()
        );
        assert!(
            cancel.is_cancelled(),
            "local execution aid is stopped when ownership cannot be verified"
        );
    }

    #[tokio::test]
    async fn heartbeat_observes_cancellation_from_another_api_replica() {
        let db = crate::test_support::test_pool().await;
        crate::test_support::seed_user_and_workspace(&db).await;
        let key = [7u8; 32];
        let owned = claimed(&db, &key).await;
        let store = ConversationStore::new(&db, &key, "user-a", "ws-1");
        let cancel = CancellationToken::new();
        let second_replica = async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            ConversationStore::new(&db, &key, "user-a", "ws-1")
                .cancel(&owned.conversation_id, &owned.run_id, now())
                .await
                .expect("other replica accepts cancellation");
        };
        let executor = async {
            cancel.cancelled().await;
            Ok("cancelled")
        };
        let (execution, ()) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(
                drive_execution(
                    &store,
                    &owned,
                    &cancel,
                    executor,
                    LeaseTiming {
                        ttl_ms: 1_000,
                        heartbeat: Duration::from_millis(10),
                    }
                ),
                second_replica,
            )
        })
        .await
        .expect("durable cancellation must be observed during the provider await");
        let (_, lease) = execution.expect("owner observes durable cancel");
        let terminal = store
            .finish(
                &owned.conversation_id,
                &owned.run_id,
                &lease,
                now(),
                RunState::Completed,
                "late result",
            )
            .await
            .expect("commit cancellation winner");
        assert_eq!(terminal.state, RunState::Cancelled);
    }
}
