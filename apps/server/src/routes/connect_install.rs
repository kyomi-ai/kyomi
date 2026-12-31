// SPDX-License-Identifier: AGPL-3.0-or-later

//! Kyomi Connect install script and latest-release download redirect.
//!
//! ## Endpoints
//!
//! - `GET /install.sh` — install script from `scripts/connect-install.sh`
//! - `GET /download/{file}` — redirect to the latest Kyomi Connect release asset
//!
//! The script is embedded at compile time from the repository so the deployed
//! bytes are the reviewed file. It is served by every Kyomi server, including
//! self-hosted installs; it is not specific to the hosted service.

use axum::{
    extract::Path,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};

use crate::state::AppState;

/// The Kyomi Connect installer, served at `/install.sh`.
const INSTALL_SCRIPT: &str = include_str!("../../../../scripts/connect-install.sh");

/// Latest published release assets, without the optional `.sha256` suffix.
const PUBLISHED_ASSETS: [&str; 4] = [
    "kyomi-connect-linux-amd64",
    "kyomi-connect-linux-arm64",
    "kyomi-connect-macos-amd64",
    "kyomi-connect-macos-arm64",
];

const GITHUB_LATEST_DOWNLOAD_BASE: &str =
    "https://github.com/kyomi-ai/kyomi-connect/releases/latest/download";

/// Build the Connect installer and download redirect router.
///
/// Mounted at the root so the full paths are:
/// - `GET /install.sh`
/// - `GET /download/{file}`
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/install.sh", get(install_sh))
        .route("/download", get(not_found))
        .route("/download/{*file}", get(download_asset))
}

/// A bare `/download` (or `/download/` after trailing-slash normalization).
async fn not_found() -> StatusCode {
    StatusCode::NOT_FOUND
}

/// `GET /install.sh` — the installer script from the repository.
async fn install_sh() -> impl IntoResponse {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        INSTALL_SCRIPT,
    )
}

/// `GET /download/{file}` — redirect to the same asset on the latest release.
///
/// Only the published platform binaries and their `.sha256` files are allowed;
/// anything else is 404 so this route cannot become an open redirect or alias.
async fn download_asset(Path(file): Path<String>) -> Response {
    if !is_published_asset(&file) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let location = format!("{GITHUB_LATEST_DOWNLOAD_BASE}/{file}");
    (StatusCode::FOUND, [(header::LOCATION, location)]).into_response()
}

fn is_published_asset(file: &str) -> bool {
    let base = file.strip_suffix(".sha256").unwrap_or(file);
    PUBLISHED_ASSETS.contains(&base)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::{
        body::{Body, to_bytes},
        http::{Request, header},
    };
    use tower::{Layer, ServiceExt};

    use super::*;

    async fn app() -> Router {
        let _ = kyomi_core::constants::load_with_fallback();
        let config = kyomi_core::Config::test_config();
        let db = kyomi_core::DbPool::Sqlite(
            sqlx::sqlite::SqlitePoolOptions::new()
                .connect_lazy("sqlite::memory:")
                .unwrap(),
        );
        let kv = kyomi_core::kv_store::create_kv_store(None).await.unwrap();
        let origin = url::Url::parse(&config.frontend_url).unwrap();
        let webauthn = kyomi_auth::webauthn::build_webauthn(
            &config.webauthn_rp_id,
            &config.webauthn_rp_name,
            &origin,
        )
        .unwrap();
        let state = crate::state::AppState {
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
            process_instance: "connect-install-test:0".into(),
        };
        crate::build_router(state, crate::ServerExtras::default())
    }

    fn request(uri: &str) -> Request<Body> {
        Request::builder()
            .uri(uri)
            .body(Body::empty())
            .unwrap()
    }

    #[tokio::test]
    async fn install_script_is_the_repository_file() {
        let response = app()
            .await
            .oneshot(request("/install.sh"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/plain; charset=utf-8"
        );
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let repository_file =
            std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/connect-install.sh"))
                .unwrap();
        assert_eq!(body.as_ref(), repository_file.as_slice());
        assert!(body.starts_with(b"#!/bin/sh\n"));
    }

    #[tokio::test]
    async fn download_redirects_every_published_asset_to_the_latest_release() {
        let app = app().await;
        for asset in PUBLISHED_ASSETS {
            for file in [asset.to_string(), format!("{asset}.sha256")] {
                let response = app
                    .clone()
                    .oneshot(request(&format!("/download/{file}")))
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::FOUND, "{file}");
                assert_eq!(
                    response.headers().get(header::LOCATION).unwrap(),
                    format!(
                        "https://github.com/kyomi-ai/kyomi-connect/releases/latest/download/{file}"
                    )
                    .as_str(),
                    "{file}"
                );
            }
        }
    }

    #[tokio::test]
    async fn download_rejects_unpublished_names() {
        let app = app().await;
        let normalized = tower_http::normalize_path::NormalizePathLayer::trim_trailing_slash()
            .layer(app.clone());
        for file in [
            "kyomi-connect-windows-amd64",
            "kyomi-connect-linux-amd64.sig",
            "kyomi-connect-linux-amd64.sha256.sha256",
            "kyomi-connect-linux-amd64/extra",
        ] {
            let response = app
                .clone()
                .oneshot(request(&format!("/download/{file}")))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{file}");
            assert!(
                response.headers().get(header::LOCATION).is_none(),
                "{file}"
            );
        }
        for uri in ["/download", "/download/"] {
            assert_eq!(
                normalized.clone().oneshot(request(uri)).await.unwrap().status(),
                StatusCode::NOT_FOUND,
                "{uri}"
            );
        }
    }

    #[test]
    fn unpublished_asset_names_are_rejected() {
        for file in [
            "../kyomi-connect-linux-amd64",
            "kyomi-connect-linux-amd64.extra",
            "",
            ".sha256",
            "kyomi-connect-freebsd-amd64",
        ] {
            assert!(!is_published_asset(file), "{file}");
        }
        for asset in PUBLISHED_ASSETS {
            assert!(is_published_asset(asset), "{asset}");
            assert!(
                is_published_asset(&format!("{asset}.sha256")),
                "{asset}.sha256"
            );
        }
    }
}
