// SPDX-License-Identifier: AGPL-3.0-or-later

//! Watch scheduler — background poller that finds due watches and executes them.
//!
//! Ports Python's `WatchPoller` from `watch_scheduler.py`.
//!
//! # Architecture
//!
//! The scheduler runs as a `tokio::spawn` background task inside the API server.
//! It polls the database every 30 seconds for watches whose `next_run_at` has passed,
//! claims them via compare-and-swap on `next_run_at`, and spawns execution tasks.
//!
//! ## Multi-pod safety
//!
//! Compare-and-swap on `watches.next_run_at` guarantees at-most-once execution
//! across multiple Kubernetes replicas. No Redis locks needed.
//!
//! ## Lifecycle
//!
//! 1. On startup: `check_missed_executions()` — catches up watches that were missed
//!    while the server was down (within last 24h), scheduling them with random jitter
//!    to avoid thundering herd.
//! 2. Poll loop: Every 30s, find due watches, claim via CAS, spawn executions.
//! 3. Daily cleanup: Permanently delete alerts soft-deleted >30 days ago, clean up
//!    expired refresh tokens.
//! 4. Graceful shutdown: Cancel token stops the loop, wait for active executions
//!    (30s timeout), mark any still-running executions as "error".

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use rand::Rng;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use kyomi_auth::email_service::EmailService;
use kyomi_auth::watch_batch_service;
use kyomi_auth::watch_service;
use kyomi_auth::websocket::WebSocketManager;
use kyomi_core::platform::PlatformRegistry;
use kyomi_core::{Config, DbPool, KVPool};
use kyomi_embed::LazyEmbedding;

use crate::watch_execution::{self, RunKind};

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// How often the scheduler polls for due watches (in seconds).
const POLL_INTERVAL_SECONDS: u64 = 30;

/// Maximum time to wait for active executions during shutdown.
const SHUTDOWN_TIMEOUT_SECONDS: u64 = 30;

/// How old a missed execution can be before we ignore it (24 hours).
const MISSED_EXECUTION_CUTOFF_HOURS: i64 = 24;

/// Minimum random jitter for catch-up scheduling (seconds).
const CATCHUP_JITTER_MIN: u64 = 30;

/// Maximum random jitter for catch-up scheduling (seconds).
const CATCHUP_JITTER_MAX: u64 = 90;

/// How often to run cleanup (24 hours in seconds).
const CLEANUP_INTERVAL_SECONDS: u64 = 86400;

/// Soft-deleted alerts older than this are permanently deleted (30 days).
const DELETED_ALERT_RETENTION_DAYS: i64 = 30;

/// Executions stuck in 'running' longer than this are considered orphaned (minutes).
const ORPHAN_EXECUTION_THRESHOLD_MINUTES: i64 = 30;

// ---------------------------------------------------------------------------
// WatchScheduler
// ---------------------------------------------------------------------------

/// A watch execution task running on this instance.
struct ActiveExecution {
    handle: JoinHandle<()>,
    /// The durable execution row this task owns; `None` for a manual run that
    /// has not created one yet (and must never be failed by scheduler shutdown).
    execution_id: Option<i32>,
}

/// Background watch scheduler with compare-and-swap distributed locking.
///
/// Polls the database every 30s for due watches, claims them via CAS on
/// `watches.next_run_at`, and spawns execution tasks.
pub struct WatchScheduler {
    db: DbPool,
    kv: KVPool,
    encryption_key: Arc<[u8; 32]>,
    embedding: LazyEmbedding,
    ws_manager: WebSocketManager,
    config: Arc<Config>,
    email_service: EmailService,
    connect_registry: Option<kyomi_datasource_server::ConnectRegistry>,
    mcp: std::sync::Arc<kyomi_auth::mcp_connection_oauth::McpAuthorizer>,
    platforms: Arc<PlatformRegistry>,
    cancel: CancellationToken,
    /// Tracks running watch execution tasks by watch_id, with the execution
    /// row id each local task owns so shutdown only fails this instance's runs.
    active_executions: Arc<Mutex<HashMap<String, ActiveExecution>>>,
    /// Tracks when we last ran cleanup.
    last_cleanup: Arc<Mutex<Option<Instant>>>,
}

/// How long past its own deadline a batch-mode run may still be unfinished
/// before it is stopped: the realtime tail budget (10 minutes) plus slack.
const BATCH_REAP_GRACE_MINUTES: i64 = 40;

/// Dependencies required to construct a [`WatchScheduler`].
///
/// Packaged into a struct to keep the constructor signature under clippy's
/// `too_many_arguments` threshold while keeping every field explicit at
/// the call site.
pub struct WatchSchedulerDeps {
    pub db: DbPool,
    pub kv: KVPool,
    pub encryption_key: Arc<[u8; 32]>,
    pub embedding: LazyEmbedding,
    pub ws_manager: WebSocketManager,
    pub config: Arc<Config>,
    pub email_service: EmailService,
    pub connect_registry: Option<kyomi_datasource_server::ConnectRegistry>,
    pub mcp: std::sync::Arc<kyomi_auth::mcp_connection_oauth::McpAuthorizer>,
    pub platforms: Arc<PlatformRegistry>,
    pub cancel: CancellationToken,
}

impl WatchScheduler {
    /// Create a new `WatchScheduler`.
    pub fn new(deps: WatchSchedulerDeps) -> Self {
        Self {
            db: deps.db,
            kv: deps.kv,
            encryption_key: deps.encryption_key,
            embedding: deps.embedding,
            ws_manager: deps.ws_manager,
            config: deps.config,
            email_service: deps.email_service,
            connect_registry: deps.connect_registry,
            mcp: deps.mcp,
            platforms: deps.platforms,
            cancel: deps.cancel,
            active_executions: Arc::new(Mutex::new(HashMap::new())),
            last_cleanup: Arc::new(Mutex::new(None)),
        }
    }

    /// Start the scheduler as a background task.
    ///
    /// Runs missed execution recovery, then enters the poll loop.
    /// Returns a `JoinHandle` that completes when the scheduler exits.
    pub fn start(self: Arc<Self>) -> JoinHandle<()> {
        tokio::spawn(async move {
            // Run missed execution recovery before entering the poll loop
            self.check_missed_executions().await;
            self.recover_orphaned_executions().await;

            info!("Watch scheduler started (poll interval: {POLL_INTERVAL_SECONDS}s)");

            self.poll_loop().await;

            info!("Watch scheduler exited");
        })
    }

