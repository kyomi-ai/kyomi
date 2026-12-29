// SPDX-License-Identifier: AGPL-3.0-or-later

//! The batch-mode LLM provider for a watch run (KYO-973).
//!
//! [`BatchingProvider`] wraps the run's realtime provider. Each `complete()`
//! call is the *nth model call of the run*; it is answered from the run's
//! durable call row at position n if there is one (a finished response, or a
//! vendor batch still being polled), and otherwise submitted as a new batch and
//! waited for.
//!
//! Because calls are keyed by position, not by request hash, a run that is
//! resumed after a restart simply replays from the start: nothing already paid
//! for is resubmitted even if replayed tool results (or context such as recent
//! alerts) differ from the first attempt.
//!
//! The wait is a lightweight poll loop. The run's lease is renewed by a
//! heartbeat for the whole run ([`LeaseHeartbeat`]) as well as on every call; if
//! it is lost to another instance this instance stops quietly
//! ([`BatchRunContext::lease_lost`]), because the record belongs to the new
//! owner. A sibling pattern for chat runs is `durable_chat`; this is a smaller
//! compare-and-swap lease on `watch_executions` because a watch run has no
//! conversation event store.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use agent_runtime::{DomainOutcome, ToolOutcome, TransportOutcome};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use kyomi_auth::watch_batch_service::{self as store, BatchCall, BatchCallState};
use kyomi_core::watch_llm::BatchFailurePolicy;
use kyomi_core::DbPool;
use tracing::{info, warn};

use crate::batch::{BatchLLMProvider, BatchPoll};
use crate::provider::{LLMProvider, RequestOptions};
use crate::types::{LLMResponse, Message, Tool};

/// How often a waiting run polls the vendor (both vendors suggest ~1/minute).
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(60);

/// How long a lease lasts without renewal. Renewed by the heartbeat.
pub const LEASE_TTL_SECONDS: i64 = 180;

/// How often the heartbeat renews the lease: a sixth of the TTL, so several
/// consecutive renewals can fail before the lease lapses.
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);

/// The poll interval a run uses. A test can shorten it process-wide; no
/// production path does.
pub fn poll_interval() -> Duration {
    #[cfg(test)]
    {
        let ms = TEST_POLL_MS.load(Ordering::Relaxed);
        if ms > 0 {
            return Duration::from_millis(ms);
        }
    }
    DEFAULT_POLL_INTERVAL
}

/// The heartbeat interval; shortened with the poll interval under test.
pub fn heartbeat_interval() -> Duration {
    poll_interval().min(HEARTBEAT_INTERVAL)
}

#[cfg(test)]
pub(crate) static TEST_POLL_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Process-wide instance identity used as the lease owner.
pub fn instance_id() -> &'static str {
    static ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ID.get_or_init(|| format!("{}:{}", std::process::id(), uuid::Uuid::new_v4()))
}

fn lease_expiry() -> DateTime<Utc> {
    Utc::now() + chrono::Duration::seconds(LEASE_TTL_SECONDS)
}

/// Told when the run starts or stops waiting on a batch, so the UI can show it
/// live. Best-effort: a failure here never affects the run.
pub type WaitingHook = Arc<dyn Fn(bool) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send + Sync>;

/// Everything a batch-mode run needs besides the provider.
#[derive(Clone)]
pub struct BatchRunContext {
    pub db: DbPool,
    pub encryption_key: Arc<[u8; 32]>,
    pub execution_id: i32,
    pub owner: String,
    /// Latest time the run may still wait on a batch.
    pub deadline: DateTime<Utc>,
    pub failure_policy: BatchFailurePolicy,
    pub poll_interval: Duration,
    /// Set when this instance lost the run's lease to another instance.
    pub lease_lost: Arc<AtomicBool>,
    pub on_waiting: Option<WaitingHook>,
    /// Position of the next model call of the run, shared by every provider of
    /// one attempt (the main turn and the JSON-correction retry).
    pub call_seq: Arc<AtomicI32>,
}

/// Renews a batch run's lease for as long as it is alive, whatever the run is
/// doing (waiting, replaying tool calls, or finishing in realtime). Sets
/// `lease_lost` when another instance owns the run.
pub struct LeaseHeartbeat {
    task: tokio::task::JoinHandle<()>,
}

impl LeaseHeartbeat {
    pub fn start(db: DbPool, execution_id: i32, owner: String, lease_lost: Arc<AtomicBool>) -> Self {
        let task = tokio::spawn(async move {
            loop {
                tokio::time::sleep(heartbeat_interval()).await;
                match store::claim_lease(&db, execution_id, &owner, lease_expiry(), Utc::now()).await {
                    Ok(true) => {}
                    Ok(false) => {
                        lease_lost.store(true, Ordering::SeqCst);
                        return;
                    }
                    // A transient DB error must not end a healthy run: the lease
                    // only lapses after several missed renewals.
                    Err(e) => warn!(execution_id, error = %e, "failed to renew the batch run lease; will retry"),
                }
            }
        });
        Self { task }
    }
}

impl Drop for LeaseHeartbeat {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub struct BatchingProvider {
    inner: Box<dyn LLMProvider>,
    provider_name: String,
    ctx: BatchRunContext,
    answered: Answered,
}

/// The position of the model call whose answer is being acted on, when that
/// answer is the one stored for the position, so a resumed run gets it again.
type Answered = Arc<std::sync::Mutex<Option<i32>>>;

/// Whether this instance still owns the run.
enum Lease {
    Held,
    Lost,
}

impl BatchingProvider {
    pub fn new(inner: Box<dyn LLMProvider>, provider_name: &str, ctx: BatchRunContext) -> Self {
        Self {
            inner,
            provider_name: provider_name.to_string(),
            ctx,
            answered: Answered::default(),
        }
    }

    /// The once-only rule for this provider's run, for its agent's tool calls.
    pub fn tool_calls(&self) -> BatchToolCalls {
        BatchToolCalls {
            db: self.ctx.db.clone(),
            encryption_key: self.ctx.encryption_key.clone(),
            execution_id: self.ctx.execution_id,
            owner: self.ctx.owner.clone(),
            lease_lost: self.ctx.lease_lost.clone(),
            answered: self.answered.clone(),
        }
    }

    fn answered_at(&self, call_index: Option<i32>) {
        *self.answered.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = call_index;
    }

