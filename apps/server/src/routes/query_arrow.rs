// SPDX-License-Identifier: AGPL-3.0-or-later

//! Arrow IPC HTTP endpoint.
//!
//! `POST /api/v1/query-arrow` — Execute a SQL query against a datasource and
//! return results in Apache Arrow IPC streaming format.
//!
//! ## Two execution paths
//!
//! - **Paginated** (`limit` set): calls `execute_query`, writes a single batch.
//!   Response headers carry `X-Total-Rows`, `X-Job-Id`, and `X-Has-More`.
//! - **Streaming** (no `limit`): calls `execute_query_stream_arrow`, streams
//!   Arrow IPC bytes to the HTTP body as each batch arrives via a background
//!   task and a bounded channel. No server-side buffering of the full result.
//!
//! A query that fails is never delivered as a shorter result. A failure before
//! the first result is an ordinary error response. Once the response has
//! started, a query that fails ends the body with an error trailer carrying the
//! same message, in place of the end-of-stream marker; any other failure aborts
//! the body.
//!
//! ## Content-Type
//!
//! `application/vnd.apache.arrow.stream`

use axum::{
    extract::{Json, State},
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Router,
};
use futures_util::StreamExt;
use serde::Deserialize;
use tracing::{Instrument, instrument};

use kyomi_datasource_server::QueryStatus;
use kyomi_ui::arrow_decode::error_trailer;

use crate::state::AppState;

// ===========================================================================
// Router
// ===========================================================================

pub fn routes() -> Router<AppState> {
    Router::new().route("/query-arrow", post(query_arrow))
}

// ===========================================================================
// Request / error types
// ===========================================================================

#[derive(Deserialize)]
struct QueryArrowRequest {
    datasource_slug: String,
    sql: String,
    #[serde(default)]
    limit: Option<i64>,
    #[serde(default)]
    offset: Option<i64>,
    #[serde(default)]
    include_total: Option<bool>,
    #[serde(default)]
    job_id: Option<String>,
}

/// Serialise an error message as `{"error": "..."}` with the given status code.
///
/// The raw message is logged at `warn` level before sanitization so that
/// internal details (credentials, hostnames) are preserved server-side for
/// debugging while the client receives only safe text.
fn error_response(status: StatusCode, message: impl Into<String>) -> Response {
    (status, axum::Json(error_body(&message.into()))).into_response()
}

/// The `{"error": "..."}` a client is given for the error `raw`, which is
/// logged here before it is sanitised.
fn error_body(raw: &str) -> serde_json::Value {
    tracing::warn!(raw_error = %raw, "query error (sanitized for client)");
    serde_json::json!({ "error": kyomi_core::sanitize_error(raw) })
}

/// What a client is told when the query's stream returns an error, before the
/// response has started or after.
fn stream_failure(error: &kyomi_connect_protocol::Error) -> String {
    format!("query stream failed: {error}")
}

// ===========================================================================
// Handler
// ===========================================================================

