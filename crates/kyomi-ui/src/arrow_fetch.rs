// SPDX-License-Identifier: AGPL-3.0-or-later

//! Browser-side helpers for consuming the Arrow IPC endpoint.
//!
//! The query functions POST to `POST /api/v1/query-arrow`, an `mcp` source to
//! `POST /api/v1/mcp-data`; each decodes the response body as Arrow IPC via [`chartml_core::data::DataTable::from_ipc_bytes`].
//!
//! ## Two execution paths
//!
//! - [`fetch_arrow_buffered`] — passes `limit` / `offset` in the request body.
//!   The server uses the **paginated** path and returns `X-Total-Rows`,
//!   `X-Job-Id`, and `X-Has-More` response headers.
//! - [`fetch_arrow_stream`] — omits `limit` so the server uses the **streaming**
//!   path.  The response is consumed fully as an `arrayBuffer()` for now; true
//!   incremental decoding via `ReadableStream` will be wired up when DataFusion
//!   streaming input lands (KYO-244).
//!
//! They are all `#[cfg(target_arch = "wasm32")]` because they rely on
//! browser-only APIs (`web_sys`, `js_sys`, `wasm_bindgen_futures`).

use wasm_bindgen::JsCast;
use wasm_bindgen_futures::JsFuture;
use web_sys::{Headers, RequestCredentials, RequestInit, Response};

use crate::chartml_mcp_provider::{McpQueryError, mcp_refusal};

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

/// Result of a buffered (paginated) Arrow fetch.
pub struct BufferedArrowResult {
    /// Decoded query result as a `DataTable`.
    pub data: chartml_core::data::DataTable,
    /// Total row count across all pages, if `include_total` was `true` and the
    /// server computed it.
    pub total_rows: Option<i64>,
    /// Server-side job identifier for continuation queries.
    pub job_id: Option<String>,
    /// `true` when more rows are available beyond the current page.
    pub has_more: bool,
}

// ---------------------------------------------------------------------------
// fetch_arrow_buffered — SQL editor paginated path
// ---------------------------------------------------------------------------

/// Fetch a page of query results from the Arrow endpoint.
///
/// Sends `datasource_slug`, `sql`, `limit`, `offset`, `include_total`, and
/// (optionally) `job_id` as a JSON body.  The server executes via the
/// paginated path and returns Arrow IPC bytes plus pagination metadata in
/// response headers.
///
/// # Errors
///
/// Returns `Err(String)` if:
/// - The network request fails.
/// - The server returns a 4xx / 5xx status (error message from the JSON body
///   `{"error": "..."}` or the raw response text is included).
/// - Arrow IPC decoding fails (e.g. truncated response from a query timeout).
pub async fn fetch_arrow_buffered(
    datasource_slug: &str,
    sql: &str,
    limit: u32,
    offset: u32,
    include_total: bool,
    job_id: Option<&str>,
) -> Result<BufferedArrowResult, String> {
    let mut body = serde_json::json!({
        "datasource_slug": datasource_slug,
        "sql": sql,
        "limit": limit,
        "offset": offset,
        "include_total": include_total,
    });
    if let Some(jid) = job_id {
        body["job_id"] = serde_json::Value::String(jid.to_string());
    }

    let resp = post_arrow_request(&body).await?;

    // Read pagination headers before consuming the body.
    let total_rows = read_header_i64(&resp, "x-total-rows");
    let job_id_out = read_header_str(&resp, "x-job-id");
    let has_more = read_header_str(&resp, "x-has-more")
        .as_deref()
        == Some("true");

    let bytes = response_to_bytes(resp).await?;

    let data =
        chartml_core::data::DataTable::from_ipc_bytes(&bytes).map_err(classify_ipc_error)?;

    Ok(BufferedArrowResult {
        data,
        total_rows,
        job_id: job_id_out,
        has_more,
    })
}

// ---------------------------------------------------------------------------
// fetch_arrow_stream — chartml streaming path (no limit)
// ---------------------------------------------------------------------------

/// Fetch a full (unlimited) query result from the Arrow endpoint.
///
/// Omitting `limit` from the request body causes the server to use the
/// **streaming** execution path, which avoids server-side buffering of large
/// result sets.  The browser still receives the full response as a single
/// `arrayBuffer()` call — true incremental decoding will be wired up in
/// KYO-244 when DataFusion streaming input is implemented.
///
/// # Errors
///
/// Returns `Err(String)` if:
/// - The network request fails.
/// - The server returns a 4xx / 5xx status.
/// - Arrow IPC decoding fails.
pub async fn fetch_arrow_stream(
    datasource_slug: &str,
    sql: &str,
) -> Result<chartml_core::data::DataTable, String> {
    let body = serde_json::json!({
        "datasource_slug": datasource_slug,
        "sql": sql,
    });

    let resp = post_arrow_request(&body).await?;
    let bytes = response_to_bytes(resp).await?;

    chartml_core::data::DataTable::from_ipc_bytes(&bytes).map_err(classify_ipc_error)
}

