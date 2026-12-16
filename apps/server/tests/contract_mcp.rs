// SPDX-License-Identifier: AGPL-3.0-or-later

//! Contract tests for MCP server endpoints.
//!
//! These tests verify the HTTP-level contract (request/response shapes, headers,
//! status codes) for the MCP endpoints under `/mcp`:
//!
//! - `POST /mcp` — JSON-RPC 2.0 request/response with session management
//! - `GET  /mcp` — SSE notification stream (requires valid session)
//! - `DELETE /mcp` — Session termination
//!
//! Test organization:
//! - Section 1: Unauthenticated 401 tests
//! - Section 2: Free tier gets 200 (MCP is not tier-gated)
//! - Section 3: Initialize response shape + session header
//! - Section 4: Tools/list response shape
//! - Section 5: Tools/call — unknown tool returns error
//! - Section 6: Resources/list response shape
//! - Section 7: Ping returns pong
//! - Section 8: MCP-only tools visible (render_chart)
//! - Section 9: Unknown method returns -32601
//! - Section 10: Session management (GET SSE, DELETE, missing/invalid session)

use serde_json::{json, Value};

use kyomi_test_harness::{base_url, cleanup_test_user, AuthContext};

// ===========================================================================
// Test infrastructure
// ===========================================================================

/// Create an authenticated test context on the Starter tier.
///
/// The tier is not what grants MCP access — nothing does, since KYO-224 removed
/// tier gating (KYO-256). Starter is simply the tier most of this file's tests
/// have always run against; `setup_free_auth_context` covers the free-tier case.
async fn setup_auth_context(suffix: &str) -> Option<AuthContext> {
    let ctx = kyomi_test_harness::setup_auth_context("MCP Test User", "mcp", suffix).await?;
    kyomi_core::db_execute!(
        &ctx.db,
        "UPDATE workspaces SET subscription_tier = 'starter' WHERE workspace_id = $1",
        &ctx.workspace_id
    )
    .expect("should upgrade to starter tier");
    Some(ctx)
}

/// Create an authenticated test context left on the default free tier.
///
/// Used by `mcp_is_available_to_free_tier` to prove MCP is *not* denied to free
/// workspaces (KYO-256).
async fn setup_free_auth_context(suffix: &str) -> Option<AuthContext> {
    kyomi_test_harness::setup_auth_context("MCP Free User", "mcp", suffix).await
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
}

/// Helper to send a JSON-RPC 2.0 request to the MCP endpoint with cookie auth.
fn mcp_post(base: &str, token: &str) -> reqwest::RequestBuilder {
    client()
        .post(format!("{base}/mcp"))
        .header("origin", "http://localhost:5173")
        .header("content-type", "application/json")
        .header("cookie", format!("access_token={token}"))
}

/// Helper to send a JSON-RPC 2.0 request with session ID header.
fn mcp_post_with_session(base: &str, token: &str, session_id: &str) -> reqwest::RequestBuilder {
    mcp_post(base, token).header("mcp-session-id", session_id)
}

/// Helper: call initialize and extract the Mcp-Session-Id header.
async fn get_session_id(ctx: &AuthContext) -> String {
    let resp = mcp_post(&ctx.base_url, &ctx.access_token)
        .body(
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize"
            })
            .to_string(),
        )
        .send()
        .await
        .expect("initialize should succeed");

    assert_eq!(resp.status(), 200, "initialize should return 200");

    let session_id = resp
        .headers()
        .get("mcp-session-id")
        .expect("initialize should return Mcp-Session-Id header")
        .to_str()
        .expect("session ID should be valid string")
        .to_string();

    assert!(!session_id.is_empty(), "session ID should not be empty");
    session_id
}

// ===========================================================================
// 1. Unauthenticated 401 tests
// ===========================================================================

#[tokio::test]
async fn mcp_post_returns_401_without_auth() {
    let base = base_url().await;
    let resp = client()
        .post(format!("{base}/mcp"))
        .header("origin", "http://localhost:5173")
        .header("content-type", "application/json")
        .body(
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize"
            })
            .to_string(),
        )
        .send()
        .await
        .unwrap();

    assert_eq!(
        resp.status(),
        401,
        "POST /mcp without auth should be 401"
    );
}

// ===========================================================================
// 2. Free tier gets 200 (MCP is not tier-gated)
// ===========================================================================

