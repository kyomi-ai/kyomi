// SPDX-License-Identifier: AGPL-3.0-or-later
//! `call_mcp` with the real services on both databases, against a fixture that
//! stands for the MCP server (and the OAuth token endpoint).
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kyomi_core::datasource_registry::Deployment;
use kyomi_core::db_execute;
use kyomi_mcp_client::{DispatchCertainty, HttpRequest, HttpResponse, HttpTransport};
use kyomi_types::mcp_connection::{
    McpAuthKind, McpConnection, McpCredentialMode, NewMcpConnection,
};
use serde_json::{Value, json};
use tokio::sync::Barrier;

use super::*;
use crate::mcp_connection_service::tests::{Fixture, on_both_databases};
use crate::mcp_connection_service::{create_connection, set_own_token, set_shared_token};
use crate::middleware::AuthUser;
use crate::test_support::json_response as response;

const KEY: [u8; 32] = [41; 32];
const ENDPOINT: &str = "https://mcp.example.com/mcp";
const TOKEN_ENDPOINT: &str = "https://accounts.example.com/token";
const DISCOVER: &str = "server/discover";
const LIST: &str = "tools/list";
const CALL: &str = "tools/call";
const TOKEN_REQUEST: &str = "token";

#[derive(Clone)]
enum Answer {
    Status(u16),
    Broken,
    RpcError(&'static str),
    Silent,
    /// Never answers, with the clock running.
    Hang,
    Result(Value),
}

#[derive(Default)]
struct Server {
    /// `(method, Authorization header)` of every request, in order.
    seen: Mutex<Vec<(String, Option<String>)>>,
    /// What a method answers instead of its usual answer.
    answers: Mutex<HashMap<&'static str, Answer>>,
    tools: Mutex<usize>,
    text: Mutex<String>,
    legacy: bool,
    /// Holds every `tools/call` until this many are in flight.
    together: Option<Barrier>,
}

impl Server {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            tools: Mutex::new(1),
            text: Mutex::new("{\"ok\":true}".into()),
            ..Self::default()
        })
    }
    fn answer(&self, method: &'static str, answer: Answer) {
        self.answers.lock().unwrap().insert(method, answer);
    }
    fn methods(&self) -> Vec<String> {
        self.seen.lock().unwrap().iter().map(|s| s.0.clone()).collect()
    }
    fn headers(&self) -> Vec<Option<String>> {
        self.seen.lock().unwrap().iter().map(|s| s.1.clone()).collect()
    }
    fn clear(&self) {
        self.seen.lock().unwrap().clear();
    }
    async fn reached(&self, method: &str) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !self.methods().iter().any(|seen| seen == method) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no {method} in {:?}", self.methods()));
    }
}

#[async_trait::async_trait]
impl HttpTransport for Server {
    async fn execute(
        &self,
        request: HttpRequest,
    ) -> std::result::Result<HttpResponse, kyomi_mcp_client::Error> {
        let (method, id) = if request.url == TOKEN_ENDPOINT {
            (TOKEN_REQUEST.to_owned(), Value::Null)
        } else if request.method == reqwest::Method::DELETE {
            ("DELETE".to_owned(), Value::Null)
        } else {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            (body["method"].as_str().unwrap().to_owned(), body["id"].clone())
        };
        self.seen
            .lock()
            .unwrap()
            .push((method.clone(), request.authorization));
        let answer = self.answers.lock().unwrap().get(method.as_str()).cloned();
        match answer {
            Some(Answer::Status(status)) => return Ok(response(status, json!({}))),
            Some(Answer::Broken) => {
                return Err(kyomi_mcp_client::Error::new(
                    kyomi_mcp_client::ErrorKind::Transport,
                    DispatchCertainty::MayHaveBeenSent,
                ));
            }
            Some(Answer::RpcError(message)) => {
                return Ok(response(
                    200,
                    json!({"jsonrpc":"2.0","id":id,"error":{"code":-32000,"message":message}}),
                ));
            }
            Some(Answer::Silent) => {
                // Every database read is done: let the clock run to the
                // client's deadline.
                tokio::time::pause();
                return std::future::pending().await;
            }
            Some(Answer::Hang) => return std::future::pending().await,
            Some(Answer::Result(result)) => {
                return Ok(response(200, json!({"jsonrpc":"2.0","id":id,"result":result})));
            }
            None => {}
        }
        let result = |result: Value| response(200, json!({"jsonrpc":"2.0","id":id,"result":result}));
        Ok(match method.as_str() {
            TOKEN_REQUEST => response(
                200,
                json!({"access_token":"renewed","token_type":"Bearer","expires_in":3600}),
            ),
            DISCOVER if self.legacy => response(
                200,
                json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method not found"}}),
            ),
            DISCOVER => result(json!({"supportedVersions":["2026-07-28"]})),
            "initialize" => HttpResponse {
                session_id: Some("session".into()),
                ..result(json!({"protocolVersion":"2025-03-26","capabilities":{}}))
            },
            "notifications/initialized" => HttpResponse {
                body: Vec::new(),
                ..response(202, Value::Null)
            },
            "DELETE" => response(204, Value::Null),
            LIST => {
                let tools: Vec<Value> = (0..*self.tools.lock().unwrap())
                    .map(|n| {
                        let name = if n == 0 { "read".to_owned() } else { format!("read_{n}") };
                        json!({"name":name,"inputSchema":{"type":"object"}})
                    })
                    .collect();
                result(json!({"tools":tools}))
            }
            CALL => {
                if let Some(together) = &self.together {
                    together.wait().await;
                }
                let text = self.text.lock().unwrap().clone();
                result(json!({"content":[{"type":"text","text":text}]}))
            }
            other => panic!("unexpected {other}"),
        })
    }
}

