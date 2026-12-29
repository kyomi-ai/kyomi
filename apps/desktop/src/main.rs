// SPDX-License-Identifier: AGPL-3.0-or-later

//! Kyomi Desktop — Tauri v2 native desktop app.
//!
//! All modes start on a bundled shell page (mode choice, startup progress or
//! a startup/remote failure). The page polls a Tauri command for state; the
//! shell validates a remote server's `/api/health` before saving it and
//! navigates the webview once the local server is healthy.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod download;
mod mode;
mod shell;

use kyomi_agent::local_agent::LocalAgentHost as _;
use mode::AppMode;
use shell::{PersonalStart, ShellRuntime, ShellState};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::Manager;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::MakeWriter;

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

    let log_path = init_logging();

    // --switch-mode flag resets mode and falls through to show the selector
    if std::env::args().any(|a| a == "--switch-mode") {
        mode::reset_mode();
        tracing::info!("Mode reset. Showing selector.");
    }

    let mode = mode::load_mode();
    // One generated context per process: its macOS dev-build Info.plist embed is
    // a single `#[no_mangle]` symbol, so a second `generate_context!()` in the
    // same binary fails to link.
    let mut context = tauri::generate_context!();
    // The bundled PNG icons are 16-bit RGBA, which Tauri's generated default
    // window icon rejects; every mode sets its window icon in `set_window_icon`.
    context.set_default_window_icon(None);
    match mode {
        AppMode::FirstLaunch => start_mode_selector(context, log_path),
        AppMode::Personal => start_personal_mode(context, user_env, log_path),
        AppMode::Remote { url } => start_remote_mode(context, url, log_path),
    }
    std::process::ExitCode::SUCCESS
}

// ═══════════════════════════════════════════════════════════════════════════
// Logging
// ═══════════════════════════════════════════════════════════════════════════

fn log_file_path() -> PathBuf {
    if let Some(home) = dirs::home_dir() {
        #[cfg(target_os = "macos")]
        {
            return home
                .join("Library")
                .join("Logs")
                .join("ai.kyomi.desktop")
                .join("kyomi-desktop.log");
        }
    }
    if let Some(data) = dirs::data_local_dir() {
        return data.join("ai.kyomi.desktop").join("logs").join("kyomi-desktop.log");
    }
    std::env::temp_dir().join("kyomi-desktop.log")
}

#[derive(Clone)]
struct LogWriter(Arc<Mutex<std::fs::File>>);

struct LogWriterHandle(Arc<Mutex<std::fs::File>>);

impl<'a> MakeWriter<'a> for LogWriter {
    type Writer = LogWriterHandle;
    fn make_writer(&'a self) -> Self::Writer {
        LogWriterHandle(self.0.clone())
    }
}

impl std::io::Write for LogWriterHandle {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut file = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let _ = file.write_all(buf);
        let _ = std::io::stderr().write_all(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        let mut file = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let _ = file.flush();
        let _ = std::io::stderr().flush();
        Ok(())
    }
}

fn init_logging() -> PathBuf {
    let path = log_file_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    match std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        Ok(file) => {
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_ansi(false)
                .with_writer(LogWriter(Arc::new(Mutex::new(file))))
                .init();
        }
        Err(_) => {
            tracing_subscriber::fmt().with_env_filter(filter).init();
        }
    }
    path
}

// ═══════════════════════════════════════════════════════════════════════════
// Shell (mode choice / remote mode / local startup)
// ═══════════════════════════════════════════════════════════════════════════

enum LaunchAction {
    None,
    Personal(PersonalStart),
    Remote(String),
}

struct StartGuard(shell::ShellRuntime);

impl Drop for StartGuard {
    fn drop(&mut self) {
        self.0.end_start();
    }
}

