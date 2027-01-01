// SPDX-License-Identifier: AGPL-3.0-or-later

//! Shared test harness for the `contract_*` integration tests in `apps/server`.
//!
//! Lives as a library crate (not a `tests/common/` module) so that `pub` items
//! are treated as public API and don't trigger `dead_code` in consumer test
//! binaries that only read a subset of `AuthContext` fields.

use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;

/// Shared server state for authenticated tests.
///
/// When `CONTRACT_TEST_BASE_URL` is set, the harness points at an external
/// server and the optional fields are `None`.
pub struct TestServer {
    pub base_url: String,
    pub db: Option<kyomi_core::DbPool>,
    pub kv: Option<kyomi_core::KVPool>,
    pub jwt_secret: Option<String>,
    pub encryption_key: Option<Arc<[u8; 32]>>,
    pub ws_manager: Option<kyomi_auth::websocket::WebSocketManager>,
}

/// An authenticated test context with a user, workspace, and JWT.
pub struct AuthContext {
    pub base_url: String,
    pub access_token: String,
    pub user_id: String,
    pub workspace_id: String,
    pub db: kyomi_core::DbPool,
    pub kv: kyomi_core::KVPool,
    pub encryption_key: Arc<[u8; 32]>,
    pub jwt_secret: String,
    pub ws_manager: kyomi_auth::websocket::WebSocketManager,
}

/// Spin up an in-process test server (or point at `CONTRACT_TEST_BASE_URL`).
pub async fn setup_server() -> TestServer {
    setup_server_with_local_agents(None).await
}

/// [`setup_server`] with a local-agent host installed, as the desktop app does in
/// personal mode. Ignored when pointing at an external server.
pub async fn setup_server_with_local_agents(
    local_agents: Option<Arc<dyn kyomi_agent::local_agent::LocalAgentHost>>,
) -> TestServer {
    setup_server_with(&|_| {}, local_agents).await
}

/// [`setup_server_with_local_agents`] with the test configuration adjusted first
/// (for example to remove the LLM keys).
pub async fn setup_server_with(
    edit_config: &dyn Fn(&mut kyomi_core::Config),
    local_agents: Option<Arc<dyn kyomi_agent::local_agent::LocalAgentHost>>,
) -> TestServer {
    setup_server_with_email_service(
        edit_config,
        local_agents,
        kyomi_auth::email_service::EmailService::from_env(),
    )
    .await
}

pub async fn setup_server_with_email_service(
    edit_config: &dyn Fn(&mut kyomi_core::Config),
    local_agents: Option<Arc<dyn kyomi_agent::local_agent::LocalAgentHost>>,
    email_service: kyomi_auth::email_service::EmailService,
) -> TestServer {
    if let Ok(url) = kyomi_core::env_vars::var(kyomi_core::env_name!("CONTRACT_TEST_BASE_URL")) {
        return TestServer {
            base_url: url,
            db: None,
            kv: None,
            jwt_secret: None,
            encryption_key: None,
            ws_manager: None,
        };
    }

    if let Ok(path) = kyomi_core::constants::find_constants_file() {
        let _ = kyomi_core::constants::load(&path);
    }

    let mut config = kyomi_core::Config::test_config();
    edit_config(&mut config);
    // KYO-242: connects to (and provisions/self-heals) this worktree's
    // private test database rather than the shared `kyomi_test` database.
    let db = kyomi_core::test_db::connect_test_pool()
        .await
        .expect("test DB should be reachable and migratable — see the error for the remedy");
    start_server(config, db, own_kv_store(), local_agents, email_service).await
}

/// A test server's own KV store, never the Redis the environment may name:
/// rate-limit counters there would be shared with every other test and run.
fn own_kv_store() -> kyomi_core::KVPool {
    kyomi_core::kv_store_memory::InMemoryKVStore::new_pool()
}

/// Spin up an in-process server in personal (desktop) mode: SQLite, no
/// authentication, every request is the local user. This is the server a local
/// agent's MCP bridge talks to in the desktop app.
pub async fn setup_personal_server(
    local_agents: Option<Arc<dyn kyomi_agent::local_agent::LocalAgentHost>>,
) -> TestServer {
    let (config, db, kv) = personal_config_db_kv().await;
    start_server(
        config,
        db,
        kv,
        local_agents,
        kyomi_auth::email_service::EmailService::from_env(),
    )
    .await
}