async fn connection(
    f: &Fixture,
    admin: &AuthUser,
    name: &str,
    mode: McpCredentialMode,
    kind: McpAuthKind,
) -> McpConnection {
    create_connection(
        &f.db,
        admin,
        Deployment::KyomiCloud,
        NewMcpConnection {
            name: name.into(),
            slug: None,
            endpoint: ENDPOINT.into(),
            auth_kind: kind,
            credential_mode: mode,
        },
    )
    .await
    .unwrap()
}

async fn bearer(f: &Fixture, name: &str, mode: McpCredentialMode) -> McpConnection {
    connection(f, &f.admin, name, mode, McpAuthKind::Bearer).await
}

async fn shared_token(f: &Fixture, connection: &McpConnection, token: &str) {
    set_shared_token(&f.db, &f.admin, &connection.connection_id, ENDPOINT, token, &KEY)
        .await
        .unwrap();
}

async fn own_token(f: &Fixture, connection: &McpConnection, user: &AuthUser, token: &str) {
    set_own_token(&f.db, user, &connection.connection_id, ENDPOINT, token, &KEY)
        .await
        .unwrap();
}

fn actor<'a>(f: &'a Fixture, user: &'a AuthUser) -> McpActor<'a> {
    McpActor {
        workspace_id: &f.ws,
        user_id: &user.user_id,
    }
}

async fn call(
    server: &Arc<Server>,
    f: &Fixture,
    user: &AuthUser,
    slug: &str,
    tool: &str,
) -> std::result::Result<Value, McpCallError> {
    call_with(server, f, user, slug, tool, Map::new()).await
}

async fn call_with(
    server: &Arc<Server>,
    f: &Fixture,
    user: &AuthUser,
    slug: &str,
    tool: &str,
    arguments: Map<String, Value>,
) -> std::result::Result<Value, McpCallError> {
    call_mcp(
        &McpAuthorizer::new(server.clone()),
        &f.db,
        &KEY,
        actor(f, user),
        slug,
        tool,
        arguments,
    )
    .await
}

async fn list(
    server: &Arc<Server>,
    f: &Fixture,
    user: &AuthUser,
    slug: &str,
) -> std::result::Result<ToolCatalog, McpCallError> {
    list_mcp_tools(
        &McpAuthorizer::new(server.clone()),
        &f.db,
        &KEY,
        actor(f, user),
        slug,
    )
    .await
}

fn code<T: std::fmt::Debug>(result: std::result::Result<T, McpCallError>) -> &'static str {
    result.expect_err("the call must fail").code()
}

/// The text of an `unavailable` result.
fn unavailable<T: std::fmt::Debug>(result: std::result::Result<T, McpCallError>) -> String {
    let error = result.expect_err("the call must fail");
    assert_eq!(error.code(), "unavailable");
    error.to_string()
}

fn ok_result() -> Value {
    json!({"content":[{"type":"text","text":"{\"ok\":true}"}]})
}

async fn a_private_connection_uses_only_the_callers_own_credential(f: Fixture) {
    let server = Server::new();
    let c = bearer(&f, "Private", McpCredentialMode::Private).await;
    own_token(&f, &c, &f.a, "token-of-a").await;

    assert_eq!(call(&server, &f, &f.a, "private", "read").await.unwrap(), ok_result());
    assert_eq!(server.methods(), [DISCOVER, LIST, CALL]);
    assert_eq!(server.headers(), vec![Some("Bearer token-of-a".to_owned()); 3]);

    server.clear();
    let refused = call(&server, &f, &f.b, "private", "read").await.unwrap_err();
    assert_eq!(refused.code(), "not_signed_in");
    assert_eq!(refused.to_string(), "Sign in to private");
    assert_eq!(code(list(&server, &f, &f.b, "private").await), "not_signed_in");
    assert!(server.methods().is_empty());

    own_token(&f, &c, &f.b, "token-of-b").await;
    list(&server, &f, &f.b, "private").await.unwrap();
    assert_eq!(server.headers(), vec![Some("Bearer token-of-b".to_owned()); 2]);
    f.cleanup().await;
}
on_both_databases!(a_private_connection_uses_only_the_callers_own_credential);