struct CancelOnDrop(tokio_util::sync::CancellationToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

fn navigate_to(app: &tauri::AppHandle<tauri::Wry>, url: &str) {
    if let Some(window) = app.get_webview_window("main")
        && let Ok(parsed) = url::Url::parse(url)
    {
        let _ = window.navigate(parsed);
    }
}

pub(crate) fn spawn_personal_start(
    app: tauri::AppHandle<tauri::Wry>,
    runtime: ShellRuntime,
    personal: PersonalStart,
) {
    if !runtime.try_begin_start() {
        return;
    }
    runtime.set(ShellState::starting("Starting Kyomi…"));
    tauri::async_runtime::spawn(async move {
        let _start_guard = StartGuard(runtime.clone());
        let port = personal.port;
        let health_url = format!("http://localhost:{port}/api/health");
        let server_runtime = runtime.clone();
        let cancel = tokio_util::sync::CancellationToken::new();
        let server_cancel = cancel.clone();
        let mut server_task = tokio::spawn(async move {
            let result = start_server(
                personal.config,
                personal.encryption_key,
                personal.port,
                personal.user_env,
                personal.base_env,
                personal.host_slot,
                server_cancel,
            )
            .await;
            match result {
                Err(error) => server_runtime.set(ShellState::server_error(error.to_string())),
                Ok(()) => server_runtime.set(ShellState::server_error(
                    "The local server stopped unexpectedly.",
                )),
            }
        });
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            tokio::select! {
                result = &mut server_task => {
                    if let Err(error) = result {
                        if error.is_panic() {
                            let message = panic_message(error.into_panic());
                            runtime.set(ShellState::server_error(format!(
                                "The local server crashed: {message}"
                            )));
                        } else {
                            runtime.set(ShellState::server_error(
                                "The local server stopped unexpectedly.",
                            ));
                        }
                    }
                    return;
                }
                _ = tokio::time::sleep(Duration::from_millis(250)) => {
                    if let Ok(client) = &client {
                        if let Ok(response) = client.get(&health_url).send().await
                            && response.status().is_success()
                        {
                            tracing::info!(port, "Backend server ready");
                            navigate_to(&app, &format!("http://localhost:{port}"));
                            return;
                        }
                    }
                    if tokio::time::Instant::now() >= deadline {
                        cancel.cancel();
                        if tokio::time::timeout(Duration::from_secs(3), &mut server_task)
                            .await
                            .is_err()
                        {
                            server_task.abort();
                        }
                        runtime.set(ShellState::server_error(
                            "The local server did not become healthy within 30 seconds.",
                        ));
                        return;
                    }
                }
            }
        }
    });
}

pub(crate) fn spawn_remote_probe(
    app: tauri::AppHandle<tauri::Wry>,
    runtime: ShellRuntime,
    url: String,
) {
    if !runtime.try_begin_start() {
        return;
    }
    runtime.set(ShellState::starting(format!("Connecting to {url}…")));
    tauri::async_runtime::spawn(async move {
        let _start_guard = StartGuard(runtime.clone());
        match shell::validate_kyomi_server_url(&url).await {
            Ok(normalized) => {
                navigate_to(&app, &normalized);
            }
            Err(reason) => {
                runtime.set(ShellState::remote_unreachable(url, reason));
            }
        }
    });
}

fn run_shell(
    context: tauri::Context<tauri::Wry>,
    runtime: ShellRuntime,
    launch: LaunchAction,
) {
    let runtime_for_setup = runtime.clone();
    let runtime_for_exit = runtime.clone();
    let launch_slot = Mutex::new(Some(launch));
    tauri::Builder::default()
        .manage(runtime)
        .manage(download::Downloads::default())
        .menu(|app| shell::build_menu(app))
        .on_menu_event(|app, event| {
            if event.id().0 == "switch-mode" {
                shell::switch_mode(app);
            }
        })
        .invoke_handler(tauri::generate_handler![
            shell::get_shell_state,
            shell::choose_local,
            shell::connect_remote,
            shell::retry_start,
            shell::open_logs,
            shell::change_server,
        ])
        .setup(move |app| {
            let popup_counter = Arc::new(std::sync::atomic::AtomicU64::new(0));
            let window = shell::build_main_window(app.handle(), popup_counter)
                .map_err(|error| format!("could not create the Kyomi window: {error}"))?;
            let _ = window.set_title("Kyomi");
            set_window_icon(&window);
            #[cfg(debug_assertions)]
            if kyomi_core::env_vars::var_os(kyomi_core::env_name!("KYOMI_DESKTOP_DEVTOOLS")).is_some() {
                window.open_devtools();
            }
            let action = launch_slot
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take()
                .unwrap_or(LaunchAction::None);
            match action {
                LaunchAction::None => {}
                LaunchAction::Personal(personal) => {
                    spawn_personal_start(
                        app.handle().clone(),
                        runtime_for_setup.clone(),
                        personal,
                    );
                }
                LaunchAction::Remote(url) => {
                    spawn_remote_probe(app.handle().clone(), runtime_for_setup.clone(), url);
                }
            }
            Ok(())
        })
        .build(context)
        .expect("error while building Kyomi Desktop")
        .run(move |_app, event| {
            if let tauri::RunEvent::Exit = event
                && let Some(personal) = runtime_for_exit.personal()
                && let Some(host) = personal
                    .host_slot
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .take()
            {
                tauri::async_runtime::block_on(
                    host.shutdown(std::time::Duration::from_secs(5)),
                );
            }
        });
}

