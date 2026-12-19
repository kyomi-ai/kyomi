// SPDX-License-Identifier: AGPL-3.0-or-later

//! Kyomi Desktop — Tauri v2 native desktop app.
//!
//! Three startup paths:
//! - **First launch**: shows a mode selector (Just Me / Connect to Server)
//! - **Personal mode**: spawns the full embedded backend on localhost
//! - **Remote mode**: thin webview pointed at a remote Kyomi server URL

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod mode;

use kyomi_agent::local_agent::LocalAgentHost as _;
use mode::{AppMode, load_mode, reset_mode, save_mode};
use tauri::Manager;
use tracing_subscriber::EnvFilter;

fn main() -> std::process::ExitCode {
    // The launch-time environment, taken before anything calls `set_var`. Agents
    // start from this snapshot minus Kyomi's own secrets (KYO-1005 design §3.2).
    let user_env = kyomi_acp::UserEnv::snapshot();

    // An agent started by Kyomi runs this binary as its MCP stdio server. That path
    // must come first: it speaks the protocol on stdout, so nothing else (tracing,
    // Tauri, mode loading) may run or print before it.
    if std::env::args().nth(1).as_deref() == Some("--mcp-stdio-bridge") {
        return kyomi_mcp_bridge::run_from_process();
    }

    // Select the TLS provider before anything can open TLS (redis, datasource
    // drivers, reqwest): both Ring and AWS-LC are linked, so Rustls cannot pick one
    // implicitly. The server binary does the same as its first statement.
    kyomi_auth::initialize_tls_provider();

    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    // --switch-mode flag resets mode and falls through to show the selector
    if std::env::args().any(|a| a == "--switch-mode") {
        reset_mode();
        tracing::info!("Mode reset. Showing selector.");
    }

    let mode = load_mode();
    // One generated context per process: its macOS dev-build Info.plist embed is
    // a single `#[no_mangle]` symbol, so a second `generate_context!()` in the
    // same binary fails to link.
    let mut context = tauri::generate_context!();
    // The bundled PNG icons are 16-bit RGBA, which Tauri's generated default
    // window icon rejects; every mode sets its window icon in `set_window_icon`.
    context.set_default_window_icon(None);
    match mode {
        AppMode::FirstLaunch => start_mode_selector(context),
        AppMode::Personal => start_personal_mode(context, user_env),
        AppMode::Remote { url } => start_remote_mode(context, &url),
    }
    std::process::ExitCode::SUCCESS
}

// ═══════════════════════════════════════════════════════════════════════════
// Mode Selector — first launch
// ═══════════════════════════════════════════════════════════════════════════