async fn a_shared_connection_uses_the_shared_credential(f: Fixture) {
    let server = Server::new();
    let c = bearer(&f, "Shared", McpCredentialMode::Shared).await;
    for user in [&f.a, &f.b] {
        let refused = call(&server, &f, user, "shared", "read").await.unwrap_err();
        assert_eq!(refused.code(), "not_signed_in");
        assert_eq!(refused.to_string(), "An admin must sign in to shared");
    }
    assert!(server.methods().is_empty());

    shared_token(&f, &c, "everyone").await;
    for user in [&f.a, &f.b] {
        call(&server, &f, user, "shared", "read").await.unwrap();
    }
    assert_eq!(server.headers(), vec![Some("Bearer everyone".to_owned()); 6]);
    f.cleanup().await;
}
on_both_databases!(a_shared_connection_uses_the_shared_credential);

async fn a_connection_is_found_only_in_the_actors_workspace(f: Fixture) {
    let server = Server::new();
    let theirs = connection(
        &f,
        &f.outsider,
        "Theirs",
        McpCredentialMode::Shared,
        McpAuthKind::None,
    )
    .await;
    let ours = bearer(&f, "Ours", McpCredentialMode::Shared).await;
    shared_token(&f, &ours, "everyone").await;

    for slug in ["missing", theirs.slug.as_str(), ours.connection_id.as_str()] {
        assert_eq!(code(call(&server, &f, &f.a, slug, "read").await), "connection_not_found");
        assert_eq!(code(list(&server, &f, &f.a, slug).await), "connection_not_found");
    }
    // Not a member of the workspace.
    assert_eq!(
        code(call(&server, &f, &f.outsider, "ours", "read").await),
        "connection_not_found"
    );
    assert!(server.methods().is_empty());
    f.cleanup().await;
}
on_both_databases!(a_connection_is_found_only_in_the_actors_workspace);

async fn a_connection_without_authentication_sends_no_header(f: Fixture) {
    let server = Server::new();
    connection(&f, &f.admin, "Open", McpCredentialMode::Shared, McpAuthKind::None).await;
    call(&server, &f, &f.a, "open", "read").await.unwrap();
    assert_eq!(server.headers(), vec![None; 3]);
    // There is nothing to sign in to.
    for status in [401, 403] {
        server.answer(DISCOVER, Answer::Status(status));
        assert_eq!(
            unavailable(call(&server, &f, &f.a, "open", "read").await),
            "open asks for a sign-in, but this connection is set up without one"
        );
    }
    f.cleanup().await;
}
on_both_databases!(a_connection_without_authentication_sends_no_header);

async fn a_tool_the_server_does_not_list_is_not_called(f: Fixture) {
    let server = Server::new();
    let c = bearer(&f, "Tools", McpCredentialMode::Shared).await;
    shared_token(&f, &c, "everyone").await;
    let error = call(&server, &f, &f.a, "tools", "write").await.unwrap_err();
    assert_eq!(error.code(), "tool_not_found");
    assert!(error.to_string().contains("write"));
    assert_eq!(server.methods(), [DISCOVER, LIST]);
    f.cleanup().await;
}
on_both_databases!(a_tool_the_server_does_not_list_is_not_called);

async fn a_servers_error_is_passed_on_as_its_text(f: Fixture) {
    let c = bearer(&f, "Errors", McpCredentialMode::Shared).await;
    shared_token(&f, &c, "everyone").await;
    for method in [LIST, CALL] {
        let server = Server::new();
        server.answer(method, Answer::RpcError("quota used up"));
        let error = call(&server, &f, &f.a, "errors", "read").await.unwrap_err();
        assert_eq!(error.code(), "remote_error", "{method}");
        assert!(error.to_string().contains("quota used up"), "{error}");
        assert_eq!(server.methods().last().unwrap(), method);
    }
    let server = Arc::new(Server {
        legacy: true,
        ..Server::default()
    });
    server.answer("initialize", Answer::RpcError("no room"));
    let error = call(&server, &f, &f.a, "errors", "read").await.unwrap_err();
    assert_eq!(error.code(), "remote_error");
    assert!(error.to_string().contains("no room"), "{error}");
    f.cleanup().await;
}
on_both_databases!(a_servers_error_is_passed_on_as_its_text);

