// SPDX-License-Identifier: AGPL-3.0-or-later

//! kyomi-api — Axum HTTP server for the Kyomi backend.
//!
//! Assembles all routes, middleware, and shared application state.

pub mod cancel_registry;
pub mod connect;
pub mod health;
pub mod leptos_frontend;
pub mod middleware;
pub mod request_log;
pub mod routes;
pub mod schema_drift;
pub mod state;
#[cfg(test)]
mod test_support;

use std::net::SocketAddr;

use axum::extract::{FromRef, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Router;
use tower::Layer;
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::normalize_path::NormalizePathLayer;
use tower_http::trace::TraceLayer;

use kyomi_core::db::DbPool;
use kyomi_core::sql_compat;
use kyomi_core::{db_execute, db_fetch_scalar};

/// Auto-provision a local user and workspace for personal (desktop) mode.
///
/// Called once at startup when `config.is_personal()` is true. If the `users`
/// table is empty, creates a fixed local user, workspace, and membership so the
/// app is immediately usable without any signup or authentication flow.
///
/// Idempotent: skips silently if any users already exist.
pub async fn auto_provision_personal_mode(db: &DbPool) -> Result<(), kyomi_core::Error> {
    let is_pg = db.is_postgres();

    let user_count: i64 = db_fetch_scalar!(db, i64, "SELECT COUNT(*) FROM users")?;
    if user_count > 0 {
        return Ok(());
    }

    let now = sql_compat::now(is_pg);
    let bool_true = sql_compat::bool_true(is_pg);

    // Create local user
    let user_sql = format!(
        "INSERT INTO users (user_id, email, name, verified, active, created_at, updated_at) \
         VALUES ($1, $2, $3, {bool_true}, {bool_true}, {now}, {now})"
    );
    db_execute!(db, sqlx::AssertSqlSafe(user_sql), "user-local", "local@localhost", "Local User")?;

    // Create workspace
    let workspace_sql = format!(
        "INSERT INTO workspaces (workspace_id, name, owner_user_id, subscription_tier, subscription_status, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, $5, {now}, {now})"
    );
    db_execute!(
        db,
        sqlx::AssertSqlSafe(workspace_sql),
        "workspace-local",
        "My Workspace",
        "user-local",
        "enterprise",
        "active"
    )?;

    // Create workspace membership
    let membership_sql = format!(
        "INSERT INTO workspace_users (workspace_id, user_id, role, active, created_at) \
         VALUES ($1, $2, $3, {bool_true}, {now})"
    );
    db_execute!(
        db,
        sqlx::AssertSqlSafe(membership_sql),
        "workspace-local",
        "user-local",
        "workspace_admin"
    )?;

    tracing::info!("Personal mode: auto-provisioned local user and workspace");

    Ok(())
}

/// Components injected into the Leptos server-function context. Passed to
/// [`build_router`] so the server-context struct can include them without
/// adding enterprise dependencies to `AppState`.
pub struct ServerExtras {
    /// Slack HTTP client for Slack Web API calls (channel listing, etc.).
    /// Present only when the `slack` feature is enabled and Slack is configured.
    #[cfg(feature = "slack")]
    pub slack_client: Option<kyomi_slack::client::SlackClient>,
    /// Mail transport used by server functions such as team invitations.
    pub email_service: kyomi_auth::email_service::EmailService,
}

impl Default for ServerExtras {
    fn default() -> Self {
        Self {
            #[cfg(feature = "slack")]
            slack_client: None,
            email_service: kyomi_auth::email_service::EmailService::from_env(),
        }
    }
}

/// Build the axum Router with all core routes and middleware.
///
/// Returns a `Router<()>` (state already applied). Platform-specific routes
/// (e.g. Slack) can be merged into this router before wrapping with
/// `NormalizePathLayer`.
///
/// `extras` carries components (e.g. Slack client, mail transport) that need
/// to reach the Leptos server-function context without polluting `AppState`.
pub fn build_router(state: state::AppState, extras: ServerExtras) -> Router {
    let demo_mode = state.config.demo_mode;

    // Health check at /api/health, /health (nginx-less deployments), and
    // /api/v1/health (uptime probes that target the versioned API prefix).
    request_log::HEALTH_PATHS
        .into_iter()
        .fold(Router::new(), |router, path| {
            router.route(path, axum::routing::get(health::health_check))
        })
        // Auth routes under /api/v1/auth
        .nest("/api/v1/auth", routes::auth_token::routes())
        .nest("/api/v1/auth", routes::auth_google_oauth::routes())
        .nest("/api/v1/auth/oauth", routes::auth_datasource_oauth::routes())
        .nest(
            "/api/v1/mcp-connections/oauth",
            routes::mcp_connection_oauth::production(&state),
        )
        .nest("/api/v1/dashboards", routes::dashboard_export::routes())
        .nest("/api/v1/billing", routes::billing::routes())
        .nest("/api/v1/integrations", routes::integrations::routes())
        .nest("/api/v1/push", routes::push::routes())
        .nest("/mcp", routes::mcp::routes())
        // OAuth well-known discovery at root level (RFC 8414, RFC 9728, OpenID)
        .merge(routes::oauth::well_known_routes())
        .nest("/api/v1/oauth", routes::oauth::routes())
        .nest("/api/v1/chartml", routes::chartml::routes())
        .nest("/api/v1", routes::query_arrow::routes())
        .nest("/api/v1", routes::mcp_data::routes())
        // Subscribe routes (public, no auth required)
        .nest("/api/v1", routes::subscribe::routes())
        // System config route (public, no auth required — frontend needs this before login)
        .nest("/api/v1/system", routes::system_config::routes())
        // JWKS endpoint for Kyomi Connect token verification (public, no auth)
        .route("/.well-known/jwks.json", axum::routing::get(jwks_handler))
        // Glama MCP directory — server ownership claim
        .route("/.well-known/glama.json", axum::routing::get(glama_json_handler))
        // Kyomi Connect installer and latest-release download redirect
        .merge(routes::connect_install::routes())
        // Kyomi Connect WebSocket (JWT-authenticated, separate from user WebSockets)
        // /connect/v1 — via app.kyomi.ai (internal/dev)
        // /v1         — via connect.kyomi.ai (production)
        .route("/connect/v1", axum::routing::get(connect::handler::connect_websocket_handler))
        .route("/v1", axum::routing::get(connect::handler::connect_websocket_handler))
        // Kyomi Connect info endpoint (JWT-authenticated, returns datasource metadata)
        .route("/api/v1/connect/info", axum::routing::get(connect::info::connect_info))
        // WebSocket routes at root level (not under /api/v1)
        .route("/ws/{user_id}", axum::routing::get(routes::websocket::ws_handler))
        // ── Shared server-function context ──────────────────────────────
        // Used by both the /leptos-api/* RPC handler and the login SSR renderer.
        // Constructed once, cloned into each handler.
        //
        // Leptos frontend routes — auth pages
        .route("/login", axum::routing::get({
            let server_ctx = kyomi_ui::server_fns::ServerContext {
                db: state.db.clone(),
                config: state.config.clone(),
                auth_state: kyomi_auth::middleware::AuthState::from_ref(&state),
                encryption_key: Some(state.encryption_key.clone()),
                kv: Some(state.kv.clone()),
                redis: state.redis.clone(),
                webauthn: Some(state.webauthn.clone()),
                embedding: state.embedding.clone(),
                connect_registry: Some(state.connect_registry.clone()),
                mcp: state.mcp.clone(),
                local_agents: state.local_agents.clone(),
                ws_manager: Some(state.ws_manager.clone()),
                cancel_registry: Some(kyomi_ui::server_fns::CancelRegistry::from_shared(
                    state.cancel_registry.tokens.clone(),
                )),
                platforms: Some(state.platforms.clone()),
                connect_token: state.connect_token.clone(),
                mcp_sessions: Some(state.mcp_sessions.clone()),
                #[cfg(feature = "slack")]
                slack_client: extras.slack_client.clone(),
                email_service: extras.email_service.clone(),
                process_instance: state.process_instance.clone(),
            };
            leptos_frontend::login_ssr_handler(server_ctx)
        }))
        .route("/signup/complete", axum::routing::get(leptos_frontend::serve_leptos_shell))
        .route("/auth/google/callback", axum::routing::get(leptos_frontend::serve_leptos_shell))
        .route("/account/recover", axum::routing::get(leptos_frontend::serve_leptos_shell))
        .route("/account/recover/complete", axum::routing::get(leptos_frontend::serve_leptos_shell))
        .route("/auth/recover-passkey", axum::routing::get(leptos_frontend::serve_leptos_shell))
        .route("/auth/recover-passkey/complete", axum::routing::get(leptos_frontend::serve_leptos_shell))
        // Billing portal return — public bounce page for SameSite=Strict cookie flow.
        // Stripe portal redirects here; the page does same-origin navigation to /settings/billing.
        .route("/billing/return", axum::routing::get(leptos_frontend::serve_leptos_shell))
        // Leptos frontend routes — protected pages (redirect to /login without auth cookie)
        .route("/dashboards", axum::routing::get(leptos_frontend::serve_protected_page))
        .route("/dashboard/{*path}", axum::routing::get(leptos_frontend::serve_protected_page))
        .route("/settings/profile", axum::routing::get(leptos_frontend::serve_protected_page))
        .route("/settings/security", axum::routing::get(leptos_frontend::serve_protected_page))
        .route("/settings/usage", axum::routing::get(leptos_frontend::serve_protected_page))
        .route("/settings/workspace", axum::routing::get(leptos_frontend::serve_protected_page))
        .route("/settings/ai", axum::routing::get(leptos_frontend::serve_protected_page))
        .route("/settings/analytics", axum::routing::get(leptos_frontend::serve_protected_page))
        .route("/settings/team", axum::routing::get(leptos_frontend::serve_protected_page))
        .route("/settings/billing", axum::routing::get(leptos_frontend::serve_protected_page))
        .route("/settings/datasources", axum::routing::get(leptos_frontend::serve_protected_page))
        .route("/settings/mcp", axum::routing::get(leptos_frontend::serve_protected_page))
        .route("/leptos/{*path}", axum::routing::get(leptos_frontend::serve_leptos_asset))
        // Leptos server functions — typed RPC replacing REST calls
        // Uses /leptos-api/ prefix to avoid conflicts with /api/v1/ REST routes
        .route("/leptos-api/{*fn_name}", axum::routing::post({
            let server_ctx = kyomi_ui::server_fns::ServerContext {
                db: state.db.clone(),
                config: state.config.clone(),
                auth_state: kyomi_auth::middleware::AuthState::from_ref(&state),
                encryption_key: Some(state.encryption_key.clone()),
                kv: Some(state.kv.clone()),
                redis: state.redis.clone(),
                webauthn: Some(state.webauthn.clone()),
                embedding: state.embedding.clone(),
                connect_registry: Some(state.connect_registry.clone()),
                mcp: state.mcp.clone(),
                local_agents: state.local_agents.clone(),
                ws_manager: Some(state.ws_manager.clone()),
                cancel_registry: Some(kyomi_ui::server_fns::CancelRegistry::from_shared(
                    state.cancel_registry.tokens.clone(),
                )),
                platforms: Some(state.platforms.clone()),
                connect_token: state.connect_token.clone(),
                mcp_sessions: Some(state.mcp_sessions.clone()),
                #[cfg(feature = "slack")]
                slack_client: extras.slack_client,
                email_service: extras.email_service,
                process_instance: state.process_instance.clone(),
            };
            move |req: axum::http::Request<axum::body::Body>| {
                let ctx = server_ctx.clone();
                async move {
                    leptos_axum::handle_server_fns_with_context(
                        move || {
                            leptos::prelude::provide_context(ctx.clone());
                        },
                        req,
                    )
                    .await
                }
            }
        }))
        .fallback(leptos_frontend::serve)
        // Transparent access-token auto-refresh — must be applied BEFORE
        // `.with_state()` so it can access `AppState` via `from_fn_with_state`.
        // On requests without any auth cookies this is a cheap no-op, so it is
        // safe to layer globally.
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            middleware::auth_refresh_middleware,
        ))
        .with_state(state)
        .layer(axum::middleware::from_fn(middleware::security_headers))
        .layer(axum::Extension(middleware::DemoModeFlag(demo_mode)))
        .layer(middleware::cors_layer())
        .layer(TraceLayer::new_for_http().make_span_with(http_trace_span))
        .layer(RequestBodyLimitLayer::new(10 * 1024 * 1024)) // 10 MB
}