/// `POST /api/v1/query-arrow`
///
/// Execute SQL against a workspace datasource and return Arrow IPC bytes.
#[instrument(skip_all, fields(slug = %req.datasource_slug))]
async fn query_arrow(
    State(state): State<AppState>,
    auth: kyomi_auth::middleware::AuthUser,
    Json(req): Json<QueryArrowRequest>,
) -> Response {
    // ------------------------------------------------------------------
    // 1. Input validation — limit and offset must not be negative.
    // ------------------------------------------------------------------
    if let Some(l) = req.limit
        && l < 0
    {
        return error_response(StatusCode::BAD_REQUEST, "limit must not be negative");
    }
    if let Some(o) = req.offset
        && o < 0
    {
        return error_response(StatusCode::BAD_REQUEST, "offset must not be negative");
    }

    let limit = req.limit.map(|v| v as u32);
    let offset = req.offset.map(|v| v as u32);
    let include_total = req.include_total.unwrap_or(false);

    // ------------------------------------------------------------------
    // 2. Resolve workspace_id from auth context.
    // ------------------------------------------------------------------
    let workspace_id = match auth.workspace.workspace_id.as_deref() {
        Some(id) => id.to_string(),
        None => {
            return error_response(StatusCode::BAD_REQUEST, "workspace context required");
        }
    };

    // ------------------------------------------------------------------
    // 3. Resolve datasource — 403 if not found/accessible.
    // ------------------------------------------------------------------
    let ds = match kyomi_auth::datasource_service::resolve_datasource(
        &state.db,
        &req.datasource_slug,
        &workspace_id,
        false,
    )
    .await
    {
        Ok(ds) => ds,
        Err(kyomi_core::Error::NotFound(_)) => {
            return error_response(
                StatusCode::FORBIDDEN,
                format!(
                    "datasource '{}' not found or not accessible",
                    req.datasource_slug
                ),
            );
        }
        Err(e) => {
            tracing::error!(error = %e, "datasource resolution failed");
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal server error",
            );
        }
    };

    // ------------------------------------------------------------------
    // 4. Build provider: per-user credentials, user context (BigQuery
    //    OAuth), connection-config decrypt, Connect-vs-direct branching.
    // ------------------------------------------------------------------
    // Variant-purity analysis (verified against the source of every function
    // called by `build_provider_for_datasource`, see KYO-138, updated for
    // KYO-146 and KYO-221): with resolution now performed separately above,
    // the helper can only surface `Error::Sqlx` (from `get_user_credential`,
    // propagated via `?` from the `db_fetch_*!` macros), or
    // `Error::CredentialDecryptionFailed` (encrypted connection_config that
    // can't be decrypted — wrong/rotated key), or, from
    // `create_provider_from_parts`, either `Error::DatasourceConnection`
    // (OAuth-refresh failure, provider construction failure, or connection
    // timeout — all three user-actionable, connection-related outcomes) or
    // `Error::Internal` (only the missing-Connect-registry case, which can't
    // happen here since we always pass `Some(&state.connect_registry)`). So:
    // DatasourceConnection -> 422 (with the "timed out" special case),
    // anything else (Sqlx, CredentialDecryptionFailed, or the unreachable
    // Internal case) -> 500.
    let provider = match kyomi_auth::datasource_service::build_provider_for_datasource(
        &state.db,
        &auth.user_id,
        &ds,
        &state.encryption_key,
        || async { Ok(build_user_context(&state, &auth).await) },
        Some(&state.connect_registry),
        kyomi_core::datasource_registry::Deployment::from_config(&state.config),
    )
    .await
    {
        Ok(p) => p,
        Err(e @ kyomi_core::Error::DatasourceConnection(_)) => {
            let msg = e.to_string();
            if msg.contains("timed out") {
                return error_response(StatusCode::UNPROCESSABLE_ENTITY, "connection timed out");
            }
            return error_response(StatusCode::UNPROCESSABLE_ENTITY, e.to_string());
        }
        Err(e) => {
            tracing::error!("failed to load user credential: {e}");
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal server error",
            );
        }
    };

    // ------------------------------------------------------------------
    // 5. Dispatch — paginated vs. streaming path.
    // ------------------------------------------------------------------
    if limit.is_some() {
        execute_paginated(provider, &req.sql, limit, offset, include_total, req.job_id.as_deref()).await
    } else {
        execute_streaming(provider, &req.sql).await
    }
}

// ===========================================================================
// Paginated path
// ===========================================================================