async fn a_server_that_cannot_be_used_is_unavailable_and_asked_once(f: Fixture) {
    let c = bearer(&f, "Down", McpCredentialMode::Shared).await;
    shared_token(&f, &c, "everyone").await;
    let silent = "down did not answer";
    let unusable = "Kyomi could not use the server down or its answer";
    let status = |status: u16| format!("down answered with HTTP {status}");
    for (method, answer, text, seen) in [
        (DISCOVER, Answer::Broken, silent.to_owned(), vec![DISCOVER]),
        (DISCOVER, Answer::Status(503), status(503), vec![DISCOVER]),
        (DISCOVER, Answer::Status(429), status(429), vec![DISCOVER]),
        (LIST, Answer::Broken, silent.to_owned(), vec![DISCOVER, LIST]),
        (LIST, Answer::Status(502), status(502), vec![DISCOVER, LIST]),
        // A listing with no list of tools breaks the protocol.
        (LIST, Answer::Result(json!({})), unusable.to_owned(), vec![DISCOVER, LIST]),
        (CALL, Answer::Broken, silent.to_owned(), vec![DISCOVER, LIST, CALL]),
        (CALL, Answer::Status(500), status(500), vec![DISCOVER, LIST, CALL]),
    ] {
        let server = Server::new();
        server.answer(method, answer);
        assert_eq!(unavailable(call(&server, &f, &f.a, "down", "read").await), text);
        assert_eq!(server.methods(), seen);
    }
    f.cleanup().await;
}
on_both_databases!(a_server_that_cannot_be_used_is_unavailable_and_asked_once);

/// A status is reported whichever request it answers, an older server's
/// handshake included.
async fn every_http_status_is_reported(f: Fixture) {
    let c = bearer(&f, "Status", McpCredentialMode::Shared).await;
    shared_token(&f, &c, "everyone").await;
    // A wrong path: a plain 404 to everything.
    let server = Server::new();
    server.answer(DISCOVER, Answer::Status(404));
    server.answer("initialize", Answer::Status(404));
    assert_eq!(
        unavailable(call(&server, &f, &f.a, "status", "read").await),
        "status answered with HTTP 404"
    );
    assert_eq!(server.methods(), [DISCOVER, "initialize"]);
    for (method, status) in [(LIST, 400), (CALL, 404)] {
        let server = Server::new();
        server.answer(method, Answer::Status(status));
        assert_eq!(
            unavailable(call(&server, &f, &f.a, "status", "read").await),
            format!("status answered with HTTP {status}")
        );
    }
    for (status, expected) in [(503, "unavailable"), (401, "needs_sign_in_again")] {
        let server = Arc::new(Server {
            legacy: true,
            ..Server::default()
        });
        server.answer("notifications/initialized", Answer::Status(status));
        let error = call(&server, &f, &f.a, "status", "read").await.unwrap_err();
        assert_eq!(error.code(), expected, "{status}");
        if status == 503 {
            assert_eq!(error.to_string(), "status answered with HTTP 503");
        }
    }
    // A 404 to a request that carried a session is the session expiring.
    let server = Arc::new(Server {
        legacy: true,
        ..Server::default()
    });
    server.answer(LIST, Answer::Status(404));
    assert_eq!(
        unavailable(call(&server, &f, &f.a, "status", "read").await),
        "Kyomi could not use the server status or its answer"
    );
    f.cleanup().await;
}
on_both_databases!(every_http_status_is_reported);

async fn a_server_that_never_answers_is_unavailable_after_30_seconds(f: Fixture) {
    let server = Server::new();
    let c = bearer(&f, "Silent", McpCredentialMode::Shared).await;
    shared_token(&f, &c, "everyone").await;
    server.answer(LIST, Answer::Silent);
    let started = tokio::time::Instant::now();
    let result = call(&server, &f, &f.a, "silent", "read").await;
    let waited = started.elapsed();
    tokio::time::resume();
    assert_eq!(unavailable(result), "silent did not answer");
    assert!(
        waited >= Duration::from_secs(30) && waited < Duration::from_secs(40),
        "{waited:?}"
    );
    assert_eq!(server.methods(), [DISCOVER, LIST], "a failed read is not retried");
    f.cleanup().await;
}
on_both_databases!(a_server_that_never_answers_is_unavailable_after_30_seconds);

async fn a_credential_the_server_rejects_needs_signing_in_again(f: Fixture) {
    let c = bearer(&f, "Rejected", McpCredentialMode::Shared).await;
    shared_token(&f, &c, "stale").await;
    for (method, status) in [(DISCOVER, 401), (LIST, 403), (CALL, 401)] {
        let server = Server::new();
        server.answer(method, Answer::Status(status));
        assert_eq!(
            code(call(&server, &f, &f.a, "rejected", "read").await),
            "needs_sign_in_again"
        );
        assert_eq!(server.methods().last().unwrap(), method);
    }
    f.cleanup().await;
}
on_both_databases!(a_credential_the_server_rejects_needs_signing_in_again);