/// JWKS endpoint handler — returns the Connect public key for token verification.
///
/// Public endpoint (no authentication required). Returns 404 if Connect is not configured.
async fn jwks_handler(State(state): State<state::AppState>) -> impl IntoResponse {
    match &state.connect_token {
        Some(service) => (
            StatusCode::OK,
            [("content-type", "application/json")],
            service.jwks().to_string(),
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// Glama MCP directory — static JSON for server ownership claim.
///
/// <https://glama.ai/mcp/servers> uses `/.well-known/glama.json` to verify
/// domain ownership of MCP servers listed in their directory.
async fn glama_json_handler() -> impl IntoResponse {
    (
        StatusCode::OK,
        [("content-type", "application/json")],
        r#"{"$schema":"https://glama.ai/mcp/schemas/connector.json","maintainers":[{"email":"hello@kyomi.ai"}]}"#,
    )
}

/// Wrap a completed `Router` with path normalization and connect-info extraction.
///
/// Called from `main.rs` after all routes (including platform-specific ones) have
/// been merged into the router.
pub fn wrap_service(
    router: Router,
    monitor: request_log::RequestMonitor,
) -> axum::extract::connect_info::IntoMakeServiceWithConnectInfo<
    tower_http::normalize_path::NormalizePath<Router>,
    SocketAddr,
> {
    // Applied here, after every platform route has been merged in, so no
    // request goes unlogged.
    let router = router.layer(axum::middleware::from_fn_with_state(
        monitor,
        request_log::log_request,
    ));
    let app = NormalizePathLayer::trim_trailing_slash().layer(router);
    axum::ServiceExt::<axum::extract::Request>::into_make_service_with_connect_info::<SocketAddr>(
        app,
    )
}

/// Build the normalized service ready for `axum::serve`.
///
/// Convenience function that builds the core router and wraps it.
/// For platform-specific route mounting, use [`build_router`] + [`wrap_service`] instead.
pub fn build_service(
    state: state::AppState,
) -> axum::extract::connect_info::IntoMakeServiceWithConnectInfo<
    tower_http::normalize_path::NormalizePath<Router>,
    SocketAddr,
> {
    let monitor = request_log::RequestMonitor::new(&state);
    wrap_service(build_router(state, ServerExtras::default()), monitor)
}

/// OAuth callback query strings contain one-use credentials. Record only path,
/// never URI, headers, or request/response bodies in the global HTTP span.
fn http_trace_span(request: &axum::http::Request<axum::body::Body>) -> tracing::Span {
    tracing::info_span!("http_request", method = %request.method(), path = request.uri().path())
}