/// Shown when the response stops before the whole result has arrived. The
/// server ends a result it cannot finish this way, having logged why.
const INTERRUPTED: &str = "Query interrupted — the response was incomplete. Please retry.";

fn classify_ipc_error(e: impl std::fmt::Display) -> String {
    let msg = e.to_string();
    if msg.contains("unexpected end") || msg.contains("truncated") || msg.contains("EOS") {
        INTERRUPTED.to_string()
    } else {
        format!("Failed to decode query results: {e}")
    }
}

// ---------------------------------------------------------------------------
// Shared fetch helpers
// ---------------------------------------------------------------------------

/// POST `body` to `/api/v1/query-arrow`, giving the server's message for a
/// refusal.
async fn post_arrow_request(body: &serde_json::Value) -> Result<Response, String> {
    post_json("/api/v1/query-arrow", body)
        .await
        .map_err(|refusal| refusal.message)
}

/// A request that gave no 2xx response.
struct Refusal {
    message: String,
    /// The error body, when it was a JSON object.
    body: Option<serde_json::Value>,
}

impl From<String> for Refusal {
    fn from(message: String) -> Self {
        Self {
            message,
            body: None,
        }
    }
}

/// POST `body` as JSON to `url` with `credentials: same-origin`.
///
/// Returns the [`Response`] on HTTP 2xx, or a [`Refusal`] on a fetch or network
/// error, or on HTTP 4xx / 5xx (message from the `{"error": "..."}` body).
async fn post_json(url: &str, body: &serde_json::Value) -> Result<Response, Refusal> {
    let opts = RequestInit::new();
    opts.set_method("POST");
    opts.set_credentials(RequestCredentials::SameOrigin);

    let headers = Headers::new().map_err(|e| format!("{e:?}"))?;
    headers
        .set("Content-Type", "application/json")
        .map_err(|e| format!("{e:?}"))?;
    opts.set_headers(&headers);

    let body_str = serde_json::to_string(body).map_err(|e| e.to_string())?;
    opts.set_body(&wasm_bindgen::JsValue::from_str(&body_str));

    let window = web_sys::window().ok_or_else(|| "no window".to_string())?;
    let resp_value = JsFuture::from(window.fetch_with_str_and_init(url, &opts))
        .await
        // No response: the connection failed, or the server ended a result
        // before the browser had read its start.
        .map_err(|_| INTERRUPTED.to_string())?;
    let resp: Response = resp_value
        .dyn_into()
        .map_err(|v| format!("response is not a Response object: {v:?}"))?;

    if resp.ok() {
        return Ok(resp);
    }

    // --- Error path: extract message from JSON body if possible ---
    let status = resp.status();
    // KYO-806: this bypasses the server_fn machinery entirely (raw fetch to
    // a REST endpoint), so PaywallAwareClient never sees this response —
    // check for the billing-lapsed refusal here instead.
    crate::utils::billing_lapse::check_rest_response_status(status);
    if let Ok(text_promise) = resp.text()
        && let Ok(text_value) = JsFuture::from(text_promise).await
        && let Some(text) = text_value.as_string()
    {
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(&text)
            && let Some(msg) = json.get("error").and_then(|v| v.as_str())
        {
            return Err(Refusal {
                message: msg.to_string(),
                body: Some(json),
            });
        }
        if !text.is_empty() {
            return Err(text.into());
        }
    }
    Err(format!("HTTP {status}").into())
}

// ---------------------------------------------------------------------------
// fetch_mcp_data — an `mcp` chart source
// ---------------------------------------------------------------------------

/// Fetch the table of an `mcp` chart source from `POST /api/v1/mcp-data`.
pub async fn fetch_mcp_data(
    body: &serde_json::Value,
) -> Result<chartml_core::data::DataTable, McpQueryError> {
    let failed = |message: String| McpQueryError {
        message,
        can_sign_in: false,
    };
    let resp = post_json("/api/v1/mcp-data", body)
        .await
        .map_err(|refusal| mcp_refusal(refusal.message, refusal.body.as_ref()))?;
    let bytes = response_to_bytes(resp).await.map_err(failed)?;
    chartml_core::data::DataTable::from_ipc_bytes(&bytes)
        .map_err(|e| failed(classify_ipc_error(e)))
}

/// Consume the response body as raw bytes via `arrayBuffer()`.
async fn response_to_bytes(resp: Response) -> Result<Vec<u8>, String> {
    let buf_promise = resp.array_buffer().map_err(|e| format!("{e:?}"))?;
    let buf = JsFuture::from(buf_promise)
        .await
        .map_err(|_| INTERRUPTED.to_string())?;
    let uint8_arr = js_sys::Uint8Array::new(&buf);
    Ok(uint8_arr.to_vec())
}

// ---------------------------------------------------------------------------
// Header-reading helpers
// ---------------------------------------------------------------------------

/// Read a response header as a string, returning `None` if absent or on error.
fn read_header_str(resp: &Response, name: &str) -> Option<String> {
    resp.headers().get(name).ok().flatten()
}

/// Read a response header and parse it as `i64`.
fn read_header_i64(resp: &Response, name: &str) -> Option<i64> {
    read_header_str(resp, name)?.parse().ok()
}