/// Execute with `limit` / `offset` (SQL editor path).
///
/// Calls `execute_query`, serialises the single `RecordBatch` (or an empty
/// schema) as a self-contained Arrow IPC stream, and sets pagination headers.
async fn execute_paginated(
    provider: Box<dyn kyomi_datasource_server::DatasourceProvider>,
    sql: &str,
    limit: Option<u32>,
    offset: Option<u32>,
    include_total: bool,
    job_id: Option<&str>,
) -> Response {
    let result = match tokio::time::timeout(
        kyomi_datasource_server::DATASOURCE_TIMEOUT_QUERY,
        provider.execute_query(sql, limit, offset, include_total, job_id),
    )
    .await
    {
        Ok(Ok(r)) => {
            provider.close().await;
            r
        }
        Ok(Err(e)) => {
            provider.close().await;
            return error_response(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("query execution failed: {e}"),
            );
        }
        Err(_) => {
            provider.close().await;
            return error_response(
                StatusCode::UNPROCESSABLE_ENTITY,
                "query timed out",
            );
        }
    };

    if result.status == QueryStatus::Error {
        let msg = result.error.unwrap_or_else(|| "query execution failed".into());
        return error_response(StatusCode::UNPROCESSABLE_ENTITY, msg);
    }

    // Serialise to Arrow IPC streaming bytes.
    let ipc_bytes = match result_to_ipc_bytes(&result) {
        Ok(b) => b,
        Err(e) => {
            tracing::error!("Arrow IPC serialisation failed: {e}");
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal server error");
        }
    };

    // Build response headers.
    let mut headers = HeaderMap::new();
    headers.insert(
        HeaderName::from_static("content-type"),
        HeaderValue::from_static("application/vnd.apache.arrow.stream"),
    );
    if let Some(total) = result.total_rows
        && let Ok(v) = HeaderValue::from_str(&total.to_string())
    {
        headers.insert(HeaderName::from_static("x-total-rows"), v);
    }
    if let Some(ref jid) = result.job_id
        && let Ok(v) = HeaderValue::from_str(jid)
    {
        headers.insert(HeaderName::from_static("x-job-id"), v);
    }
    headers.insert(
        HeaderName::from_static("x-has-more"),
        HeaderValue::from_static(if result.has_more { "true" } else { "false" }),
    );

    (StatusCode::OK, headers, ipc_bytes).into_response()
}

/// Serialise a `QueryResult` (with or without a `record_batch`) as Arrow IPC.
///
/// If `record_batch` is `None` (e.g. DDL), writes schema-only with zero rows.
fn result_to_ipc_bytes(
    result: &kyomi_datasource_server::QueryResult,
) -> Result<Vec<u8>, arrow_schema::ArrowError> {
    use arrow_ipc::writer::StreamWriter;

    if let Some(batch) = &result.record_batch {
        let mut buf = Vec::new();
        let mut writer = StreamWriter::try_new(&mut buf, batch.schema_ref())?;
        writer.write(batch)?;
        writer.finish()?;
        Ok(buf)
    } else {
        // No data batch: build an empty schema from column metadata and write
        // a zero-row stream so the client receives a valid IPC container.
        let columns = result.columns.as_deref().unwrap_or(&[]);
        let fields: Vec<arrow_schema::Field> = columns
            .iter()
            .map(|c| simple_type_to_field(&c.name, c.col_type))
            .collect();
        let schema = std::sync::Arc::new(arrow_schema::Schema::new(fields));

        let mut buf = Vec::new();
        let mut writer = StreamWriter::try_new(&mut buf, &schema)?;
        writer.finish()?;
        Ok(buf)
    }
}

// ===========================================================================
// Streaming path
// ===========================================================================