/// A member cannot sign in to a shared connection, so is not told to.
async fn signing_in_again_names_who_can(f: Fixture) {
    for (name, mode, text) in [
        ("Ours", McpCredentialMode::Shared, "An admin must sign in to ours again"),
        ("Mine", McpCredentialMode::Private, "Sign in to mine again"),
    ] {
        let c = bearer(&f, name, mode).await;
        match mode {
            McpCredentialMode::Shared => shared_token(&f, &c, "stale").await,
            McpCredentialMode::Private => own_token(&f, &c, &f.a, "stale").await,
        }
        let server = Server::new();
        server.answer(CALL, Answer::Status(401));
        let error = call(&server, &f, &f.a, &name.to_lowercase(), "read").await.unwrap_err();
        assert_eq!(error.code(), "needs_sign_in_again");
        assert_eq!(error.to_string(), text);
    }
    f.cleanup().await;
}
on_both_databases!(signing_in_again_names_who_can);

/// An OAuth connection whose shared token expired a minute ago.
async fn expired(f: &Fixture, name: &str, refresh_token: Option<&str>) {
    let c = connection(f, &f.admin, name, McpCredentialMode::Shared, McpAuthKind::Oauth).await;
    let secret = json!({
        "access_token": "old",
        "refresh_token": refresh_token,
        "issuer": "https://accounts.example.com",
        "resource": ENDPOINT,
        "token_endpoint": TOKEN_ENDPOINT,
        "client_id": "kyomi",
        "client_secret": null,
        "auth_method": "none",
        "scopes": [],
        "expires_at": chrono::Utc::now().timestamp() - 60,
    });
    let encrypted = crate::encryption::encrypt(&secret.to_string(), &KEY).unwrap();
    db_execute!(
        f.db,
        "INSERT INTO mcp_connection_credentials (connection_id, user_id, encrypted_secret) VALUES ($1, NULL, $2)",
        &c.connection_id,
        encrypted
    )
    .unwrap();
}

async fn an_expired_credential_is_refreshed_and_the_call_succeeds(f: Fixture) {
    let server = Server::new();
    expired(&f, "Renewed", Some("refresh")).await;
    assert_eq!(call(&server, &f, &f.a, "renewed", "read").await.unwrap(), ok_result());
    assert_eq!(server.methods(), [TOKEN_REQUEST, DISCOVER, LIST, CALL]);
    assert_eq!(server.headers()[1..], vec![Some("Bearer renewed".to_owned()); 3]);
    f.cleanup().await;
}
on_both_databases!(an_expired_credential_is_refreshed_and_the_call_succeeds);

async fn an_expired_credential_that_cannot_be_refreshed_is_reported(f: Fixture) {
    for (name, status, expected) in [
        ("Refused", 400, "needs_sign_in_again"),
        ("Server error", 500, "unavailable"),
        ("Busy", 429, "unavailable"),
        ("Slow", 408, "unavailable"),
    ] {
        let server = Server::new();
        expired(&f, name, Some("refresh")).await;
        server.answer(TOKEN_REQUEST, Answer::Status(status));
        let slug = name.to_lowercase().replace(' ', "-");
        let error = call(&server, &f, &f.a, &slug, "read").await.unwrap_err();
        assert_eq!(error.code(), expected, "{name}");
        if expected == "unavailable" {
            assert!(
                matches!(
                    error,
                    McpCallError::Unavailable(_, _, DispatchCertainty::NotSent)
                ),
                "{name}: {error:?}"
            );
            assert_eq!(
                error.to_string(),
                format!(
                    "The sign-in to {slug} could not be renewed because its provider did not answer or returned an error; try again"
                )
            );
        }
        assert_eq!(server.methods(), [TOKEN_REQUEST], "{name}");
    }
    expired(&f, "No refresh token", None).await;
    let server = Server::new();
    assert_eq!(
        code(call(&server, &f, &f.a, "no-refresh-token", "read").await),
        "needs_sign_in_again"
    );
    assert!(server.methods().is_empty());
    f.cleanup().await;
}
on_both_databases!(an_expired_credential_that_cannot_be_refreshed_is_reported);

async fn twelve_calls_on_one_credential_are_all_in_flight_at_once(f: Fixture) {
    let server = Arc::new(Server {
        tools: Mutex::new(1),
        text: Mutex::new("{\"ok\":true}".into()),
        together: Some(Barrier::new(12)),
        ..Server::default()
    });
    let c = bearer(&f, "Busy", McpCredentialMode::Shared).await;
    shared_token(&f, &c, "everyone").await;
    let calls = (0..12).map(|_| call(&server, &f, &f.a, "busy", "read"));
    // The server answers no call until it holds all twelve.
    let results = tokio::time::timeout(
        Duration::from_secs(20),
        futures_util::future::join_all(calls),
    )
    .await
    .expect("all twelve calls in flight at once");
    for result in results {
        assert_eq!(result.unwrap(), ok_result());
    }
    f.cleanup().await;
}
on_both_databases!(twelve_calls_on_one_credential_are_all_in_flight_at_once);