    async fn set_waiting(&self, waiting: bool) {
        if let Err(e) = store::set_waiting(&self.ctx.db, self.ctx.execution_id, waiting).await {
            warn!(execution_id = self.ctx.execution_id, error = %e, "failed to update the waiting status");
        }
        if let Some(hook) = &self.ctx.on_waiting {
            hook(waiting).await;
        }
    }

    /// Renew the lease. A lost lease is final; a database error is not (the
    /// run keeps going and the lease only lapses after several misses).
    async fn hold_lease(&self) -> Lease {
        if self.ctx.lease_lost.load(Ordering::SeqCst) {
            return Lease::Lost;
        }
        match store::claim_lease(&self.ctx.db, self.ctx.execution_id, &self.ctx.owner, lease_expiry(), Utc::now()).await {
            Ok(true) => Lease::Held,
            Ok(false) => {
                self.ctx.lease_lost.store(true, Ordering::SeqCst);
                Lease::Lost
            }
            Err(e) => {
                warn!(execution_id = self.ctx.execution_id, error = %e, "failed to renew the batch run lease; will retry");
                Lease::Held
            }
        }
    }

    fn lease_lost_error() -> kyomi_core::Error {
        kyomi_core::Error::Internal("watch run lease was taken by another instance".into())
    }

    /// Realtime call that also keeps its response for replay.
    async fn realtime_and_keep(
        &self,
        call: Option<&BatchCall>,
        messages: &[Message],
        tools: &[Tool],
        options: &RequestOptions,
        user_names: &HashMap<String, String>,
    ) -> kyomi_core::Result<LLMResponse> {
        let response = self.inner.complete(messages, tools, options, user_names).await?;
        // The answer and what it cost are kept in one write, so a crash cannot
        // keep one without the other and a second driver's answer to the same
        // position is neither kept nor billed.
        if let Some(call) = call {
            match store::attach_fallback_response(&self.ctx.db, &self.ctx.encryption_key, &call.call_id, &response.raw_response).await {
                Ok(true) => self.answered_at(Some(call.call_index)),
                // Another driver answered this position first; its answer and
                // usage are the ones kept (this driver is being displaced).
                Ok(false) => warn!(execution_id = self.ctx.execution_id, call_id = %call.call_id, "realtime answer not kept: the call was already answered"),
                Err(e) => warn!(execution_id = self.ctx.execution_id, error = %e, "failed to keep the realtime fallback response"),
            }
        }
        Ok(response)
    }

    /// Apply the failure policy to a batch that did not produce a response.
    async fn on_batch_failure(
        &self,
        call: &BatchCall,
        reason: String,
        messages: &[Message],
        tools: &[Tool],
        options: &RequestOptions,
        user_names: &HashMap<String, String>,
    ) -> kyomi_core::Result<LLMResponse> {
        warn!(execution_id = self.ctx.execution_id, %reason, policy = ?self.ctx.failure_policy, "watch batch did not produce a response");
        store::note_fallback(&self.ctx.db, self.ctx.execution_id, &reason).await?;
        match self.ctx.failure_policy {
            BatchFailurePolicy::RealtimeRetry => {
                self.realtime_and_keep(Some(call), messages, tools, options, user_names).await
            }
            BatchFailurePolicy::Error => Err(kyomi_core::Error::Internal(format!(
                "watch batch failed: {reason}"
            ))),
        }
    }

    /// The nth call hit the run's deadline: stop waiting, abandon the batch (a
    /// late result is ignored) and answer in realtime. This is the guard that
    /// keeps a slow batch from delaying or dropping an alert, so it applies
    /// whatever the failure policy.
    async fn on_deadline(
        &self,
        batch: &dyn BatchLLMProvider,
        call: &BatchCall,
        messages: &[Message],
        tools: &[Tool],
        options: &RequestOptions,
        user_names: &HashMap<String, String>,
    ) -> kyomi_core::Result<LLMResponse> {
        let reason = "batch not finished before the next scheduled run was due; \
                      cancelled and re-run in realtime"
            .to_string();
        store::finish_call(&self.ctx.db, &self.ctx.encryption_key, &call.call_id, BatchCallState::Abandoned, None, Some(&reason)).await?;
        if let Some(vendor_id) = &call.vendor_batch_id
            && let Err(e) = batch.cancel(vendor_id).await
        {
            warn!(batch_id = %vendor_id, error = %e, "failed to cancel the abandoned batch");
        }
        store::note_fallback(&self.ctx.db, self.ctx.execution_id, &reason).await?;
        self.realtime_and_keep(Some(call), messages, tools, options, user_names).await
    }
}

/// A batch run makes each tool call that acts outside Kyomi at most once,
/// however often it is resumed: a resumed run replays the model's answers, so
/// without this it would repeat them in someone else's system.
pub struct BatchToolCalls {
    db: DbPool,
    encryption_key: Arc<[u8; 32]>,
    execution_id: i32,
    owner: String,
    lease_lost: Arc<AtomicBool>,
    answered: Answered,
}

impl BatchToolCalls {
    /// Make `call`, the `tool_position`th tool call of the current model
    /// answer, unless the run made it before; then this is that call's result.
    pub async fn once(
        &self,
        tool_position: usize,
        call: impl std::future::Future<Output = ToolOutcome> + Send,
    ) -> ToolOutcome {
        let answered = *self.answered.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let position = answered.zip(i32::try_from(tool_position).ok()).map(
            |(call_index, tool_position)| store::ToolCallPosition { call_index, tool_position },
        );
        let Some(position) = position else {
            return not_made("Kyomi could not save the request that asked for this call, so the call was not made.");
        };
        match self.claim(position).await {
            Ok(store::ToolCallClaim::Claimed) => {
                let outcome = call.await;
                if let Err(e) = self.keep(position, &outcome).await {
                    warn!(execution_id = self.execution_id, error = %e, "failed to store a tool call's result; a resumed run will report it as not known");
                }
                outcome
            }
            Ok(store::ToolCallClaim::Before(Some(stored))) => serde_json::from_value(stored)
                .unwrap_or_else(|e| {
                    warn!(execution_id = self.execution_id, error = %e, "unreadable stored tool call result");
                    unknown_outcome()
                }),
            Ok(store::ToolCallClaim::Before(None)) => unknown_outcome(),
            Ok(store::ToolCallClaim::NotHeld) => {
                self.lease_lost.store(true, Ordering::SeqCst);
                not_made("Another instance is now running this watch, so the call was not made.")
            }
            Err(e) => {
                warn!(execution_id = self.execution_id, error = %e, "failed to claim a tool call");
                // An earlier attempt may have made it: this failure does not say.
                ToolOutcome {
                    transport: TransportOutcome::Failed,
                    domain: DomainOutcome::Unknown,
                    text: "Kyomi could not check its record of this call, so it did not make it now. It is not known whether it was made before.".to_string(),
                }
            }
        }
    }