/// Execute without a limit (chartml streaming path).
///
/// Calls `execute_query_stream_arrow` and streams Arrow IPC bytes to the HTTP
/// body as each batch arrives — no server-side buffering of the full result set.
///
/// One task owns the datasource from the start, so it is also closed when the
/// request is dropped while the query is still running.
async fn execute_streaming(
    provider: Box<dyn kyomi_datasource_server::DatasourceProvider>,
    sql: &str,
) -> Response {
    let (response_tx, response_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(run_stream(provider, sql.to_string(), response_tx).in_current_span());
    response_rx.await.unwrap_or_else(|_| {
        tracing::error!("Arrow stream task ended without a response");
        error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal server error")
    })
}

/// Start the query, answer the request, write the body and close the
/// datasource.
async fn run_stream(
    provider: Box<dyn kyomi_datasource_server::DatasourceProvider>,
    sql: String,
    mut response: tokio::sync::oneshot::Sender<Response>,
) {
    let started = tokio::select! {
        started = start_stream(provider.as_ref(), &sql) => Some(started),
        // The request was dropped: nobody is waiting for the result.
        () = response.closed() => None,
    };
    match started {
        Some(Ok((arrow_stream, writer))) => {
            // One chunk in flight: the driver is read at the pace the client reads.
            let (body_tx, body_rx) = tokio::sync::mpsc::channel(1);
            if response.send(streaming_response(body_rx)).is_ok() {
                drive_arrow_stream(arrow_stream, writer, body_tx).await;
            }
        }
        Some(Err((status, message))) => {
            // A failed send means the request has been dropped.
            let _ = response.send(error_response(status, message));
        }
        None => {}
    }
    provider.close().await;
}

type StartedStream = (
    kyomi_connect_protocol::ArrowStream,
    arrow_ipc::writer::StreamWriter<Vec<u8>>,
);

/// Run the query as far as its first event.
///
/// That happens before the response starts, so a query the database rejects
/// gets the same sanitised error response as a paginated one.
async fn start_stream(
    provider: &dyn kyomi_datasource_server::DatasourceProvider,
    sql: &str,
) -> Result<StartedStream, (StatusCode, String)> {
    let rejected = |message: String| (StatusCode::UNPROCESSABLE_ENTITY, message);
    let internal = |message: String| {
        tracing::error!("{message}");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal server error".to_string(),
        )
    };

    let mut arrow_stream = tokio::time::timeout(
        kyomi_datasource_server::DATASOURCE_TIMEOUT_QUERY,
        provider.execute_query_stream_arrow(sql, None, None, false, None),
    )
    .await
    .map_err(|_| rejected("query timed out".to_string()))?
    .map_err(|e| rejected(stream_failure(&e)))?;

    let writer = match arrow_stream.next().await {
        Some(Ok(event)) => ipc_writer_for(event).map_err(internal)?,
        Some(Err(e)) => return Err(rejected(stream_failure(&e))),
        None => {
            return Err(internal(
                "the query stream ended without a result".to_string(),
            ));
        }
    };
    Ok((arrow_stream, writer))
}

/// What the writing task sends to the response body.
enum BodyPart {
    Chunk(Vec<u8>),
    /// The whole result has been sent.
    End,
}

/// A response whose body ends normally only on [`BodyPart::End`]. A task that
/// stops without sending it, for any reason, leaves an error in the body, which
/// aborts the response. A failed query's trailer is sent before `End`, as an
/// aborted body would not reach the browser.
fn streaming_response(body_rx: tokio::sync::mpsc::Receiver<BodyPart>) -> Response {
    let body_stream = futures_util::stream::unfold(Some(body_rx), |body_rx| async move {
        let mut body_rx = body_rx?;
        match body_rx.recv().await {
            Some(BodyPart::Chunk(chunk)) => Some((Ok(chunk), Some(body_rx))),
            Some(BodyPart::End) => None,
            None => Some((Err(std::io::Error::other("query failed")), None)),
        }
    });

    let mut headers = HeaderMap::new();
    headers.insert(
        HeaderName::from_static("content-type"),
        HeaderValue::from_static("application/vnd.apache.arrow.stream"),
    );
    (
        StatusCode::OK,
        headers,
        axum::body::Body::from_stream(body_stream),
    )
        .into_response()
}

