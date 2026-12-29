// SPDX-License-Identifier: AGPL-3.0-or-later

//! `POST /api/v1/mcp-data` — the table behind an `mcp` chart source: one tool
//! call on a workspace's MCP connection, made as the signed-in viewer, read by
//! the chart's `result:` block and returned as Arrow IPC.
//!
//! Authentication is `POST /api/v1/query-arrow`'s. A failure is
//! `{ "error", "code" }`; a sign-in failure the viewer can put right themselves
//! also carries `"can_sign_in": true`.

use axum::{
    Router,
    extract::{Json, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use chartml_core::ResultSpec;
use kyomi_agent::tools::mcp_table::{McpTableError, McpTableSource, mcp_table};
use kyomi_auth::mcp_call::{McpActor, McpCallError};
use kyomi_types::mcp_connection::McpCredentialMode;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tracing::instrument;

use crate::state::AppState;

pub fn routes() -> Router<AppState> {
    Router::new().route("/mcp-data", post(mcp_data))
}

#[derive(Deserialize)]
struct McpDataRequest {
    connection: String,
    tool: String,
    #[serde(default)]
    arguments: Map<String, Value>,
    result: ResultSpec,
}

/// Why there is no table.
enum Failure {
    Call(McpCallError),
    /// The payload does not match the chart's `result:` block.
    Decode(String),
    Encode,
}

impl Failure {
    fn status(&self) -> StatusCode {
        let Self::Call(error) = self else {
            return match self {
                Self::Encode => StatusCode::INTERNAL_SERVER_ERROR,
                _ => StatusCode::UNPROCESSABLE_ENTITY,
            };
        };
        match error {
            McpCallError::ConnectionNotFound(_) => StatusCode::NOT_FOUND,
            // Not 401, which says the Kyomi session itself is over.
            McpCallError::NotSignedIn(..) | McpCallError::NeedsSignInAgain(..) => {
                StatusCode::FORBIDDEN
            }
            McpCallError::ToolNotFound(_)
            | McpCallError::ToolRejected(..)
            | McpCallError::InvalidArguments(_)
            | McpCallError::RemoteError(_)
            | McpCallError::NotTabular(_)
            | McpCallError::TooLarge(_) => StatusCode::UNPROCESSABLE_ENTITY,
            // Not 502 or 504: a proxy in front of Kyomi may replace their body.
            McpCallError::Unavailable(..) => StatusCode::SERVICE_UNAVAILABLE,
            McpCallError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn can_sign_in(&self) -> bool {
        matches!(
            self,
            Self::Call(
                McpCallError::NotSignedIn(_, McpCredentialMode::Private)
                    | McpCallError::NeedsSignInAgain(_, McpCredentialMode::Private)
            )
        )
    }

    fn body(&self) -> Value {
        let (error, code) = match self {
            Self::Call(error) => (error.to_string(), error.code()),
            Self::Decode(message) => (message.clone(), "decode_failed"),
            Self::Encode => ("The result could not be returned".to_string(), "internal"),
        };
        let mut body = json!({ "error": error, "code": code });
        if self.can_sign_in() {
            body["can_sign_in"] = Value::Bool(true);
        }
        body
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        (self.status(), axum::Json(self.body())).into_response()
    }
}

/// The Arrow IPC bytes of the request's table.
async fn table(
    state: &AppState,
    actor: McpActor<'_>,
    request: McpDataRequest,
) -> Result<Vec<u8>, Failure> {
    mcp_table(
        &state.mcp,
        &state.db,
        &state.encryption_key,
        actor,
        McpTableSource {
            connection: &request.connection,
            tool: &request.tool,
            arguments: request.arguments,
            result: &request.result,
        },
    )
    .await
    .map_err(|error| match error {
        McpTableError::Call(error) => Failure::Call(error),
        McpTableError::Decode(message) => Failure::Decode(message),
    })?
        .to_ipc_bytes()
        .map_err(|error| {
            tracing::error!(%error, "an MCP table could not be written as Arrow IPC");
            Failure::Encode
        })
}

#[instrument(skip_all, fields(connection = %request.connection))]
async fn mcp_data(
    State(state): State<AppState>,
    auth: kyomi_auth::middleware::AuthUser,
    Json(request): Json<McpDataRequest>,
) -> Response {
    let Some(workspace_id) = auth.workspace.workspace_id.as_deref() else {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({ "error": "workspace context required" })),
        )
            .into_response();
    };
    let actor = McpActor {
        workspace_id,
        user_id: &auth.user_id,
    };
    match table(&state, actor, request).await {
        Ok(bytes) => (
            [(header::CONTENT_TYPE, "application/vnd.apache.arrow.stream")],
            bytes,
        )
            .into_response(),
        Err(failure) => failure.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kyomi_auth::mcp_call::UnavailableReason;
    use kyomi_mcp_client::DispatchCertainty;

    /// No browser chart has a row cap, so the route never makes this one; only
    /// the server-rendered charts do, without going through it.
    #[test]
    fn a_table_over_the_row_cap_is_unprocessable() {
        let failure = Failure::Call(McpCallError::TooLarge(5000));
        assert_eq!(failure.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            failure.body(),
            json!({ "error": "The result has more than 5000 rows", "code": "too_large" })
        );
    }

    /// Whether the request was sent matters to agents, not to a chart.
    #[test]
    fn an_unusable_server_is_answered_the_same_whether_or_not_the_request_was_sent() {
        for dispatch in [
            DispatchCertainty::NotSent,
            DispatchCertainty::MayHaveBeenSent,
            DispatchCertainty::ResponseReceived,
        ] {
            let failure = Failure::Call(McpCallError::Unavailable(
                "tracker".into(),
                UnavailableReason::NoAnswer,
                dispatch,
            ));
            assert_eq!(failure.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(
                failure.body(),
                json!({ "error": "tracker did not answer", "code": "unavailable" })
            );
        }
    }
}
