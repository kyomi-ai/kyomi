// SPDX-License-Identifier: AGPL-3.0-or-later

//! Shared application state passed to all axum handlers.

use axum::extract::FromRef;
use kyomi_auth::connect_token::ConnectTokenService;
use kyomi_auth::mcp_session_manager::MCPSessionManager;
use kyomi_auth::middleware::AuthState;
// SlackClient moved to enterprise/kyomi-slack crate (Phase 12).
use kyomi_auth::stripe_service::StripeService;
use kyomi_auth::websocket::WebSocketManager;
use webauthn_rs::Webauthn;

use kyomi_core::platform::PlatformRegistry;

use crate::cancel_registry::CancelRegistry;
use crate::connect::registry::ConnectRegistry;
use crate::schema_drift::SchemaDriftStatus;

/// Application-wide shared state.
///
/// Implements `Clone` (all fields are Arc-wrapped or cheaply cloneable).
#[derive(Clone)]
pub struct AppState {
    pub db: kyomi_core::DbPool,
    /// KVStore abstraction for auth, rate limiting, and session ops.
    /// Backed by Redis when `REDIS_URL` is set, otherwise in-memory (single-instance mode).
    pub kv: kyomi_core::KVPool,
    /// Raw Redis connection pool for components that require direct Redis access:
    /// agent execution (Lua scripts, pub/sub), ConnectRegistry, analytics counters,
    /// and trial chat sessions. `None` when running without Redis (in-memory mode).
    pub redis: Option<kyomi_core::RedisPool>,
    pub config: std::sync::Arc<kyomi_core::Config>,
    /// Derived 32-byte AES-256-GCM encryption key for credentials at rest.
    /// Derived once at startup from `Config::encryption_key` (base64url string).
    pub encryption_key: std::sync::Arc<[u8; 32]>,
    /// WebAuthn instance for passkey operations. Built once at startup.
    pub webauthn: std::sync::Arc<Webauthn>,
    /// Lazy-loaded embedding model for catalog search (all-MiniLM-L6-v2, 384 dims).
    /// Loads on a background thread; endpoints that need it get 503 during warmup (~440ms).
    pub embedding: kyomi_embed::LazyEmbedding,
    /// WebSocket manager with Redis pub/sub for multi-replica delivery.
    /// Cheaply cloneable (inner Arc).
    pub ws_manager: WebSocketManager,
    /// Stripe service for billing operations.
    /// `None` when `STRIPE_SECRET_KEY` is not configured (dev/test).
    pub stripe: Option<std::sync::Arc<StripeService>>,
    // SlackClient field removed — Slack integration moved to enterprise/kyomi-slack (Phase 12).
    /// MCP session manager for Streamable HTTP session tracking.
    /// Redis-backed for multi-replica consistency. Cheaply cloneable.
    pub mcp_sessions: MCPSessionManager,
    /// Registry for cancelling in-flight agent tasks via WebSocket `cancel_request`.
    /// Cheaply cloneable (inner Arc + DashMap).
    pub cancel_registry: CancelRegistry,
    /// JWT token service for Kyomi Connect (ES256 asymmetric signing).
    /// `None` when `CONNECT_JWT_PRIVATE_KEY` is not configured — Connect features unavailable.
    pub connect_token: Option<std::sync::Arc<ConnectTokenService>>,
    /// Registry of active Kyomi Connect WebSocket connections.
    /// Maps `datasource_config_id` to the command channel for each connection.
    /// Cheaply cloneable (inner `Arc` + `DashMap`).
    pub connect_registry: ConnectRegistry,
    /// Signs and carries every call to a workspace's MCP connections.
    pub mcp: std::sync::Arc<kyomi_auth::mcp_connection_oauth::McpAuthorizer>,
    /// Host of the user's local coding agents (KYO-1005). `Some` only in the
    /// desktop binary's personal mode; server builds, tests and the harness pass
    /// `None`, and `/mcp` then rejects any chat-binding header.
    pub local_agents: Option<std::sync::Arc<dyn kyomi_agent::local_agent::LocalAgentHost>>,
    /// Registry of messaging platform implementations (Slack, Teams, etc.).
    /// Immutable after startup — populated during `AppState` construction.
    pub platforms: std::sync::Arc<PlatformRegistry>,
    /// Most recently observed migration-drift status, published by the
    /// periodic background check in `main.rs` and read by `/api/health`
    /// without ever querying the database itself. See
    /// `crate::schema_drift` and KYO-716.
    pub schema_drift: SchemaDriftStatus,
    /// This process's identity for owning `chat_messages` rows that are
    /// `in_progress` (KYO-493's `owner_instance` column). Resolved exactly
    /// once, here at startup (`main.rs`, via
    /// `kyomi_core::resolve_process_instance`), so a missing
    /// `HOSTNAME` fails the server at boot instead of panicking on a
    /// user's first chat message. `"{HOSTNAME}:{PORT}"` outside personal
    /// mode — the port disambiguates multiple local server processes that
    /// share both `HOSTNAME` and Postgres (dev.kyomi.ai plus worktree
    /// verifier servers on this machine) and stays stable across restarts
    /// of the same instance, which the later stuck-row sweep (KYO-493
    /// Phase 4) relies on. The fixed literal `"desktop"` in personal mode.
    pub process_instance: String,
}

// Allow extracting AuthState from AppState for the auth middleware.
impl FromRef<AppState> for AuthState {
    fn from_ref(state: &AppState) -> Self {
        AuthState {
            jwt_secret: state.config.jwt_secret.clone(),
            db: state.db.clone(),
            is_personal: state.config.is_personal(),
            self_hosted: state.config.self_hosted,
        }
    }
}