    /// Main poll loop — runs until the cancel token is triggered.
    ///
    /// Each iteration:
    /// 1. Clean up finished tasks from `active_executions`
    /// 2. Poll for due watches and claim them via CAS
    /// 3. Run daily cleanup if due
    /// 4. Sleep for POLL_INTERVAL or until cancelled
    async fn poll_loop(self: &Arc<Self>) {
        loop {
            // Run one poll cycle
            if let Err(e) = self.poll_due_watches().await {
                error!(error = %e, "Error in watch poll loop");
            }

            // Resume batch-mode runs whose driver is gone
            self.resume_batch_runs().await;

            // Recover any executions orphaned by a crashed pod
            self.recover_orphaned_executions().await;

            // Run cleanup if due
            if let Err(e) = self.maybe_run_cleanup().await {
                error!(error = %e, "Error in watch cleanup");
            }

            // Wait for the next poll interval, or cancel
            tokio::select! {
                _ = self.cancel.cancelled() => {
                    info!("Watch scheduler received cancel signal");
                    break;
                }
                _ = tokio::time::sleep(Duration::from_secs(POLL_INTERVAL_SECONDS)) => {
                    // Normal timeout — continue polling
                }
            }
        }
    }

    /// Find watches where `next_run_at <= NOW()` and claim them via compare-and-swap.
    ///
    /// For each due watch:
    /// 1. Skip if already in `active_executions`
    /// 2. Clear a stale failure latch after an observed successful run
    ///    (rolling-deploy/crash cleanup)
    /// 3. Skip while a batch run of the watch is unfinished
    /// 4. Cancel a stale pending retry after an observed successful run
    /// 5. Compute new `next_run_at` from cron schedule
    /// 6. Atomically claim the occurrence and create its execution row via
    ///    `claim_due_watch_run`; spawn and track it in `active_executions`
    /// 7. If the claim loses: another pod claimed it or the watch changed, skip
    async fn poll_due_watches(&self) -> Result<(), String> {
        // Clean up finished executions from tracking map
        self.clean_finished_executions().await;

        // Query for due watches, filtering out any whose workspace's
        // billing is lapsed (KYO-805) — see `due_watches_to_execute`.
        let due_watches: Vec<DueWatch> =
            due_watches_to_execute(&self.db, self.config.self_hosted, Utc::now()).await?;

        if due_watches.is_empty() {
            return Ok(());
        }

        info!(count = due_watches.len(), "Found due watches");

        for watch in due_watches {
            let watch_id = &watch.watch_id;

            // Skip if already executing
            {
                let active = self.active_executions.lock().await;
                if active.contains_key(watch_id) {
                    continue;
                }
            }

            // A successful last run: success itself, or an alert run whose
            // LLM ran and found nothing to report. An LLM-not-configured skip
            // also stores `no_alert` without running, so it is not a success.
            let last_run_succeeded = match watch.last_run_status {
                Some(kyomi_core::WatchExecutionStatus::Success) => true,
                Some(kyomi_core::WatchExecutionStatus::NoAlert) => {
                    match watch_service::latest_run_is_llm_no_alert(&self.db, watch_id).await {
                        Ok(v) => v,
                        Err(e) => {
                            error!(watch_id = %watch_id, error = %e, "Failed to classify the latest watch run");
                            false
                        }
                    }
                }
                _ => false,
            };

            // An old server during a rolling deploy (or a crash before this
            // pod saw the success) may leave the failure latch set after a
            // successful run. Clear it before the next scheduled failure can
            // start a new streak.
            if watch.failure_notified
                && last_run_succeeded
                && let Err(e) = watch_service::clear_failure_notification(&self.db, watch_id).await
            {
                error!(watch_id = %watch_id, error = %e, "Failed to clear stale failure email latch");
            }

            // A batch-mode run of this watch that has not finished blocks the
            // next occurrence: it is left due (not advanced) and picked up
            // once the run ends, so occurrences never overlap or get lost.
            match watch_batch_service::has_unfinished_batch_run(&self.db, watch_id).await {
                Ok(true) => {
                    tracing::debug!(watch_id = %watch_id, "Skipping due watch: a batch run is still outstanding");
                    continue;
                }
                Ok(false) => {}
                Err(e) => {
                    error!(watch_id = %watch_id, error = %e, "Failed to check for an outstanding batch run");
                    continue;
                }
            }

            // A success (including one from an old server during a rolling
            // deploy) means any still-pending retry is stale. If its retry
            // time was pulled earlier than the next cron run, cancel it and
            // restore the normal next run; if the normal next run is due now,
            // treat this occurrence as a normal scheduled run, not a retry.
            let mut is_retry = watch.retry_pending;
            if watch.retry_pending && last_run_succeeded {
                let base = watch.last_run_at.unwrap_or_else(Utc::now);
                match watch_service::calculate_next_run_in_timezone_after(
                    &watch.schedule,
                    watch.timezone.as_deref(),
                    base,
                ) {
                    Ok(normal_next) if normal_next > Utc::now() => {
                        let bool_false = kyomi_core::sql_compat::bool_false(self.db.is_postgres());
                        let bool_true = kyomi_core::sql_compat::bool_true(self.db.is_postgres());
                        let sql = format!(
                            "UPDATE watches SET next_run_at = $1, retry_pending = {bool_false} \
                             WHERE watch_id = $2 AND next_run_at = $3 AND retry_pending = {bool_true}"
                        );
                        match kyomi_core::db_execute!(
                            self.db,
                            sqlx::AssertSqlSafe(sql),
                            normal_next,
                            watch_id as &str,
                            watch.next_run_at
                        ) {
                            Ok(res) if res.rows_affected() == 1 => {
                                info!(
                                    watch_id = %watch_id,
                                    next_run_at = %normal_next,
                                    "Cancelled a stale pending retry after a successful run"
                                );
                            }
                            Ok(_) => {}
                            Err(e) => {
                                error!(watch_id = %watch_id, error = %e, "Failed to cancel a stale pending retry");
                            }
                        }
                        continue;
                    }
                    Ok(_) => {
                        is_retry = false;
                    }
                    Err(e) => {
                        error!(watch_id = %watch_id, error = %e, "Invalid cron schedule for watch");
                        continue;
                    }
                }
            }

            // Compute new next_run_at from cron schedule
            let new_next_run = match watch_service::calculate_next_run_in_timezone(&watch.schedule, watch.timezone.as_deref()) {
                Ok(next) => next,
                Err(e) => {
                    error!(watch_id = %watch_id, error = %e, "Invalid cron schedule for watch");
                    continue;
                }
            };

            // Compare-and-swap and create the durable execution record in one
            // transaction: only this pod gets to execute if it wins, and a
            // crash right after the claim is recoverable by orphan recovery.
            match watch_service::claim_due_watch_run(
                &self.db,
                watch_id,
                watch.next_run_at,
                watch.retry_pending,
                new_next_run,
                is_retry,
            )
            .await
            {
                Ok(Some(claimed)) => {
                    info!(
                        watch_id = %watch_id,
                        execution_id = claimed.execution_id,
                        is_retry,
                        "Claimed watch, spawning execution"
                    );
                    self.spawn_watch_run(
                        watch_id,
                        RunKind::ScheduledPrepared {
                            execution_id: claimed.execution_id,
                            is_retry,
                        },
                    )
                    .await;
                }
                Ok(None) => {
                    // Another pod claimed it or the watch changed; skip.
                }
                Err(e) => {
                    error!(
                        watch_id = %watch_id,
                        error = %e,
                        "Failed to claim watch occurrence"
                    );
                }
            }
        }

        Ok(())
    }