/// The IPC writer for the response, from the stream's opening `Schema` event.
fn ipc_writer_for(
    event: kyomi_connect_protocol::ArrowStreamEvent,
) -> Result<arrow_ipc::writer::StreamWriter<Vec<u8>>, String> {
    let kyomi_connect_protocol::ArrowStreamEvent::Schema { schema_ipc, .. } = event else {
        return Err("the query stream did not start with a schema".to_string());
    };
    let reader = arrow_ipc::reader::StreamReader::try_new(std::io::Cursor::new(schema_ipc), None)
        .map_err(|e| format!("failed to decode Arrow schema: {e}"))?;
    arrow_ipc::writer::StreamWriter::try_new(Vec::new(), &reader.schema())
        .map_err(|e| format!("failed to create Arrow IPC writer: {e}"))
}

/// Why a started response stops before its end-of-stream marker.
enum StreamStop {
    /// The client is no longer reading (disconnected or cancelled).
    ClientGone,
    /// The query's stream returned an error, which the client is told.
    Query(String),
    /// The result cannot be delivered whole.
    Failed(String),
}

/// Writes the rest of the query's events to the response body. The body ends
/// normally after a stream that reaches `Complete`, with the end-of-stream
/// marker, or one that returns an error, with its trailer.
async fn drive_arrow_stream(
    arrow_stream: kyomi_connect_protocol::ArrowStream,
    writer: arrow_ipc::writer::StreamWriter<Vec<u8>>,
    body: tokio::sync::mpsc::Sender<BodyPart>,
) {
    match write_batches(arrow_stream, writer, &body).await {
        Ok(()) => {
            // A failed send means the client has already gone.
            let _ = body.send(BodyPart::End).await;
        }
        Err(StreamStop::Query(message)) => {
            tracing::error!("Arrow stream error: {message}");
            let trailer = error_trailer(&error_body(&message));
            // A failed send means the client has already gone.
            if body.send(BodyPart::Chunk(trailer)).await.is_ok() {
                let _ = body.send(BodyPart::End).await;
            }
        }
        Err(StreamStop::Failed(e)) => tracing::error!("Arrow stream error: {e}"),
        Err(StreamStop::ClientGone) => {}
    }
}

async fn write_batches(
    mut arrow_stream: kyomi_connect_protocol::ArrowStream,
    mut writer: arrow_ipc::writer::StreamWriter<Vec<u8>>,
    body: &tokio::sync::mpsc::Sender<BodyPart>,
) -> Result<(), StreamStop> {
    use arrow_ipc::reader::StreamReader as IpcReader;
    use kyomi_connect_protocol::ArrowStreamEvent;

    // The writer already holds the schema; send it so the response is under
    // way before the database is waited on again.
    send_written(&mut writer, body).await?;

    let failed = |context: &str, e: &dyn std::fmt::Display| {
        StreamStop::Failed(format!("{context}: {e}"))
    };

    while let Some(event) = arrow_stream.next().await {
        match event.map_err(|e| StreamStop::Query(stream_failure(&e)))? {
            ArrowStreamEvent::Schema { .. } => {
                return Err(StreamStop::Failed("second Arrow schema".to_string()));
            }
            ArrowStreamEvent::Batch { ipc_bytes, .. } => {
                let batches = IpcReader::try_new(std::io::Cursor::new(ipc_bytes), None)
                    .map_err(|e| failed("failed to decode Arrow batch", &e))?;
                for batch in batches {
                    let batch = batch.map_err(|e| failed("failed to read Arrow batch", &e))?;
                    writer
                        .write(&batch)
                        .map_err(|e| failed("failed to write Arrow batch", &e))?;
                }
                send_written(&mut writer, body).await?;
            }
            // Arrow IPC streaming format does not support per-batch schema
            // metadata — it's sent once in the initial Schema message. Execution
            // statistics from the Complete event are not transmitted to streaming
            // clients. Callers that need execution_time_ms/bytes_processed should
            // use the paginated path (with `limit` set) which exposes them via
            // HTTP response headers.
            ArrowStreamEvent::Complete { .. } => {
                writer
                    .finish()
                    .map_err(|e| failed("failed to finish Arrow IPC stream", &e))?;
                return send_written(&mut writer, body).await;
            }
        }
    }

    Err(StreamStop::Failed(
        "the query stream ended before it was complete".to_string(),
    ))
}

