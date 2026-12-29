// SPDX-License-Identifier: AGPL-3.0-or-later

//! Dashboard REST endpoints.
//!
//! The PDF export returns binary content and cannot be a Leptos server_fn.
//! The list endpoint supplies JSON to API clients.
//!
//! ## Endpoint
//!
//! - `GET /` — List dashboards visible to the current user
//! - `GET /{dashboard_id}/export/pdf` — Export dashboard as PDF

use axum::{
    extract::{Path, Query, State},
    http::header,
    response::IntoResponse,
    routing::get,
    Json, Router,
};
use serde::Deserialize;
use serde_json::Value;

use kyomi_agent::tools::chart_palettes;
use kyomi_auth::{dashboard_service, middleware::AuthUser};

use crate::state::AppState;

// ===========================================================================
// Router
// ===========================================================================

/// Build the `/dashboards` router.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(list_dashboards))
        .route("/{dashboard_id}/export/pdf", get(export_pdf))
}

// ===========================================================================
// Request types
// ===========================================================================

#[derive(Deserialize)]
struct ExportPdfParams {
    #[serde(default)]
    parameters: Option<String>,
}

// ===========================================================================
// Handler
// ===========================================================================

// GET / — List dashboards visible in the authenticated workspace.
async fn list_dashboards(
    State(state): State<AppState>,
    user: AuthUser,
) -> Result<Json<Vec<Value>>, kyomi_core::Error> {
    let workspace_id = user
        .workspace
        .workspace_id
        .as_deref()
        .ok_or_else(|| kyomi_core::Error::BadRequest("Workspace context required".into()))?;
    let dashboards = dashboard_service::list_dashboards_for_sync(
        &state.db,
        workspace_id,
        &user.user_id,
    )
    .await?;
    Ok(Json(dashboards))
}

// ---------------------------------------------------------------------------
// GET /{dashboard_id}/export/pdf — Export dashboard as PDF
// ---------------------------------------------------------------------------

async fn export_pdf(
    State(state): State<AppState>,
    user: AuthUser,
    Path(dashboard_id): Path<String>,
    Query(params): Query<ExportPdfParams>,
) -> impl IntoResponse {
    export_pdf_inner(state, user, dashboard_id, params).await.into_response()
}

async fn export_pdf_inner(
    state: AppState,
    user: AuthUser,
    dashboard_id: String,
    params: ExportPdfParams,
) -> Result<impl IntoResponse, kyomi_core::Error> {
    let workspace_id = user
        .workspace
        .workspace_id
        .as_deref()
        .ok_or_else(|| kyomi_core::Error::BadRequest("Workspace context required".into()))?;

    // 1. Fetch dashboard
    let dashboard =
        dashboard_service::get_dashboard(&state.db, &dashboard_id, workspace_id, &user.user_id).await?;
    let dashboard = dashboard.ok_or_else(|| {
        kyomi_core::Error::NotFound(format!("Dashboard {dashboard_id} not found"))
    })?;

    // 2. Parse optional parameter values
    let parameter_values: Option<Value> = if let Some(ref params_json) = params.parameters {
        Some(serde_json::from_str(params_json).map_err(|_| {
            kyomi_core::Error::BadRequest("Invalid parameters JSON".into())
        })?)
    } else {
        None
    };

    // 5. Get user palette
    let user_palette =
        chart_palettes::get_user_palette(&state.db, &user.user_id).await;

    // 6. Build QueryContext
    let query_ctx = kyomi_agent::tools::QueryContext {
        db: state.db.clone(),
        user_id: user.user_id.clone(),
        workspace_id: workspace_id.to_string(),
        encryption_key: state.encryption_key.clone(),
        config: state.config.clone(),
        connect_registry: Some(state.connect_registry.clone()),
    };

    // 7. Generate PDF
    let pdf_bytes = kyomi_agent::pdf_export::generate_dashboard_pdf(
        &dashboard.content,
        &dashboard.title,
        &query_ctx,
        &state.mcp,
        &user_palette,
        parameter_values.as_ref(),
    )
    .await
    .map_err(|e| {
        tracing::error!(
            error = %e,
            dashboard_id = %dashboard_id,
            "PDF generation failed"
        );
        kyomi_core::Error::Internal(format!("PDF generation failed: {e}"))
    })?;

    // 8. Build filename from title
    let safe_title: String = dashboard
        .title
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == ' ' || *c == '-' || *c == '_')
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<&str>>()
        .join("_");
    let filename = if safe_title.is_empty() {
        "Dashboard.pdf".to_string()
    } else {
        format!("{safe_title}.pdf")
    };

    Ok((
        [
            (header::CONTENT_TYPE, "application/pdf".to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{filename}\""),
            ),
        ],
        pdf_bytes,
    )
        .into_response())
}
