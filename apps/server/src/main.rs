// SPDX-License-Identifier: AGPL-3.0-or-later

//! Kyomi Rust backend — entry point.
//!
//! Subcommands:
//!   (none) / serve  — start the HTTP server (default)
//!   health          — probe localhost:$PORT/api/health, exit 0 if healthy

use kyomi_core::Config;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

fn main() {
    kyomi_auth::initialize_tls_provider();
    let arg = std::env::args().nth(1);

    if arg.as_deref() == Some("health") {
        std::process::exit(health_probe());
    }

    // Default: start the server
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("failed to build tokio runtime")
        .block_on(serve());
}

/// Minimal health probe — hits the local health endpoint and exits.
/// Used by Docker HEALTHCHECK in scratch images where curl isn't available.
fn health_probe() -> i32 {
    let port = kyomi_core::env_vars::var(kyomi_core::env_name!("PORT")).unwrap_or_else(|_| "3000".into());
    let url = format!("http://localhost:{port}/api/health");

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("failed to build tokio runtime");

    rt.block_on(async {
        match reqwest::get(&url).await {
            Ok(resp) if resp.status().is_success() => 0,
            Ok(resp) => {
                eprintln!("health check failed: HTTP {}", resp.status());
                1
            }
            Err(e) => {
                eprintln!("health check failed: {e}");
                1
            }
        }
    })
}