    async fn claim(&self, position: store::ToolCallPosition) -> kyomi_core::Result<store::ToolCallClaim> {
        // Renew first, so a renewal that failed for a while does not read as a
        // lost lease while nobody else has taken the run.
        if !store::claim_lease(&self.db, self.execution_id, &self.owner, lease_expiry(), Utc::now()).await? {
            return Ok(store::ToolCallClaim::NotHeld);
        }
        store::begin_tool_call(&self.db, &self.encryption_key, self.execution_id, &self.owner, position).await
    }

    async fn keep(&self, position: store::ToolCallPosition, outcome: &ToolOutcome) -> kyomi_core::Result<()> {
        let result = serde_json::to_value(outcome)
            .map_err(|e| kyomi_core::Error::Internal(format!("tool call result: {e}")))?;
        store::finish_tool_call(&self.db, &self.encryption_key, self.execution_id, position, &result).await
    }
}

fn not_made(text: &str) -> ToolOutcome {
    ToolOutcome {
        transport: TransportOutcome::Failed,
        domain: DomainOutcome::Rejected,
        text: text.to_string(),
    }
}

fn unknown_outcome() -> ToolOutcome {
    ToolOutcome {
        transport: TransportOutcome::Unknown,
        domain: DomainOutcome::Unknown,
        text: "Kyomi restarted while this call was being made, so it is not known whether it took effect. Kyomi has not made the call again.".to_string(),
    }
}

/// Bill a batch run once, through the claim-then-insert transaction (`bill_run_once`),
/// with the row built by [`batch_run_row`]. The one place a run is billed: the
/// driver calls it with the lease fence when the run ends, the reaper with the
/// stopped-run fence. A failure rolls the whole claim back (nothing is billed)
/// and is returned for the caller to log.
pub(crate) async fn bill_run(
    db: &kyomi_core::DbPool,
    execution_id: i32,
    fence: store::BillingFence<'_>,
    who: &store::UsageBill<'_>,
    billing: &RunBilling<'_>,
) -> kyomi_core::Result<bool> {
    store::bill_run_once(db, execution_id, fence, chrono::Utc::now(), who, |calls| batch_run_row(calls, billing)).await
}

/// Who a batch run's one usage row is for.
pub(crate) struct RunBilling<'a> {
    pub is_byok: bool,
    pub provider: &'a str,
    pub model: &'a str,
    pub component: &'a str,
}

/// The `api_usage_log` row for a whole batch run: every call's stored vendor
/// response is parsed by the provider's own parser (which prices it, at the batch
/// tier for a batch result) and recorded into a [`UsageLedger`], and the ledger
/// builds the row. The same ledger code builds every other LLM call's row, so
/// pricing, markup, the BYOK rule and the cache totals live in one place; this
/// only chooses which calls to put in it: all of the run's, from every attempt,
/// each exactly once (a replayed call is one stored response, not a second one).
pub(crate) fn batch_run_row(
    calls: &[store::StoredResponse],
    billing: &RunBilling<'_>,
) -> kyomi_core::Result<Option<kyomi_core::models::ApiUsageInsert>> {
    let ledger = crate::usage_ledger::UsageLedger::default();
    for call in calls {
        let parsed = match call.provider.as_str() {
            "anthropic" => crate::anthropic::AnthropicClient::parse_response(&call.model, &call.response, None)?,
            "openai" => crate::openai::OpenAIProvider::parse_response(&call.model, &call.response)?,
            other => {
                return Err(kyomi_core::Error::Internal(format!(
                    "cannot price a stored batch response from provider '{other}'"
                )));
            }
        };
        ledger.record(&call.model, &parsed);
    }
    Ok(ledger.billing_row(billing.is_byok, billing.provider, billing.model, billing.component))
}