    /// Spawn one watch execution task and track it in `active_executions`.
    async fn spawn_watch_run(&self, watch_id: &str, kind: RunKind) {
        let execution_id = match kind {
            RunKind::ScheduledPrepared { execution_id, .. }
            | RunKind::Resume { execution_id } => Some(execution_id),
            RunKind::Manual => None,
        };
        let db = self.db.clone();
        let kv = self.kv.clone();
        let encryption_key = self.encryption_key.clone();
        // Wait for embedding model (fast path: already loaded after ~440ms)
        let embedding = match self.embedding.wait_ready().await {
            Ok(emb) => emb.clone(),
            Err(e) => {
                tracing::error!(error = %e, "Embedding service not ready for watch execution");
                if let RunKind::ScheduledPrepared { execution_id, is_retry } = kind {
                    let reason = watch_execution::FAILURE_REASON_NOT_STARTED;
                    if let Err(close_err) = watch_service::complete_execution(
                        &self.db,
                        execution_id,
                        kyomi_core::WatchExecutionStatus::Error,
                        None,
                        Some(reason),
                        0,
                        0,
                        None,
                        false,
                        None,
                        None,
                    )
                    .await
                    {
                        error!(watch_id = %watch_id, execution_id, error = %close_err, "Failed to close an unstarted watch run");
                        if let Err(minimal_err) =
                            watch_service::fail_execution_minimal(&self.db, execution_id, reason).await
                        {
                            error!(watch_id = %watch_id, execution_id, error = %minimal_err, "Failed to minimally close an unstarted watch run");
                        }
                    }
                    if let Err(status_err) =
                        watch_service::update_watch_run_status(&self.db, watch_id, "error", None).await
                    {
                        error!(watch_id = %watch_id, error = %status_err, "Failed to update watch status for an unstarted run");
                    }
                    match watch_service::execution_started_at(&self.db, execution_id).await {
                        Ok(Some(started_at)) => {
                            watch_execution::handle_scheduled_run_failure(
                                watch_execution::FailedScheduledRun {
                                    db: &self.db,
                                    config: self.config.as_ref(),
                                    email_service: &self.email_service,
                                    watch_id,
                                    execution_id,
                                    started_at,
                                    is_retry,
                                    reason,
                                },
                            )
                            .await;
                        }
                        Ok(None) => {}
                        Err(lookup_err) => {
                            error!(watch_id = %watch_id, execution_id, error = %lookup_err, "Failed to load an unstarted watch run");
                        }
                    }
                }
                return;
            }
        };
        let ws_manager = self.ws_manager.clone();
        let app_config = self.config.clone();
        let email_service = self.email_service.clone();
        let cr = self.connect_registry.clone();
        let mcp = self.mcp.clone();
        let platforms = self.platforms.clone();
        let wid = watch_id.to_string();

        let handle = tokio::spawn(async move {
            if let Err(e) = watch_execution::execute_watch_with(
                watch_execution::WatchRunEnv {
                    db: &db,
                    kv: &kv,
                    encryption_key: &encryption_key,
                    embedding: &embedding,
                    ws_manager: &ws_manager,
                    app_config: &app_config,
                    email_service: &email_service,
                    connect_registry: cr,
                    mcp: &mcp,
                    platforms: &platforms,
                },
                &wid,
                kind,
            )
            .await
            {
                error!(watch_id = %wid, error = %e, "Watch execution failed");
            }
        });

        let mut active = self.active_executions.lock().await;
        active.insert(watch_id.to_string(), ActiveExecution { handle, execution_id });
    }

    /// Bill the calls a reaped batch run paid for before it was stopped.
    async fn bill_reaped_run(&self, run: &watch_batch_service::ReapedRun) {
        let (Some(user_id), Some(workspace_id), Some(provider)) =
            (run.created_by.as_deref(), run.workspace_id.as_deref(), run.llm_provider.as_deref())
        else {
            return;
        };
        let bill = watch_batch_service::UsageBill {
            encryption_key: &self.encryption_key,
            user_id,
            workspace_id,
            session_id: run.session_id.as_deref().unwrap_or(""),
        };
        let model = run.llm_model.as_deref().unwrap_or("");
        let billing = crate::batch_run::RunBilling {
            is_byok: run.llm_workspace_billed,
            provider,
            model,
            component: "kyomi_watch",
        };
        if let Err(e) = crate::batch_run::bill_run(
            &self.db,
            run.id,
            watch_batch_service::BillingFence::StoppedRun,
            &bill,
            &billing,
        )
        .await
        {
            error!(execution_id = run.id, error = %e, "Failed to bill a reaped batch run");
        }
    }

    /// Resume batch-mode runs whose driving instance is gone (KYO-973).
    ///
    /// A run is resumable when its lease lapsed (crash, restart) or was
    /// released (graceful shutdown). The lease is claimed with a
    /// compare-and-swap, so exactly one instance resumes each run, and a run
    /// already tracked by this instance is never started twice.
    async fn resume_batch_runs(&self) {
        let now = Utc::now();
        let runs = match watch_batch_service::resumable_runs(&self.db, now, 20).await {
            Ok(runs) => runs,
            Err(e) => {
                error!(error = %e, "Failed to list resumable batch runs");
                return;
            }
        };
        for run in runs {
            let Some(watch_id) = run.watch_id.clone() else {
                // The watch was deleted mid-run: nothing to resume into.
                if let Err(e) = watch_service::fail_execution_minimal(
                    &self.db,
                    run.id,
                    "Watch was deleted while a batch run was in progress",
                )
                .await
                {
                    error!(execution_id = run.id, error = %e, "Failed to close a batch run of a deleted watch");
                }
                continue;
            };
            if self.active_executions.lock().await.contains_key(&watch_id) {
                continue;
            }
            let won = watch_batch_service::take_over_lease(
                &self.db,
                run.id,
                crate::batch_run::instance_id(),
                now + chrono::Duration::seconds(crate::batch_run::LEASE_TTL_SECONDS),
                now,
            )
            .await;
            match won {
                Ok(true) => {
                    info!(watch_id = %watch_id, execution_id = run.id, "Resuming batch-mode watch run");
                    self.spawn_watch_run(&watch_id, RunKind::Resume { execution_id: run.id }).await;
                }
                Ok(false) => {} // another instance won it
                Err(e) => error!(execution_id = run.id, error = %e, "Failed to claim a batch run lease"),
            }
        }
    }