#[tokio::test]
async fn mcp_is_available_to_free_tier() {
    let ctx = setup_free_auth_context("free-tier").await;
    if ctx.is_none() {
        eprintln!("SKIP: mcp_is_available_to_free_tier — requires Rust-backend mode");
        return;
    }
    let ctx = ctx.unwrap();

    let resp = mcp_post(&ctx.base_url, &ctx.access_token)
        .body(
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize"
            })
            .to_string(),
        )
        .send()
        .await
        .expect("MCP request should succeed");

    // KYO-256: the tier gate this test used to assert (402 for free tier) was
    // removed in KYO-224 — `has_capability` no longer exists in the codebase,
    // and `mcp.rs` has no 402 branch. MCP access is available to every tier,
    // not gated by subscription (see the module doc above), so a free-tier
    // `initialize` call succeeds like any other tier's.
    assert_eq!(
        resp.status(),
        200,
        "MCP is not tier-gated — free tier should get 200"
    );
    assert!(
        resp.headers().get("mcp-session-id").is_some(),
        "successful initialize should return Mcp-Session-Id header"
    );

    let body: Value = resp.json().await.expect("should return JSON");
    assert!(
        body.get("result").is_some(),
        "initialize should return a JSON-RPC success response with a 'result' field"
    );

    cleanup_test_user(&ctx.db, "mcp-test-free-tier@contract-test.local").await;
}

// ===========================================================================
// 3. Initialize — response shape + session header
// ===========================================================================

#[tokio::test]
async fn initialize_returns_correct_response_shape() {
    let ctx = setup_auth_context("init-shape").await;
    if ctx.is_none() {
        eprintln!(
            "SKIP: initialize_returns_correct_response_shape — requires Rust-backend mode"
        );
        return;
    }
    let ctx = ctx.unwrap();

    let resp = mcp_post(&ctx.base_url, &ctx.access_token)
        .body(
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize"
            })
            .to_string(),
        )
        .send()
        .await
        .expect("initialize request should succeed");

    assert_eq!(resp.status(), 200, "initialize should return 200");

    // Verify Mcp-Session-Id header is present
    let session_id = resp
        .headers()
        .get("mcp-session-id")
        .expect("initialize should return Mcp-Session-Id header");
    assert!(
        !session_id.to_str().unwrap().is_empty(),
        "session ID should not be empty"
    );

    let body: Value = resp.json().await.expect("should return JSON");

    // Verify JSON-RPC 2.0 envelope
    assert_eq!(body["jsonrpc"], "2.0", "jsonrpc should be '2.0'");
    assert_eq!(body["id"], 1, "id should match request");

    // Verify result fields
    let result = &body["result"];
    assert_eq!(
        result["protocolVersion"], "2025-03-26",
        "protocolVersion should match spec 2025-03-26"
    );

    // Verify capabilities — tools.listChanged = true (notifications via GET SSE stream)
    let capabilities = &result["capabilities"];
    assert!(
        capabilities.get("tools").is_some(),
        "capabilities should have 'tools'"
    );
    assert_eq!(
        capabilities["tools"]["listChanged"], true,
        "tools.listChanged should be true (SSE notification channel)"
    );
    assert!(
        capabilities.get("resources").is_some(),
        "capabilities should have 'resources'"
    );

    // Verify server info
    let server_info = &result["serverInfo"];
    assert_eq!(
        server_info["name"], "kyomi-mcp",
        "serverInfo.name should be 'kyomi-mcp'"
    );
    assert_eq!(
        server_info["version"], "1.4.0",
        "serverInfo.version should be '1.4.0'"
    );

    cleanup_test_user(&ctx.db, "mcp-test-init-shape@contract-test.local").await;
}

// ===========================================================================
// 4. Tools/list — response shape
// ===========================================================================

#[tokio::test]
async fn tools_list_returns_non_empty_array() {
    let ctx = setup_auth_context("tools-list").await;
    if ctx.is_none() {
        eprintln!("SKIP: tools_list_returns_non_empty_array — requires Rust-backend mode");
        return;
    }
    let ctx = ctx.unwrap();
    let session_id = get_session_id(&ctx).await;

    let resp = mcp_post_with_session(&ctx.base_url, &ctx.access_token, &session_id)
        .body(
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/list"
            })
            .to_string(),
        )
        .send()
        .await
        .expect("tools/list request should succeed");

    assert_eq!(resp.status(), 200, "tools/list should return 200");

    let body: Value = resp.json().await.expect("should return JSON");

    assert_eq!(body["jsonrpc"], "2.0");
    assert_eq!(body["id"], 2);

    let result = &body["result"];
    let tools = result["tools"].as_array().expect("tools should be an array");
    assert!(!tools.is_empty(), "tools/list should return at least one tool");

    // Each tool should have name, description, inputSchema
    for tool in tools {
        assert!(
            tool["name"].is_string(),
            "tool missing 'name': {:?}",
            tool
        );
        assert!(
            tool["description"].is_string(),
            "tool '{}' missing 'description'",
            tool["name"]
        );
        assert!(
            tool["inputSchema"].is_object(),
            "tool '{}' missing 'inputSchema'",
            tool["name"]
        );
    }

    cleanup_test_user(&ctx.db, "mcp-test-tools-list@contract-test.local").await;
}