/// Show a mode selector page on a tiny local HTTP server, then restart into
/// the chosen mode.
fn start_mode_selector(context: tauri::Context<tauri::Wry>) {
    tracing::info!("First launch — showing mode selector");

    // Pick a random port for the selector's HTTP server
    let port = portpicker::pick_unused_port().expect("no free TCP port");

    // Spawn a tiny HTTP server that serves the selector HTML and receives the choice
    let (tx, rx) = std::sync::mpsc::channel::<AppMode>();

    let tx_clone = tx.clone();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Runtime::new().expect("failed to create tokio runtime");
        rt.block_on(async {
            use axum::{routing::{get, post}, Router, Json, response::Html};

            let html = mode::selector_html(port);
            let tx = tx_clone;

            let app = Router::new()
                .route("/", get(move || async move { Html(html.clone()) }))
                .route("/select", post(move |Json(body): Json<serde_json::Value>| async move {
                    let mode_str = body.get("mode").and_then(|v| v.as_str()).unwrap_or("");
                    let chosen = match mode_str {
                        "personal" => AppMode::Personal,
                        "remote" => {
                            let url = body.get("url").and_then(|v| v.as_str())
                                .unwrap_or("https://app.kyomi.ai").to_string();
                            AppMode::Remote { url }
                        }
                        _ => return "error",
                    };
                    save_mode(&chosen);
                    let _ = tx.send(chosen);
                    "ok"
                }));

            let listener = tokio::net::TcpListener::bind(format!("127.0.0.1:{port}"))
                .await.expect("failed to bind selector HTTP server");
            axum::serve(listener, app).await.expect("selector HTTP server error");
        });
    });

    // Build Tauri and navigate to the selector page
    tauri::Builder::default()
        .setup(move |app| {
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.set_title("Kyomi — Get Started");
                set_window_icon(&window);

                let url = format!("http://localhost:{port}/");
                let parsed = url::Url::parse(&url).expect("valid URL");
                let _ = tauri::WebviewWindow::navigate(&window, parsed);
            }

            // Wait for mode selection, then re-exec the binary without --switch-mode
            let app_handle = app.handle().clone();
            std::thread::spawn(move || {
                if let Ok(_mode) = rx.recv() {
                    // Re-exec ourselves without --switch-mode to start in the chosen mode.
                    let exe = std::env::current_exe().expect("failed to get current exe path");
                    let _ = std::process::Command::new(exe).spawn();
                    app_handle.exit(0);
                }
            });

            Ok(())
        })
        .run(context)
        .expect("error while running mode selector");
}

// ═══════════════════════════════════════════════════════════════════════════
// Remote Mode — thin webview client
// ═══════════════════════════════════════════════════════════════════════════

/// Open a webview pointed at a remote Kyomi server. No embedded backend.
fn start_remote_mode(context: tauri::Context<tauri::Wry>, server_url: &str) {
    tracing::info!(url = server_url, "Starting Kyomi Desktop (remote mode)");

    let url = server_url.to_string();

    tauri::Builder::default()
        .setup(move |app| {
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.set_title("Kyomi");
                set_window_icon(&window);

                let parsed = url::Url::parse(&url).expect("valid server URL");
                let _ = tauri::WebviewWindow::navigate(&window, parsed);
            }
            Ok(())
        })
        .run(context)
        .expect("error while running Kyomi Desktop (remote)");
}

// ═══════════════════════════════════════════════════════════════════════════
// Personal Mode — full embedded backend
// ═══════════════════════════════════════════════════════════════════════════