    /// Remove completed executions from the active tracking map.
    async fn clean_finished_executions(&self) {
        let mut active = self.active_executions.lock().await;
        active.retain(|_, run| !run.handle.is_finished());
    }

    /// On startup, fix watches with stale `next_run_at` (in the past, within 24h).
    ///
    /// Sets `next_run_at = now + random(30..90)s` via CAS so the poll loop picks them
    /// up naturally. The random jitter prevents thundering herd after server restart.
    async fn check_missed_executions(&self) {
        let now = Utc::now();
        let cutoff = now - chrono::Duration::hours(MISSED_EXECUTION_CUTOFF_HOURS);

        let is_pg = self.db.is_postgres();
        let bool_true = kyomi_core::sql_compat::bool_true(is_pg);
        let missed_sql = format!(
            "SELECT watch_id, name, next_run_at \
             FROM watches \
             WHERE enabled = {bool_true} \
               AND next_run_at IS NOT NULL \
               AND next_run_at < $1 \
               AND next_run_at >= $2"
        );
        let rows = match kyomi_core::db_fetch_all!(
            self.db, MissedWatch,
            sqlx::AssertSqlSafe(missed_sql),
            now,
            cutoff
        ) {
            Ok(r) => r,
            Err(e) => {
                error!(error = %e, "Failed to check missed executions");
                return;
            }
        };

        if rows.is_empty() {
            info!("No missed watch executions to catch up on");
            return;
        }

        info!(count = rows.len(), "Found watches with missed executions, scheduling catch-up");

        for watch in rows {
            // Generate jitter inside a block so ThreadRng doesn't live across await
            let delay_secs = {
                let mut rng = rand::rng();
                rng.random_range(CATCHUP_JITTER_MIN..=CATCHUP_JITTER_MAX)
            };
            let catch_up_time = now + chrono::Duration::seconds(delay_secs as i64);

            match kyomi_core::db_execute!(
                self.db,
                "UPDATE watches \
                 SET next_run_at = $1 \
                 WHERE watch_id = $2 \
                   AND next_run_at = $3",
                catch_up_time,
                &watch.watch_id,
                watch.next_run_at
            ) {
                Ok(res) if res.rows_affected() == 1 => {
                    info!(
                        watch_id = %watch.watch_id,
                        name = %watch.name,
                        delay_secs = delay_secs,
                        "Missed watch execution, catch-up scheduled"
                    );
                }
                Ok(_) => {
                    // Another pod already handled this watch
                }
                Err(e) => {
                    error!(
                        watch_id = %watch.watch_id,
                        error = %e,
                        "Failed to schedule catch-up for watch"
                    );
                }
            }
        }
    }

    /// Record that an interrupted/failed execution ended and apply the retry
    /// or failure-email follow-up. If a newer successful run exists, this old
    /// failure is not the watch's latest outcome: leave its status and
    /// streak alone. A newer failed or skipped run does not suppress the
    /// scheduled failure's follow-up.
    async fn mark_failed_run_and_follow_up(
        &self,
        watch_id: &str,
        execution_id: i32,
        started_at: DateTime<Utc>,
        is_scheduled: bool,
        is_retry: bool,
        reason: &'static str,
    ) {
        match watch_service::has_successful_run_after(&self.db, watch_id, execution_id, started_at)
            .await
        {
            Ok(true) => {
                info!(
                    watch_id = %watch_id,
                    execution_id,
                    "Skipped failure follow-up for an older interrupted run: a newer success exists"
                );
                return;
            }
            Ok(false) => {}
            Err(e) => {
                error!(
                    watch_id = %watch_id,
                    execution_id,
                    error = %e,
                    "Failed to check for a newer successful run; continuing failure follow-up"
                );
            }
        }
        if let Err(e) =
            watch_service::update_watch_run_status(&self.db, watch_id, "error", None).await
        {
            error!(
                watch_id = %watch_id,
                execution_id,
                error = %e,
                "Failed to update watch status after an interrupted run"
            );
        }
        if !is_scheduled {
            return;
        }
        watch_execution::handle_scheduled_run_failure(watch_execution::FailedScheduledRun {
            db: &self.db,
            config: self.config.as_ref(),
            email_service: &self.email_service,
            watch_id,
            execution_id,
            started_at,
            is_retry,
            reason,
        })
        .await;
    }