// ===========================================================================
// 5. Tools/list — MCP-only tools visible, copilot-only hidden
// ===========================================================================

#[tokio::test]
async fn tools_list_includes_render_chart() {
    let ctx = setup_auth_context("tools-render").await;
    if ctx.is_none() {
        eprintln!("SKIP: tools_list_includes_render_chart — requires Rust-backend mode");
        return;
    }
    let ctx = ctx.unwrap();
    let session_id = get_session_id(&ctx).await;

    let resp = mcp_post_with_session(&ctx.base_url, &ctx.access_token, &session_id)
        .body(
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/list"
            })
            .to_string(),
        )
        .send()
        .await
        .expect("tools/list request should succeed");

    assert_eq!(resp.status(), 200);

    let body: Value = resp.json().await.expect("should return JSON");
    let tools = body["result"]["tools"].as_array().unwrap();

    let tool_names: Vec<&str> = tools
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();

    // render_chart (MCP-only) should be present
    assert!(
        tool_names.contains(&"render_chart"),
        "render_chart should be in MCP tools list"
    );

    // render_chart should have _meta.ui.resourceUri
    let render_chart = tools
        .iter()
        .find(|t| t["name"] == "render_chart")
        .expect("render_chart should exist");

    assert_eq!(
        render_chart["_meta"]["ui"]["resourceUri"],
        "ui://kyomi/chart",
        "render_chart should have correct resourceUri"
    );

    // update_chart (copilot-only) should NOT be present. Was
    // update_dashboard before KYO-536 deleted that tool entirely — the
    // dashboard copilot now writes through the shared, non-copilot-only
    // `modify_dashboard`.
    assert!(
        !tool_names.contains(&"update_chart"),
        "update_chart (copilot-only) should NOT be in MCP tools"
    );

    cleanup_test_user(&ctx.db, "mcp-test-tools-render@contract-test.local").await;
}

// ===========================================================================
// 6. Tools/call — unknown tool returns JSON-RPC error
// ===========================================================================

#[tokio::test]
async fn tools_call_unknown_tool_returns_error() {
    let ctx = setup_auth_context("tools-unknown").await;
    if ctx.is_none() {
        eprintln!(
            "SKIP: tools_call_unknown_tool_returns_error — requires Rust-backend mode"
        );
        return;
    }
    let ctx = ctx.unwrap();
    let session_id = get_session_id(&ctx).await;

    let resp = mcp_post_with_session(&ctx.base_url, &ctx.access_token, &session_id)
        .body(
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "nonexistent_tool_xyz",
                    "arguments": {}
                }
            })
            .to_string(),
        )
        .send()
        .await
        .expect("tools/call request should succeed");

    assert_eq!(resp.status(), 200, "tools/call should still return 200 (error in JSON-RPC body)");

    let body: Value = resp.json().await.expect("should return JSON");

    assert_eq!(body["jsonrpc"], "2.0");
    assert_eq!(body["id"], 4);

    // Should have an error field
    assert!(
        body.get("error").is_some(),
        "unknown tool should return JSON-RPC error"
    );
    assert_eq!(
        body["error"]["code"], -32602,
        "error code should be -32602 (Invalid params)"
    );
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("nonexistent_tool_xyz"),
        "error message should mention the unknown tool name"
    );

    cleanup_test_user(&ctx.db, "mcp-test-tools-unknown@contract-test.local").await;
}

// ===========================================================================
// 7. Tools/call — missing tool name returns error
// ===========================================================================

#[tokio::test]
async fn tools_call_missing_name_returns_error() {
    let ctx = setup_auth_context("tools-noname").await;
    if ctx.is_none() {
        eprintln!(
            "SKIP: tools_call_missing_name_returns_error — requires Rust-backend mode"
        );
        return;
    }
    let ctx = ctx.unwrap();
    let session_id = get_session_id(&ctx).await;

    let resp = mcp_post_with_session(&ctx.base_url, &ctx.access_token, &session_id)
        .body(
            json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "arguments": {}
                }
            })
            .to_string(),
        )
        .send()
        .await
        .expect("tools/call request should succeed");

    assert_eq!(resp.status(), 200);

    let body: Value = resp.json().await.expect("should return JSON");

    assert!(body.get("error").is_some(), "missing name should return error");
    assert_eq!(body["error"]["code"], -32602);

    cleanup_test_user(&ctx.db, "mcp-test-tools-noname@contract-test.local").await;
}

// ===========================================================================
// 8. Resources/list — response shape
// ===========================================================================