/// Like [`setup_personal_server`], but builds the local-agent host from the
/// server's own database and bound port before the router starts serving. The
/// desktop app knows its port before starting the server too, and the host's MCP
/// bridge URL must point at that exact port.
pub async fn setup_personal_server_with_agents<F>(make_local_agents: F) -> TestServer
where
    F: FnOnce(&kyomi_core::DbPool, u16) -> Option<Arc<dyn kyomi_agent::local_agent::LocalAgentHost>>,
{
    setup_personal_server_with_mcp(production_mcp(), make_local_agents).await
}

/// [`setup_personal_server_with_agents`] reaching MCP servers through the
/// test's authorizer.
pub async fn setup_personal_server_with_mcp<F>(
    mcp: Arc<kyomi_auth::mcp_connection_oauth::McpAuthorizer>,
    make_local_agents: F,
) -> TestServer
where
    F: FnOnce(&kyomi_core::DbPool, u16) -> Option<Arc<dyn kyomi_agent::local_agent::LocalAgentHost>>,
{
    let (config, db, kv) = personal_config_db_kv().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("failed to bind test server");
    let port = listener
        .local_addr()
        .expect("failed to get local addr")
        .port();
    let local_agents = make_local_agents(&db, port);
    start_server_with_mcp(
        config,
        db,
        kv,
        listener,
        local_agents,
        mcp,
        kyomi_auth::email_service::EmailService::from_env(),
    )
    .await
}

async fn personal_config_db_kv() -> (
    kyomi_core::Config,
    kyomi_core::DbPool,
    kyomi_core::KVPool,
) {
    if let Ok(path) = kyomi_core::constants::find_constants_file() {
        let _ = kyomi_core::constants::load(&path);
    }

    let mut config = kyomi_core::Config::test_config();
    config.mode = kyomi_core::config::KyomiMode::Personal;
    // As `Config::from_env` derives it: personal mode is self-hosted.
    config.self_hosted = true;
    let db = kyomi_core::DbPool::connect("sqlite::memory:")
        .await
        .expect("in-memory SQLite should open and migrate");
    kyomi_server::auto_provision_personal_mode(&db)
        .await
        .expect("personal mode should provision its local user");
    (config, db, own_kv_store())
}

async fn start_server(
    config: kyomi_core::Config,
    db: kyomi_core::DbPool,
    kv: kyomi_core::KVPool,
    local_agents: Option<Arc<dyn kyomi_agent::local_agent::LocalAgentHost>>,
    email_service: kyomi_auth::email_service::EmailService,
) -> TestServer {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("failed to bind test server");
    start_server_on_listener(config, db, kv, listener, local_agents, email_service).await
}

/// An in-process server on a test's own database, reaching MCP servers through
/// the test's authorizer. `edit_config` adjusts the test configuration first.
pub async fn setup_server_with_mcp(
    db: kyomi_core::DbPool,
    mcp: Arc<kyomi_auth::mcp_connection_oauth::McpAuthorizer>,
    edit_config: &dyn Fn(&mut kyomi_core::Config),
) -> TestServer {
    setup_server_with_mcp_and_local_agents(db, mcp, edit_config, None).await
}

/// [`setup_server_with_mcp`] with a local-agent host installed.
pub async fn setup_server_with_mcp_and_local_agents(
    db: kyomi_core::DbPool,
    mcp: Arc<kyomi_auth::mcp_connection_oauth::McpAuthorizer>,
    edit_config: &dyn Fn(&mut kyomi_core::Config),
    local_agents: Option<Arc<dyn kyomi_agent::local_agent::LocalAgentHost>>,
) -> TestServer {
    if let Ok(path) = kyomi_core::constants::find_constants_file() {
        let _ = kyomi_core::constants::load(&path);
    }
    let mut config = kyomi_core::Config::test_config();
    edit_config(&mut config);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("failed to bind test server");
    start_server_with_mcp(
        config,
        db,
        own_kv_store(),
        listener,
        local_agents,
        mcp,
        kyomi_auth::email_service::EmailService::from_env(),
    )
    .await
}

async fn start_server_on_listener(
    config: kyomi_core::Config,
    db: kyomi_core::DbPool,
    kv: kyomi_core::KVPool,
    listener: tokio::net::TcpListener,
    local_agents: Option<Arc<dyn kyomi_agent::local_agent::LocalAgentHost>>,
    email_service: kyomi_auth::email_service::EmailService,
) -> TestServer {
    start_server_with_mcp(
        config,
        db,
        kv,
        listener,
        local_agents,
        production_mcp(),
        email_service,
    )
    .await
}

fn production_mcp() -> Arc<kyomi_auth::mcp_connection_oauth::McpAuthorizer> {
    Arc::new(
        kyomi_auth::mcp_connection_oauth::McpAuthorizer::production(
            kyomi_core::datasource_registry::Deployment::KyomiCloud,
        )
        .expect("MCP transport"),
    )
}