fn start_personal_mode(context: tauri::Context<tauri::Wry>, user_env: kyomi_acp::UserEnv) {
    use std::sync::{Arc, OnceLock};
    // Pick port: prefer 3000, fall back to random
    let port = if std::net::TcpListener::bind("127.0.0.1:3000").is_ok() {
        3000u16
    } else {
        portpicker::pick_unused_port().expect("no free TCP port available")
    };
    let server_url = format!("http://localhost:{port}");

    // Set env vars BEFORE Config::from_env() reads them.
    unsafe {
        std::env::set_var("KYOMI_MODE", "personal");
        std::env::set_var("PORT", port.to_string());
        std::env::set_var("FRONTEND_URL", &server_url);
        std::env::set_var("BASE_URL", &server_url);
        std::env::set_var("ENABLE_SCHEDULERS", "true");
    }

    // Use OS-standard app data directory if DATA_DIR not already set
    if kyomi_core::env_vars::var(kyomi_core::env_name!("DATA_DIR")).is_err()
        && let Some(data_dir) = dirs::data_dir()
    {
        let kyomi_data = data_dir.join("ai.kyomi.desktop");
        unsafe {
            std::env::set_var("DATA_DIR", kyomi_data.to_string_lossy().as_ref());
        }
    }

    kyomi_core::constants::load_with_fallback().expect("failed to load shared constants");

    let config = kyomi_core::Config::from_env();
    let config_arc = Arc::new(config);

    let encryption_key = kyomi_auth::encryption::derive_key(&config_arc.encryption_key)
        .expect("ENCRYPTION_KEY must be a valid 32-byte base64url-encoded key");
    let encryption_key_arc = Arc::new(encryption_key);

    tracing::info!(port, "Starting Kyomi Desktop (personal mode)");

    let config_for_server = config_arc.clone();
    let encryption_key_for_server = encryption_key_arc.clone();
    // Holds the local-agent host once the embedded server has opened its database,
    // so the exit event can stop every agent process this desktop instance started.
    let host_slot: Arc<OnceLock<Arc<kyomi_acp::AcpLocalAgentHost>>> = Arc::new(OnceLock::new());
    let host_slot_for_exit = host_slot.clone();

    // Clear WebKit cache on startup so the webview always loads fresh embedded assets.
    if let Some(data_dir) = dirs::data_dir() {
        let cache_dir = data_dir.join("ai.kyomi.desktop");
        for dir_name in &["WebKitCache", "CacheStorage", "serviceworkers"] {
            let dir = cache_dir.join(dir_name);
            if dir.exists() {
                let _ = std::fs::remove_dir_all(&dir);
            }
        }
    }

    tauri::Builder::default()
        .setup(move |app| {
            if let Some(window) = app.get_webview_window("main") {
                let title = if port == 3000 {
                    "Kyomi".to_string()
                } else {
                    format!("Kyomi (port {port})")
                };
                let _ = window.set_title(&title);
                set_window_icon(&window);

                #[cfg(debug_assertions)]
                window.open_devtools();
            }

            let app_handle = app.handle().clone();
            let config_arc = config_for_server;
            let encryption_key_arc = encryption_key_for_server;
            let host_slot = host_slot.clone();

            tauri::async_runtime::spawn(async move {
                if let Err(e) = start_server(
                    config_arc,
                    encryption_key_arc,
                    port,
                    user_env,
                    host_slot,
                )
                .await
                {
                    tracing::error!(error = %e, "Server failed");
                }
            });

            let server_url = format!("http://localhost:{port}");
            tauri::async_runtime::spawn(async move {
                wait_for_server_and_navigate(&server_url, &app_handle).await;
            });

            Ok(())
        })
        .build(context)
        .expect("error while building Kyomi Desktop")
        .run(move |_app, event| {
            if let tauri::RunEvent::Exit = event
                && let Some(host) = host_slot_for_exit.get()
            {
                tauri::async_runtime::block_on(
                    host.shutdown(std::time::Duration::from_secs(5)),
                );
            }
        });
}

// ═══════════════════════════════════════════════════════════════════════════
// Shared helpers
// ═══════════════════════════════════════════════════════════════════════════


fn set_window_icon(window: &tauri::WebviewWindow) {
    let icon_bytes = include_bytes!("../icons/128x128.png");
    if let Ok(icon) = tauri::image::Image::from_bytes(icon_bytes) {
        let _ = window.set_icon(icon);
    }
}