#[tokio::test]
async fn resources_list_returns_chart_viewer() {
    let ctx = setup_auth_context("res-list").await;
    if ctx.is_none() {
        eprintln!("SKIP: resources_list_returns_chart_viewer — requires Rust-backend mode");
        return;
    }
    let ctx = ctx.unwrap();
    let session_id = get_session_id(&ctx).await;

    let resp = mcp_post_with_session(&ctx.base_url, &ctx.access_token, &session_id)
        .body(
            json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "resources/list"
            })
            .to_string(),
        )
        .send()
        .await
        .expect("resources/list request should succeed");

    assert_eq!(resp.status(), 200, "resources/list should return 200");

    let body: Value = resp.json().await.expect("should return JSON");

    assert_eq!(body["jsonrpc"], "2.0");
    assert_eq!(body["id"], 6);

    let result = &body["result"];
    let resources = result["resources"]
        .as_array()
        .expect("resources should be an array");

    assert_eq!(resources.len(), 1, "should have 1 resource (chart viewer)");

    let chart_viewer = &resources[0];
    assert_eq!(
        chart_viewer["uri"], "ui://kyomi/chart",
        "resource URI should be 'ui://kyomi/chart'"
    );
    assert_eq!(
        chart_viewer["name"], "Kyomi Chart Viewer",
        "resource name should be 'Kyomi Chart Viewer'"
    );
    assert_eq!(
        chart_viewer["mimeType"], "text/html;profile=mcp-app",
        "resource mimeType should be 'text/html;profile=mcp-app'"
    );

    cleanup_test_user(&ctx.db, "mcp-test-res-list@contract-test.local").await;
}

// ===========================================================================
// 9. Ping — returns empty result
// ===========================================================================

#[tokio::test]
async fn ping_returns_pong() {
    let ctx = setup_auth_context("ping").await;
    if ctx.is_none() {
        eprintln!("SKIP: ping_returns_pong — requires Rust-backend mode");
        return;
    }
    let ctx = ctx.unwrap();
    let session_id = get_session_id(&ctx).await;

    let resp = mcp_post_with_session(&ctx.base_url, &ctx.access_token, &session_id)
        .body(
            json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "ping"
            })
            .to_string(),
        )
        .send()
        .await
        .expect("ping request should succeed");

    assert_eq!(resp.status(), 200, "ping should return 200");

    let body: Value = resp.json().await.expect("should return JSON");

    assert_eq!(body["jsonrpc"], "2.0");
    assert_eq!(body["id"], 7);
    assert!(body.get("result").is_some(), "ping should have a result");
    assert!(body.get("error").is_none(), "ping should not have an error");

    cleanup_test_user(&ctx.db, "mcp-test-ping@contract-test.local").await;
}

// ===========================================================================
// 10. Unknown method — returns -32601
// ===========================================================================

#[tokio::test]
async fn unknown_method_returns_method_not_found() {
    let ctx = setup_auth_context("unknown-method").await;
    if ctx.is_none() {
        eprintln!(
            "SKIP: unknown_method_returns_method_not_found — requires Rust-backend mode"
        );
        return;
    }
    let ctx = ctx.unwrap();
    let session_id = get_session_id(&ctx).await;

    let resp = mcp_post_with_session(&ctx.base_url, &ctx.access_token, &session_id)
        .body(
            json!({
                "jsonrpc": "2.0",
                "id": 8,
                "method": "nonexistent/method"
            })
            .to_string(),
        )
        .send()
        .await
        .expect("request should succeed");

    assert_eq!(resp.status(), 200);

    let body: Value = resp.json().await.expect("should return JSON");

    assert_eq!(body["jsonrpc"], "2.0");
    assert_eq!(body["id"], 8);

    assert!(
        body.get("error").is_some(),
        "unknown method should return error"
    );
    assert_eq!(
        body["error"]["code"], -32601,
        "error code should be -32601 (Method not found)"
    );
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("nonexistent/method"),
        "error message should mention the unknown method"
    );

    cleanup_test_user(&ctx.db, "mcp-test-unknown-method@contract-test.local").await;
}

// ===========================================================================
// 11. Initialize with string ID
// ===========================================================================

#[tokio::test]
async fn initialize_with_string_id_returns_same_id() {
    let ctx = setup_auth_context("str-id").await;
    if ctx.is_none() {
        eprintln!(
            "SKIP: initialize_with_string_id_returns_same_id — requires Rust-backend mode"
        );
        return;
    }
    let ctx = ctx.unwrap();

    let resp = mcp_post(&ctx.base_url, &ctx.access_token)
        .body(
            json!({
                "jsonrpc": "2.0",
                "id": "abc-123",
                "method": "initialize"
            })
            .to_string(),
        )
        .send()
        .await
        .expect("initialize request should succeed");

    assert_eq!(resp.status(), 200);

    let body: Value = resp.json().await.expect("should return JSON");

    // JSON-RPC 2.0 allows string IDs
    assert_eq!(body["id"], "abc-123", "id should match string request id");

    cleanup_test_user(&ctx.db, "mcp-test-str-id@contract-test.local").await;
}