    /// Find watch executions stuck in 'running' for over 30 minutes and mark
    /// them as errors.
    ///
    /// Handles the case where the backend crashes mid-execution (SIGKILL, OOM,
    /// etc.) before cleanup can run. In a multi-pod deployment, any pod can
    /// clean up orphaned executions from any other pod because we use a time
    /// threshold — legitimate executions complete in minutes, not 30+ minutes.
    ///
    /// Called on startup and during each poll cycle.
    async fn recover_orphaned_executions(&self) {
        let threshold =
            Utc::now() - chrono::Duration::minutes(ORPHAN_EXECUTION_THRESHOLD_MINUTES);

        let is_pg = self.db.is_postgres();
        let now_fn = kyomi_core::sql_compat::now(is_pg);
        let orphan_sql = format!(
            "UPDATE watch_executions \
             SET status = 'error', \
                 error_message = 'Execution orphaned — recovered after server restart', \
                 completed_at = {now_fn} \
             WHERE status = 'running' \
               AND {not_batch} \
               AND started_at < $1 \
             RETURNING id, watch_id, started_at, is_scheduled, is_retry",
            not_batch = watch_batch_service::NOT_A_BATCH_RUN
        );
        struct RecoveredFailure {
            watch_id: String,
            execution_id: i32,
            started_at: DateTime<Utc>,
            is_scheduled: bool,
            is_retry: bool,
            reason: &'static str,
        }
        let mut failures: Vec<RecoveredFailure> = Vec::new();

        // A batch-mode run is exempt from the 30-minute rule above (it waits for
        // hours), but not forever: far past its own deadline it is stopped.
        match watch_batch_service::reap_overdue_runs(
            &self.db,
            Utc::now(),
            chrono::Duration::minutes(BATCH_REAP_GRACE_MINUTES),
        )
        .await
        {
            Ok(stopped) if !stopped.is_empty() => {
                warn!(count = stopped.len(), "Stopped batch-mode runs that were far past their deadline");
                // What a stopped run paid for before the stop is still billed.
                for run in &stopped {
                    self.bill_reaped_run(run).await;
                }
                for run in stopped {
                    let Some(watch_id) = run.watch_id else {
                        continue;
                    };
                    // A driver wedged on this instance would otherwise keep the
                    // watch blocked: stop it, and show the failure.
                    if let Some(active) = self.active_executions.lock().await.remove(&watch_id) {
                        active.handle.abort();
                    }
                    failures.push(RecoveredFailure {
                        watch_id,
                        execution_id: run.id,
                        started_at: run.started_at,
                        is_scheduled: run.is_scheduled,
                        is_retry: run.is_retry,
                        reason: watch_execution::FAILURE_REASON_REAPED,
                    });
                }
            }
            Ok(_) => {}
            Err(e) => error!(error = %e, "Failed to reap overdue batch runs"),
        }
        match kyomi_core::db_fetch_all!(
            self.db,
            FailedRunRow,
            sqlx::AssertSqlSafe(orphan_sql),
            threshold
        ) {
            Ok(rows) => {
                if !rows.is_empty() {
                    warn!(
                        count = rows.len(),
                        "Recovered orphaned watch executions (stuck in 'running' for >30 minutes)"
                    );
                }
                for row in rows {
                    let Some(watch_id) = row.watch_id.clone() else {
                        continue;
                    };
                    failures.push(RecoveredFailure {
                        watch_id,
                        execution_id: row.id,
                        started_at: row.started_at,
                        is_scheduled: row.is_scheduled,
                        is_retry: row.is_retry,
                        reason: watch_execution::FAILURE_REASON_ORPHANED,
                    });
                }
            }
            Err(e) => {
                error!(error = %e, "Failed to recover orphaned executions");
            }
        }

        // Process both recovery sources in chronological order so a later
        // failed retry is terminal before an earlier first try schedules a
        // retry, regardless of which query returned the row.
        failures.sort_by_key(|failure| (failure.started_at, failure.execution_id));
        for failure in failures {
            self.mark_failed_run_and_follow_up(
                &failure.watch_id,
                failure.execution_id,
                failure.started_at,
                failure.is_scheduled,
                failure.is_retry,
                failure.reason,
            )
            .await;
        }
    }

    /// Run daily cleanup if more than 24 hours since last run.
    ///
    /// Cleanup tasks:
    /// 1. Permanently delete `watch_executions` that were soft-deleted >30 days ago
    /// 2. Delete expired refresh tokens
    /// 3. Clean up stale push subscriptions (>5 failures or >90 days unused)
    async fn maybe_run_cleanup(&self) -> Result<(), String> {
        let should_run = {
            let last = self.last_cleanup.lock().await;
            match *last {
                None => true,
                Some(t) => t.elapsed().as_secs() >= CLEANUP_INTERVAL_SECONDS,
            }
        };

        if !should_run {
            return Ok(());
        }

        // Update last_cleanup timestamp
        {
            let mut last = self.last_cleanup.lock().await;
            *last = Some(Instant::now());
        }

        info!("Running daily watch cleanup");

        // 1. Delete old soft-deleted alerts
        self.cleanup_old_deleted_alerts().await;

        // 2. Delete expired refresh tokens
        self.cleanup_expired_tokens().await;

        // 3. Clean up orphaned active refresh tokens from concurrent grace-period rotations
        self.cleanup_orphaned_active_tokens().await;

        Ok(())
    }

    /// Permanently delete watch executions that were soft-deleted more than 30 days ago.
    async fn cleanup_old_deleted_alerts(&self) {
        let cutoff = Utc::now() - chrono::Duration::days(DELETED_ALERT_RETENTION_DAYS);

        match kyomi_core::db_execute!(
            self.db,
            "DELETE FROM watch_executions \
             WHERE deleted_at IS NOT NULL \
               AND deleted_at < $1",
            cutoff
        ) {
            Ok(result) => {
                let count = result.rows_affected();
                if count > 0 {
                    info!(count = count, "Cleaned up deleted alerts older than 30 days");
                }
            }
            Err(e) => {
                error!(error = %e, "Failed to cleanup deleted alerts");
            }
        }
    }

    /// Clean up orphaned active refresh tokens created by concurrent grace-period rotations.
    ///
    /// When multiple tabs refresh simultaneously during the grace period, each gets a new
    /// token in the same family. The "losing" tokens (not held by any client) are never
    /// used again. This cleans up active tokens in families with multiple active tokens
    /// where the token hasn't been used in over 1 hour.
    async fn cleanup_orphaned_active_tokens(&self) {
        let is_pg = self.db.is_postgres();
        let bool_true = kyomi_core::sql_compat::bool_true(is_pg);
        let one_hour_ago = chrono::Utc::now() - chrono::Duration::hours(1);

        // Use a cross-database approach: keep the newest token per family_id
        // SQLite doesn't support DISTINCT ON, so use MAX(created_at) subquery instead
        let sql = format!(
            "DELETE FROM refresh_tokens \
             WHERE is_active = {bool_true} \
               AND replaced_at IS NULL \
               AND last_used < $1 \
               AND family_id IN ( \
                 SELECT family_id FROM refresh_tokens \
                 WHERE is_active = {bool_true} AND replaced_at IS NULL \
                 GROUP BY family_id \
                 HAVING COUNT(*) > 1 \
               ) \
               AND token_id NOT IN ( \
                 SELECT t2.token_id FROM refresh_tokens t2 \
                 INNER JOIN ( \
                   SELECT family_id, MAX(created_at) AS max_created \
                   FROM refresh_tokens \
                   WHERE is_active = {bool_true} AND replaced_at IS NULL \
                   GROUP BY family_id \
                 ) latest ON t2.family_id = latest.family_id AND t2.created_at = latest.max_created \
               )"
        );
        match kyomi_core::db_execute!(
            self.db,
            sqlx::AssertSqlSafe(sql),
            one_hour_ago
        ) {
            Ok(result) => {
                let count = result.rows_affected();
                if count > 0 {
                    info!(count = count, "Cleaned up orphaned active refresh tokens from concurrent rotations");
                }
            }
            Err(e) => {
                error!(error = %e, "Failed to cleanup orphaned active refresh tokens");
            }
        }
    }

    /// Delete expired refresh tokens.
    async fn cleanup_expired_tokens(&self) {
        let is_pg = self.db.is_postgres();
        let now_fn = kyomi_core::sql_compat::now(is_pg);
        let sql = format!("DELETE FROM refresh_tokens WHERE expires_at < {now_fn}");
        match kyomi_core::db_execute!(self.db, sqlx::AssertSqlSafe(sql)) {
            Ok(result) => {
                let count = result.rows_affected();
                if count > 0 {
                    info!(count = count, "Cleaned up expired refresh tokens");
                }
            }
            Err(e) => {
                error!(error = %e, "Failed to cleanup expired refresh tokens");
            }
        }
    }