async fn start_server_with_mcp(
    config: kyomi_core::Config,
    db: kyomi_core::DbPool,
    kv: kyomi_core::KVPool,
    listener: tokio::net::TcpListener,
    local_agents: Option<Arc<dyn kyomi_agent::local_agent::LocalAgentHost>>,
    mcp: Arc<kyomi_auth::mcp_connection_oauth::McpAuthorizer>,
    email_service: kyomi_auth::email_service::EmailService,
) -> TestServer {
    let encryption_key = kyomi_auth::encryption::derive_key(&config.encryption_key)
        .expect("test encryption key should be valid base64url");

    let rp_origin =
        url::Url::parse(&config.frontend_url).expect("frontend_url must be a valid URL");
    let webauthn = kyomi_auth::webauthn::build_webauthn(
        &config.webauthn_rp_id,
        &config.webauthn_rp_name,
        &rp_origin,
    )
    .expect("webauthn build");

    let jwt_secret = config.jwt_secret.clone();
    let encryption_key_arc = Arc::new(encryption_key);

    let state = kyomi_server::state::AppState {
        db: db.clone(),
        kv: kv.clone(),
        redis: None,
        config: Arc::new(config.clone()),
        encryption_key: encryption_key_arc.clone(),
        webauthn: Arc::new(webauthn),
        embedding: kyomi_embed::LazyEmbedding::loaded(
            kyomi_embed::EmbeddingService::new().expect("embedding model"),
        ),
        ws_manager: kyomi_auth::websocket::WebSocketManager::new(None, db.clone()),
        stripe: None,
        mcp_sessions: kyomi_auth::mcp_session_manager::MCPSessionManager::new(kv.clone()),
        cancel_registry: kyomi_server::cancel_registry::CancelRegistry::default(),
        connect_token: None,
        connect_registry: kyomi_server::connect::registry::ConnectRegistry::new_local(),
        mcp,
        local_agents,
        platforms: Arc::new(kyomi_core::platform::PlatformRegistry::new()),
        schema_drift: kyomi_server::schema_drift::SchemaDriftStatus::default(),
        process_instance: "test-instance:0".to_string(),
    };

    // Mirrors apps/server/src/main.rs's route assembly: build the core
    // router, then conditionally nest platform-specific routes. Without
    // this, `/api/v1/slack/*` falls through to the SPA fallback in every
    // contract test — see KYO-254. `AppState` is `Clone`, so `slack_state`
    // is derived from the already-built `state` rather than duplicating
    // each field's construction.
    #[cfg(feature = "slack")]
    let slack_state = kyomi_slack::SlackState {
        db: state.db.clone(),
        kv: state.kv.clone(),
        redis: state.redis.clone(),
        config: state.config.clone(),
        encryption_key: state.encryption_key.clone(),
        slack_client: kyomi_slack::client::SlackClient::new()
            .expect("Slack client should build — construction only builds a reqwest::Client"),
        ws_manager: state.ws_manager.clone(),
        embedding: state.embedding.clone(),
        connect_registry: state.connect_registry.clone(),
        mcp: state.mcp.clone(),
        platforms: state.platforms.clone(),
    };

    let extras = kyomi_server::ServerExtras {
        #[cfg(feature = "slack")]
        slack_client: Some(slack_state.slack_client.clone()),
        email_service,
    };
    let ws_manager = state.ws_manager.clone();
    let monitor = kyomi_server::request_log::RequestMonitor::new(&state);
    let router = kyomi_server::build_router(state, extras);
    #[cfg(feature = "slack")]
    let router = router.nest(
        "/api/v1/slack",
        kyomi_slack::routes::routes().with_state(slack_state),
    );
    let app = kyomi_server::wrap_service(router, monitor);

    let addr = listener.local_addr().expect("failed to get local addr");

    tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("test server exited with error");
    });

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    TestServer {
        base_url: format!("http://{addr}"),
        db: Some(db),
        kv: Some(kv),
        jwt_secret: Some(jwt_secret),
        encryption_key: Some(encryption_key_arc),
        ws_manager: Some(ws_manager),
    }
}

/// Base URL for unauthenticated tests.
pub async fn base_url() -> String {
    setup_server().await.base_url
}