async fn wait_for_server_and_navigate(url: &str, app_handle: &tauri::AppHandle<tauri::Wry>) {
    let health_url = format!("{url}/api/health");
    let client = reqwest::Client::new();

    for attempt in 1..=60 {
        match client.get(&health_url).send().await {
            Ok(resp) if resp.status().is_success() => {
                tracing::info!(url, "Backend server ready");
                if let Some(window) = app_handle.get_webview_window("main") {
                    let parsed = url::Url::parse(url).expect("valid URL");
                    let _ = tauri::WebviewWindow::navigate(&window, parsed);
                }
                return;
            }
            _ => {
                if attempt % 10 == 0 {
                    tracing::debug!(attempt, "Waiting for backend server...");
                }
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
        }
    }
    tracing::error!("Backend server did not become ready within 15 seconds");
}

/// Start the full Kyomi axum server (personal mode only).
async fn start_server(
    config_arc: std::sync::Arc<kyomi_core::Config>,
    encryption_key_arc: std::sync::Arc<[u8; 32]>,
    port: u16,
    user_env: kyomi_acp::UserEnv,
    host_slot: std::sync::Arc<std::sync::OnceLock<std::sync::Arc<kyomi_acp::AcpLocalAgentHost>>>,
) -> Result<(), Box<dyn std::error::Error>> {
    use std::sync::Arc;
    use tokio_util::sync::CancellationToken;

    let embedding = kyomi_embed::LazyEmbedding::new();
    let embedding_for_loader = embedding.clone();
    tokio::task::spawn_blocking(move || match kyomi_embed::EmbeddingService::new() {
        Ok(svc) => embedding_for_loader.set(svc),
        Err(e) => {
            tracing::error!("Failed to load embedding model: {e}");
            tracing::error!("Full error chain: {e:?}");
        }
    });

    let db = kyomi_core::db::DbPool::connect(&config_arc.database_url).await?;

    if config_arc.is_personal() {
        kyomi_server::auto_provision_personal_mode(&db).await?;
    }

    let kv = kyomi_core::create_kv_store(None).await?;

    let rp_origin = url::Url::parse(&config_arc.frontend_url)?;
    let webauthn = match kyomi_auth::webauthn::build_webauthn(
        &config_arc.webauthn_rp_id,
        &config_arc.webauthn_rp_name,
        &rp_origin,
    ) {
        Ok(w) => w,
        Err(e) => {
            tracing::warn!("WebAuthn unavailable ({e}) — passkeys disabled");
            let localhost_origin = url::Url::parse("http://localhost")?;
            kyomi_auth::webauthn::build_webauthn(
                "localhost",
                &config_arc.webauthn_rp_name,
                &localhost_origin,
            )?
        }
    };

    let enable_schedulers = config_arc.enable_schedulers;
    let ws_manager = kyomi_auth::websocket::WebSocketManager::new(None, db.clone());
    let data_dir = kyomi_core::standalone::data_dir();
    let work_root = kyomi_acp::process::default_work_root()?;
    let spawner = kyomi_acp::process::AgentSpawner::start(work_root, &data_dir)?;
    let local_agent_host = Arc::new(kyomi_acp::AcpLocalAgentHost::new(kyomi_acp::HostOptions {
        data_dir,
        encryption_key: *encryption_key_arc,
        port,
        db: db.clone(),
        ws_manager: ws_manager.clone(),
        user_env,
        spawner,
        bridge_program: std::env::current_exe()?,
    }));
    let _ = host_slot.set(local_agent_host.clone());
    let local_agents: Arc<dyn kyomi_agent::local_agent::LocalAgentHost> =
        local_agent_host.clone();
    let mcp_sessions = kyomi_auth::mcp_session_manager::MCPSessionManager::new(kv.clone());
    let connect_registry = kyomi_datasource_server::ConnectRegistry::new_local();
    kyomi_agent::catalog::connect_transport::install_connect_registry(connect_registry.clone());
    let registry = kyomi_core::platform::PlatformRegistry::new();
    let platforms = Arc::new(registry);

    // KYO-493: resolved once at startup — see the doc on
    // `resolve_process_instance` for why. `config_arc.is_personal()` is
    // always true on this boot path, so this always resolves to the fixed
    // "desktop" literal regardless of HOSTNAME/port.
    let process_instance = kyomi_core::resolve_process_instance(
        &config_arc,
        kyomi_core::env_vars::var(kyomi_core::env_name!("HOSTNAME")).ok().as_deref(),
        config_arc.port,
    );

    let state = kyomi_server::state::AppState {
        db: db.clone(),
        kv: kv.clone(),
        redis: None,
        config: config_arc.clone(),
        encryption_key: encryption_key_arc.clone(),
        webauthn: Arc::new(webauthn),
        embedding: embedding.clone(),
        ws_manager: ws_manager.clone(),
        stripe: None,
        mcp_sessions,
        cancel_registry: kyomi_server::cancel_registry::CancelRegistry::default(),
        connect_token: None,
        connect_registry: connect_registry.clone(),
        local_agents: Some(local_agents.clone()),
        platforms: platforms.clone(),
        // No periodic re-check here (KYO-716 only wires that into
        // apps/server/src/main.rs) — `Default` is still truthful at this
        // instant: `db` above just finished `DbPool::connect`, which always
        // migrates before returning successfully, so drift is zero here by
        // construction.
        schema_drift: kyomi_server::schema_drift::SchemaDriftStatus::default(),
        process_instance: process_instance.clone(),
    };

    let shutdown_token = CancellationToken::new();

    let _durable_chat_worker = kyomi_agent::durable_chat::DurableChatWorker {
        db: state.db.clone(),
        kv: state.kv.clone(),
        encryption_key: state.encryption_key.clone(),
        embedding: state.embedding.clone(),
        ws_manager: state.ws_manager.clone(),
        app_config: state.config.clone(),
        connect_registry: Some(state.connect_registry.clone()),
        local_agents: Some(local_agents),
        platforms: state.platforms.clone(),
        owner: state.process_instance.clone(),
        shutdown: shutdown_token.child_token(),
    }.start();

    let watch_scheduler = if enable_schedulers {
        let catalog_scheduler = Arc::new(kyomi_agent::CatalogRefreshScheduler::new(
            db.clone(),
            kv.clone(),
            encryption_key_arc.clone(),
            embedding.clone(),
            shutdown_token.child_token(),
            config_arc.clone(),
        ));
        let _ = catalog_scheduler.start();
        tracing::info!("Catalog refresh scheduler started");

        let scheduler = Arc::new(kyomi_agent::WatchScheduler::new(
            kyomi_agent::WatchSchedulerDeps {
                db: db.clone(),
                kv,
                encryption_key: encryption_key_arc,
                embedding,
                ws_manager,
                config: config_arc.clone(),
                connect_registry: Some(connect_registry),
                platforms,
                cancel: shutdown_token.child_token(),
            },
        ));
        let _scheduler_handle = scheduler.clone().start();
        tracing::info!("Watch scheduler started");
        Some(scheduler)
    } else {
        None
    };

    let router = kyomi_server::build_router(state, kyomi_server::ServerExtras::default());
    let app = kyomi_server::wrap_service(router);
    // KYO-493 Phase 4: startup sweep — in personal mode this process is
    // the fixed `"desktop"` identity, so this reclaims any `in_progress`
    // chat row a previous run of the app left behind, plus rows past the
    // hard-timeout age bound. Best-effort: a sweep failure must not keep
    // the app from starting.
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

    let listener = tokio::net::TcpListener::bind(format!("127.0.0.1:{port}")).await?;

    tracing::info!(port, "Kyomi backend listening");
    axum::serve(listener, app).await?;

    shutdown_token.cancel();
    if let Some(scheduler) = watch_scheduler {
        scheduler.shutdown().await;
    }

    // KYO-493 Phase 4: graceful-shutdown sweep — runs still `in_progress`
    // when the app exits are about to lose their process, so their rows
    // become `interrupted` now instead of waiting for the next launch. A
    // detached run that still lands its final write after this sweep
    // simply overwrites the status with its true terminal state
    // (`update_message` writes status unconditionally).
    match kyomi_auth::chat_service::sweep_interrupted_rows(
        &db,
        &process_instance,
        kyomi_auth::chat_service::IN_PROGRESS_HARD_TIMEOUT,
    )
    .await
    {
        Ok(n) if n > 0 => tracing::info!(
            count = n,
            "shutdown sweep: marked unfinished chat rows as interrupted"
        ),
        Ok(_) => {}
        Err(e) => tracing::warn!("shutdown sweep of in_progress chat rows failed: {e}"),
    }

    tracing::info!("Kyomi backend shutdown complete");
    Ok(())
}