async fn serve() {
    // Structured logging — respects RUST_LOG env var
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .json()
        .init();

    // Load shared constants — tries disk first, falls back to embedded copy for standalone mode
    kyomi_core::constants::load_with_fallback()
        .expect("failed to load shared constants");

    let mut config = Config::from_env();
    let port = config.port;

    // Fetch context window size from the LLM provider's model list API.
    // For OpenRouter-compatible providers, this queries /api/v1/models/{model}
    // to get context_length. Runs once at startup — no per-request overhead.
    if let (Some(base_url), Some(model)) = (&config.llm_base_url, &config.llm_model) {
        match fetch_model_context_window(base_url, model).await {
            Ok(ctx) if ctx > 0 => {
                tracing::info!(model = %model, context_window = ctx, "LLM context window resolved from provider API");
                config.apply_fetched_context_window(ctx);
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(error = %e, "Failed to fetch LLM context window (non-fatal)");
            }
        }
    }

    // The watch LLM configuration (LLM_WATCH_*) must be usable: batch mode on a
    // provider without a batch API is a startup error, not a failed run later.
    if let Err(e) = kyomi_agent::watch_llm::validate_instance(&config) {
        panic!("{e}");
    }

    // Web search / fetch backends must be compatible with the LLM provider
    // (KYO-969). Fail fast with a clear message rather than a 400 at runtime.
    if let Err(e) = kyomi_agent::web::validate_startup(&config) {
        eprintln!("FATAL: invalid web search/fetch configuration: {e}");
        std::process::exit(1);
    }

    // Derive encryption key at startup (fail fast if misconfigured)
    let encryption_key = kyomi_auth::encryption::derive_key(&config.encryption_key)
        .expect("ENCRYPTION_KEY must be a valid 32-byte base64url-encoded key");

    // Workspace-level secrets master key (BYOK). Required in SaaS mode — the
    // server refuses to start without it so BYOK can never be silently broken
    // in production. In self-hosted mode, absence is allowed and BYOK features
    // gate themselves off via `workspace_secrets::is_available()`.
    if !config.self_hosted && config.workspace_secrets_key.is_none() {
        eprintln!(
            "FATAL: WORKSPACE_SECRETS_KEY is required in SaaS mode.\n\
             \n\
             This key encrypts workspace-level BYOK API keys at rest. Generate\n\
             a new key with:\n\
             \n\
             \topenssl rand -base64 32\n\
             \n\
             Then set WORKSPACE_SECRETS_KEY=<value> in your environment."
        );
        std::process::exit(1);
    }

    // Lazy-load embedding model on a background thread (~440ms).
    // The server starts listening immediately; endpoints that need embeddings
    // get 503 during the brief warmup window.
    let embedding = kyomi_embed::LazyEmbedding::new();
    let embedding_for_loader = embedding.clone();
    tokio::task::spawn_blocking(move || {
        match kyomi_embed::EmbeddingService::new() {
            Ok(svc) => embedding_for_loader.set(svc),
            Err(e) => {
                tracing::error!("Failed to load embedding model: {e}");
                tracing::error!("Full error chain: {e:?}");
                std::process::exit(1);
            }
        }
    });

    // Connect to database and run migrations (Postgres or SQLite based on URL prefix)
    let db = kyomi_core::db::DbPool::connect(&config.database_url)
        .await
        .expect("failed to connect to database");

    // Migration schema drift (KYO-716): `connect()` above just ran `.run()`
    // to completion, so drift is zero by definition at this instant — the
    // `Default` seed here is truthful, not a placeholder. The periodic watch
    // task started further down keeps it that way as the schema and this
    // process's own lifetime diverge afterwards.
    let schema_drift = kyomi_server::schema_drift::SchemaDriftStatus::default();

    // Post-SQL-migration hook: convert knowledge-file folders to collections,
    // then drop the old knowledge_files table. Idempotent — no-op if already done.
    kyomi_knowledge::unify::migrate_folders_to_collections(&db)
        .await
        .expect("failed to run folder-to-collection migration");

    // Post-SQL-migration hook (KYO-219): the SQL migrations above are a
    // coarse best-effort purge of invalid push subscription endpoints — this
    // sweep is the authoritative pass, revalidating every remaining row
    // against the real `validate_push_endpoint` predicate. Idempotent and
    // cheap; safe to run on every boot. Non-fatal on failure — a purge
    // sweep failing shouldn't block the server from starting, since egress
    // re-validation already guards every send regardless.
    match kyomi_auth::push_service::purge_invalid_subscriptions(&db).await {
        Ok(count) if count > 0 => {
            tracing::info!(
                purged = count,
                "Startup sweep purged invalid push subscription endpoints"
            );
        }
        Ok(_) => {}
        Err(e) => {
            tracing::warn!(error = %e, "Push subscription startup purge sweep failed");
        }
    }

    // Post-migration hook (KYO-485): `user_datasource_credentials.credentials`
    // is a single AES-256-GCM-encrypted blob, so — unlike
    // `datasource_configs.connection_config` (repaired in place by the
    // KYO-460 SQL migration) — a SQL `UPDATE` cannot see inside it. This
    // sweep decrypts each row, retypes any string-typed boolean leaf that
    // predates KYO-428's `serde_qs` -> JSON codec fix (currently just
    // `iam`, the Redshift IAM-auth flag — see
    // `datasource_service::BOOLEAN_CREDENTIAL_LEAVES`), and re-encrypts.
    // Idempotent and safe to run on every boot: a row with nothing to
    // retype is never re-written. Non-fatal on failure — same posture as
    // the push-subscription sweep above.
    match kyomi_auth::datasource_service::retype_credential_scalars(&db, &encryption_key).await {
        Ok(count) if count > 0 => {
            tracing::info!(
                retyped = count,
                "Startup sweep retyped string-typed boolean credential leaves"
            );
        }
        Ok(_) => {}
        Err(e) => {
            tracing::warn!(error = %e, "Credential startup retype sweep failed");
        }
    }

    // Kyomi's own ClickHouse targets for the two server-provisioned datasources
    // (sample data and analytics sites). On Kyomi Cloud only those marked
    // datasources may reach these server-configured endpoints (KYO-1027).
    let sample_clickhouse =
        kyomi_auth::catalog::indexers::sample_data::SampleClickHouseConfig::from_env();
    if let Some(sample) = &sample_clickhouse {
        // Legacy sample rows predate the server-owned marker; adopt one only
        // when its saved target matches this server's configured sample target.
        match kyomi_auth::datasource_service::backfill_legacy_sample_datasources(
            &db,
            &sample.host,
            sample.port,
            sample.secure,
            &sample.database,
        )
        .await
        {
            Ok(count) if count > 0 => {
                tracing::info!(
                    count,
                    "Startup sweep marked legacy sample datasources from legacy is_sample rows"
                );
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(error = %e, "Legacy sample-datasource startup sweep failed");
            }
        }
    }
    kyomi_datasource_server::set_managed_clickhouse_targets(
        kyomi_datasource_server::ManagedClickHouseTargets {
            sample_data: sample_clickhouse.map(|sample| {
                kyomi_datasource_server::ManagedClickHouseEndpoint {
                    host: sample.host,
                    port: sample.port,
                    secure: sample.secure,
                    database: Some(sample.database),
                }
            }),
            analytics_site: Some(kyomi_datasource_server::ManagedClickHouseEndpoint {
                host: config.analytics_clickhouse_host.clone(),
                port: config.analytics_clickhouse_port,
                secure: config.analytics_clickhouse_secure,
                database: None,
            }),
        },
    );

    // Personal mode: auto-provision local user and workspace on first boot
    if config.is_personal() {
        kyomi_server::auto_provision_personal_mode(&db)
            .await
            .expect("failed to auto-provision personal mode user and workspace");
    }

    // KVStore: abstracted key-value store for auth, rate limiting, and session ops.
    // Uses Redis when REDIS_URL is set; falls back to in-memory for single-instance mode.
    let redis_url = config.redis_url.clone(); // now Option<String>
    let kv = kyomi_core::create_kv_store(redis_url.as_deref())
        .await
        .expect("failed to initialise KV store");

    // Raw Redis pool for components that require direct Redis access:
    // agent execution (Lua scripts, pub/sub), ConnectRegistry, analytics counters.
    let redis: Option<kyomi_core::RedisPool> = if let Some(ref url) = redis_url {
        match kyomi_core::redis::create_pool(url).await {
            Ok(pool) => Some(pool),
            Err(e) => {
                tracing::error!(error = %e, "Failed to connect to Redis");
                std::process::exit(1);
            }
        }
    } else {
        tracing::info!("REDIS_URL not set — running in single-instance mode (in-memory KV store)");
        None
    };

    // Build WebAuthn instance.
    // In self-hosted mode, passkeys may not be available (e.g., HTTP-only or IP
    // address origin). Fall back to localhost so the server starts — passkey routes
    // will be unavailable but password auth works.
    let rp_origin = url::Url::parse(&config.frontend_url)
        .expect("FRONTEND_URL must be a valid URL for WebAuthn RP origin");
    let webauthn = match kyomi_auth::webauthn::build_webauthn(
        &config.webauthn_rp_id,
        &config.webauthn_rp_name,
        &rp_origin,
    ) {
        Ok(w) => w,
        Err(e) if config.self_hosted => {
            tracing::warn!(
                "WebAuthn unavailable ({e}) — passkeys disabled. \
                 Passkeys require HTTPS and a domain name (not an IP address)."
            );
            let localhost_origin = url::Url::parse("http://localhost")
                .expect("hardcoded URL");
            kyomi_auth::webauthn::build_webauthn("localhost", &config.webauthn_rp_name, &localhost_origin)
                .expect("fallback WebAuthn with localhost should always succeed")
        }
        Err(e) => panic!("failed to build WebAuthn instance: {e}"),
    };

    let enable_schedulers = config.enable_schedulers;
    let encryption_key_arc = Arc::new(encryption_key);

    // Clone state needed for analytics background jobs (Postgres-only)
    let analytics_redis = redis.clone(); // Option<RedisPool>
    let analytics_pg = if db.is_postgres() {
        Some(db.pg_pool().clone())
    } else {
        None
    };

    // WebSocket manager — uses Redis pub/sub when available for multi-replica delivery.
    let ws_redis = redis.as_ref().map(|pool| (pool.clone(), redis_url.clone().expect("redis pool implies redis_url")));
    let ws_manager = kyomi_auth::websocket::WebSocketManager::new(
        ws_redis,
        db.clone(),
    );

    let config_arc = Arc::new(config);
    let analytics_config = config_arc.clone();

    // Validate Slack configuration: warn if client ID is set but signing secret is missing.
    // In production this means webhook signature verification is disabled — a security risk.
    #[cfg(feature = "slack")]
    if config_arc.slack_client_id.as_ref().is_some_and(|s| !s.is_empty())
        && config_arc
            .slack_signing_secret
            .as_ref()
            .is_none_or(|s| s.is_empty())
    {
        tracing::warn!(
            "SLACK_CLIENT_ID is set but SLACK_SIGNING_SECRET is missing — \
             Slack webhook signature verification is DISABLED. \
             This is expected in dev but dangerous in production."
        );
    }

    // Build Stripe service if configured (optional — dev/test may not have keys)
    let stripe = match (
        config_arc.stripe_secret_key.as_deref(),
        config_arc.stripe_webhook_secret.as_deref(),
    ) {
        (Some(secret_key), Some(webhook_secret)) if !secret_key.is_empty() => {
            let svc =
                kyomi_auth::stripe_service::StripeService::new(secret_key, webhook_secret);
            let is_test = kyomi_auth::stripe_config::is_test_mode(secret_key);
            tracing::info!(
                test_mode = is_test,
                "Stripe service initialised"
            );
            Some(Arc::new(svc))
        }
        _ => {
            tracing::info!("Stripe not configured — billing features disabled");
            None
        }
    };

    // SlackClient creation moved to enterprise/kyomi-slack crate (Phase 12).
    // Create SlackClient early; SlackPlatform + SlackState built after connect_registry.
    #[cfg(feature = "slack")]
    let slack_client = match kyomi_slack::client::SlackClient::new() {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(error = %e, "Failed to create Slack client");
            std::process::exit(1);
        }
    };

    // MCP session manager — KVPool-backed for multi-replica consistency.
    let mcp_sessions = kyomi_auth::mcp_session_manager::MCPSessionManager::new(kv.clone());

    // Build ConnectTokenService if private key is configured (optional — Connect features)
    let connect_token = match config_arc.connect_jwt_private_key.as_deref() {
        Some(pem) if !pem.is_empty() => {
            match kyomi_auth::connect_token::ConnectTokenService::new(pem, &config_arc.connect_url) {
                Ok(svc) => {
                    tracing::info!("Connect token service initialised (JWKS available at /.well-known/jwks.json)");
                    Some(Arc::new(svc))
                }
                Err(e) => {
                    tracing::error!(error = %e, "Failed to initialise Connect token service — Connect features disabled");
                    None
                }
            }
        }
        _ => {
            tracing::info!("CONNECT_JWT_PRIVATE_KEY not configured — Connect features disabled");
            None
        }
    };

    // ConnectRegistry: backed by Redis for cross-replica routing when available,
    // local-only (single-pod) when Redis is absent.
    let connect_registry = if let (Some(redis_pool), Some(url)) = (&redis, &redis_url) {
        kyomi_datasource_server::ConnectRegistry::new(redis_pool.clone(), url.clone())
    } else {
        tracing::info!("ConnectRegistry running in local-only mode — REDIS_URL not configured");
        kyomi_datasource_server::ConnectRegistry::new_local()
    };

    let connect_registry = match kyomi_core::env_vars::var_os(kyomi_core::env_name!("CONNECT_OWNER_RECOVERY_DIR")) {
        Some(directory) => connect_registry.with_owner_recovery(std::path::Path::new(&directory))
            .expect("CONNECT_OWNER_RECOVERY_DIR must be a persistent local Linux lock directory"),
        None => connect_registry,
    };

    // Connect is a transport for catalog indexing (KYO-967): install the
    // registry once so every indexing caller reaches Connect datasources.
    kyomi_agent::catalog::connect_transport::install_connect_registry(connect_registry.clone());

    let mcp = Arc::new(
        kyomi_auth::mcp_connection_oauth::McpAuthorizer::production(
            kyomi_core::datasource_registry::Deployment::from_config(&config_arc),
        )
        .expect("MCP transport configuration is fixed and valid"),
    );

    // Platform registry — register messaging platform implementations.
    #[cfg_attr(not(feature = "slack"), allow(unused_mut))]
    let mut registry = kyomi_core::platform::PlatformRegistry::new();

    #[cfg(feature = "slack")]
    {
        let slack_platform = kyomi_slack::SlackPlatform::new(
            slack_client.clone(),
            db.clone(),
            config_arc.clone(),
            encryption_key_arc.clone(),
            Some(connect_registry.clone()),
            mcp.clone(),
        );
        registry.register(Arc::new(slack_platform));
    }

    let platforms = Arc::new(registry);

    #[cfg(feature = "slack")]
    let slack_state = kyomi_slack::SlackState {
        db: db.clone(),
        kv: kv.clone(),
        redis: redis.clone(),
        config: config_arc.clone(),
        encryption_key: encryption_key_arc.clone(),
        slack_client,
        ws_manager: ws_manager.clone(),
        embedding: embedding.clone(),
        connect_registry: connect_registry.clone(),
        mcp: mcp.clone(),
        platforms: platforms.clone(),
    };

    // KYO-493: resolved once, here at startup, so a misconfigured HOSTNAME
    // fails the server at boot instead of panicking on a user's first chat
    // message. `config_arc.port` is the same `PORT` this process is
    // actually listening on — see `resolve_process_instance`'s doc for why
    // that (not HOSTNAME alone) is the identity, and why it must not be
    // read from `PORT` a second time here.
    let process_instance = kyomi_core::resolve_process_instance(
        &config_arc,
        kyomi_core::env_vars::var(kyomi_core::env_name!("HOSTNAME")).ok().as_deref(),
        config_arc.port,
    );

    let state = kyomi_server::state::AppState {
        db: db.clone(),
        kv: kv.clone(),
        redis: redis.clone(),
        config: config_arc.clone(),
        encryption_key: encryption_key_arc.clone(),
        webauthn: Arc::new(webauthn),
        embedding: embedding.clone(),
        ws_manager: ws_manager.clone(),
        stripe,
        mcp_sessions,
        cancel_registry: kyomi_server::cancel_registry::CancelRegistry::default(),
        connect_token,
        connect_registry,
        local_agents: None,
        platforms,
        schema_drift: schema_drift.clone(),
        process_instance: process_instance.clone(),
        mcp,
    };

    // Shared cancellation token for graceful shutdown of all background tasks
    let shutdown_token = CancellationToken::new();

    let _durable_chat_worker = kyomi_agent::durable_chat::DurableChatWorker {
        db: state.db.clone(),
        kv: state.kv.clone(),
        encryption_key: state.encryption_key.clone(),
        embedding: state.embedding.clone(),
        ws_manager: state.ws_manager.clone(),
        app_config: state.config.clone(),
        connect_registry: Some(state.connect_registry.clone()),
        mcp: state.mcp.clone(),
        local_agents: None,
        platforms: state.platforms.clone(),
        owner: state.process_instance.clone(),
        shutdown: shutdown_token.child_token(),
    }.start();

    // Start background schedulers (if enabled)
    let watch_scheduler: Option<Arc<kyomi_agent::WatchScheduler>> = if enable_schedulers {
        // Catalog refresh scheduler — hourly catalog re-indexing + daily token cleanup
        let catalog_scheduler = Arc::new(kyomi_agent::CatalogRefreshScheduler::new(
            db.clone(),
            kv.clone(),
            encryption_key_arc.clone(),
            embedding.clone(),
            shutdown_token.child_token(),
            config_arc.clone(),
        ));
        let (_refresh_handle, _cleanup_handle, _query_history_cleanup_handle, _public_dataset_handle) = catalog_scheduler.start();
        tracing::info!("Catalog refresh scheduler started");

        // Watch scheduler — polls for due watches every 30s
        let scheduler = Arc::new(kyomi_agent::WatchScheduler::new(
            kyomi_agent::WatchSchedulerDeps {
                db: db.clone(),
                kv: kv.clone(),
                encryption_key: encryption_key_arc,
                embedding,
                ws_manager,
                config: config_arc.clone(),
                connect_registry: Some(state.connect_registry.clone()),
                platforms: state.platforms.clone(),
                mcp: state.mcp.clone(),
                cancel: shutdown_token.child_token(),
            },
        ));
        let _handle = scheduler.clone().start();
        tracing::info!("Watch scheduler started");

        Some(scheduler)
    } else {
        tracing::info!("Background schedulers disabled (ENABLE_SCHEDULERS=false)");
        None
    };

    // Analytics background jobs are Postgres-only (ClickHouse migration, notifications, etc.)
    if let Some(analytics_db) = analytics_pg {
        // One-shot: migrate analytics properties columns (Map -> String/JSON)
        {
            let db = analytics_db.clone();
            let ch_host = analytics_config.analytics_clickhouse_host.clone();
            let ch_port = analytics_config.analytics_clickhouse_port;
            let ch_pass = analytics_config.analytics_clickhouse_password.clone();
            let ch_secure = analytics_config.analytics_clickhouse_secure;
            tokio::spawn(async move {
                if let Err(e) = kyomi_auth::analytics_clickhouse::migrate_all_properties_columns(
                    &db, &ch_host, ch_port, &ch_pass, ch_secure,
                ).await {
                    tracing::warn!(error = %e, "Analytics properties migration failed — will retry on next restart");
                }
            });
        }

        // Analytics background jobs (notification dispatch, reconciliation, retention cleanup)
        // These require Redis for counter tracking — skipped in single-instance (no-Redis) mode.
        if enable_schedulers {
            if let Some(analytics_redis_pool) = analytics_redis {
            let email_service = kyomi_auth::email_service::EmailService::from_env();
            let frontend_url = analytics_config.frontend_url.clone();

            // Notification dispatch — every 30 seconds
            {
                let mut redis = analytics_redis_pool.clone();
                let db = analytics_db.clone();
                let shutdown = shutdown_token.child_token();
                tokio::spawn(async move {
                    let mut interval = tokio::time::interval(std::time::Duration::from_secs(30));
                    loop {
                        tokio::select! {
                            _ = shutdown.cancelled() => break,
                            _ = interval.tick() => {
                                kyomi_auth::analytics_notifications::dispatch_notifications(
                                    &mut redis, &db, &email_service, &frontend_url,
                                ).await;
                            }
                        }
                    }
                    tracing::info!("Analytics notification dispatcher stopped");
                });
                tracing::info!("Analytics notification dispatcher started (30s interval)");
            }

            // Counter reconciliation — every 6 hours
            {
                let mut redis = analytics_redis_pool.clone();
                let db = analytics_db.clone();
                let config = analytics_config.clone();
                let shutdown = shutdown_token.child_token();
                tokio::spawn(async move {
                    let mut interval = tokio::time::interval(std::time::Duration::from_secs(6 * 3600));
                    loop {
                        tokio::select! {
                            _ = shutdown.cancelled() => break,
                            _ = interval.tick() => {
                                if let Err(e) = kyomi_auth::analytics_quota::reconcile_counters(
                                    &mut redis, &db,
                                    &config.analytics_clickhouse_host,
                                    config.analytics_clickhouse_port,
                                    &config.analytics_clickhouse_password,
                                    config.analytics_clickhouse_secure,
                                ).await {
                                    tracing::warn!(error = %e, "Analytics counter reconciliation failed");
                                }
                            }
                        }
                    }
                    tracing::info!("Analytics counter reconciliation stopped");
                });
                tracing::info!("Analytics counter reconciliation started (6h interval)");
            }

            // Retention cleanup — every 24 hours
            {
                let db = analytics_db.clone();
                let config = analytics_config.clone();
                let shutdown = shutdown_token.child_token();
                tokio::spawn(async move {
                    let mut interval = tokio::time::interval(std::time::Duration::from_secs(24 * 3600));
                    loop {
                        tokio::select! {
                            _ = shutdown.cancelled() => break,
                            _ = interval.tick() => {
                                if let Err(e) = kyomi_auth::analytics_quota::cleanup_retention(
                                    &db,
                                    &config.analytics_clickhouse_host,
                                    config.analytics_clickhouse_port,
                                    &config.analytics_clickhouse_password,
                                    config.analytics_clickhouse_secure,
                                ).await {
                                    tracing::warn!(error = %e, "Analytics retention cleanup failed");
                                }
                            }
                        }
                    }
                    tracing::info!("Analytics retention cleanup stopped");
                });
                tracing::info!("Analytics retention cleanup started (24h interval)");
            }
            } else {
                tracing::info!("Analytics background jobs skipped — no Redis configured (single-instance mode)");
            }
        }
    } else {
        tracing::info!("SQLite backend — analytics background jobs disabled");
    }

    // Sync log pruning — startup + every 24 hours
    {
        let db = state.db.clone();
        let shutdown = shutdown_token.child_token();
        tokio::spawn(async move {
            match kyomi_auth::sync_log_service::prune_old_entries(&db, 30).await {
                Ok(count) if count > 0 => tracing::info!(deleted = count, "Pruned old sync_log entries"),
                Ok(_) => {}
                Err(e) => tracing::warn!(error = %e, "Sync log pruning failed"),
            }
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(24 * 3600));
            interval.tick().await;
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = interval.tick() => {
                        match kyomi_auth::sync_log_service::prune_old_entries(&db, 30).await {
                            Ok(count) if count > 0 => tracing::info!(deleted = count, "Pruned old sync_log entries"),
                            Ok(_) => {}
                            Err(e) => tracing::warn!(error = %e, "Sync log pruning failed"),
                        }
                    }
                }
            }
            tracing::info!("Sync log pruning task stopped");
        });
        tracing::info!("Sync log pruning started (startup + 24h interval, 30-day retention)");
    }

    // Migration drift watch — every 15 minutes (KYO-716).
    //
    // `DbPool::connect` above already checks for drift once, before running
    // migrations — but that boot-time check can never catch the case that
    // actually matters here: a process that connected *before* newer
    // migrations existed. Right after `connect()` succeeds, drift is zero
    // by definition (it just ran every migration it knows about), so only a
    // repeating check — not another boot-time one — can later notice the
    // schema moving ahead of this already-running process. That's the
    // incident this ticket exists for: an 18-day-old process on
    // dev.kyomi.ai whose pool was still open, invisible until the next
    // restart failed outright.
    {
        const MIGRATION_DRIFT_CHECK_INTERVAL: std::time::Duration =
            std::time::Duration::from_secs(15 * 60);

        let db = state.db.clone();
        let schema_drift = state.schema_drift.clone();
        let shutdown = shutdown_token.child_token();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(MIGRATION_DRIFT_CHECK_INTERVAL);
            // The immediate first tick is consumed rather than acted on —
            // `schema_drift` was already seeded truthfully in `serve()`
            // right after `connect()`'s own fresh check, so re-checking
            // again this instant would be redundant.
            interval.tick().await;
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = interval.tick() => {
                        match kyomi_core::db::detect_migration_drift(&db).await {
                            Ok(drift) if !drift.is_empty() => {
                                tracing::warn!(
                                    missing_versions = ?drift.missing_versions,
                                    "database schema has migrations this binary does not embed \
                                     — a restart of this process will fail until a newer binary \
                                     is deployed"
                                );
                                schema_drift.set(drift.missing_versions);
                            }
                            Ok(_) => schema_drift.set(Vec::new()),
                            Err(e) => {
                                tracing::warn!(error = %e, "migration drift check failed");
                            }
                        }
                    }
                }
            }
            tracing::info!("Migration drift watch stopped");
        });
        tracing::info!(
            interval_minutes = MIGRATION_DRIFT_CHECK_INTERVAL.as_secs() / 60,
            "Migration drift watch started"
        );
    }

    // Leptos server functions self-register with the Axum server_fn registry
    // via `inventory` (see the `#[server]` macro) — no explicit call is
    // needed here. KYO-191 measured, under the production build profile
    // (`lto = true`, `codegen-units = 1`, `strip = true`), that an explicit
    // `register_explicit::<T>()` sweep registered zero functions beyond what
    // `inventory` already provided, and removed it. Do not re-add one; see
    // `kyomi_ui::server_fn_registration_tests` for the regression guard.
    tracing::info!(
        count = leptos::server_fn::axum::server_fn_paths().count(),
        "Leptos server functions registered"
    );

    // Build the core router, then conditionally mount platform-specific routes.
    let extras = kyomi_server::ServerExtras {
        #[cfg(feature = "slack")]
        slack_client: Some(slack_state.slack_client.clone()),
    };
    let monitor = kyomi_server::request_log::RequestMonitor::new(&state);
    let alerting = {
        let shutdown = shutdown_token.child_token();
        monitor.spawn_alerting(&state, async move { shutdown.cancelled().await })
    };
    let router = kyomi_server::build_router(state, extras);

    #[cfg(feature = "slack")]
    let router = router.nest(
        "/api/v1/slack",
        kyomi_slack::routes::routes().with_state(slack_state),
    );

    let app = kyomi_server::wrap_service(router, monitor);

    let listener = tokio::net::TcpListener::bind(format!("0.0.0.0:{port}"))
        .await
        .expect("failed to bind");

    // Startup banner
    let db_type = if config_arc.database_url.starts_with("sqlite://") || config_arc.database_url.starts_with("sqlite:") {
        "SQLite"
    } else {
        "PostgreSQL"
    };
    let edition = match config_arc.edition {
        kyomi_core::config::SelfHostedEdition::Enterprise => "Enterprise",
        kyomi_core::config::SelfHostedEdition::Community => "Community",
    };
    let llm_status = if config_arc.llm_configured() {
        "configured"
    } else {
        "not configured (set ANTHROPIC_API_KEY, OPENAI_API_KEY, or LLM_API_KEY)"
    };

    eprintln!();
    eprintln!("  Kyomi Data Intelligence Platform");
    eprintln!("  \u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}");
    eprintln!("  URL:      http://localhost:{port}");
    eprintln!("  Edition:  {edition}");
    eprintln!("  Database: {db_type}");
    eprintln!("  LLM:      {llm_status}");
    eprintln!();

    tracing::info!("Kyomi Rust backend listening on port {port}");

    // KYO-493 Phase 4: startup sweep — reclassify `in_progress` chat rows
    // this instance's previous incarnation left behind (it died mid-turn)
    // as `interrupted`, plus any row past the hard-timeout age bound. See
    // `kyomi_auth::chat_service::sweep_interrupted_rows` for the two
    // clauses and why the identity boundary keeps this from touching
    // another local instance's live runs. Best-effort by design: a sweep
    // failure must not keep the server from serving — the next boot or the
    // age bound catches whatever was missed.
    match kyomi_auth::chat_service::sweep_interrupted_rows(
        &db,
        &process_instance,
        kyomi_auth::chat_service::IN_PROGRESS_HARD_TIMEOUT,
    )
    .await
    {
        Ok(n) if n > 0 => tracing::info!(
            count = n,
            "startup sweep: marked stranded in_progress chat rows as interrupted"
        ),
        Ok(_) => {}
        Err(e) => tracing::warn!("startup sweep of in_progress chat rows failed: {e}"),
    }

    // Run server with graceful shutdown on SIGTERM/SIGINT
    let shutdown_signal = async {
        let ctrl_c = tokio::signal::ctrl_c();
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("failed to register SIGTERM handler");

        tokio::select! {
            _ = ctrl_c => {
                tracing::info!("Received SIGINT, initiating graceful shutdown");
            }
            _ = sigterm.recv() => {
                tracing::info!("Received SIGTERM, initiating graceful shutdown");
            }
        }
    };

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal)
        .await
        .expect("server error");

    // Server has stopped accepting new connections — shut down background tasks
    tracing::info!("HTTP server stopped, shutting down background tasks");

    // Cancel all background tasks via the shared token
    shutdown_token.cancel();

    if let Err(e) = alerting.await {
        tracing::error!(error = %e, "Security alert task failed");
    }

    // Wait for the watch scheduler to drain active executions
    if let Some(scheduler) = watch_scheduler {
        scheduler.shutdown().await;
    }

    // KYO-493 Phase 4: graceful-shutdown sweep — runs still `in_progress`
    // here are about to lose their process, so their rows become
    // `interrupted` now instead of waiting for this instance's next boot.
    // A detached run that still lands its final write after this sweep
    // simply overwrites the status with its true terminal state
    // (`update_message` writes status unconditionally). Rows that already
    // carry a terminal status are untouched — the sweep only moves rows
    // still `in_progress`.
    match kyomi_auth::chat_service::sweep_interrupted_rows(
        &db,
        &process_instance,
        kyomi_auth::chat_service::IN_PROGRESS_HARD_TIMEOUT,
    )
    .await
    {
        Ok(n) if n > 0 => tracing::info!(
            count = n,
            "shutdown sweep: marked this instance's unfinished chat rows as interrupted"
        ),
        Ok(_) => {}
        Err(e) => tracing::warn!("shutdown sweep of in_progress chat rows failed: {e}"),
    }

    tracing::info!("Kyomi Rust backend shutdown complete");
}

/// Fetch the context window size for a model from an OpenAI-compatible API.
///
/// Queries `{base_url}/models` and looks for a matching model entry with a
/// `context_length` field. Works with OpenRouter and other providers that
/// expose model metadata via the standard models endpoint.
async fn fetch_model_context_window(base_url: &str, model: &str) -> kyomi_core::Result<u32> {
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let resp = reqwest::get(&url)
        .await
        .map_err(|e| kyomi_core::Error::Internal(format!("models API request failed: {e}")))?;

    if !resp.status().is_success() {
        return Err(kyomi_core::Error::Internal(format!(
            "models API returned {}",
            resp.status()
        )));
    }

    #[derive(serde::Deserialize)]
    struct ModelEntry {
        id: String,
        #[serde(default)]
        context_length: u32,
    }
    #[derive(serde::Deserialize)]
    struct ModelsResponse {
        data: Vec<ModelEntry>,
    }

    let body: ModelsResponse = resp
        .json()
        .await
        .map_err(|e| kyomi_core::Error::Internal(format!("models API parse failed: {e}")))?;

    let ctx = body
        .data
        .iter()
        .find(|m| m.id == model)
        .map(|m| m.context_length)
        .unwrap_or(0);

    Ok(ctx)
}