/// Create an authenticated test context with a unique admin user and workspace.
///
/// `display_name` and `email_prefix` vary per test file so parallel runs don't
/// collide (e.g. `"Billing Test User"` + `"bill"` produces emails of the form
/// `bill-test-<suffix>@contract-test.local`).
pub async fn setup_auth_context(
    display_name: &str,
    email_prefix: &str,
    suffix: &str,
) -> Option<AuthContext> {
    setup_auth_context_with_local_agents(display_name, email_prefix, suffix, None).await
}

/// [`setup_auth_context`] against a server that has a local-agent host installed.
pub async fn setup_auth_context_with_local_agents(
    display_name: &str,
    email_prefix: &str,
    suffix: &str,
    local_agents: Option<Arc<dyn kyomi_agent::local_agent::LocalAgentHost>>,
) -> Option<AuthContext> {
    setup_auth_context_with(display_name, email_prefix, suffix, &|_| {}, local_agents).await
}

/// [`setup_auth_context_with_local_agents`] with the test configuration adjusted
/// first (for example to remove the LLM keys).
pub async fn setup_auth_context_with(
    display_name: &str,
    email_prefix: &str,
    suffix: &str,
    edit_config: &dyn Fn(&mut kyomi_core::Config),
    local_agents: Option<Arc<dyn kyomi_agent::local_agent::LocalAgentHost>>,
) -> Option<AuthContext> {
    let server = setup_server_with(edit_config, local_agents).await;
    add_user(server, display_name, email_prefix, suffix).await
}

/// [`setup_auth_context_with`] on a server whose server functions use the
/// supplied mail transport (for example a local test receiver).
pub async fn setup_auth_context_with_email_service(
    display_name: &str,
    email_prefix: &str,
    suffix: &str,
    edit_config: &dyn Fn(&mut kyomi_core::Config),
    email_service: kyomi_auth::email_service::EmailService,
) -> Option<AuthContext> {
    let server = setup_server_with_email_service(edit_config, None, email_service).await;
    add_user(server, display_name, email_prefix, suffix).await
}

/// [`setup_auth_context`] against an in-process server on a database the caller
/// chose, for tests that run on both SQLite and Postgres (see
/// [`on_both_databases`]).
pub async fn setup_auth_context_on(
    db: kyomi_core::DbPool,
    display_name: &str,
    email_prefix: &str,
    suffix: &str,
) -> AuthContext {
    let _ = kyomi_core::constants::load_with_fallback();
    let server = start_server(
        kyomi_core::Config::test_config(),
        db,
        own_kv_store(),
        None,
        kyomi_auth::email_service::EmailService::from_env(),
    )
    .await;
    add_user(server, display_name, email_prefix, suffix)
        .await
        .expect("an in-process server has a database")
}

/// Run `async fn $body(db: DbPool)` against SQLite, and against a Postgres
/// database of its own.
#[macro_export]
macro_rules! on_both_databases {
    ($body:ident) => {
        mod $body {
            #[tokio::test]
            async fn sqlite() {
                let _ = kyomi_core::constants::load_with_fallback();
                let db = kyomi_core::DbPool::connect("sqlite::memory:")
                    .await
                    .expect("in-memory SQLite");
                super::$body(db).await;
            }

            #[tokio::test]
            async fn postgres() {
                let database = kyomi_core::test_db::IsolatedTestDatabase::create()
                    .await
                    .expect("a test database — see the error for the remedy");
                super::$body(database.pool.clone()).await;
                database.drop_database().await.expect("drop the test database");
            }
        }
    };
}

async fn add_user(
    server: TestServer,
    display_name: &str,
    email_prefix: &str,
    suffix: &str,
) -> Option<AuthContext> {
    let db = server.db?;
    let kv = server.kv.expect("kv should be set when db is set");
    let jwt_secret = server
        .jwt_secret
        .expect("jwt_secret should be set in Rust mode");
    let encryption_key = server
        .encryption_key
        .expect("encryption_key should be set in Rust mode");
    let ws_manager = server
        .ws_manager
        .expect("ws_manager should be set in Rust mode");

    let email = format!("{email_prefix}-test-{suffix}@contract-test.local");

    cleanup_test_user(&db, &email).await;

    let user = kyomi_auth::user_service::create_user(&db, &email, Some(display_name), true)
        .await
        .expect("should create test user");

    let workspace_id = kyomi_auth::user_service::create_workspace_for_user(
        &db,
        &user.user_id,
        Some(display_name),
        &email,
        None,
    )
    .await
    .expect("should create test workspace");

    let mut extra = HashMap::new();
    extra.insert("user_id".to_string(), json!(user.user_id));
    extra.insert("email".to_string(), json!(email));
    extra.insert("name".to_string(), json!(display_name));
    extra.insert("workspace_id".to_string(), json!(workspace_id));
    extra.insert("workspace_roles".to_string(), json!(["workspace_admin"]));

    let access_token =
        kyomi_auth::jwt::create_access_token_str(&user.user_id, &jwt_secret, 60, extra)
            .expect("should create access token");

    Some(AuthContext {
        base_url: server.base_url,
        access_token,
        user_id: user.user_id,
        workspace_id,
        db,
        kv,
        encryption_key,
        jwt_secret,
        ws_manager,
    })
}