// ===========================================================================
// 12. Tools/list — tools have annotations
// ===========================================================================

#[tokio::test]
async fn tools_list_tools_have_annotations() {
    let ctx = setup_auth_context("tools-ann").await;
    if ctx.is_none() {
        eprintln!(
            "SKIP: tools_list_tools_have_annotations — requires Rust-backend mode"
        );
        return;
    }
    let ctx = ctx.unwrap();
    let session_id = get_session_id(&ctx).await;

    let resp = mcp_post_with_session(&ctx.base_url, &ctx.access_token, &session_id)
        .body(
            json!({
                "jsonrpc": "2.0",
                "id": 9,
                "method": "tools/list"
            })
            .to_string(),
        )
        .send()
        .await
        .expect("tools/list request should succeed");

    assert_eq!(resp.status(), 200);

    let body: Value = resp.json().await.expect("should return JSON");
    let tools = body["result"]["tools"]
        .as_array()
        .expect("tools should be an array");

    for tool in tools {
        assert!(
            tool.get("annotations").is_some(),
            "Tool '{}' should have 'annotations'",
            tool["name"]
        );
    }

    cleanup_test_user(&ctx.db, "mcp-test-tools-ann@contract-test.local").await;
}

// ===========================================================================
// 13. Copilot-only tools are hidden from tools/list
// ===========================================================================

#[tokio::test]
async fn tools_list_hides_copilot_only_tools() {
    let ctx = setup_auth_context("tools-copilot").await;
    if ctx.is_none() {
        eprintln!(
            "SKIP: tools_list_hides_copilot_only_tools — requires Rust-backend mode"
        );
        return;
    }
    let ctx = ctx.unwrap();
    let session_id = get_session_id(&ctx).await;

    let resp = mcp_post_with_session(&ctx.base_url, &ctx.access_token, &session_id)
        .body(
            json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "tools/list"
            })
            .to_string(),
        )
        .send()
        .await
        .expect("tools/list request should succeed");

    assert_eq!(resp.status(), 200);

    let body: Value = resp.json().await.expect("should return JSON");
    let tools = body["result"]["tools"]
        .as_array()
        .expect("tools should be an array");

    let tool_names: Vec<&str> = tools
        .iter()
        .map(|t| t["name"].as_str().unwrap_or(""))
        .collect();

    // update_chart is copilot-only and should NOT appear in MCP tools/list
    assert!(
        !tool_names.contains(&"update_chart"),
        "update_chart (copilot-only) should not appear in MCP tools/list"
    );

    // preview_watch is copilot-only and should NOT appear in MCP tools/list
    assert!(
        !tool_names.contains(&"preview_watch"),
        "preview_watch (copilot-only) should not appear in MCP tools/list"
    );

    cleanup_test_user(&ctx.db, "mcp-test-tools-copilot@contract-test.local").await;
}

// ===========================================================================
// 14. Invalid JSON returns parse error
// ===========================================================================

#[tokio::test]
async fn invalid_json_returns_parse_error() {
    let ctx = setup_auth_context("invalid-json").await;
    if ctx.is_none() {
        eprintln!(
            "SKIP: invalid_json_returns_parse_error — requires Rust-backend mode"
        );
        return;
    }
    let ctx = ctx.unwrap();

    let resp = mcp_post(&ctx.base_url, &ctx.access_token)
        .body("this is not json")
        .send()
        .await
        .expect("request should succeed at transport level");

    // Invalid JSON should return an error (either 400 or 200 with JSON-RPC error)
    let status = resp.status().as_u16();
    assert!(
        status == 200 || status == 400 || status == 422,
        "invalid JSON should return 200 (JSON-RPC error), 400, or 422, got {status}"
    );

    cleanup_test_user(&ctx.db, "mcp-test-invalid-json@contract-test.local").await;
}

// ===========================================================================
// 15. GET /mcp — SSE notification stream
// ===========================================================================

#[tokio::test]
async fn get_without_auth_returns_401() {
    let base = base_url().await;
    let resp = client()
        .get(format!("{base}/mcp"))
        .header("origin", "http://localhost:5173")
        .send()
        .await
        .unwrap();

    assert_eq!(
        resp.status(),
        401,
        "GET /mcp without auth should return 401"
    );
}

#[tokio::test]
async fn get_without_session_returns_400() {
    let ctx = setup_auth_context("get-no-session").await;
    if ctx.is_none() {
        eprintln!("SKIP: get_without_session_returns_400 — requires Rust-backend mode");
        return;
    }
    let ctx = ctx.unwrap();

    let resp = client()
        .get(format!("{}/mcp", ctx.base_url))
        .header("origin", "http://localhost:5173")
        .header("cookie", format!("access_token={}", ctx.access_token))
        .send()
        .await
        .unwrap();

    assert_eq!(
        resp.status(),
        400,
        "GET /mcp without Mcp-Session-Id should return 400"
    );

    cleanup_test_user(&ctx.db, "mcp-test-get-no-session@contract-test.local").await;
}

