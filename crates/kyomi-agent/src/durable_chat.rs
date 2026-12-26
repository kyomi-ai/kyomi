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
use kyomi_types::local_agent::{ChatBackend, LocalAgentErrorKind};
use tokio_util::sync::CancellationToken;

use crate::adapter::DurableRun;
use crate::local_agent::{
    LocalAgentFailure, LocalAgentTurn, LocalAgentTurnResult, TurnRun, TurnSteps,
};
use crate::{
    AgentExecutionConfig, AgentExecutionEnv, AssistantMessagePersistence, UserMessagePersistence,
};

const LEASE_MS: i64 = 30_000;
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
const MAX_ACTIVE: usize = 32;

/// Shown when a chat that uses a local agent is run by a build without a host.
const DESKTOP_ONLY_MESSAGE: &str =
    "This chat uses a local agent, which only runs in the Kyomi desktop app.";

/// What one execution produced: Kyomi's own agent loop, or a local agent's turn.
enum Executed {
    Kyomi(crate::AgentExecutionResult),
    Local {
        agent_id: String,
        outcome: Result<LocalAgentTurnResult, LocalAgentFailure>,
    },
}

#[derive(Clone)]
pub struct DurableChatWorker {
    pub db: DbPool,
    pub kv: KVPool,
    pub encryption_key: Arc<[u8; 32]>,
    pub embedding: LazyEmbedding,
    pub ws_manager: WebSocketManager,
    pub app_config: Arc<kyomi_core::Config>,
    pub connect_registry: Option<kyomi_datasource_server::ConnectRegistry>,
    pub mcp: std::sync::Arc<kyomi_auth::mcp_connection_oauth::McpAuthorizer>,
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
        // A local agent's steps, held here so a stopped turn keeps them.
        let turn_steps = TurnSteps::new(TurnRun {
            db: self.db.clone(),
            encryption_key: self.encryption_key.clone(),
            conversation_id: conversation.clone(),
            run_id: run_id.clone(),
            lease: lease.clone(),
            user_id: queued.actor_id.clone(),
            workspace_id: queued.workspace_id.clone(),
            assistant_message_id: submitted.assistant_message_id.0.clone(),
            ws_manager: self.ws_manager.clone(),
        });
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
            let backend = ChatBackend::from_context(&submitted.context).map_err(|error| {
                kyomi_core::Error::Internal(format!("Unreadable chat backend in the submission: {error}"))
            })?;
            if let ChatBackend::LocalAgent(agent_id) = backend {
                let Some(host) = self.local_agents.as_ref() else {
                    return Ok(Executed::Local {
                        outcome: Err(LocalAgentFailure {
                            kind: LocalAgentErrorKind::DesktopOnly,
                            message: DESKTOP_ONLY_MESSAGE.to_owned(),
                            agent_name: agent_id.clone(),
                            thinking_events: Vec::new(),
                        }),
                        agent_id,
                    });
                };
                let turn = LocalAgentTurn {
                    session_id: conversation.0.clone(),
                    run_id: run_id.0.clone(),
                    assistant_message_id: submitted.assistant_message_id.0.clone(),
                    user_id: queued.actor_id.clone(),
                    workspace_id: queued.workspace_id.clone(),
                    agent_id: agent_id.clone(),
                    user_text: submitted
                        .submitted
                        .detail
                        .clone()
                        .unwrap_or_else(|| text.preview.clone()),
                    cancel: cancel.clone(),
                    steps: turn_steps.clone(),
                    tracker: crate::thinking::AgentThinkingTrackerConfig {
                        workspace_id: queued.workspace_id.clone(),
                        session_id: conversation.0.clone(),
                        user_id: queued.actor_id.clone(),
                        message_id: submitted.assistant_message_id.0.clone(),
                        ws_manager: self.ws_manager.clone(),
                        workspace_user_ids: None,
                        context_type: Some("chat".to_owned()),
                        context_window: 0,
                        incremental_flush: None,
                    },
                };
                return Ok(Executed::Local {
                    outcome: host.run_turn(turn).await,
                    agent_id,
                });
            }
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
                    mcp: self.mcp.clone(),
                    platforms: self.platforms.clone(),
                },
            )
            .await
            .map(Executed::Kyomi)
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
        let mut local_agent_error = None;
        let is_local = matches!(result, Ok(Executed::Local { .. }));
        let (state, content, metadata, model, usage) = match result {
            Ok(Executed::Kyomi(result)) => {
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
            Ok(Executed::Local { agent_id, outcome }) => {
                let finished = local_agent_terminal(&agent_id, outcome);
                local_agent_error = finished.error;
                (
                    finished.state,
                    finished.content,
                    Some(finished.metadata),
                    Some(finished.agent_name),
                    None,
                )
            }
            Err(error) => (
                RunState::Failed,
                format!("Error: {}", error.user_message()),
                // A local agent's turn that was stopped keeps its steps.
                turn_steps.stopped().await.map(|turn| {
                    local_agent_metadata(&turn.agent_id, &turn.agent_name, turn.thinking_events)
                }),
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
        // KYO-1029: a real answer to the setup checklist's Try-it starter chat
        // in personal mode completes guided setup. Only the completed flag is
        // stored; item status stays derived from real state. Ordinary chats
        // carry setup_try = false and never complete setup.
        let is_setup_try = submitted
            .context
            .get("setup_try")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        if self.app_config.is_personal()
            && is_setup_try
            && terminal.state == RunState::Completed
            && !content.trim().is_empty()
            && let Err(error) =
                kyomi_auth::workspace_service::update_workspace_setup_state(
                    &self.db,
                    &queued.workspace_id,
                    |mut state| {
                        state.completed = true;
                        state
                    },
                )
                .await
        {
            tracing::warn!(%error, workspace_id = %queued.workspace_id, "could not mark desktop setup completed");
        }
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
            if is_local {
                // Same frame `deliver_response` sends, plus why a local agent failed.
                kyomi_auth::websocket::helpers::send_chat_complete(
                    kyomi_auth::websocket::helpers::ChatCompleteParams {
                        manager: self.ws_manager.for_workspace(&queued.workspace_id),
                        user_id: &queued.actor_id,
                        session_id: conversation.as_str(),
                        message_id: terminal.assistant_message_id.as_str(),
                        full_content: &content,
                        model: model.as_deref().unwrap_or("unknown"),
                        usage_stats: None,
                        context_type: Some("chat"),
                        local_agent_error: local_agent_error.as_ref(),
                    },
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
            }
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

/// What every local-agent turn stores with its assistant message.
fn local_agent_metadata(
    agent_id: &str,
    agent_name: &str,
    thinking_events: Vec<serde_json::Value>,
) -> serde_json::Value {
    serde_json::json!({
        "component": "local_agent",
        "agent_id": agent_id,
        "agent_name": agent_name,
        "thinking_events": thinking_events,
    })
}

/// How a local-agent turn ends a run, and what is stored with the assistant message.
struct LocalTerminal {
    state: RunState,
    content: String,
    metadata: serde_json::Value,
    /// Also the `model` label of the response.
    agent_name: String,
    /// Sent with `chat_complete`; never `StoppedByKyomi`.
    error: Option<LocalAgentErrorKind>,
}

/// Map a local agent's turn onto a run outcome. Metadata is stored on both outcomes
/// (`component: local_agent`). `StoppedByKyomi` means the durable store is already
/// finishing the run as cancelled, so it is never stored as a message error.
fn local_agent_terminal(
    agent_id: &str,
    outcome: Result<LocalAgentTurnResult, LocalAgentFailure>,
) -> LocalTerminal {
    match outcome {
        Ok(result) => {
            let mut metadata =
                local_agent_metadata(agent_id, &result.agent_name, result.thinking_events);
            metadata["stop_reason"] = serde_json::json!(result.stop_reason);
            LocalTerminal {
                state: RunState::Completed,
                metadata,
                content: result.content,
                agent_name: result.agent_name,
                error: None,
            }
        }
        Err(failure) => {
            let error = (failure.kind != LocalAgentErrorKind::StoppedByKyomi).then_some(failure.kind);
            let mut metadata =
                local_agent_metadata(agent_id, &failure.agent_name, failure.thinking_events);
            if let Some(kind) = &error {
                metadata["local_agent_error"] = serde_json::json!(kind);
            }
            LocalTerminal {
                state: RunState::Failed,
                metadata,
                content: failure.message,
                agent_name: failure.agent_name,
                error,
            }
        }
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
        submitted_as(db, key, "heartbeat-request").await
    }

    async fn submitted_as(db: &DbPool, key: &[u8; 32], request: &str) -> (ConversationId, RunId) {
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
                client_msg_id: Some(request),
                owner_instance: "test",
                execution_context: None, chat_backend: None,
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
        claimed_as(db, key, "heartbeat-request").await
    }

    async fn claimed_as(db: &DbPool, key: &[u8; 32], request: &str) -> DurableRun {
        let (conversation_id, run_id) = submitted_as(db, key, request).await;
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
            mcp: crate::test_support::test_mcp(),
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

    /// A local turn's steps for `owned`, with one finished tool call recorded.
    async fn recorded_steps(db: &DbPool, key: &[u8; 32], owned: &DurableRun) -> (TurnSteps, String) {
        let message_id = kyomi_core::db_fetch_scalar!(
            db,
            String,
            "SELECT assistant_message_id FROM conversation_runs WHERE run_id=$1",
            owned.run_id.as_str()
        )
        .expect("assistant message id");
        let steps = TurnSteps::new(TurnRun {
            db: db.clone(),
            encryption_key: Arc::new(*key),
            conversation_id: owned.conversation_id.clone(),
            run_id: owned.run_id.clone(),
            lease: owned.lease.clone(),
            user_id: "user-a".into(),
            workspace_id: "ws-1".into(),
            assistant_message_id: message_id.clone(),
            ws_manager: WebSocketManager::new(None, db.clone()),
        });
        let mut tracker =
            crate::thinking::AgentThinkingTracker::new(crate::thinking::AgentThinkingTrackerConfig {
                workspace_id: "ws-1".into(),
                session_id: owned.conversation_id.0.clone(),
                user_id: "user-a".into(),
                message_id: message_id.clone(),
                ws_manager: WebSocketManager::new(None, db.clone()),
                workspace_user_ids: None,
                context_type: Some("chat".into()),
                context_window: 0,
                incremental_flush: None,
            });
        tracker.tool_execution_started("run_query", &serde_json::json!({})).await;
        steps.record("claude-code", "Claude Code", &tracker);
        (steps, message_id)
    }

    async fn saved_steps(db: &DbPool, key: &[u8; 32], owned: &DurableRun, message_id: &str) -> usize {
        kyomi_auth::chat_service::get_session_messages(db, key, owned.conversation_id.as_str(), 100)
            .await
            .expect("messages")
            .into_iter()
            .find(|message| message.message_id == message_id)
            .expect("assistant message")
            .thinking_events
            .len()
    }

    #[tokio::test]
    async fn a_step_write_after_the_final_one_changes_nothing() {
        let db = crate::test_support::test_pool().await;
        crate::test_support::seed_user_and_workspace(&db).await;
        let key = [7u8; 32];
        let owned = claimed(&db, &key).await;
        let (steps, message_id) = recorded_steps(&db, &key, &owned).await;
        ConversationStore::new(&db, &key, "user-a", "ws-1")
            .finish_with_metadata(
                &owned.conversation_id,
                &owned.run_id,
                &owned.lease,
                now(),
                (RunState::Completed, "done"),
                Some(&serde_json::json!({"thinking_events": [], "agent_name": "Claude Code"})),
            )
            .await
            .expect("final write");
        steps.save().await;
        assert_eq!(saved_steps(&db, &key, &owned, &message_id).await, 0);
    }

    /// Stopping a turn drops the future that is saving its steps, at whatever
    /// point it has reached. The test database has one connection.
    #[tokio::test]
    async fn a_step_write_dropped_part_way_leaves_the_final_write_working() {
        let db = crate::test_support::test_pool().await;
        crate::test_support::seed_user_and_workspace(&db).await;
        let key = [7u8; 32];
        let mut completed = false;
        for polls in 1.. {
            if completed {
                break;
            }
            let owned = claimed_as(&db, &key, &format!("dropped-{polls}")).await;
            let (steps, message_id) = recorded_steps(&db, &key, &owned).await;
            {
                let save = steps.save();
                tokio::pin!(save);
                for _ in 0..polls {
                    if futures_util::poll!(&mut save).is_ready() {
                        completed = true;
                        break;
                    }
                    // Long enough for the database's thread to answer.
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            }
            let turn = steps.stopped().await.expect("recorded");
            ConversationStore::new(&db, &key, "user-a", "ws-1")
                .finish_with_metadata(
                    &owned.conversation_id,
                    &owned.run_id,
                    &owned.lease,
                    now(),
                    (RunState::Failed, "stopped"),
                    Some(&local_agent_metadata(&turn.agent_id, &turn.agent_name, turn.thinking_events)),
                )
                .await
                .unwrap_or_else(|error| panic!("final write after {polls} polls: {error}"));
            assert_eq!(saved_steps(&db, &key, &owned, &message_id).await, 1, "{polls} polls");
        }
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

    // ── KYO-1009: local-agent turns ────────────────────────────────────────

    /// A host that answers every turn with a scripted outcome and records the turns.
    struct ScriptedHost {
        outcome: Box<dyn Fn() -> Result<LocalAgentTurnResult, LocalAgentFailure> + Send + Sync>,
        turns: std::sync::Mutex<Vec<(String, String, String)>>,
    }

    #[async_trait::async_trait]
    impl crate::local_agent::LocalAgentHost for ScriptedHost {
        fn resolve_chat_binding(&self, _token: &str) -> Option<String> {
            None
        }

        async fn run_turn(
            &self,
            turn: LocalAgentTurn,
        ) -> Result<LocalAgentTurnResult, LocalAgentFailure> {
            self.turns
                .lock()
                .expect("lock")
                .push((turn.agent_id, turn.user_text, turn.assistant_message_id));
            (self.outcome)()
        }

        fn selected_backend(&self) -> ChatBackend {
            ChatBackend::Kyomi
        }

        async fn settings(
            &self,
        ) -> kyomi_core::Result<kyomi_types::local_agent::LocalAgentSettings> {
            Ok(kyomi_types::local_agent::LocalAgentSettings {
                selected: self.selected_backend(),
                agents: Vec::new(),
                shell_env_error: None,
                selection_explicit: false,
            })
        }

        async fn check_agent(
            &self,
            _agent_id: &str,
            _recapture_env: bool,
        ) -> kyomi_core::Result<kyomi_types::local_agent::LocalAgentCheckResult> {
            Err(kyomi_core::Error::NotImplemented(
                "test host does not check agents".into(),
            ))
        }

        async fn authenticate_agent(
            &self,
            _agent_id: &str,
            _method_id: &str,
        ) -> kyomi_core::Result<()> {
            Err(kyomi_core::Error::NotImplemented(
                "test host does not authenticate agents".into(),
            ))
        }

        async fn update_settings(
            &self,
            _update: kyomi_types::local_agent::LocalAgentSettingsUpdate,
        ) -> kyomi_core::Result<()> {
            Err(kyomi_core::Error::NotImplemented(
                "test host does not change settings".into(),
            ))
        }

        async fn release(
            &self,
            session_id: &str,
            _expected: &crate::local_agent::SessionIdentity,
        ) -> kyomi_core::Result<crate::local_agent::ReleaseHold> {
            Ok(crate::local_agent::ReleaseHold::noop(session_id))
        }

        async fn commit_release(
            &self,
            mut hold: crate::local_agent::ReleaseHold,
        ) -> kyomi_core::Result<()> {
            hold.disarm();
            Ok(())
        }

        async fn reopen_for_new_chat(&self, _session_id: &str) {}

        async fn restart(
        &self,
        _session_id: &str,
        _expected: &crate::local_agent::SessionIdentity,
    ) -> kyomi_core::Result<()> {
            Ok(())
        }

        async fn authenticate(
        &self,
        _session_id: &str,
        _expected: &crate::local_agent::SessionIdentity,
        _method_id: &str,
    ) -> kyomi_core::Result<()> {
            Ok(())
        }

        fn pending_permissions(
            &self,
            _session_id: &str,
        ) -> Vec<kyomi_types::local_agent::PermissionRequestView> {
            Vec::new()
        }

        async fn answer_permission(
            &self,
            _session_id: &str,
            _request_id: &str,
            _option_id: &str,
        ) -> kyomi_core::Result<()> {
            Err(kyomi_core::Error::NotFound(
                "Permission request not found".into(),
            ))
        }

        async fn agent_options(
            &self,
            _request: crate::local_agent::AgentOptionsRequest,
            _start: bool,
        ) -> kyomi_core::Result<kyomi_types::local_agent::AgentOptionsView> {
            Err(kyomi_core::Error::NotImplemented(
                "test host has no agent options".into(),
            ))
        }

        async fn set_agent_option(
            &self,
            _request: crate::local_agent::AgentOptionsRequest,
            _kind: kyomi_types::local_agent::AgentOptionKind,
            _value: String,
        ) -> kyomi_core::Result<kyomi_types::local_agent::AgentOptionsView> {
            Err(kyomi_core::Error::NotImplemented(
                "test host has no agent options".into(),
            ))
        }

        async fn shutdown(&self, _deadline: Duration) {}
    }

    fn scripted(
        outcome: impl Fn() -> Result<LocalAgentTurnResult, LocalAgentFailure> + Send + Sync + 'static,
    ) -> Arc<ScriptedHost> {
        Arc::new(ScriptedHost {
            outcome: Box::new(outcome),
            turns: Default::default(),
        })
    }

    /// A submitted "hello" on a new chat bound to `agent-a`, with a worker running.
    struct LocalRun {
        db: DbPool,
        key: Arc<[u8; 32]>,
        conversation: String,
        run_id: String,
        assistant_message_id: String,
        shutdown: CancellationToken,
        worker: tokio::task::JoinHandle<()>,
    }

    async fn submit_local_agent_turn(
        db: &DbPool,
        key: &[u8; 32],
        client_msg_id: &str,
    ) -> (String, String, String) {
        submit_local_agent_turn_with_context(db, key, client_msg_id, None).await
    }

    async fn submit_local_agent_turn_with_context(
        db: &DbPool,
        key: &[u8; 32],
        client_msg_id: &str,
        execution_context: Option<&serde_json::Value>,
    ) -> (String, String, String) {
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
                client_msg_id: Some(client_msg_id),
                owner_instance: "test",
                execution_context,
                chat_backend: Some("agent-a"),
            },
        )
        .await
        .expect("submit");
        let kyomi_auth::chat_service::ChatDispatchOutcome::Ready {
            run_id,
            assistant_message_id,
            ..
        } = accepted
        else {
            panic!("ready");
        };
        (conversation, run_id, assistant_message_id)
    }

    fn local_agent_worker(
        db: &DbPool,
        key: Arc<[u8; 32]>,
        host: Option<Arc<dyn crate::local_agent::LocalAgentHost>>,
        shutdown: CancellationToken,
    ) -> DurableChatWorker {
        local_agent_worker_config(db, key, host, shutdown, false)
    }

    fn local_agent_worker_config(
        db: &DbPool,
        key: Arc<[u8; 32]>,
        host: Option<Arc<dyn crate::local_agent::LocalAgentHost>>,
        shutdown: CancellationToken,
        personal: bool,
    ) -> DurableChatWorker {
        let context = crate::test_support::build_ctx(db.clone());
        let app_config = if personal {
            let mut config = (*context.config).clone();
            config.mode = kyomi_core::config::KyomiMode::Personal;
            Arc::new(config)
        } else {
            context.config
        };
        DurableChatWorker {
            db: db.clone(),
            kv: context.kv,
            encryption_key: key,
            embedding: context.embedding,
            ws_manager: context.ws_manager,
            app_config,
            connect_registry: None,
            local_agents: host,
            platforms: context.platforms,
            mcp: crate::test_support::test_mcp(),
            owner: "local-agent-worker".into(),
            shutdown,
        }
    }

    async fn start_local_agent_run(
        host: Option<Arc<dyn crate::local_agent::LocalAgentHost>>,
    ) -> LocalRun {
        let db = crate::test_support::test_pool().await;
        crate::test_support::seed_user_and_workspace(&db).await;
        let key = Arc::new([7u8; 32]);
        let (conversation, run_id, assistant_message_id) =
            submit_local_agent_turn(&db, &key, "local-agent-request").await;
        let shutdown = CancellationToken::new();
        let worker = local_agent_worker(&db, key.clone(), host, shutdown.clone()).start();
        LocalRun {
            db,
            key,
            conversation,
            run_id,
            assistant_message_id,
            shutdown,
            worker,
        }
    }

    impl LocalRun {
        async fn state(&self) -> String {
            kyomi_core::db_fetch_scalar!(
                &self.db,
                String,
                "SELECT state FROM conversation_runs WHERE run_id=$1",
                &self.run_id
            )
            .expect("run state")
        }

        /// Wait for the run to finish, stop the worker, and return the final state
        /// with the assistant message.
        async fn finish(self, wait: Duration) -> (String, kyomi_auth::chat_service::MessageItem) {
            let state = tokio::time::timeout(wait, async {
                loop {
                    let state = self.state().await;
                    if !matches!(state.as_str(), "queued" | "running") {
                        break state;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the worker finishes the run");
            self.shutdown.cancel();
            self.worker.await.expect("worker stops");
            let messages = kyomi_auth::chat_service::get_session_messages(
                &self.db,
                &self.key,
                &self.conversation,
                100,
            )
            .await
            .expect("messages");
            let assistant = messages
                .into_iter()
                .find(|m| m.message_id == self.assistant_message_id)
                .expect("assistant message");
            (state, assistant)
        }
    }

    async fn run_local_agent_turn(
        host: Option<Arc<dyn crate::local_agent::LocalAgentHost>>,
    ) -> (String, kyomi_auth::chat_service::MessageItem) {
        start_local_agent_run(host).await.finish(Duration::from_secs(10)).await
    }

    /// A host whose turn never ends; it records when the turn's future is dropped.
    struct HangingHost {
        entered: tokio::sync::Notify,
        dropped: Arc<std::sync::atomic::AtomicBool>,
    }

    struct DropFlag(Arc<std::sync::atomic::AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[async_trait::async_trait]
    impl crate::local_agent::LocalAgentHost for HangingHost {
        fn resolve_chat_binding(&self, _token: &str) -> Option<String> {
            None
        }

        async fn run_turn(
            &self,
            _turn: LocalAgentTurn,
        ) -> Result<LocalAgentTurnResult, LocalAgentFailure> {
            // Teardown lives in a drop guard: the worker drops this future on Stop.
            let _guard = DropFlag(self.dropped.clone());
            self.entered.notify_one();
            std::future::pending().await
        }

        fn selected_backend(&self) -> ChatBackend {
            ChatBackend::Kyomi
        }

        async fn settings(
            &self,
        ) -> kyomi_core::Result<kyomi_types::local_agent::LocalAgentSettings> {
            Ok(kyomi_types::local_agent::LocalAgentSettings {
                selected: self.selected_backend(),
                agents: Vec::new(),
                shell_env_error: None,
                selection_explicit: false,
            })
        }

        async fn check_agent(
            &self,
            _agent_id: &str,
            _recapture_env: bool,
        ) -> kyomi_core::Result<kyomi_types::local_agent::LocalAgentCheckResult> {
            Err(kyomi_core::Error::NotImplemented(
                "test host does not check agents".into(),
            ))
        }

        async fn authenticate_agent(
            &self,
            _agent_id: &str,
            _method_id: &str,
        ) -> kyomi_core::Result<()> {
            Err(kyomi_core::Error::NotImplemented(
                "test host does not authenticate agents".into(),
            ))
        }

        async fn update_settings(
            &self,
            _update: kyomi_types::local_agent::LocalAgentSettingsUpdate,
        ) -> kyomi_core::Result<()> {
            Err(kyomi_core::Error::NotImplemented(
                "test host does not change settings".into(),
            ))
        }

        async fn release(
            &self,
            session_id: &str,
            _expected: &crate::local_agent::SessionIdentity,
        ) -> kyomi_core::Result<crate::local_agent::ReleaseHold> {
            Ok(crate::local_agent::ReleaseHold::noop(session_id))
        }

        async fn commit_release(
            &self,
            mut hold: crate::local_agent::ReleaseHold,
        ) -> kyomi_core::Result<()> {
            hold.disarm();
            Ok(())
        }

        async fn reopen_for_new_chat(&self, _session_id: &str) {}

        async fn restart(
        &self,
        _session_id: &str,
        _expected: &crate::local_agent::SessionIdentity,
    ) -> kyomi_core::Result<()> {
            Ok(())
        }

        async fn authenticate(
        &self,
        _session_id: &str,
        _expected: &crate::local_agent::SessionIdentity,
        _method_id: &str,
    ) -> kyomi_core::Result<()> {
            Ok(())
        }

        fn pending_permissions(
            &self,
            _session_id: &str,
        ) -> Vec<kyomi_types::local_agent::PermissionRequestView> {
            Vec::new()
        }

        async fn answer_permission(
            &self,
            _session_id: &str,
            _request_id: &str,
            _option_id: &str,
        ) -> kyomi_core::Result<()> {
            Err(kyomi_core::Error::NotFound(
                "Permission request not found".into(),
            ))
        }

        async fn agent_options(
            &self,
            _request: crate::local_agent::AgentOptionsRequest,
            _start: bool,
        ) -> kyomi_core::Result<kyomi_types::local_agent::AgentOptionsView> {
            Err(kyomi_core::Error::NotImplemented(
                "test host has no agent options".into(),
            ))
        }

        async fn set_agent_option(
            &self,
            _request: crate::local_agent::AgentOptionsRequest,
            _kind: kyomi_types::local_agent::AgentOptionKind,
            _value: String,
        ) -> kyomi_core::Result<kyomi_types::local_agent::AgentOptionsView> {
            Err(kyomi_core::Error::NotImplemented(
                "test host has no agent options".into(),
            ))
        }

        async fn shutdown(&self, _deadline: Duration) {}
    }

    #[tokio::test]
    async fn stopping_a_local_agent_turn_drops_the_host_future_and_cancels_the_run() {
        let host = Arc::new(HangingHost {
            entered: tokio::sync::Notify::new(),
            dropped: Default::default(),
        });
        let run = start_local_agent_run(Some(host.clone())).await;
        tokio::time::timeout(Duration::from_secs(10), host.entered.notified())
            .await
            .expect("the worker hands the turn to the host");

        ConversationStore::new(&run.db, &run.key, "user-a", "ws-1")
            .cancel(
                &ConversationId(run.conversation.clone()),
                &RunId(run.run_id.clone()),
                now(),
            )
            .await
            .expect("the user stops the run");
        // The worker's heartbeat sees the stop and drops the turn's future. Wait for
        // that before the worker is shut down, because shutting the worker down
        // drops every execution too and would hide a broken Stop path.
        tokio::time::timeout(Duration::from_secs(15), async {
            while !host.dropped.load(std::sync::atomic::Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("a Stop drops the turn's future, running its teardown");
        let (state, _) = run.finish(Duration::from_secs(15)).await;

        assert_eq!(state, "cancelled");
    }

    #[tokio::test]
    async fn a_local_agent_chat_without_a_host_fails_as_desktop_only() {
        let (state, message) = run_local_agent_turn(None).await;
        assert_eq!(state, "failed");
        assert_eq!(message.content, DESKTOP_ONLY_MESSAGE);
        assert_eq!(message.metadata["component"], "local_agent");
        assert_eq!(message.metadata["agent_id"], "agent-a");
        assert_eq!(message.metadata["local_agent_error"], serde_json::json!({"kind": "desktop_only"}));
    }

    #[tokio::test]
    async fn a_local_agent_turn_runs_on_the_host_and_stores_success_metadata() {
        let host = scripted(|| {
            Ok(LocalAgentTurnResult {
                content: "the answer".into(),
                stop_reason: "end_turn".into(),
                agent_name: "Agent A".into(),
                thinking_events: vec![serde_json::json!({"event_id": "acp-plan"})],
            })
        });
        let (state, message) = run_local_agent_turn(Some(host.clone())).await;
        assert_eq!(state, "completed");
        assert_eq!(message.content, "the answer");
        assert_eq!(message.metadata["component"], "local_agent");
        assert_eq!(message.metadata["agent_id"], "agent-a");
        assert_eq!(message.metadata["agent_name"], "Agent A");
        assert_eq!(message.metadata["stop_reason"], "end_turn");
        assert_eq!(message.metadata["thinking_events"][0]["event_id"], "acp-plan");
        assert!(message.metadata.get("local_agent_error").is_none());
        let turns = host.turns.lock().expect("lock");
        assert_eq!(turns.len(), 1, "run_turn was called exactly once");
        assert_eq!((turns[0].0.as_str(), turns[0].1.as_str()), ("agent-a", "hello"));
        assert_eq!(turns[0].2, message.message_id);
    }

    #[tokio::test]
    async fn a_local_agent_failure_stores_its_error_kind() {
        let host = scripted(|| {
            Err(LocalAgentFailure {
                kind: LocalAgentErrorKind::Crashed,
                message: "Agent A stopped unexpectedly.".into(),
                agent_name: "Agent A".into(),
                thinking_events: Vec::new(),
            })
        });
        let (state, message) = run_local_agent_turn(Some(host)).await;
        assert_eq!(state, "failed");
        assert_eq!(message.content, "Agent A stopped unexpectedly.");
        assert_eq!(message.metadata["agent_name"], "Agent A");
        assert_eq!(message.metadata["local_agent_error"], serde_json::json!({"kind": "crashed"}));
    }

    #[tokio::test]
    async fn membership_revoked_after_claim_fails_before_the_local_agent_runs() {
        let db = crate::test_support::test_pool().await;
        crate::test_support::seed_user_and_workspace(&db).await;
        let key = Arc::new([7u8; 32]);
        let (_conversation, run_id, _assistant_message_id) =
            submit_local_agent_turn(&db, &key, "revoke-after-claim").await;
        let discovered = discover_queue(&db, agent_runtime::MAX_REPLAY_EVENTS)
            .await
            .expect("discover accepted queue");
        assert_eq!(discovered.len(), 1);
        assert!(!discovered[0].expired, "membership is active at discovery");
        let queued = discovered.into_iter().next().expect("queued run");
        // Revoke membership inside the claim transaction, after the claim's own
        // authorization check and before the worker's post-claim re-check.
        kyomi_core::db_execute!(
            &db,
            "CREATE TRIGGER revoke_membership_on_claim AFTER UPDATE OF state ON conversation_runs WHEN NEW.state = 'running' BEGIN UPDATE workspace_users SET active = FALSE WHERE workspace_id = NEW.workspace_id AND user_id = NEW.actor_id; END"
        )
        .expect("install claim trigger");

        let host = scripted(|| {
            Ok(LocalAgentTurnResult {
                content: "must not run".into(),
                stop_reason: "end_turn".into(),
                agent_name: "Agent A".into(),
                thinking_events: Vec::new(),
            })
        });
        let shutdown = CancellationToken::new();
        let worker = local_agent_worker(&db, key.clone(), Some(host.clone()), shutdown);
        let result = worker.execute(queued).await;
        assert!(
            result
                .as_ref()
                .is_err_and(|error| error.to_string().contains("conversation access denied")),
            "finalization is refused after the membership revocation: {result:?}"
        );
        let row: Option<(String, Option<String>)> = kyomi_core::db_fetch_optional!(
            &db,
            (String, Option<String>),
            "SELECT state, lease_owner FROM conversation_runs WHERE run_id=$1",
            &run_id
        )
        .expect("read run");
        let (state, lease_owner) = row.expect("run exists");
        assert_eq!(state, "running", "the claim succeeded before membership was revoked");
        assert!(lease_owner.is_some(), "the claim installed a lease");
        assert!(
            host.turns.lock().expect("lock").is_empty(),
            "the local agent must not run after the post-claim membership re-check"
        );
    }

    #[tokio::test]
    async fn stopped_by_kyomi_is_never_stored_as_the_message_error() {
        let host = scripted(|| {
            Err(LocalAgentFailure {
                kind: LocalAgentErrorKind::StoppedByKyomi,
                message: "Stopped.".into(),
                agent_name: "Agent A".into(),
                thinking_events: Vec::new(),
            })
        });
        let (_, message) = run_local_agent_turn(Some(host)).await;
        assert_eq!(message.metadata["component"], "local_agent");
        assert!(message.metadata.get("local_agent_error").is_none());
    }

    async fn run_setup_try_case(personal: bool, setup_try: bool) -> bool {
        let db = crate::test_support::test_pool().await;
        crate::test_support::seed_user_and_workspace(&db).await;
        kyomi_auth::workspace_service::update_workspace_setup_state(&db, "ws-1", |_| {
            kyomi_core::models::WorkspaceSetupState::default()
        })
        .await
        .expect("reset setup state");
        let key = Arc::new([7u8; 32]);
        let context = serde_json::json!({"model_name": null, "setup_try": setup_try});
        let (_conversation, run_id, _assistant_message_id) =
            submit_local_agent_turn_with_context(&db, &key, "setup-try-case", Some(&context))
                .await;
        let discovered = discover_queue(&db, agent_runtime::MAX_REPLAY_EVENTS)
            .await
            .expect("discover accepted queue");
        assert_eq!(discovered.len(), 1, "the submitted turn is queued");
        let queued = discovered.into_iter().next().expect("queued run");
        let host = scripted(|| {
            Ok(LocalAgentTurnResult {
                content: "a real answer".into(),
                stop_reason: "end_turn".into(),
                agent_name: "Agent A".into(),
                thinking_events: Vec::new(),
            })
        });
        let worker = local_agent_worker_config(
            &db,
            key,
            Some(host),
            CancellationToken::new(),
            personal,
        );
        worker.execute(queued).await.expect("execute setup-try turn");
        let state: String = kyomi_core::db_fetch_scalar!(
            &db,
            String,
            "SELECT state FROM conversation_runs WHERE run_id=$1",
            &run_id
        )
        .expect("run state");
        assert_eq!(state, "completed");
        kyomi_auth::workspace_service::get_workspace_setup_state(&db, "ws-1")
            .await
            .expect("setup state")
            .completed
    }

    #[tokio::test]
    async fn only_a_personal_setup_try_answer_marks_setup_completed() {
        assert!(
            run_setup_try_case(true, true).await,
            "a real Try-it answer in personal mode completes setup"
        );
        assert!(
            !run_setup_try_case(true, false).await,
            "an ordinary personal chat answer must not complete setup"
        );
        assert!(
            !run_setup_try_case(false, true).await,
            "hosted builds never mark desktop setup completed"
        );
    }
}