/// Move the bytes the IPC writer has buffered to the response body.
async fn send_written(
    writer: &mut arrow_ipc::writer::StreamWriter<Vec<u8>>,
    body: &tokio::sync::mpsc::Sender<BodyPart>,
) -> Result<(), StreamStop> {
    let chunk = std::mem::take(writer.get_mut());
    if chunk.is_empty() {
        return Ok(());
    }
    body.send(BodyPart::Chunk(chunk))
        .await
        .map_err(|_| StreamStop::ClientGone)
}

// ===========================================================================
// Helpers
// ===========================================================================

/// Build a `UserContext` for BigQuery provider creation (OAuth path).
///
/// Delegates to `kyomi_auth::google_oauth::build_datasource_user_context`.
/// Errors are swallowed — a missing or expired token causes `oauth_data`
/// to be `None`, and BigQuery falls back to other auth modes.
async fn build_user_context(
    state: &AppState,
    auth: &kyomi_auth::middleware::AuthUser,
) -> Option<kyomi_datasource_server::UserContext> {
    let workspace_id = auth.workspace.workspace_id.clone().unwrap_or_default();
    kyomi_auth::google_oauth::build_datasource_user_context(
        &state.db,
        &auth.user_id,
        Some(&state.encryption_key),
        state.config.google_oauth_client_id.as_deref(),
        state.config.google_oauth_client_secret.as_deref(),
        auth.email.clone(),
        workspace_id,
    )
    .await
    .ok()
    .flatten()
}