#[tokio::test]
async fn get_with_invalid_session_auto_heals() {
    let ctx = setup_auth_context("get-bad-session").await;
    if ctx.is_none() {
        eprintln!("SKIP: get_with_invalid_session_auto_heals — requires Rust-backend mode");
        return;
    }
    let ctx = ctx.unwrap();

    let resp = client()
        .get(format!("{}/mcp", ctx.base_url))
        .header("origin", "http://localhost:5173")
        .header("cookie", format!("access_token={}", ctx.access_token))
        .header("mcp-session-id", "bogus-session-id")
        .send()
        .await
        .unwrap();

    // KYO-256: `handle_mcp_sse` (mcp.rs) auto-heals an invalid session instead
    // of 404ing — it mints a fresh session and streams from it, mirroring the
    // `request_with_invalid_session_auto_heals` test for the POST path.
    assert_eq!(
        resp.status(),
        200,
        "GET /mcp with invalid session should auto-heal and return 200"
    );

    let content_type = resp
        .headers()
        .get("content-type")
        .map(|v| v.to_str().unwrap().to_string())
        .unwrap_or_default();
    assert!(
        content_type.contains("text/event-stream"),
        "GET /mcp should return text/event-stream, got: {content_type}"
    );

    // A genuinely new session must be minted — not the bogus id echoed back.
    let resp_session = resp
        .headers()
        .get("mcp-session-id")
        .map(|v| v.to_str().unwrap().to_string());
    assert!(
        resp_session.is_some(),
        "auto-healed response should include a new Mcp-Session-Id header"
    );
    assert_ne!(
        resp_session.as_deref(),
        Some("bogus-session-id"),
        "auto-healed session id must differ from the bogus one sent"
    );

    cleanup_test_user(&ctx.db, "mcp-test-get-bad-session@contract-test.local").await;
}

#[tokio::test]
async fn get_with_valid_session_returns_sse_stream() {
    let ctx = setup_auth_context("get-sse").await;
    if ctx.is_none() {
        eprintln!("SKIP: get_with_valid_session_returns_sse_stream — requires Rust-backend mode");
        return;
    }
    let ctx = ctx.unwrap();
    let session_id = get_session_id(&ctx).await;

    let resp = client()
        .get(format!("{}/mcp", ctx.base_url))
        .header("origin", "http://localhost:5173")
        .header("cookie", format!("access_token={}", ctx.access_token))
        .header("mcp-session-id", &session_id)
        .send()
        .await
        .unwrap();

    assert_eq!(
        resp.status(),
        200,
        "GET /mcp with valid session should return 200"
    );

    // Should have SSE content type
    let content_type = resp
        .headers()
        .get("content-type")
        .map(|v| v.to_str().unwrap().to_string())
        .unwrap_or_default();
    assert!(
        content_type.contains("text/event-stream"),
        "GET /mcp should return text/event-stream, got: {content_type}"
    );

    // Should echo back the session ID
    let resp_session = resp
        .headers()
        .get("mcp-session-id")
        .map(|v| v.to_str().unwrap().to_string());
    assert_eq!(
        resp_session.as_deref(),
        Some(session_id.as_str()),
        "Response should include Mcp-Session-Id header"
    );

    cleanup_test_user(&ctx.db, "mcp-test-get-sse@contract-test.local").await;
}

// ===========================================================================
// 16. DELETE /mcp removes session (proven by the POST auto-heal header, since
//     a deleted session no longer 404s — see KYO-256 comment below)
// ===========================================================================