/// Remove every trace of a test user: owned workspaces, memberships, and any
/// per-workspace domain data (datasources, feedback, SQL history, …).
///
/// Deletes are ordered for FK safety and are idempotent — missing rows are
/// no-ops, so a test that only touches some of these tables still cleans up
/// fine.
pub async fn cleanup_test_user(db: &kyomi_core::DbPool, email: &str) {
    let user_id: Option<String> = match db {
        kyomi_core::db::DbPool::Postgres(pg) => {
            sqlx::query_scalar::<_, String>("SELECT user_id FROM users WHERE email = $1")
                .bind(email)
                .fetch_optional(pg)
                .await
                .unwrap_or(None)
        }
        kyomi_core::db::DbPool::Sqlite(sq) => {
            sqlx::query_scalar::<_, String>("SELECT user_id FROM users WHERE email = $1")
                .bind(email)
                .fetch_optional(sq)
                .await
                .unwrap_or(None)
        }
    };

    let Some(uid) = user_id else { return };

    let _ = kyomi_core::db_execute!(db, "DELETE FROM feedback WHERE user_id = $1", &uid);
    let _ = kyomi_core::db_execute!(db, "DELETE FROM refresh_tokens WHERE user_id = $1", &uid);

    let workspace_ids: Vec<String> = match db {
        kyomi_core::db::DbPool::Postgres(pg) => {
            sqlx::query_scalar::<_, String>(
                "SELECT workspace_id FROM workspaces WHERE owner_user_id = $1",
            )
            .bind(&uid)
            .fetch_all(pg)
            .await
            .unwrap_or_default()
        }
        kyomi_core::db::DbPool::Sqlite(sq) => {
            sqlx::query_scalar::<_, String>(
                "SELECT workspace_id FROM workspaces WHERE owner_user_id = $1",
            )
            .bind(&uid)
            .fetch_all(sq)
            .await
            .unwrap_or_default()
        }
    };

    for ws_id in &workspace_ids {
        let _ = kyomi_core::db_execute!(
            db,
            "DELETE FROM sql_query_history WHERE workspace_id = $1",
            ws_id
        );
        let _ = kyomi_core::db_execute!(
            db,
            "DELETE FROM datasource_search_embeddings WHERE datasource_config_id IN \
             (SELECT id FROM datasource_configs WHERE workspace_id = $1)",
            ws_id
        );
        let _ = kyomi_core::db_execute!(
            db,
            "DELETE FROM datasource_table_cache WHERE datasource_config_id IN \
             (SELECT id FROM datasource_configs WHERE workspace_id = $1)",
            ws_id
        );
        let _ = kyomi_core::db_execute!(
            db,
            "DELETE FROM user_datasource_preferences WHERE datasource_config_id IN \
             (SELECT id FROM datasource_configs WHERE workspace_id = $1)",
            ws_id
        );
        let _ = kyomi_core::db_execute!(
            db,
            "DELETE FROM user_datasource_credentials WHERE workspace_id = $1",
            ws_id
        );
        let _ = kyomi_core::db_execute!(
            db,
            "DELETE FROM datasource_configs WHERE workspace_id = $1",
            ws_id
        );
        let _ = kyomi_core::db_execute!(
            db,
            "DELETE FROM workspace_users WHERE workspace_id = $1",
            ws_id
        );
        let _ = kyomi_core::db_execute!(db, "DELETE FROM dashboards WHERE workspace_id = $1", ws_id);
        let _ =
            kyomi_core::db_execute!(db, "DELETE FROM workspaces WHERE workspace_id = $1", ws_id);
    }

    let _ = kyomi_core::db_execute!(
        db,
        "DELETE FROM workspace_users WHERE user_id = $1",
        &uid
    );
    let _ = kyomi_core::db_execute!(db, "DELETE FROM users WHERE user_id = $1", &uid);
}


/// URL of a Leptos server function on the test server (its macro-generated
/// path, including the compile-time hash).
pub fn server_fn_url<T: leptos::server_fn::ServerFn>(base: &str) -> String {
    format!("{base}{}", T::PATH)
}