    /// Gracefully shut down the scheduler.
    ///
    /// 1. Signal the cancel token to stop the poll loop
    /// 2. Wait for active executions (timeout after 30s)
    /// 3. Mark any still-running executions as "error" with "interrupted by shutdown"
    pub async fn shutdown(&self) {
        self.shutdown_with_timeout(Duration::from_secs(SHUTDOWN_TIMEOUT_SECONDS))
            .await;
    }

    async fn shutdown_with_timeout(&self, grace: Duration) {
        info!("Shutting down watch scheduler");

        // Signal the poll loop to stop
        self.cancel.cancel();

        // Batch-mode runs cannot finish within a shutdown grace period by
        // design and are resumable, so stop them and hand their leases back
        // first: waiting out the grace period for them would let a SIGKILL
        // arrive before the release, and a heartbeat could re-extend a lease
        // released too late.
        match watch_batch_service::my_batch_watch_ids(&self.db, crate::batch_run::instance_id()).await {
            Ok(watch_ids) => {
                let handles: Vec<_> = {
                    let mut active = self.active_executions.lock().await;
                    watch_ids
                        .iter()
                        .filter_map(|wid| active.remove(wid).map(|run| run.handle))
                        .collect()
                };
                for handle in handles {
                    handle.abort();
                    // Wait for the driver (and with it its lease heartbeat) to be
                    // gone before releasing, or the heartbeat could re-extend a
                    // lease released a moment earlier.
                    let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
                }
            }
            Err(e) => error!(error = %e, "Failed to list this instance's batch runs on shutdown"),
        }
        match watch_batch_service::release_all_leases(&self.db, crate::batch_run::instance_id(), Utc::now()).await {
            Ok(n) if n > 0 => info!(count = n, "Released batch-mode run leases for resumption"),
            Ok(_) => {}
            Err(e) => error!(error = %e, "Failed to release batch-mode run leases on shutdown"),
        }

        // Wait for active executions with timeout
        let active = {
            let active = self.active_executions.lock().await;
            active.len()
        };

        let mut drained_runs: Vec<(String, i32)> = Vec::new();
        if active > 0 {
            info!(count = active, "Waiting for active watch executions to complete");

            let deadline = Instant::now() + grace;

            loop {
                // Check if all done
                let remaining = {
                    let active = self.active_executions.lock().await;
                    active.values().filter(|run| !run.handle.is_finished()).count()
                };

                if remaining == 0 {
                    break;
                }

                if Instant::now() >= deadline {
                    warn!(
                        remaining = remaining,
                        "Shutdown timeout reached, {remaining} executions still running"
                    );
                    // Abort remaining tasks, keeping only this pod's tracked
                    // execution ids for the failure handling below.
                    let mut active = self.active_executions.lock().await;
                    for (wid, run) in active.drain() {
                        if !run.handle.is_finished() {
                            warn!(watch_id = %wid, "Aborting watch execution on shutdown");
                            run.handle.abort();
                        }
                        if let Some(execution_id) = run.execution_id {
                            drained_runs.push((wid, execution_id));
                        }
                    }
                    break;
                }

                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }

        // Mark this pod's aborted watch executions as "error". Match by the
        // tracked execution row id, not just watch_id: another instance may be
        // running the same watch concurrently and must not be touched.
        if !drained_runs.is_empty() {
            let is_pg = self.db.is_postgres();
            let now_fn = kyomi_core::sql_compat::now(is_pg);
            let mut interrupted: Vec<FailedRunRow> = Vec::new();
            for (wid, execution_id) in &drained_runs {
                let sql = format!(
                    "UPDATE watch_executions \
                     SET status = 'error', \
                         error_message = 'Execution interrupted by scheduler shutdown', \
                         completed_at = {now_fn} \
                     WHERE id = $1 \
                       AND status = 'running' \
                       AND {not_batch} \
                       AND watch_id = $2 \
                     RETURNING id, watch_id, started_at, is_scheduled, is_retry",
                    not_batch = watch_batch_service::NOT_A_BATCH_RUN
                );
                match kyomi_core::db_fetch_all!(
                    self.db,
                    FailedRunRow,
                    sqlx::AssertSqlSafe(sql),
                    *execution_id,
                    wid as &str
                ) {
                    Ok(rows) => interrupted.extend(rows),
                    Err(e) => {
                        error!(watch_id = %wid, execution_id, error = %e, "Failed to clean up running execution on shutdown");
                    }
                }
            }
            if !interrupted.is_empty() {
                warn!(
                    count = interrupted.len(),
                    "Marked running executions as interrupted by shutdown"
                );
            }
            let mut interrupted = interrupted;
            interrupted.sort_by_key(|row| (row.started_at, row.id));
            for row in interrupted {
                let Some(watch_id) = row.watch_id.clone() else {
                    continue;
                };
                self.mark_failed_run_and_follow_up(
                    &watch_id,
                    row.id,
                    row.started_at,
                    row.is_scheduled,
                    row.is_retry,
                    watch_execution::FAILURE_REASON_ORPHANED,
                )
                .await;
            }
        }

        info!("Watch scheduler shutdown complete");
    }
}

// ---------------------------------------------------------------------------
// Query helper types
// ---------------------------------------------------------------------------

/// Row type for the due watches query.
#[derive(Debug, sqlx::FromRow)]
struct DueWatch {
    watch_id: String,
    workspace_id: String,
    schedule: String,
    timezone: Option<String>,
    next_run_at: DateTime<Utc>,
    retry_pending: bool,
    failure_notified: bool,
    last_run_at: Option<DateTime<Utc>>,
    last_run_status: Option<kyomi_core::WatchExecutionStatus>,
}

/// Query watches due for execution and filter out any belonging to a
/// billing-lapsed SaaS workspace (KYO-805) — split out from
/// `WatchScheduler::poll_due_watches` so the gating logic is testable
/// without constructing a full `WatchScheduler` (KV store, embedding
/// model, `WebSocketManager`, Connect registry, platform registry — none
/// of which this query or its filter need).
///
/// Routes each due watch's workspace through
/// `kyomi_auth::billing_gate::check_workspace_billing_gate` — the single
/// "load workspace, apply the KYO-805 gate, fail closed" implementation
/// also used by the WS sync handlers (`apps/server/src/routes/websocket.rs`)
/// and the catalog refresh scheduler
/// (`kyomi_agent::catalog_scheduler::CatalogRefreshScheduler`), extracted
/// (KYO-805 follow-up) so none of the three can drift from each other —
/// never re-derives lapsed-ness from a status string in SQL. A workspace
/// that fails to load, or doesn't exist, is skipped rather than executed:
/// the shared helper fails closed and logs the reason itself.
async fn due_watches_to_execute(
    db: &DbPool,
    self_hosted: bool,
    now: DateTime<Utc>,
) -> Result<Vec<DueWatch>, String> {
    let is_pg = db.is_postgres();
    let bool_true = kyomi_core::sql_compat::bool_true(is_pg);
    let due_sql = format!(
        "SELECT watch_id, workspace_id, schedule, timezone, next_run_at, retry_pending, \
                failure_notified, last_run_at, last_run_status \
         FROM watches \
         WHERE enabled = {bool_true} \
           AND next_run_at IS NOT NULL \
           AND next_run_at <= $1"
    );
    let due_watches: Vec<DueWatch> = kyomi_core::db_fetch_all!(db, DueWatch, sqlx::AssertSqlSafe(due_sql), now)
        .map_err(|e| format!("failed to query due watches: {e}"))?;

    let mut executable = Vec::with_capacity(due_watches.len());
    for watch in due_watches {
        if kyomi_auth::billing_gate::check_workspace_billing_gate(
            db,
            &watch.workspace_id,
            self_hosted,
            now,
        )
        .await
        .blocks()
        {
            info!(
                watch_id = %watch.watch_id,
                workspace_id = %watch.workspace_id,
                "Skipping watch execution — workspace billing is lapsed or could not be verified"
            );
            continue;
        }
        executable.push(watch);
    }

    Ok(executable)
}

/// Row type for the missed watches query.
#[derive(sqlx::FromRow)]
struct MissedWatch {
    watch_id: String,
    name: String,
    next_run_at: DateTime<Utc>,
}

/// Execution rows just marked failed by orphan recovery or shutdown.
#[derive(sqlx::FromRow)]
struct FailedRunRow {
    id: i32,
    watch_id: Option<String>,
    started_at: DateTime<Utc>,
    is_scheduled: bool,
    is_retry: bool,
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn poll_interval_is_30_seconds() {
        assert_eq!(POLL_INTERVAL_SECONDS, 30);
    }