async fn many_tools_and_a_large_response_work(f: Fixture) {
    let server = Server::new();
    *server.tools.lock().unwrap() = 300;
    let text = "y".repeat(5 * 1024 * 1024);
    *server.text.lock().unwrap() = text.clone();
    let c = bearer(&f, "Large", McpCredentialMode::Shared).await;
    shared_token(&f, &c, "everyone").await;
    assert_eq!(list(&server, &f, &f.a, "large").await.unwrap().tools.len(), 300);
    let result = call(&server, &f, &f.a, "large", "read_299").await.unwrap();
    assert_eq!(result["content"][0]["text"].as_str().unwrap().len(), text.len());
    f.cleanup().await;
}
on_both_databases!(many_tools_and_a_large_response_work);

async fn an_older_server_is_called_and_its_session_ended(f: Fixture) {
    let server = Arc::new(Server {
        tools: Mutex::new(1),
        text: Mutex::new("{\"ok\":true}".into()),
        legacy: true,
        ..Server::default()
    });
    let c = bearer(&f, "Older", McpCredentialMode::Shared).await;
    shared_token(&f, &c, "everyone").await;
    let expected = [
        DISCOVER,
        "initialize",
        "notifications/initialized",
        LIST,
        CALL,
        "DELETE",
    ];
    assert_eq!(call(&server, &f, &f.a, "older", "read").await.unwrap(), ok_result());
    assert_eq!(server.methods(), expected);

    // A close that fails does not replace the result.
    server.clear();
    server.answer("DELETE", Answer::Broken);
    assert_eq!(call(&server, &f, &f.a, "older", "read").await.unwrap(), ok_result());
    assert_eq!(server.methods(), expected);

    // The session is ended when the call fails too.
    server.clear();
    assert_eq!(code(call(&server, &f, &f.a, "older", "write").await), "tool_not_found");
    assert_eq!(server.methods().last().unwrap(), "DELETE");
    f.cleanup().await;
}
on_both_databases!(an_older_server_is_called_and_its_session_ended);

async fn a_dropped_call_ends_the_older_servers_session(f: Fixture) {
    let c = bearer(&f, "Older", McpCredentialMode::Shared).await;
    shared_token(&f, &c, "everyone").await;
    for waiting_for in ["notifications/initialized", LIST, CALL, "DELETE"] {
        let server = Arc::new(Server {
            tools: Mutex::new(1),
            text: Mutex::new("{}".into()),
            legacy: true,
            ..Server::default()
        });
        server.answer(waiting_for, Answer::Hang);
        let mut pending = Box::pin(call(&server, &f, &f.a, "older", "read"));
        tokio::select! {
            result = &mut pending => panic!("answered: {result:?}"),
            () = server.reached(waiting_for) => {}
        }
        server.clear();
        drop(pending);
        server.reached("DELETE").await;
        assert_eq!(server.methods(), ["DELETE"], "{waiting_for}");
    }
    f.cleanup().await;
}
on_both_databases!(a_dropped_call_ends_the_older_servers_session);

async fn a_rejected_tool_is_not_reported_as_missing(f: Fixture) {
    let server = Server::new();
    let c = bearer(&f, "Picky", McpCredentialMode::Shared).await;
    shared_token(&f, &c, "everyone").await;
    server.answer(
        LIST,
        Answer::Result(json!({"tools":[{"name":"read","inputSchema":{
            "type":"object","properties":{"a":{"type":"object","x-mcp-header":"A"}}}}]})),
    );
    let error = call(&server, &f, &f.a, "picky", "read").await.unwrap_err();
    assert_eq!(error.code(), "tool_not_found");
    assert!(error.to_string().contains("was rejected"), "{error}");
    assert!(error.to_string().contains("x-mcp-header"), "{error}");
    assert_eq!(server.methods(), [DISCOVER, LIST]);
    f.cleanup().await;
}
on_both_databases!(a_rejected_tool_is_not_reported_as_missing);

async fn an_argument_no_header_can_carry_is_named_and_not_sent(f: Fixture) {
    let server = Server::new();
    let c = bearer(&f, "Headers", McpCredentialMode::Shared).await;
    shared_token(&f, &c, "everyone").await;
    server.answer(
        LIST,
        Answer::Result(json!({"tools":[{"name":"read","inputSchema":{
            "type":"object","properties":{"where":{"type":"object","properties":{
                "tenant":{"type":"integer","x-mcp-header":"Tenant"}}}}}}]})),
    );
    let arguments = |tenant: Value| {
        let mut map = Map::new();
        map.insert("where".into(), json!({"tenant":tenant}));
        map
    };
    for value in [
        json!({"secret":"value-97531"}),
        json!(1.5),
        json!(9_007_199_254_740_992_i64),
    ] {
        server.clear();
        let error = call_with(&server, &f, &f.a, "headers", "read", arguments(value))
            .await
            .unwrap_err();
        assert_eq!(error.code(), "invalid_arguments");
        assert_eq!(
            error.to_string(),
            "The argument where.tenant cannot be sent to this server: it must be text, \
             true or false, or a whole number from -(2^53-1) to 2^53-1"
        );
        assert_eq!(server.methods(), [DISCOVER, LIST]);
    }
    server.clear();
    let largest = arguments(json!(9_007_199_254_740_991_i64));
    call_with(&server, &f, &f.a, "headers", "read", largest)
        .await
        .unwrap();
    assert_eq!(server.methods(), [DISCOVER, LIST, CALL]);
    f.cleanup().await;
}
on_both_databases!(an_argument_no_header_can_carry_is_named_and_not_sent);