#[tokio::test]
async fn delete_removes_session() {
    let ctx = setup_auth_context("delete-sess").await;
    if ctx.is_none() {
        eprintln!("SKIP: delete_removes_session — requires Rust-backend mode");
        return;
    }
    let ctx = ctx.unwrap();
    let session_id = get_session_id(&ctx).await;

    // DELETE the session
    let resp = client()
        .delete(format!("{}/mcp", ctx.base_url))
        .header("origin", "http://localhost:5173")
        .header("cookie", format!("access_token={}", ctx.access_token))
        .header("mcp-session-id", &session_id)
        .send()
        .await
        .expect("DELETE should succeed");

    assert_eq!(resp.status(), 200, "DELETE should return 200");

    // Now try to use the deleted session — the POST auto-heal path (mcp.rs)
    // kicks in instead of a 404: `validate_session` fails for the removed id,
    // so the server mints a new session and attaches it via `Mcp-Session-Id`.
    //
    // KYO-256: this is actually a *stronger* proof of removal than the old
    // 404 assertion. The auto-heal header is only attached when
    // `validate_session` fails. Had the session survived the DELETE, no heal
    // would occur and the response would carry no `Mcp-Session-Id` header at
    // all — so the header's presence, and its difference from the deleted
    // id, is the removal proof.
    let resp = mcp_post_with_session(&ctx.base_url, &ctx.access_token, &session_id)
        .body(
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/list"
            })
            .to_string(),
        )
        .send()
        .await
        .expect("request should succeed at transport level");

    assert_eq!(
        resp.status(),
        200,
        "Using a deleted session should auto-heal and return 200"
    );

    let healed_session = resp
        .headers()
        .get("mcp-session-id")
        .map(|v| v.to_str().unwrap().to_string());
    assert!(
        healed_session.is_some(),
        "auto-heal after DELETE should attach a new Mcp-Session-Id header"
    );
    assert_ne!(
        healed_session.as_deref(),
        Some(session_id.as_str()),
        "healed session id must differ from the deleted session id"
    );

    cleanup_test_user(&ctx.db, "mcp-test-delete-sess@contract-test.local").await;
}

// ===========================================================================
// 17. Request without session header is allowed (backwards compatibility)
// ===========================================================================

#[tokio::test]
async fn request_without_session_is_allowed() {
    let ctx = setup_auth_context("no-session").await;
    if ctx.is_none() {
        eprintln!("SKIP: request_without_session_is_allowed — requires Rust-backend mode");
        return;
    }
    let ctx = ctx.unwrap();

    // Send tools/list without Mcp-Session-Id header — should still work
    // (backwards compatibility with clients that don't implement sessions)
    let resp = mcp_post(&ctx.base_url, &ctx.access_token)
        .body(
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/list"
            })
            .to_string(),
        )
        .send()
        .await
        .expect("request should succeed at transport level");

    assert_eq!(
        resp.status(),
        200,
        "tools/list without Mcp-Session-Id should return 200 (backwards compat)"
    );

    let body: Value = resp.json().await.expect("should return JSON");
    assert!(
        body["result"]["tools"].as_array().is_some(),
        "should still return tools"
    );

    cleanup_test_user(&ctx.db, "mcp-test-no-session@contract-test.local").await;
}

// ===========================================================================
// 18. Request with stale session auto-heals (returns 200 + new session ID)
// ===========================================================================

#[tokio::test]
async fn request_with_invalid_session_auto_heals() {
    let ctx = setup_auth_context("bad-session").await;
    if ctx.is_none() {
        eprintln!("SKIP: request_with_invalid_session_auto_heals — requires Rust-backend mode");
        return;
    }
    let ctx = ctx.unwrap();

    // Send tools/list with a bogus session ID — server should auto-heal
    // by creating a new session instead of returning 404.
    let resp = mcp_post_with_session(&ctx.base_url, &ctx.access_token, "bogus-session-id-12345")
        .body(
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/list"
            })
            .to_string(),
        )
        .send()
        .await
        .expect("request should succeed at transport level");

    assert_eq!(
        resp.status(),
        200,
        "tools/list with stale session should auto-heal and return 200"
    );

    // The response should include a new session ID header
    assert!(
        resp.headers().get("mcp-session-id").is_some(),
        "auto-healed response should include new Mcp-Session-Id header"
    );

    cleanup_test_user(&ctx.db, "mcp-test-bad-session@contract-test.local").await;
}

// ===========================================================================
// 19. Concurrent calls on one stale session converge on ONE healed session
//     (KYO-1021)
// ===========================================================================

#[tokio::test]
async fn concurrent_calls_on_a_stale_session_heal_to_one_session() {
    let ctx = setup_auth_context("concurrent-heal").await;
    if ctx.is_none() {
        eprintln!("SKIP: concurrent_calls_on_a_stale_session_heal_to_one_session — requires Rust-backend mode");
        return;
    }
    let ctx = ctx.unwrap();

    const CALLS: usize = 8;
    let stale = "stale-session-id-for-concurrent-heal";
    let calls = (0..CALLS).map(|i| {
        let request = mcp_post_with_session(&ctx.base_url, &ctx.access_token, stale).body(
            json!({"jsonrpc": "2.0", "id": i, "method": "tools/list"}).to_string(),
        );
        async move {
            let resp = request.send().await.expect("request should succeed");
            assert_eq!(resp.status(), 200, "a stale session heals, it does not fail");
            resp.headers()
                .get("mcp-session-id")
                .expect("a healed response carries the new Mcp-Session-Id")
                .to_str()
                .unwrap()
                .to_string()
        }
    });
    let healed: std::collections::BTreeSet<String> =
        futures_util::future::join_all(calls).await.into_iter().collect();

    assert_eq!(
        healed.len(),
        1,
        "{CALLS} concurrent calls on one stale session must share one healed session, got {healed:?}"
    );

    cleanup_test_user(&ctx.db, "mcp-test-concurrent-heal@contract-test.local").await;
}