    #[test]
    fn shutdown_timeout_is_30_seconds() {
        assert_eq!(SHUTDOWN_TIMEOUT_SECONDS, 30);
    }

    #[test]
    fn missed_execution_cutoff_is_24_hours() {
        assert_eq!(MISSED_EXECUTION_CUTOFF_HOURS, 24);
    }

    #[test]
    fn catchup_jitter_range_is_valid() {
        const { assert!(CATCHUP_JITTER_MIN < CATCHUP_JITTER_MAX) };
        assert_eq!(CATCHUP_JITTER_MIN, 30);
        assert_eq!(CATCHUP_JITTER_MAX, 90);
    }

    #[test]
    fn cleanup_interval_is_24_hours() {
        assert_eq!(CLEANUP_INTERVAL_SECONDS, 86400);
    }

    #[test]
    fn deleted_alert_retention_is_30_days() {
        assert_eq!(DELETED_ALERT_RETENTION_DAYS, 30);
    }

    // -- DueWatch and MissedWatch query types --

    #[test]
    fn due_watch_has_required_fields() {
        // Verify the DueWatch struct has the fields we expect for the poll query
        let now = Utc::now();
        let watch = DueWatch {
            watch_id: "watch-abc".into(),
            workspace_id: "ws-1".into(),
            schedule: "0 9 * * *".into(),
            timezone: None,
            next_run_at: now,
            retry_pending: false,
            failure_notified: false,
            last_run_at: None,
            last_run_status: None,
        };
        assert_eq!(watch.watch_id, "watch-abc");
        assert_eq!(watch.workspace_id, "ws-1");
        assert_eq!(watch.schedule, "0 9 * * *");
        assert_eq!(watch.next_run_at, now);
        assert!(!watch.retry_pending);
    }

    #[test]
    fn missed_watch_has_required_fields() {
        let now = Utc::now();
        let watch = MissedWatch {
            watch_id: "watch-xyz".into(),
            name: "Revenue Monitor".into(),
            next_run_at: now,
        };
        assert_eq!(watch.watch_id, "watch-xyz");
        assert_eq!(watch.name, "Revenue Monitor");
        assert_eq!(watch.next_run_at, now);
    }

    // -- Catch-up jitter range validation --

    #[test]
    fn catchup_jitter_range_reasonable() {
        // Jitter min should be at least 10s to avoid immediate thundering herd
        const { assert!(CATCHUP_JITTER_MIN >= 10) };
        // Jitter max should be under 2 minutes for reasonable catch-up time
        const { assert!(CATCHUP_JITTER_MAX <= 120) };
        // Range should allow meaningful spread
        const { assert!(CATCHUP_JITTER_MAX - CATCHUP_JITTER_MIN >= 30) };
    }

    // -- Poll interval and cleanup interval relationship --

    #[test]
    fn cleanup_runs_much_less_frequently_than_polling() {
        // Cleanup should run at least 100x less frequently than polling
        const { assert!(CLEANUP_INTERVAL_SECONDS / POLL_INTERVAL_SECONDS >= 100) };
    }

    // -- Missed execution cutoff is in hours --

    #[test]
    fn missed_execution_cutoff_reasonable() {
        // Cutoff should be at least 1 hour and at most 48 hours
        const { assert!(MISSED_EXECUTION_CUTOFF_HOURS >= 1) };
        const { assert!(MISSED_EXECUTION_CUTOFF_HOURS <= 48) };
    }

    // -- due_watches_to_execute (KYO-805: skip lapsed workspaces) --

    mod due_watches_to_execute_tests {
        use super::*;
        use crate::test_support::{seed_user_and_workspace, test_pool};

        fn sqlite(db: &DbPool) -> &sqlx::SqlitePool {
            match db {
                DbPool::Sqlite(sq) => sq,
                DbPool::Postgres(_) => unreachable!("test pool is always sqlite"),
            }
        }

        async fn insert_watch(
            db: &DbPool,
            watch_id: &str,
            workspace_id: &str,
            owner: &str,
            next_run_at: DateTime<Utc>,
        ) {
            sqlx::query(
                "INSERT INTO watches \
                 (watch_id, workspace_id, created_by, name, prompt, schedule, enabled, next_run_at) \
                 VALUES ($1, $2, $3, 'Test Watch', 'test prompt', '0 9 * * *', 1, $4)",
            )
            .bind(watch_id)
            .bind(workspace_id)
            .bind(owner)
            .bind(next_run_at)
            .execute(sqlite(db))
            .await
            .expect("insert watch");
        }