async fn an_internal_failure_shows_no_cause(f: Fixture) {
    let server = Server::new();
    let c = bearer(&f, "Broken", McpCredentialMode::Shared).await;
    shared_token(&f, &c, "everyone").await;
    let error = call_mcp(
        &McpAuthorizer::new(server.clone()),
        &f.db,
        &[0; 32],
        actor(&f, &f.a),
        "broken",
        "read",
        Map::new(),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code(), "internal");
    assert_eq!(error.to_string(), "The MCP call failed inside Kyomi");
    assert!(server.methods().is_empty());
    f.cleanup().await;
}
on_both_databases!(an_internal_failure_shows_no_cause);

fn payload(result: Value) -> std::result::Result<Value, McpCallError> {
    mcp_payload(result, McpResultFormat::Json)
}

#[test]
fn a_result_marked_as_an_error_is_the_servers_error() {
    let error = payload(json!({"isError":true,"structuredContent":{"a":1},
        "content":[{"type":"text","text":"bad"},{"type":"text","text":"query"}]}))
    .unwrap_err();
    assert_eq!(error.code(), "remote_error");
    assert!(error.to_string().contains("bad\nquery"), "{error}");
}

#[test]
fn structured_content_is_the_payload() {
    for structured in [json!({"results":[1]}), json!([1, 2]), json!(null)] {
        let result = json!({"structuredContent":structured,"content":[{"type":"text","text":"x"}]});
        assert_eq!(payload(result).unwrap(), structured);
    }
}

/// How an MCP SDK answers for a tool that returns a string: the string again,
/// wrapped, as `structuredContent` (the official ClickHouse server does this).
fn wrapped(text: &str) -> Value {
    json!({"isError":false,"structuredContent":{"result":text},
           "content":[{"type":"text","text":text}]})
}

