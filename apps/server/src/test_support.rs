// SPDX-License-Identifier: AGPL-3.0-or-later

//! Shared lightweight `AppState` fixture for in-crate server tests.
//!
//! No migrations, network or embedding model are needed unless a test
//! configures them; individual tests replace only the fields they care about.

use std::sync::Arc;

use crate::state::AppState;

/// Build an `AppState` backed by lazy in-memory SQLite and an in-memory KV store.
pub(crate) async fn app_state() -> AppState {
    let _ = kyomi_core::constants::load_with_fallback();
    let config = kyomi_core::Config::test_config();
    let db = kyomi_core::DbPool::Sqlite(
        sqlx::sqlite::SqlitePoolOptions::new()
            .connect_lazy("sqlite::memory:")
            .expect("lazy SQLite pool"),
    );
    let kv = kyomi_core::kv_store::create_kv_store(None)
        .await
        .expect("in-memory KV store");
    let origin = url::Url::parse(&config.frontend_url).expect("test frontend URL");
    let webauthn = kyomi_auth::webauthn::build_webauthn(
        &config.webauthn_rp_id,
        &config.webauthn_rp_name,
        &origin,
    )
    .expect("test WebAuthn");
    AppState {
        db: db.clone(),
        kv: kv.clone(),
        redis: None,
        config: Arc::new(config),
        encryption_key: Arc::new([43; 32]),
        webauthn: Arc::new(webauthn),
        embedding: kyomi_embed::LazyEmbedding::new(),
        ws_manager: kyomi_auth::websocket::WebSocketManager::new(None, db),
        stripe: None,
        mcp_sessions: kyomi_auth::mcp_session_manager::MCPSessionManager::new(kv),
        cancel_registry: crate::cancel_registry::CancelRegistry::default(),
        connect_token: None,
        connect_registry: crate::connect::registry::ConnectRegistry::new_local(),
        mcp: Arc::new(
            kyomi_auth::mcp_connection_oauth::McpAuthorizer::production(
                kyomi_core::datasource_registry::Deployment::KyomiCloud,
            )
            .expect("MCP transport"),
        ),
        local_agents: None,
        platforms: Arc::new(kyomi_core::platform::PlatformRegistry::new()),
        schema_drift: crate::schema_drift::SchemaDriftStatus::default(),
        process_instance: "server-test:0".into(),
    }
}