        async fn insert_workspace(db: &DbPool, workspace_id: &str, owner: &str, status: &str) {
            sqlx::query(
                "INSERT INTO workspaces (workspace_id, name, owner_user_id, subscription_status) \
                 VALUES ($1, $2, $3, $4)",
            )
            .bind(workspace_id)
            .bind(format!("Workspace {workspace_id}"))
            .bind(owner)
            .bind(status)
            .execute(sqlite(db))
            .await
            .expect("insert workspace");
        }

        async fn set_subscription_status(db: &DbPool, workspace_id: &str, status: &str) {
            sqlx::query("UPDATE workspaces SET subscription_status = $1 WHERE workspace_id = $2")
                .bind(status)
                .bind(workspace_id)
                .execute(sqlite(db))
                .await
                .expect("update subscription_status");
        }

        #[tokio::test]
        async fn timezone_due_watch_round_trip_uses_local_recurrence() {
            let db = test_pool().await;
            seed_user_and_workspace(&db).await;
            let cutoff: DateTime<Utc> = "2026-10-03T00:00:00Z".parse().unwrap();
            insert_watch(&db, "watch-zone", "ws-1", "user-a", cutoff).await;
            sqlx::query("UPDATE watches SET schedule = '0 9 * * 1', timezone = 'Australia/Sydney' WHERE watch_id = 'watch-zone'")
                .execute(sqlite(&db)).await.unwrap();
            let due = due_watches_to_execute(&db, false, cutoff).await.unwrap();
            assert_eq!(due.len(), 1);
            assert_eq!(due[0].timezone.as_deref(), Some("Australia/Sydney"));
            assert_eq!(watch_service::calculate_next_run_in_timezone_after(&due[0].schedule, due[0].timezone.as_deref(), cutoff).unwrap(),
                "2026-10-04T22:00:00Z".parse::<DateTime<Utc>>().unwrap());
        }

        #[tokio::test]
        async fn active_workspace_watch_is_included() {
            let db = test_pool().await;
            seed_user_and_workspace(&db).await;
            let now = Utc::now();
            insert_watch(&db, "watch-1", "ws-1", "user-a", now - chrono::Duration::minutes(1)).await;

            let due = due_watches_to_execute(&db, false, now)
                .await
                .expect("query due watches");
            assert_eq!(
                due.iter().map(|w| w.watch_id.as_str()).collect::<Vec<_>>(),
                vec!["watch-1"]
            );
        }

        #[tokio::test]
        async fn lapsed_workspace_watch_is_skipped() {
            let db = test_pool().await;
            seed_user_and_workspace(&db).await;
            set_subscription_status(&db, "ws-1", "past_due").await;
            let now = Utc::now();
            insert_watch(&db, "watch-1", "ws-1", "user-a", now - chrono::Duration::minutes(1)).await;

            let due = due_watches_to_execute(&db, false, now)
                .await
                .expect("query due watches");
            assert!(
                due.is_empty(),
                "a watch belonging to a billing-lapsed workspace must be skipped, got {due:?}"
            );
        }

        /// KYO-1062: a subscription or trial that ended leaves a free-tier
        /// workspace. A watch scheduled before it ended must not run.
        #[tokio::test]
        async fn an_existing_watch_is_skipped_after_the_subscription_ends() {
            let db = test_pool().await;
            seed_user_and_workspace(&db).await;
            let now = Utc::now();
            insert_watch(&db, "watch-1", "ws-1", "user-a", now - chrono::Duration::minutes(1)).await;
            let ws = kyomi_auth::websocket::WebSocketManager::new(None, db.clone());
            kyomi_auth::subscription_service::revert_subscription_to_free(&db, &ws, "ws-1")
                .await
                .expect("revert to free");

            let due = due_watches_to_execute(&db, false, now)
                .await
                .expect("query due watches");
            assert!(due.is_empty(), "{due:?}");
        }

        #[tokio::test]
        async fn self_hosted_never_skips_even_with_past_due_workspace() {
            let db = test_pool().await;
            seed_user_and_workspace(&db).await;
            set_subscription_status(&db, "ws-1", "past_due").await;
            let now = Utc::now();
            insert_watch(&db, "watch-1", "ws-1", "user-a", now - chrono::Duration::minutes(1)).await;

            let due = due_watches_to_execute(&db, true, now)
                .await
                .expect("query due watches");
            assert_eq!(
                due.len(),
                1,
                "self-hosted/personal mode must never skip a watch on billing status"
            );
        }

        #[tokio::test]
        async fn mixed_batch_only_skips_the_lapsed_workspaces_watch() {
            let db = test_pool().await;
            seed_user_and_workspace(&db).await;
            insert_workspace(&db, "ws-2", "user-a", "past_due").await;
            let now = Utc::now();
            insert_watch(&db, "watch-active", "ws-1", "user-a", now - chrono::Duration::minutes(1)).await;
            insert_watch(&db, "watch-lapsed", "ws-2", "user-a", now - chrono::Duration::minutes(1)).await;

            let due = due_watches_to_execute(&db, false, now)
                .await
                .expect("query due watches");
            assert_eq!(
                due.iter().map(|w| w.watch_id.as_str()).collect::<Vec<_>>(),
                vec!["watch-active"]
            );
        }

        #[tokio::test]
        async fn workspace_load_error_fails_closed() {
            let db = test_pool().await;
            seed_user_and_workspace(&db).await;
            // Corrupt subscription_status so decoding the workspace row
            // fails — same technique as
            // `kyomi_auth::middleware::tests::db_error_loading_workspace_fails_closed`.
            // A DB/decode error must skip the watch, not execute it.
            set_subscription_status(&db, "ws-1", "not-a-real-status").await;
            let now = Utc::now();
            insert_watch(&db, "watch-1", "ws-1", "user-a", now - chrono::Duration::minutes(1)).await;

            let due = due_watches_to_execute(&db, false, now)
                .await
                .expect("query due watches");
            assert!(
                due.is_empty(),
                "a workspace load/decode error must fail closed (skip), got {due:?}"
            );
        }

        #[tokio::test]
        async fn not_yet_due_watch_is_excluded_regardless_of_billing() {
            let db = test_pool().await;
            seed_user_and_workspace(&db).await;
            let now = Utc::now();
            insert_watch(&db, "watch-future", "ws-1", "user-a", now + chrono::Duration::hours(1)).await;

            let due = due_watches_to_execute(&db, false, now)
                .await
                .expect("query due watches");
            assert!(due.is_empty());
        }
    }
}

#[cfg(test)]
#[path = "scheduler_batch_tests.rs"]
mod scheduler_batch_tests;

#[cfg(test)]
#[path = "scheduler_batch_pg_tests.rs"]
mod scheduler_batch_pg_tests;

#[cfg(test)]
#[path = "scheduler_failure_retry_tests.rs"]
mod scheduler_failure_retry_tests;