// ===========================================================================
// 20. A healed session keeps what the client negotiated at initialize (KYO-1021)
// ===========================================================================

const INLINE_CHART: &str = "type: chart\ntitle: Revenue\ndata:\n  provider: inline\n  rows:\n    - {month: Jan, revenue: 10}\n    - {month: Feb, revenue: 20}\nvisualize:\n  type: bar\n  columns: month\n  rows: revenue\n";

/// Initialize (optionally declaring MCP Apps) and return the session id.
async fn initialize_session(ctx: &AuthContext, with_mcp_apps: bool) -> String {
    let capabilities = if with_mcp_apps {
        json!({"extensions": {"io.modelcontextprotocol/ui": {"mimeTypes": ["text/html;profile=mcp-app"]}}})
    } else {
        json!({})
    };
    let resp = mcp_post(&ctx.base_url, &ctx.access_token)
        .body(
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"capabilities": capabilities}})
                .to_string(),
        )
        .send()
        .await
        .expect("initialize should succeed");
    resp.headers()
        .get("mcp-session-id")
        .expect("initialize returns a session id")
        .to_str()
        .unwrap()
        .to_string()
}

/// `render_chart` on `session_id`: whether it came back interactive, and the
/// session id the response named (if the session was healed).
async fn render_chart_on(ctx: &AuthContext, session_id: &str) -> (bool, Option<String>) {
    let resp = mcp_post_with_session(&ctx.base_url, &ctx.access_token, session_id)
        .body(
            json!({
                "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": {"name": "render_chart", "arguments": {"chartml": INLINE_CHART}}
            })
            .to_string(),
        )
        .send()
        .await
        .expect("tools/call should succeed");
    assert_eq!(resp.status(), 200);
    let healed = resp
        .headers()
        .get("mcp-session-id")
        .map(|v| v.to_str().unwrap().to_string());
    let body: Value = resp.json().await.unwrap();
    assert!(body.get("error").is_none(), "{body}");
    (body["result"].get("structuredContent").is_some(), healed)
}

#[tokio::test]
async fn healed_session_keeps_mcp_apps_after_workspace_invalidation() {
    let Some(ctx) = setup_auth_context("heal-keeps-apps").await else {
        eprintln!("SKIP: healed_session_keeps_mcp_apps_after_workspace_invalidation — requires Rust-backend mode");
        return;
    };
    let apps = initialize_session(&ctx, true).await;
    let plain = initialize_session(&ctx, false).await;
    assert!(render_chart_on(&ctx, &apps).await.0, "the initialized session is interactive");

    kyomi_auth::mcp_session_manager::MCPSessionManager::new(ctx.kv.clone())
        .invalidate_workspace_sessions(&ctx.workspace_id)
        .await;

    let (interactive, healed) = render_chart_on(&ctx, &apps).await;
    let healed = healed.expect("an invalidated session is healed");
    assert_ne!(healed, apps);
    assert!(interactive, "the healed session keeps MCP Apps");
    // The client adopts the healed id; its next call is on a live session, still interactive.
    let (interactive, again) = render_chart_on(&ctx, &healed).await;
    assert!(interactive && again.is_none(), "the healed session is live and interactive");

    let (interactive, healed_plain) = render_chart_on(&ctx, &plain).await;
    assert!(healed_plain.is_some());
    assert!(!interactive, "a client that never negotiated MCP Apps does not gain it");

    cleanup_test_user(&ctx.db, "mcp-test-heal-keeps-apps@contract-test.local").await;
}

#[tokio::test]
async fn another_workspace_cannot_use_a_session_it_did_not_open() {
    let (Some(owner), Some(other)) = (
        setup_auth_context("heal-owner").await,
        setup_auth_context("heal-other").await,
    ) else {
        eprintln!("SKIP: another_workspace_cannot_use_a_session_it_did_not_open — requires Rust-backend mode");
        return;
    };
    let apps = initialize_session(&owner, true).await;

    // `other` presents the owner's live session id and is moved onto its own session,
    // which does not inherit the owner's negotiated capabilities.
    let (interactive, healed) = render_chart_on(&other, &apps).await;
    let healed = healed.expect("a session of another workspace is healed, not used");
    assert_ne!(healed, apps);
    assert!(!interactive, "no capability leaks across workspaces");
    // The owner's session is untouched.
    let (interactive, healed) = render_chart_on(&owner, &apps).await;
    assert!(interactive && healed.is_none());

    cleanup_test_user(&owner.db, "mcp-test-heal-owner@contract-test.local").await;
    cleanup_test_user(&other.db, "mcp-test-heal-other@contract-test.local").await;
}