#[async_trait]
impl LLMProvider for BatchingProvider {
    async fn complete(
        &self,
        messages: &[Message],
        tools: &[Tool],
        options: &RequestOptions,
        user_names: &HashMap<String, String>,
    ) -> kyomi_core::Result<LLMResponse> {
        let batch = self.inner.batch().ok_or_else(|| {
            kyomi_core::Error::Internal(format!(
                "batch mode is not supported by the {} provider; use realtime",
                self.provider_name
            ))
        })?;
        let index = self.ctx.call_seq.fetch_add(1, Ordering::SeqCst);
        self.answered_at(None);
        let key = &self.ctx.encryption_key;
        if matches!(self.hold_lease().await, Lease::Lost) {
            return Err(Self::lease_lost_error());
        }

        let body = batch.build_body(messages, tools, options, user_names);
        let past_deadline = Utc::now() >= self.ctx.deadline;

        // The nth call already has a row: this is a replay of an earlier attempt.
        let existing = store::find_call(&self.ctx.db, key, self.ctx.execution_id, index).await?;
        let call = match existing {
            Some(call) => {
                match call.state {
                    BatchCallState::Succeeded => {
                        let response = call.response.as_ref().ok_or_else(|| {
                            kyomi_core::Error::Internal("succeeded batch call has no stored response".into())
                        })?;
                        let parsed = batch.parse_response(response)?;
                        self.answered_at(Some(index));
                        return Ok(parsed);
                    }
                    // A realtime answer was already obtained for this position.
                    BatchCallState::Failed | BatchCallState::Expired | BatchCallState::Abandoned => {
                        if let Some(response) = &call.response {
                            let parsed = batch.parse_response(response)?;
                            self.answered_at(Some(index));
                            return Ok(parsed);
                        }
                        if call.state == BatchCallState::Abandoned {
                            // The deadline fallback, not a failure: no policy applies.
                            return self.realtime_and_keep(Some(&call), messages, tools, options, user_names).await;
                        }
                        let reason = call.error_message.clone().unwrap_or_else(|| format!("earlier batch call ended {}", call.state.as_str()));
                        return self.on_batch_failure(&call, reason, messages, tools, options, user_names).await;
                    }
                    BatchCallState::Submitting | BatchCallState::Pending => call,
                }
            }
            None => {
                if past_deadline {
                    // No time left to wait: this and every later call is realtime,
                    // and nothing is submitted. The call still gets a row, holding
                    // its realtime answer, so a restart during the tail replays it
                    // instead of paying for the model again.
                    let reason = "run reached its batch deadline; remaining calls ran in realtime";
                    store::note_fallback(&self.ctx.db, self.ctx.execution_id, reason).await?;
                    let row = store::begin_call(&self.ctx.db, key, self.ctx.execution_id, index, &self.provider_name, self.inner.model()).await?;
                    store::finish_call(&self.ctx.db, key, &row.call_id, BatchCallState::Abandoned, None, Some(reason)).await?;
                    return self.realtime_and_keep(Some(&row), messages, tools, options, user_names).await;
                }
                store::begin_call(&self.ctx.db, key, self.ctx.execution_id, index, &self.provider_name, self.inner.model()).await?
            }
        };

        let vendor_id = match &call.vendor_batch_id {
            Some(id) => id.clone(),
            None if past_deadline => {
                // Recorded but never submitted, and out of time.
                return self.on_deadline(batch, &call, messages, tools, options, user_names).await;
            }
            None => match batch.submit(&call.call_id, &body).await {
                Ok(id) => {
                    store::mark_submitted(&self.ctx.db, &call.call_id, &id).await?;
                    info!(execution_id = self.ctx.execution_id, batch_id = %id, "submitted watch batch");
                    id
                }
                Err(e) => {
                    // Never submitted: no vendor batch to wait for.
                    store::finish_call(&self.ctx.db, key, &call.call_id, BatchCallState::Failed, None, Some(&e.to_string())).await?;
                    return self
                        .on_batch_failure(&call, format!("batch submit failed: {e}"), messages, tools, options, user_names)
                        .await;
                }
            },
        };
        let call = BatchCall { vendor_batch_id: Some(vendor_id.clone()), ..call };
        if let Err(e) = store::sync_batch_ids(&self.ctx.db, self.ctx.execution_id).await {
            warn!(execution_id = self.ctx.execution_id, error = %e, "failed to record the batch id on the execution");
        }

        self.set_waiting(true).await;
        let outcome = loop {
            if Utc::now() >= self.ctx.deadline {
                break None;
            }
            if matches!(self.hold_lease().await, Lease::Lost) {
                return Err(Self::lease_lost_error());
            }
            match batch.poll(&vendor_id, &call.call_id).await {
                Ok(BatchPoll::Pending) => tokio::time::sleep(self.ctx.poll_interval).await,
                Ok(other) => break Some(other),
                // A transient poll error (already retried) must not lose a
                // run that is otherwise fine; keep waiting until the deadline.
                Err(e) if e.is_transient() => {
                    warn!(execution_id = self.ctx.execution_id, error = %e, "batch poll failed; will retry");
                    tokio::time::sleep(self.ctx.poll_interval).await;
                }
                Err(e) => break Some(BatchPoll::Failed(e.to_string())),
            }
        };
        self.set_waiting(false).await;

        match outcome {
            Some(BatchPoll::Succeeded(response)) => match batch.parse_response(&response) {
                Ok(parsed) => {
                    if store::finish_call(&self.ctx.db, key, &call.call_id, BatchCallState::Succeeded, Some(&response), None).await? {
                        self.answered_at(Some(index));
                    } else {
                        warn!(execution_id = self.ctx.execution_id, call_id = %call.call_id, "batch result not stored: the call was already decided");
                    }
                    Ok(parsed)
                }
                Err(e) => {
                    // A result that cannot be read is a failed batch, with the
                    // run's failure policy applied; it is not stored as a success.
                    let reason = format!("unreadable batch result: {e}");
                    store::finish_call(&self.ctx.db, key, &call.call_id, BatchCallState::Failed, None, Some(&reason)).await?;
                    self.on_batch_failure(&call, reason, messages, tools, options, user_names).await
                }
            },
            Some(BatchPoll::Failed(reason)) => {
                store::finish_call(&self.ctx.db, key, &call.call_id, BatchCallState::Failed, None, Some(&reason)).await?;
                self.on_batch_failure(&call, reason, messages, tools, options, user_names).await
            }
            Some(BatchPoll::Expired) => {
                let reason = "the provider batch expired before completing".to_string();
                store::finish_call(&self.ctx.db, key, &call.call_id, BatchCallState::Expired, None, Some(&reason)).await?;
                self.on_batch_failure(&call, reason, messages, tools, options, user_names).await
            }
            Some(BatchPoll::Pending) => unreachable!("pending never breaks the poll loop"),
            None => self.on_deadline(batch, &call, messages, tools, options, user_names).await,
        }
    }

    fn model(&self) -> &str {
        self.inner.model()
    }

    fn context_window(&self) -> u32 {
        self.inner.context_window()
    }

    fn context_window_source(&self) -> kyomi_core::llm_compaction::ContextWindowSource {
        self.inner.context_window_source()
    }
}

