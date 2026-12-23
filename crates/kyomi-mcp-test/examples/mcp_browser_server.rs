// SPDX-License-Identifier: AGPL-3.0-or-later

//! A local MCP server for checking MCP charts in a browser. An example, so no
//! build of the product contains it.
//!
//! `cargo run -p kyomi-mcp-test --example mcp_browser_server -- 127.0.0.1:3239`
//!
//! The rows of `list_issues` and `count_issues` depend on the bearer token, and
//! every `tools/call` is printed, so a browser run shows whose sign-in each
//! chart used and when it was fetched again.

use std::collections::HashMap;
use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::IntoResponse;
use kyomi_mcp_client::{HttpRequest, HttpTransport};
use kyomi_mcp_test::FakeMcp;
use serde_json::{Value, json};

/// The tokens `mcp_browser_seed` stores, and how many issues each one sees.
const SIGN_INS: [(&str, u64); 3] = [("shared-token", 7), ("token-a", 3), ("token-b", 5)];

fn server_for(token: &str, count: u64) -> FakeMcp {
    let server = FakeMcp::default();
    server.set_tools(
        ["list_issues", "count_issues"]
            .map(|name| json!({"name": name, "inputSchema": {"type": "object"}}))
            .to_vec(),
    );
    let teams = ["Core", "Data", "Web"];
    let issues: Vec<Value> = (1..=count)
        .map(|n| {
            let team = teams[n as usize % teams.len()];
            json!({"issue": format!("{token} #{n}"), "team": team, "points": n})
        })
        .collect();
    server.set_result(
        "list_issues",
        json!({"structuredContent": {"issues": issues}, "content": []}),
    );
    let rows: Vec<Value> = teams
        .iter()
        .map(|team| json!([team, count]))
        .collect();
    server.set_result(
        "count_issues",
        json!({"structuredContent": {"columns": ["team", "open"], "rows": rows}, "content": []}),
    );
    server
}

async fn handle(
    State(servers): State<Arc<HashMap<String, FakeMcp>>>,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    let authorization = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let token = authorization
        .as_deref()
        .and_then(|value| value.strip_prefix("Bearer "))
        .unwrap_or_default();
    let Some(server) = servers.get(token) else {
        println!("refused a request without a known token");
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let call: Value = serde_json::from_slice(&body).unwrap_or_default();
    if call["method"] == "tools/call" {
        println!("tools/call {token} {}", call["params"]);
    }
    let request = HttpRequest {
        method,
        url: String::new(),
        authorization,
        content_type: None,
        body: body.to_vec(),
        mcp_headers: Vec::new(),
    };
    match server.execute(request).await {
        Ok(response) => (
            StatusCode::from_u16(response.status).unwrap_or(StatusCode::BAD_GATEWAY),
            [(header::CONTENT_TYPE, response.content_type)],
            response.body,
        )
            .into_response(),
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()).into_response(),
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let address = std::env::args()
        .nth(1)
        .ok_or("usage: mcp_browser_server <address>")?;
    let servers: HashMap<String, FakeMcp> = SIGN_INS
        .into_iter()
        .map(|(token, count)| (token.to_string(), server_for(token, count)))
        .collect();
    let listener = tokio::net::TcpListener::bind(&address).await?;
    println!("MCP server on http://{address}/mcp");
    let app = Router::new()
        .fallback(handle)
        .with_state(Arc::new(servers));
    axum::serve(listener, app).await?;
    Ok(())
}