/// Map a `SimpleType` to an Arrow `Field` with the appropriate data type.
fn simple_type_to_field(
    name: &str,
    col_type: kyomi_datasource_server::SimpleType,
) -> arrow_schema::Field {
    use kyomi_datasource_server::SimpleType;

    let data_type = match col_type {
        SimpleType::Number => arrow_schema::DataType::Float64,
        SimpleType::Boolean => arrow_schema::DataType::Boolean,
        SimpleType::Date => arrow_schema::DataType::Date32,
        SimpleType::Time => arrow_schema::DataType::Time64(arrow_schema::TimeUnit::Microsecond),
        SimpleType::Timestamp => {
            arrow_schema::DataType::Timestamp(arrow_schema::TimeUnit::Microsecond, None)
        }
        SimpleType::TimestampTz => arrow_schema::DataType::Timestamp(
            arrow_schema::TimeUnit::Microsecond,
            Some("UTC".into()),
        ),
        SimpleType::String | SimpleType::Unknown => arrow_schema::DataType::Utf8,
    };
    arrow_schema::Field::new(name, data_type, true)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use arrow_array::{Int64Array, RecordBatch};
    use arrow_ipc::{reader::StreamReader, writer::StreamWriter};
    use arrow_schema::{DataType, Field, Schema};
    use kyomi_connect_protocol::{ArrowStreamEvent, Error, Result};
    use kyomi_datasource_server::{DatasourceProvider, QueryResult};
    use kyomi_ui::arrow_decode::decode_result;

    use super::*;

    /// A datasource that hands out one stream and records being closed.
    struct Watched {
        stream: Mutex<Option<kyomi_connect_protocol::ArrowStream>>,
        closed: Arc<tokio::sync::Notify>,
    }

    impl Watched {
        fn new(stream: kyomi_connect_protocol::ArrowStream) -> Self {
            Self {
                stream: Mutex::new(Some(stream)),
                closed: Arc::default(),
            }
        }
    }

    #[async_trait::async_trait]
    impl DatasourceProvider for Watched {
        async fn test_connection(&self) -> Result<bool> {
            Ok(true)
        }

        async fn execute_query(
            &self,
            _sql: &str,
            _limit: Option<u32>,
            _offset: Option<u32>,
            _include_total: bool,
            _job_id: Option<&str>,
        ) -> Result<QueryResult> {
            Ok(QueryResult::success_empty())
        }

        async fn execute_query_stream_arrow(
            &self,
            _sql: &str,
            _limit: Option<u32>,
            _offset: Option<u32>,
            _include_total: bool,
            _chunk_size: Option<u32>,
        ) -> Result<kyomi_connect_protocol::ArrowStream> {
            Ok(self.stream.lock().unwrap().take().expect("one stream"))
        }

        async fn close(&self) {
            self.closed.notify_one();
        }
    }

    fn one_row() -> RecordBatch {
        let schema = Arc::new(Schema::new(vec![Field::new("n", DataType::Int64, true)]));
        RecordBatch::try_new(schema, vec![Arc::new(Int64Array::from(vec![7]))]).unwrap()
    }

    fn ipc(batch: Option<&RecordBatch>) -> Vec<u8> {
        let mut bytes = Vec::new();
        let schema = one_row().schema();
        let mut writer = StreamWriter::try_new(&mut bytes, &schema).unwrap();
        if let Some(batch) = batch {
            writer.write(batch).unwrap();
        }
        writer.finish().unwrap();
        drop(writer);
        bytes
    }

    fn schema() -> Result<ArrowStreamEvent> {
        Ok(ArrowStreamEvent::Schema {
            schema_ipc: ipc(None),
            columns: Vec::new(),
            total_rows: None,
        })
    }

    fn batch() -> Result<ArrowStreamEvent> {
        Ok(ArrowStreamEvent::Batch {
            ipc_bytes: ipc(Some(&one_row())),
            chunk_index: 0,
        })
    }

    fn complete() -> Result<ArrowStreamEvent> {
        Ok(ArrowStreamEvent::Complete {
            execution_time_ms: None,
            bytes_processed: None,
            total_chunks: 1,
            total_rows_returned: 1,
        })
    }

    fn driver_error() -> Result<ArrowStreamEvent> {
        Err(Error::Internal(
            "relation \"orders\" failed at postgres://u:secret@db.internal/x".into(),
        ))
    }

    async fn respond(events: Vec<Result<ArrowStreamEvent>>) -> (StatusCode, Option<Vec<u8>>) {
        let stream = Box::pin(futures_util::stream::iter(events));
        let response = execute_streaming(Box::new(Watched::new(stream)), "SELECT n").await;
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .ok()
            .map(|b| b.to_vec());
        (status, body)
    }

    /// What the browser makes of the response to these events.
    async fn decoded(events: Vec<Result<ArrowStreamEvent>>) -> std::result::Result<usize, String> {
        let (status, body) = respond(events).await;
        assert_eq!(status, StatusCode::OK);
        decode_result(&body.expect("a readable body")).map(|table| table.num_rows())
    }

    fn unshowable_value() -> Result<ArrowStreamEvent> {
        Err(Error::Internal(
            "Arrow IPC serialization error: Column 'x' has type cube".into(),
        ))
    }

    /// The message a failure before the first result is answered with.
    async fn refusal(error: Result<ArrowStreamEvent>) -> String {
        let (_, body) = respond(vec![error]).await;
        let body: serde_json::Value = serde_json::from_slice(&body.unwrap()).unwrap();
        body["error"].as_str().unwrap().to_string()
    }

    #[tokio::test]
    async fn a_value_that_cannot_be_shown_is_named_after_the_response_has_started() {
        let message = refusal(unshowable_value()).await;
        assert!(message.contains("Column 'x' has type cube"), "{message}");

        let first_batch = vec![schema(), unshowable_value()];
        let later_batch = vec![schema(), batch(), unshowable_value()];
        assert_eq!(decoded(first_batch).await, Err(message.clone()));
        assert_eq!(decoded(later_batch).await, Err(message));
    }

    async fn assert_body_fails(events: Vec<Result<ArrowStreamEvent>>) {
        let (status, body) = respond(events).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.is_none(), "the body ended as a success: {body:?}");
    }

    #[tokio::test]
    async fn complete_stream_delivers_its_rows() {
        let (status, body) = respond(vec![schema(), batch(), complete()]).await;
        assert_eq!(status, StatusCode::OK);
        let rows: usize = StreamReader::try_new(std::io::Cursor::new(body.unwrap()), None)
            .unwrap()
            .map(|b| b.unwrap().num_rows())
            .sum();
        assert_eq!(rows, 1);
    }

    #[tokio::test]
    async fn driver_error_after_rows_is_sanitised_and_is_never_a_result() {
        let expected = refusal(driver_error()).await;
        let message = decoded(vec![schema(), batch(), driver_error()])
            .await
            .expect_err("a failed query was accepted as a result");
        assert_eq!(message, expected);
        assert!(message.contains("orders"), "{message}");
        assert!(!message.contains("secret") && !message.contains("db.internal"), "{message}");
    }

    #[tokio::test]
    async fn stream_that_stops_without_completing_fails_the_body() {
        assert_body_fails(vec![schema(), batch()]).await;
    }

    #[tokio::test]
    async fn undecodable_schema_fails_the_request() {
        let (status, _) = respond(vec![Ok(ArrowStreamEvent::Schema {
            schema_ipc: vec![1, 2, 3],
            columns: Vec::new(),
            total_rows: None,
        })])
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn undecodable_batch_fails_the_body() {
        assert_body_fails(vec![
            schema(),
            Ok(ArrowStreamEvent::Batch {
                ipc_bytes: vec![1, 2, 3],
                chunk_index: 0,
            }),
            complete(),
        ])
        .await;
    }

    #[tokio::test]
    async fn batch_before_the_schema_fails_the_request() {
        let (status, _) = respond(vec![batch(), complete()]).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    }

    /// A client that disconnects or cancels stops the query quietly.
    #[tokio::test]
    async fn client_that_goes_away_ends_the_task_without_a_failure() {
        let (body, receiver) = tokio::sync::mpsc::channel(1);
        drop(receiver);
        let events = futures_util::stream::iter(vec![batch(), complete()]);
        let Ok(first) = schema() else { unreachable!() };
        let outcome =
            write_batches(Box::pin(events), ipc_writer_for(first).unwrap(), &body).await;
        assert!(matches!(outcome, Err(StreamStop::ClientGone)));
    }

    #[tokio::test]
    async fn error_before_the_first_result_is_a_sanitised_query_error() {
        let (status, body) = respond(vec![driver_error()]).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let body = String::from_utf8(body.unwrap()).unwrap();
        assert!(body.contains("orders"), "{body}");
        assert!(!body.contains("secret") && !body.contains("db.internal"), "{body}");
    }

    /// The task writing the body dying must not look like the end of the result.
    #[tokio::test]
    async fn stream_that_panics_fails_the_body() {
        let events = futures_util::stream::iter([schema()]).chain(futures_util::stream::poll_fn(
            |_| -> std::task::Poll<Option<Result<ArrowStreamEvent>>> { panic!("driver bug") },
        ));
        let response = execute_streaming(Box::new(Watched::new(Box::pin(events))), "SELECT n").await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .is_err()
        );
    }

    /// Cancelling a query still waiting for its first result closes the datasource.
    #[tokio::test]
    async fn request_dropped_before_the_first_result_closes_the_datasource() {
        let provider = Watched::new(Box::pin(futures_util::stream::pending()));
        let closed = provider.closed.clone();
        let request = execute_streaming(Box::new(provider), "SELECT n");
        let wait = std::time::Duration::from_millis(50);
        assert!(tokio::time::timeout(wait, request).await.is_err());
        tokio::time::timeout(std::time::Duration::from_secs(5), closed.notified())
            .await
            .expect("the datasource was not closed");
    }
}