#[cfg(test)]
#[path = "batch_tool_calls_tests.rs"]
mod batch_tool_calls_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::anthropic::AnthropicClient;
    use crate::test_support::{anthropic_text_reply, FakeHttpServer, RecordedRequest};
    use serde_json::{json, Value};
    use std::sync::atomic::AtomicUsize;

    const KEY: [u8; 32] = [7u8; 32];

    struct Fixture {
        db: DbPool,
        execution_id: i32,
    }

    async fn fixture() -> Fixture {
        let db = crate::test_support::test_pool().await;
        crate::test_support::seed_user_and_workspace(&db).await;
        kyomi_core::db_execute!(
            db,
            "INSERT INTO watches (watch_id, workspace_id, created_by, name, prompt, schedule, enabled) \
             VALUES ('w1', 'ws-1', 'user-a', 'W', 'p', '0 9 * * *', 1)"
        )
        .unwrap();
        let e = kyomi_auth::watch_service::create_execution(&db, "w1", "W", "ws-1", kyomi_core::WatchMode::Alert, "user-a", kyomi_auth::watch_service::ExecutionOrigin::MANUAL)
            .await
            .unwrap();
        store::record_run_llm(
            &db,
            e.id,
            &store::RunLlm {
                provider: "anthropic",
                model: "claude-x",
                mode: "batch",
                deadline: None,
                fallback_reason: None,
                lease: Some(("me", Utc::now() + chrono::Duration::seconds(LEASE_TTL_SECONDS))),
                workspace_billed: false,
            },
        )
        .await
        .unwrap();
        Fixture { db, execution_id: e.id }
    }

    fn ctx(f: &Fixture, deadline_in: chrono::Duration, policy: BatchFailurePolicy) -> BatchRunContext {
        BatchRunContext {
            db: f.db.clone(),
            encryption_key: Arc::new(KEY),
            execution_id: f.execution_id,
            owner: "me".into(),
            deadline: Utc::now() + deadline_in,
            failure_policy: policy,
            poll_interval: Duration::from_millis(5),
            lease_lost: Arc::new(AtomicBool::new(false)),
            on_waiting: None,
            call_seq: Arc::new(AtomicI32::new(0)),
        }
    }

    fn provider(server: &FakeHttpServer, ctx: BatchRunContext) -> BatchingProvider {
        let client = AnthropicClient::with_base_url("k".into(), Some("claude-x".into()), server.base_url.clone()).unwrap();
        BatchingProvider::new(Box::new(client), "anthropic", ctx)
    }

    fn msgs() -> Vec<Message> {
        vec![Message::system("sys"), Message::user("check")]
    }

    async fn call(p: &BatchingProvider) -> kyomi_core::Result<LLMResponse> {
        p.complete(&msgs(), &[], &RequestOptions::new(256), &HashMap::new()).await
    }

    /// An Anthropic fake: `polls_pending` in-progress polls, then `end`.
    fn anthropic_batches(polls_pending: usize, end: &'static str) -> (impl Fn(&RecordedRequest) -> (u16, String), Arc<AtomicUsize>) {
        let polls = Arc::new(AtomicUsize::new(0));
        let p = polls.clone();
        (
            move |req: &RecordedRequest| match (req.method.as_str(), req.path.as_str()) {
                ("POST", "/v1/messages/batches") => (200, json!({"id": "msgbatch_1", "processing_status": "in_progress"}).to_string()),
                ("GET", "/v1/messages/batches/msgbatch_1") => {
                    if p.fetch_add(1, Ordering::SeqCst) < polls_pending {
                        (200, json!({"processing_status": "in_progress"}).to_string())
                    } else {
                        let host = req.headers.get("host").cloned().unwrap_or_default();
                        (200, json!({"processing_status": "ended", "results_url": format!("http://{host}/results")}).to_string())
                    }
                }
                ("GET", "/results") => {
                    let id = req.headers.get("x-test-custom-id").cloned();
                    let _ = id;
                    (200, end.to_string())
                }
                ("POST", "/v1/messages") => (200, anthropic_text_reply("realtime answer")),
                ("POST", "/v1/messages/batches/msgbatch_1/cancel") => (200, json!({"processing_status": "canceling"}).to_string()),
                _ => (404, "{}".into()),
            },
            polls,
        )
    }

    /// The results line must carry the call's own custom_id; look it up from the DB.
    async fn ended_line(f: &Fixture, text: &str) -> &'static str {
        let row: (String,) = sqlx::query_as("SELECT call_id FROM watch_batch_calls LIMIT 1")
            .fetch_one(kyomi_test_db::sqlite_pool(&f.db))
            .await
            .unwrap();
        Box::leak(
            json!({"custom_id": row.0, "result": {"type": "succeeded", "message": serde_json::from_str::<Value>(&anthropic_text_reply(text)).unwrap()}})
                .to_string()
                .into_boxed_str(),
        )
    }

    fn count(server: &FakeHttpServer, method: &str, path: &str) -> usize {
        server.requests().iter().filter(|r| r.method == method && r.path == path).count()
    }

    /// Wait for the submitted batch's id to be saved: only then does a new
    /// life resume it. The request reaching the server is not enough.
    async fn batch_id_recorded(f: &Fixture) {
        tokio::time::timeout(Duration::from_secs(20), async {
            while !store::batch_ids(&f.db, f.execution_id).await.unwrap().iter().any(|id| id == "msgbatch_1") {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the first life never recorded its batch");
    }

    #[tokio::test]
    async fn a_batch_call_submits_waits_returns_the_response_and_records_it() {
        let f = fixture().await;
        // The custom_id is only known after the row exists, so serve the
        // results line lazily from the DB via a pre-registered call id.
        let line = {
            let c = store::begin_call(&f.db, &KEY, f.execution_id, 0, "anthropic", "claude-x").await.unwrap();
            Box::leak(
                json!({"custom_id": c.call_id, "result": {"type": "succeeded", "message": serde_json::from_str::<Value>(&anthropic_text_reply("batched answer")).unwrap()}})
                    .to_string()
                    .into_boxed_str(),
            ) as &'static str
        };
        let (handler, polls) = anthropic_batches(2, line);
        let server = FakeHttpServer::start(handler).await;
        let p = provider(&server, ctx(&f, chrono::Duration::hours(1), BatchFailurePolicy::RealtimeRetry));

        let r = call(&p).await.unwrap();
        assert_eq!(r.content, "batched answer");
        assert_eq!(polls.load(Ordering::SeqCst), 3, "two in-progress polls then the ended poll");
        assert_eq!(count(&server, "POST", "/v1/messages/batches"), 1);
        assert_eq!(count(&server, "POST", "/v1/messages"), 0, "no realtime call on the happy path");

        let e = kyomi_auth::watch_service::get_execution_by_id_only(&f.db, f.execution_id, "ws-1", "user-a").await.unwrap().unwrap();
        assert_eq!(e.status, kyomi_core::WatchExecutionStatus::Running, "back to running after the wait");
        assert_eq!(e.batch_ids.as_deref(), Some(r#"["msgbatch_1"]"#));
        assert_eq!(e.llm_mode.as_deref(), Some("batch"));
    }

    #[tokio::test]
    async fn the_run_shows_waiting_on_batch_while_the_batch_is_pending() {
        let f = fixture().await;
        let (handler, _) = anthropic_batches(usize::MAX, "");
        let server = FakeHttpServer::start(handler).await;
        let p = provider(&server, ctx(&f, chrono::Duration::hours(1), BatchFailurePolicy::RealtimeRetry));
        let task = tokio::spawn(async move { call(&p).await });
        let status = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let e = kyomi_auth::watch_service::get_execution_by_id_only(&f.db, f.execution_id, "ws-1", "user-a").await.unwrap().unwrap();
                if e.status == kyomi_core::WatchExecutionStatus::WaitingBatch {
                    break e.status;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the run never showed waiting_batch");
        assert_eq!(status, kyomi_core::WatchExecutionStatus::WaitingBatch);
        task.abort();
    }

    #[tokio::test]
    async fn a_restarted_run_answers_finished_calls_from_the_cache_without_any_request() {
        let f = fixture().await;
        let c = store::begin_call(&f.db, &KEY, f.execution_id, 0, "anthropic", "claude-x").await.unwrap();
        store::mark_submitted(&f.db, &c.call_id, "msgbatch_old").await.unwrap();
        store::finish_call(&f.db, &KEY, &c.call_id, BatchCallState::Succeeded, Some(&serde_json::from_str(&anthropic_text_reply("from the first life")).unwrap()), None).await.unwrap();

        let server = FakeHttpServer::start(|_| (500, "{}".into())).await;
        let p = provider(&server, ctx(&f, chrono::Duration::hours(1), BatchFailurePolicy::RealtimeRetry));
        assert_eq!(call(&p).await.unwrap().content, "from the first life");
        assert!(server.requests().is_empty(), "a cached call must not touch the network");
    }

    #[tokio::test]
    async fn a_restart_mid_wait_resumes_polling_the_same_vendor_batch_and_never_resubmits() {
        let f = fixture().await;
        // First life: the batch is submitted and never finishes before the "crash".
        let (h1, _) = anthropic_batches(usize::MAX, "");
        let s1 = FakeHttpServer::start(h1).await;
        let p1 = provider(&s1, ctx(&f, chrono::Duration::hours(1), BatchFailurePolicy::RealtimeRetry));
        let t = tokio::spawn(async move { call(&p1).await });
        batch_id_recorded(&f).await;
        t.abort(); // the process dies mid-wait
        assert_eq!(count(&s1, "POST", "/v1/messages/batches"), 1);

        // Second life (a new provider over the same durable state): the batch has ended.
        let line = ended_line(&f, "after the restart").await;
        let (h2, _) = anthropic_batches(0, line);
        let s2 = FakeHttpServer::start(h2).await;
        let p2 = provider(&s2, ctx(&f, chrono::Duration::hours(1), BatchFailurePolicy::RealtimeRetry));
        assert_eq!(call(&p2).await.unwrap().content, "after the restart");
        assert_eq!(count(&s2, "POST", "/v1/messages/batches"), 0, "the resumed run must not submit a second batch");
        assert_eq!(store::batch_ids(&f.db, f.execution_id).await.unwrap(), vec!["msgbatch_1"]);
    }

    #[tokio::test]
    async fn a_failed_batch_retries_once_in_realtime_under_the_default_policy_and_records_why() {
        let f = fixture().await;
        let (handler, _) = anthropic_batches(0, "");
        let server = FakeHttpServer::start(move |req: &RecordedRequest| {
            if req.path == "/results" {
                // custom_id patched below via DB lookup is not possible here; an
                // empty results body means "no result for this request" -> failed.
                (200, String::new())
            } else {
                handler(req)
            }
        })
        .await;
        let p = provider(&server, ctx(&f, chrono::Duration::hours(1), BatchFailurePolicy::RealtimeRetry));
        let r = call(&p).await.unwrap();
        assert_eq!(r.content, "realtime answer");
        assert_eq!(count(&server, "POST", "/v1/messages"), 1, "exactly one realtime retry");
        let e = kyomi_auth::watch_service::get_execution_by_id_only(&f.db, f.execution_id, "ws-1", "user-a").await.unwrap().unwrap();
        assert!(e.batch_fallback_reason.unwrap().contains("no result"));
    }

    #[tokio::test]
    async fn a_failed_batch_fails_the_call_under_the_error_policy_and_never_goes_realtime() {
        let f = fixture().await;
        let (handler, _) = anthropic_batches(0, "");
        let server = FakeHttpServer::start(move |req: &RecordedRequest| if req.path == "/results" { (200, String::new()) } else { handler(req) }).await;
        let p = provider(&server, ctx(&f, chrono::Duration::hours(1), BatchFailurePolicy::Error));
        let err = call(&p).await.unwrap_err();
        assert!(err.to_string().contains("watch batch failed"), "{err}");
        assert_eq!(count(&server, "POST", "/v1/messages"), 0);
    }

    #[tokio::test]
    async fn a_batch_still_pending_at_the_deadline_is_cancelled_and_the_rest_of_the_run_is_realtime() {
        let f = fixture().await;
        let (handler, _) = anthropic_batches(usize::MAX, "");
        let server = FakeHttpServer::start(handler).await;
        let p = provider(&server, ctx(&f, chrono::Duration::milliseconds(1500), BatchFailurePolicy::Error));
        // Even under the Error policy the deadline guard falls back: it is not a failure.
        assert_eq!(call(&p).await.unwrap().content, "realtime answer");
        assert_eq!(count(&server, "POST", "/v1/messages/batches/msgbatch_1/cancel"), 1, "the batch is cancelled");
        assert_eq!(count(&server, "POST", "/v1/messages"), 1);

        // Later calls of the same run never batch again.
        let other = vec![Message::system("sys"), Message::user("a different second request")];
        p.complete(&other, &[], &RequestOptions::new(256), &HashMap::new()).await.unwrap();
        assert_eq!(count(&server, "POST", "/v1/messages/batches"), 1, "no new batch after the deadline fallback");
        assert_eq!(count(&server, "POST", "/v1/messages"), 2);
        let e = kyomi_auth::watch_service::get_execution_by_id_only(&f.db, f.execution_id, "ws-1", "user-a").await.unwrap().unwrap();
        assert!(e.batch_fallback_reason.unwrap().contains("next scheduled run"));
    }

    #[tokio::test]
    async fn a_run_whose_lease_was_taken_stops_without_touching_the_provider_or_the_record() {
        let f = fixture().await;
        // Another instance claimed the run.
        kyomi_core::db_execute!(
            f.db,
            "UPDATE watch_executions SET lease_owner = 'someone-else', lease_expires_at = $1 WHERE id = $2",
            Utc::now() + chrono::Duration::seconds(120),
            f.execution_id
        )
        .unwrap();
        let (handler, _) = anthropic_batches(0, "");
        let server = FakeHttpServer::start(handler).await;
        let c = ctx(&f, chrono::Duration::hours(1), BatchFailurePolicy::RealtimeRetry);
        let flag = c.lease_lost.clone();
        let p = provider(&server, c);
        assert!(call(&p).await.is_err());
        assert!(flag.load(Ordering::SeqCst), "the lease loss is signalled to the caller");
        assert!(server.requests().is_empty(), "a displaced instance must not submit or call realtime");
    }

    #[tokio::test]
    async fn an_unsupported_provider_is_an_error_not_a_silent_realtime_call() {
        let f = fixture().await;
        let server = FakeHttpServer::start(|_| (200, "{}".into())).await;
        // An OpenAI-compatible endpoint that is not OpenRouter has no batch API.
        let plain = crate::openai::OpenAIProvider::new("k".into(), Some("m".into()), Some(server.base_url.clone())).unwrap();
        let p = BatchingProvider::new(Box::new(plain), "openai", ctx(&f, chrono::Duration::hours(1), BatchFailurePolicy::RealtimeRetry));
        assert!(call(&p).await.unwrap_err().to_string().contains("not supported"));
        assert!(server.requests().is_empty());
    }

    #[tokio::test]
    async fn a_replayed_call_whose_request_drifted_still_resumes_the_same_batch_and_never_resubmits() {
        let f = fixture().await;
        // First life submitted the call for position 0 with one request ...
        let (h1, _) = anthropic_batches(usize::MAX, "");
        let s1 = FakeHttpServer::start(h1).await;
        let p1 = provider(&s1, ctx(&f, chrono::Duration::hours(1), BatchFailurePolicy::RealtimeRetry));
        let t = tokio::spawn(async move { call(&p1).await });
        batch_id_recorded(&f).await;
        t.abort();

        // ... and the replay builds a *different* request for position 0 (a
        // replayed tool result changed). It must poll the recorded batch.
        let line = ended_line(&f, "answer to the original").await;
        let (h2, _) = anthropic_batches(0, line);
        let s2 = FakeHttpServer::start(h2).await;
        let p2 = provider(&s2, ctx(&f, chrono::Duration::hours(1), BatchFailurePolicy::RealtimeRetry));
        let drifted = vec![Message::system("sys"), Message::user("check, with different replayed data")];
        let r = p2.complete(&drifted, &[], &RequestOptions::new(256), &HashMap::new()).await.unwrap();
        assert_eq!(r.content, "answer to the original");
        assert_eq!(count(&s2, "POST", "/v1/messages/batches"), 0, "a drifted request must not resubmit a paid batch");
        assert_eq!(store::batch_ids(&f.db, f.execution_id).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_replayed_deadline_fallback_is_answered_from_the_stored_realtime_response_even_under_the_error_policy() {
        let f = fixture().await;
        // Life 1: deadline hit, answered in realtime, response kept.
        let (handler, _) = anthropic_batches(usize::MAX, "");
        let s1 = FakeHttpServer::start(handler).await;
        let p1 = provider(&s1, ctx(&f, chrono::Duration::milliseconds(1500), BatchFailurePolicy::Error));
        assert_eq!(call(&p1).await.unwrap().content, "realtime answer");
        assert_eq!(count(&s1, "POST", "/v1/messages"), 1);

        // Life 2 (a resume): the same position is served from the row, no HTTP at all.
        let s2 = FakeHttpServer::start(|_| (500, "{}".into())).await;
        let p2 = provider(&s2, ctx(&f, chrono::Duration::milliseconds(1500), BatchFailurePolicy::Error));
        assert_eq!(call(&p2).await.unwrap().content, "realtime answer");
        assert!(s2.requests().is_empty(), "the kept fallback response must be replayed without a model call");
    }

    #[tokio::test]
    async fn a_call_with_no_time_left_goes_straight_to_realtime_without_submitting() {
        let f = fixture().await;
        let (handler, _) = anthropic_batches(0, "");
        let server = FakeHttpServer::start(handler).await;
        let p = provider(&server, ctx(&f, chrono::Duration::seconds(-1), BatchFailurePolicy::RealtimeRetry));
        assert_eq!(call(&p).await.unwrap().content, "realtime answer");
        assert_eq!(count(&server, "POST", "/v1/messages/batches"), 0, "nothing is submitted after the deadline");
        assert_eq!(count(&server, "POST", "/v1/messages"), 1);
    }

    #[tokio::test]
    async fn the_heartbeat_keeps_the_lease_alive_and_signals_when_another_instance_takes_it() {
        let f = fixture().await;
        TEST_POLL_MS.store(5, Ordering::Relaxed);
        let lost = Arc::new(AtomicBool::new(false));
        let _hb = LeaseHeartbeat::start(f.db.clone(), f.execution_id, "me".into(), lost.clone());
        // Let the lease nearly lapse; the heartbeat must extend it.
        kyomi_core::db_execute!(f.db, "UPDATE watch_executions SET lease_expires_at = $1 WHERE id = $2", Utc::now() + chrono::Duration::milliseconds(50), f.execution_id).unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;
        let runs = store::resumable_runs(&f.db, Utc::now(), 10).await.unwrap();
        assert!(runs.is_empty(), "a heartbeating run is never resumable");
        assert!(!lost.load(Ordering::SeqCst));

        // Another instance takes over: the heartbeat reports the loss.
        kyomi_core::db_execute!(f.db, "UPDATE watch_executions SET lease_owner = 'someone-else', lease_expires_at = $1 WHERE id = $2", Utc::now() + chrono::Duration::seconds(120), f.execution_id).unwrap();
        tokio::time::timeout(Duration::from_secs(20), async {
            while !lost.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the heartbeat never noticed the takeover");
    }

    /// The run's billing row as the ledger builds it from the calls stored so far.
    async fn run_row(f: &Fixture, calls: i32) -> Option<kyomi_core::models::ApiUsageInsert> {
        let mut stored = Vec::new();
        for i in 0..calls {
            if let Some(c) = store::find_call(&f.db, &KEY, f.execution_id, i).await.unwrap()
                && let Some(response) = c.response
            {
                stored.push(store::StoredResponse { provider: c.provider, model: c.model, response });
            }
        }
        let billing = RunBilling { is_byok: false, provider: "anthropic", model: "claude-x", component: "kyomi_watch" };
        batch_run_row(&stored, &billing).unwrap()
    }

    #[tokio::test]
    async fn each_live_call_is_in_the_runs_row_once_and_a_replay_adds_nothing() {
        let f = fixture().await;
        let (handler, _) = anthropic_batches(0, "");
        let server = FakeHttpServer::start(handler).await;
        // Position 0: a realtime answer (past the deadline); usage 11 in / 7 out.
        let p = provider(&server, ctx(&f, chrono::Duration::seconds(-1), BatchFailurePolicy::RealtimeRetry));
        call(&p).await.unwrap();
        let first = run_row(&f, 1).await.unwrap();
        assert_eq!((first.input_tokens, first.output_tokens), (11, 7));

        // A restart replays position 0 from its row: the run's row is unchanged.
        let p2 = provider(&server, ctx(&f, chrono::Duration::seconds(-1), BatchFailurePolicy::RealtimeRetry));
        call(&p2).await.unwrap();
        assert_eq!(run_row(&f, 1).await.unwrap(), first, "a replayed call must not add usage");

        // A new position adds its own.
        let other = vec![Message::system("sys"), Message::user("second")];
        p2.complete(&other, &[], &RequestOptions::new(256), &HashMap::new()).await.unwrap();
        let both = run_row(&f, 2).await.unwrap();
        assert_eq!((both.input_tokens, both.output_tokens), (22, 14));
    }

    fn anthropic_message(tier: Option<&str>, input: u64, output: u64) -> store::StoredResponse {
        let mut usage = json!({"input_tokens": input, "output_tokens": output});
        if let Some(t) = tier {
            usage["service_tier"] = json!(t);
        }
        store::StoredResponse {
            provider: "anthropic".into(),
            model: "claude-haiku-5-5".into(),
            response: json!({"id": "m", "type": "message", "role": "assistant", "model": "claude-haiku-5-5",
                             "content": [{"type": "text", "text": "x"}], "stop_reason": "end_turn", "usage": usage}),
        }
    }

    fn billing() -> RunBilling<'static> {
        RunBilling { is_byok: false, provider: "anthropic", model: "claude-haiku-5-5", component: "kyomi_watch" }
    }

    /// A run that mixes a batch result with the realtime answer that replaced a
    /// failed batch is billed once, each at its own tier: the batch call at half
    /// price, the realtime fallback at the standard price.
    #[test]
    fn a_batch_call_and_a_realtime_fallback_are_each_billed_once_at_their_own_tier() {
        use crate::anthropic_pricing::{price_call, CallTokens};
        let calls = [anthropic_message(Some("batch"), 1000, 200), anthropic_message(Some("standard"), 1000, 200)];
        let row = batch_run_row(&calls, &billing()).unwrap().unwrap();
        assert_eq!((row.input_tokens, row.output_tokens), (2000, 400));
        let one = price_call("claude-haiku-5-5", CallTokens { input: 1000, output: 200, ..Default::default() }).cost_usd;
        let expected = (one * 0.5 + one) * crate::usage_ledger::AI_COST_MULTIPLIER;
        assert!((row.cost_estimate - expected).abs() < 1e-12, "{} vs {expected}", row.cost_estimate);
        let metadata: Value = serde_json::from_str(row.extra_metadata.as_deref().unwrap()).unwrap();
        let tiers: Vec<_> = metadata["calls"].as_array().unwrap().iter().map(|c| c["service_tier"].clone()).collect();
        assert_eq!(tiers, vec![json!("batch"), json!("standard")]);
        // A run with no stored response has nothing to bill.
        assert!(batch_run_row(&[], &billing()).unwrap().is_none());
    }

    #[test]
    fn an_openrouter_result_is_billed_at_the_cost_the_provider_reported() {
        let call = store::StoredResponse {
            provider: "openai".into(),
            model: "anthropic/claude-haiku-5.5".into(),
            response: json!({"choices": [{"message": {"content": "x"}, "finish_reason": "stop"}],
                             "usage": {"prompt_tokens": 20, "completion_tokens": 9, "cost": 0.01}}),
        };
        let row = batch_run_row(&[call], &billing()).unwrap().unwrap();
        assert_eq!((row.input_tokens, row.output_tokens), (20, 9));
        assert!((row.cost_estimate - 0.01 * crate::usage_ledger::AI_COST_MULTIPLIER).abs() < 1e-12);
        let byok = RunBilling { is_byok: true, ..billing() };
        let call = store::StoredResponse {
            provider: "openai".into(),
            model: "m".into(),
            response: json!({"choices": [{"message": {"content": "x"}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 20, "completion_tokens": 9, "cost": 0.01}}),
        };
        let row = batch_run_row(&[call], &byok).unwrap().unwrap();
        assert_eq!((row.cost_estimate, row.provider_cost_usd), (0.0, Some(0.01)), "a workspace's own key costs Kyomi credits nothing");
    }

    #[test]
    fn a_stored_response_from_a_provider_with_no_parser_is_an_error_never_a_free_run() {
        let call = store::StoredResponse { provider: "gemini".into(), model: "m".into(), response: json!({}) };
        let err = batch_run_row(&[call], &billing()).unwrap_err();
        assert!(err.to_string().contains("cannot price"), "{err}");
    }

    #[tokio::test]
    async fn the_realtime_tail_after_the_deadline_is_durable_and_replayed_without_a_model_call() {
        let f = fixture().await;
        let (handler, _) = anthropic_batches(0, "");
        let s1 = FakeHttpServer::start(handler).await;
        let p1 = provider(&s1, ctx(&f, chrono::Duration::seconds(-1), BatchFailurePolicy::RealtimeRetry));
        assert_eq!(call(&p1).await.unwrap().content, "realtime answer");
        assert_eq!(count(&s1, "POST", "/v1/messages"), 1);

        // After a restart the same position is served from its row.
        let s2 = FakeHttpServer::start(|_| (500, "{}".into())).await;
        let p2 = provider(&s2, ctx(&f, chrono::Duration::seconds(-1), BatchFailurePolicy::RealtimeRetry));
        assert_eq!(call(&p2).await.unwrap().content, "realtime answer");
        assert!(s2.requests().is_empty(), "a tail call already answered must not be paid for twice");
    }
}