/// First launch: show the two-card mode choice on the bundled shell page.
fn start_mode_selector(context: tauri::Context<tauri::Wry>, log_path: PathBuf) {
    tracing::info!("First launch — showing mode selector");
    let runtime = ShellRuntime::new(ShellState::mode_choice(false, None), log_path);
    run_shell(context, runtime, LaunchAction::None);
}

/// Remote mode: probe the saved server at launch; show a shell page with
/// Retry / Change server / Use Kyomi on this Mac when it cannot be reached.
fn start_remote_mode(context: tauri::Context<tauri::Wry>, server_url: String, log_path: PathBuf) {
    tracing::info!(url = server_url, "Starting Kyomi Desktop (remote mode)");
    let runtime = ShellRuntime::new(
        ShellState::starting(format!("Connecting to {server_url}…")),
        log_path,
    );
    run_shell(context, runtime, LaunchAction::Remote(server_url));
}

// ═══════════════════════════════════════════════════════════════════════════
// Personal Mode — full embedded backend
// ═══════════════════════════════════════════════════════════════════════════

/// Copy the two Google ADC shell variables from the login-shell capture into
/// this process when the launch environment did not set them (KYO-1029).
fn propagate_google_adc_shell_env(
    user_env: &kyomi_acp::UserEnv,
) -> Arc<kyomi_acp::env::AgentBaseEnv> {
    let shell_env = Arc::new(kyomi_acp::env::AgentBaseEnv::resolve(user_env));
    for (name, value) in kyomi_acp::env::google_adc_shell_overrides(&shell_env, user_env) {
        // SAFETY: called before the server runtime or any threads that read
        // the environment are started.
        unsafe {
            std::env::set_var(name, value);
        }
    }
    shell_env
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "unknown startup error".to_string()
    }
}