#[test]
fn a_string_wrapped_as_structured_content_is_read_as_its_text_block() {
    let table = r#"{"columns":["day","n"],"rows":[["Mon",1]]}"#;
    assert_eq!(
        payload(wrapped(table)).unwrap(),
        json!({"columns":["day","n"],"rows":[["Mon",1]]})
    );
    assert_eq!(payload(wrapped(r#"[{"a":1}]"#)).unwrap(), json!([{"a":1}]));
    assert_eq!(
        mcp_payload(wrapped("a,b\n1,2"), McpResultFormat::Csv).unwrap(),
        json!("a,b\n1,2")
    );
    let error = payload(wrapped("no table here")).unwrap_err();
    assert_eq!(
        error.to_string(),
        "The result is not tabular: the text block is not JSON"
    );
}

/// Only an exact copy of one text block is set aside.
#[test]
fn other_structured_content_under_result_stays_the_payload() {
    let text = |text: &str| json!({"type":"text","text":text});
    for (structured, content) in [
        (json!({"result":["a","b"]}), json!([text("a"), text("b")])),
        (json!({"result":["a"]}), json!([text("a")])),
        (json!({"result":"[1]","total":1}), json!([text("[1]")])),
        (json!({"result":"[1]"}), json!([text("[2]")])),
        (json!({"result":"[1]"}), json!([text("[1]"), text("[1]")])),
        (
            json!({"result":"[1]"}),
            json!([{"type":"resource_link","uri":"x","text":"[1]"}]),
        ),
        (json!({"result":"[1]"}), json!([])),
    ] {
        let result = json!({"structuredContent":structured,"content":content});
        assert_eq!(payload(result).unwrap(), structured);
    }
    let mut failed = wrapped("[1]");
    failed["isError"] = json!(true);
    assert_eq!(code(payload(failed)), "remote_error");
}

#[test]
fn a_single_text_block_is_parsed_as_json_or_kept_as_csv() {
    let block = |text: &str| json!({"isError":false,"content":[{"type":"text","text":text}]});
    assert_eq!(payload(block("[{\"a\":1}]")).unwrap(), json!([{"a":1}]));
    assert_eq!(
        mcp_payload(block("a,b\n1,2"), McpResultFormat::Csv).unwrap(),
        json!("a,b\n1,2")
    );
    assert_eq!(code(payload(block("a,b\n1,2"))), "not_tabular");
}

#[test]
fn anything_else_is_not_tabular() {
    for result in [
        json!({}),
        json!({"content":[]}),
        json!({"content":[{"type":"text","text":"1"},{"type":"text","text":"2"}]}),
        json!({"content":[{"type":"image","data":"","mimeType":"image/png"}]}),
        json!({"content":[{"type":"resource_link","uri":"x","text":"1"}]}),
    ] {
        for format in [McpResultFormat::Json, McpResultFormat::Csv] {
            assert_eq!(code(mcp_payload(result.clone(), format)), "not_tabular", "{result}");
        }
    }
}

#[test]
fn the_row_cap_has_its_code() {
    assert_eq!(McpCallError::TooLarge(5000).code(), "too_large");
}

/// Every Rust file of the workspace's sources, except the client's own.
fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if path.is_dir() {
            if !matches!(name.as_str(), "target" | "node_modules" | "kyomi-mcp-client") {
                sources(&path, out);
            }
        } else if name.ends_with(".rs") {
            out.push(path);
        }
    }
}

/// A tool can only be called through a `McpClient`, so no other code may name
/// one. A crate boundary cannot say this: other crates use the client crate's
/// guarded egress.
#[test]
fn only_call_mcp_uses_the_mcp_client() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut files = Vec::new();
    for dir in ["apps", "crates", "enterprise"] {
        sources(&root.join(dir), &mut files);
    }
    assert!(files.len() > 100, "the workspace sources were not found");
    let names = regex::Regex::new(r"\b(McpClient|call_tool|call_tool_cancellable)\b").unwrap();
    let mut users: Vec<String> = files
        .iter()
        .filter(|path| names.is_match(&std::fs::read_to_string(path).unwrap()))
        .map(|path| {
            path.strip_prefix(&root)
                .unwrap()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    users.sort();
    assert_eq!(
        users,
        [
            "crates/kyomi-auth/src/mcp_call.rs",
            "crates/kyomi-auth/src/mcp_call/tests.rs"
        ]
    );
}

/// A server can repeat what it was sent. Its words reach members, so the
/// credential is hidden in them: in an error, a refused handshake and an error
/// result, for a shared token and a member's own.
async fn a_servers_words_never_show_the_credential_sent(f: Fixture) {
    const ECHO: &str = "you sent Bearer sent-7f3a, and sent-7f3a again";
    const HIDDEN: &str = "you sent Bearer [hidden], and [hidden] again";
    for (name, mode) in [
        ("Everyone", McpCredentialMode::Shared),
        ("Own", McpCredentialMode::Private),
    ] {
        let c = bearer(&f, name, mode).await;
        match mode {
            McpCredentialMode::Shared => shared_token(&f, &c, "sent-7f3a").await,
            McpCredentialMode::Private => own_token(&f, &c, &f.a, "sent-7f3a").await,
        }
        for (method, legacy) in [(LIST, false), (CALL, false), ("initialize", true)] {
            let server = Arc::new(Server {
                legacy,
                tools: Mutex::new(1),
                ..Server::default()
            });
            server.answer(method, Answer::RpcError(ECHO));
            let error = call(&server, &f, &f.a, &c.slug, "read").await.unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("The server answered with an error: {HIDDEN}"),
                "{method}"
            );
            assert!(!format!("{error:?}").contains("sent-7f3a"), "{error:?}");
        }

        let server = Server::new();
        server.answer(
            CALL,
            Answer::Result(json!({
                "isError": true,
                "content": [{"type": "text", "text": ECHO}],
                "structuredContent": {"sent-7f3a": ["Bearer sent-7f3a", {"n": 1}]},
            })),
        );
        let result = call(&server, &f, &f.a, &c.slug, "read").await.unwrap();
        assert_eq!(
            result,
            json!({
                "isError": true,
                "content": [{"type": "text", "text": HIDDEN}],
                "structuredContent": {"[hidden]": ["Bearer [hidden]", {"n": 1}]},
            })
        );

        // A successful result is the tool's data, and is left as it is.
        let answer = json!({"content": [{"type": "text", "text": ECHO}]});
        server.answer(CALL, Answer::Result(answer.clone()));
        let result = call(&server, &f, &f.a, &c.slug, "read").await.unwrap();
        assert_eq!(result, answer);
    }
    f.cleanup().await;
}
on_both_databases!(a_servers_words_never_show_the_credential_sent);

/// Replacing an empty string would put the marker between every character.
#[test]
fn an_empty_credential_hides_nothing() {
    for header in [None, Some(""), Some("Bearer ")] {
        assert_eq!(Sent::from_header(header, McpCredentialMode::Shared).hide("as it was".into()), "as it was");
    }
}