/// Prepare the local-mode configuration without letting a startup panic or
/// error escape before the shell window exists (KYO-1029 requirement 11).
fn prepare_personal_start(
    port: u16,
    server_url: &str,
    user_env: kyomi_acp::UserEnv,
    base_env: Arc<kyomi_acp::env::AgentBaseEnv>,
) -> Result<PersonalStart, String> {
    // Set env vars BEFORE Config::from_env() reads them.
    unsafe {
        std::env::set_var("KYOMI_MODE", "personal");
        std::env::set_var("PORT", port.to_string());
        std::env::set_var("FRONTEND_URL", server_url);
        std::env::set_var("BASE_URL", server_url);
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

    kyomi_core::constants::load_with_fallback()
        .map_err(|error| format!("Failed to load Kyomi constants: {error}"))?;

    let config = std::panic::catch_unwind(std::panic::AssertUnwindSafe(kyomi_core::Config::from_env))
        .map_err(panic_message)?;
    let encryption_key = kyomi_auth::encryption::derive_key(&config.encryption_key)
        .map_err(|error| format!("ENCRYPTION_KEY is not a valid 32-byte base64url-encoded key: {error}"))?;
    let host_slot: Arc<Mutex<Option<Arc<kyomi_acp::AcpLocalAgentHost>>>> =
        Arc::new(Mutex::new(None));
    Ok(PersonalStart {
        config: Arc::new(config),
        encryption_key: Arc::new(encryption_key),
        port,
        user_env,
        base_env,
        host_slot,
    })
}

fn start_personal_mode(
    context: tauri::Context<tauri::Wry>,
    user_env: kyomi_acp::UserEnv,
    log_path: PathBuf,
) {
    // KYO-1029: the datasource driver reads Google ADC variables from this
    // process's own environment. A Finder-launched app does not inherit shell
    // rc variables, so export only the two Google ADC names from the login
    // shell capture when the launch environment did not already set them.
    let base_env = propagate_google_adc_shell_env(&user_env);

    // Pick port: prefer 3000, fall back to random
    let port = if std::net::TcpListener::bind("127.0.0.1:3000").is_ok() {
        3000u16
    } else {
        portpicker::pick_unused_port().expect("no free TCP port available")
    };
    let server_url = format!("http://localhost:{port}");

    tracing::info!(port, "Starting Kyomi Desktop (personal mode)");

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

    match prepare_personal_start(port, &server_url, user_env, base_env) {
        Ok(personal) => {
            let runtime = ShellRuntime::new(ShellState::starting("Starting Kyomi…"), log_path)
                .with_personal(personal.clone());
            run_shell(context, runtime, LaunchAction::Personal(personal));
        }
        Err(message) => {
            tracing::error!(error = %message, "Kyomi Desktop startup failed before the server started");
            let runtime = ShellRuntime::new(ShellState::server_error(message), log_path);
            run_shell(context, runtime, LaunchAction::None);
        }
    }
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

/// Start the full Kyomi axum server (personal mode only).
pub(crate) async fn start_server(
    config_arc: std::sync::Arc<kyomi_core::Config>,
    encryption_key_arc: std::sync::Arc<[u8; 32]>,
    port: u16,
    user_env: kyomi_acp::UserEnv,
    base_env: std::sync::Arc<kyomi_acp::env::AgentBaseEnv>,
    host_slot: std::sync::Arc<
        std::sync::Mutex<Option<std::sync::Arc<kyomi_acp::AcpLocalAgentHost>>>,
    >,
    cancel: tokio_util::sync::CancellationToken,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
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
        precaptured_env: Some(base_env),
    }));
    let previous_host = host_slot
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .replace(local_agent_host.clone());
    if let Some(previous_host) = previous_host {
        let _ = tokio::time::timeout(
            Duration::from_secs(5),
            previous_host.shutdown(Duration::from_secs(5)),
        )
        .await;
    }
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

    let mcp = Arc::new(
        kyomi_auth::mcp_connection_oauth::McpAuthorizer::production(
            kyomi_core::datasource_registry::Deployment::from_config(&config_arc),
        )?,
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
        mcp,
    };

    let shutdown_token = CancellationToken::new();
    let _shutdown_guard = CancelOnDrop(shutdown_token.clone());

    let _durable_chat_worker = kyomi_agent::durable_chat::DurableChatWorker {
        db: state.db.clone(),
        kv: state.kv.clone(),
        encryption_key: state.encryption_key.clone(),
        embedding: state.embedding.clone(),
        ws_manager: state.ws_manager.clone(),
        app_config: state.config.clone(),
        connect_registry: Some(state.connect_registry.clone()),
        mcp: state.mcp.clone(),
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
                email_service: kyomi_auth::email_service::EmailService::from_env(),
                connect_registry: Some(connect_registry),
                mcp: state.mcp.clone(),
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

    let monitor = kyomi_server::request_log::RequestMonitor::new(&state);
    let alerting_shutdown = shutdown_token.child_token();
    let alerting =
        monitor.spawn_alerting(&state, async move { alerting_shutdown.cancelled().await });
    let router = kyomi_server::build_router(state, kyomi_server::ServerExtras::default());
    let app = kyomi_server::wrap_service(router, monitor);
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

    if cancel.is_cancelled() {
        return Err("The local server start was cancelled.".into());
    }
    let listener = tokio::net::TcpListener::bind(format!("127.0.0.1:{port}")).await?;

    tracing::info!(port, "Kyomi backend listening");
    tokio::select! {
        result = axum::serve(listener, app) => {
            result?;
        }
        _ = cancel.cancelled() => {}
    }

    shutdown_token.cancel();
    if let Err(e) = alerting.await {
        tracing::error!(error = %e, "Security alert task failed");
    }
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
