// SPDX-License-Identifier: AGPL-3.0-or-later
//! Which revision `McpClient::connect` speaks, by the server's answer to
//! `server/discover`, and exactly which requests the server sees. The legacy
//! answers are the ones Trakkt's `/mcp` route gives (`2025-03-26`).
use async_trait::async_trait;
use kyomi_mcp_client::*;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

const DISCOVER: &str = "server/discover";
const INITIALIZE: &str = "initialize";
const INITIALIZED: &str = "notifications/initialized";

fn json_response(status: u16, body: &Value) -> HttpResponse {
    HttpResponse {
        status,
        content_type: "application/json".into(),
        session_id: None,
        body: serde_json::to_vec(body).unwrap(),
        www_authenticate: None,
        retry_after: None,
    }
}
fn plain(status: u16, content_type: &str, body: &str) -> HttpResponse {
    HttpResponse {
        content_type: content_type.into(),
        body: body.into(),
        ..json_response(status, &json!(null))
    }
}
fn rpc_error(status: u16, id: Value, code: i64, data: Value) -> HttpResponse {
    json_response(
        status,
        &json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":"no","data":data}}),
    )
}
/// Answers `server/discover` with `discover` and everything else as a legacy
/// server does.
struct Server {
    discover: Mutex<Option<Result<HttpResponse, Error>>>,
    initialize: Value,
    seen: Mutex<Vec<String>>,
}
#[async_trait]
impl HttpTransport for Server {
    async fn execute(&self, request: HttpRequest) -> Result<HttpResponse, Error> {
        if request.method == reqwest::Method::DELETE {
            self.seen.lock().unwrap().push("DELETE".into());
            return Ok(plain(204, "", ""));
        }
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let method = body["method"].as_str().unwrap().to_owned();
        self.seen.lock().unwrap().push(method.clone());
        Ok(match method.as_str() {
            DISCOVER => return self.discover.lock().unwrap().take().expect("one discover"),
            INITIALIZE => HttpResponse {
                session_id: Some("session".into()),
                ..json_response(
                    200,
                    &json!({"jsonrpc":"2.0","id":body["id"],"result":self.initialize}),
                )
            },
            INITIALIZED => plain(202, "", ""),
            "tools/list" => json_response(
                200,
                &json!({"jsonrpc":"2.0","id":body["id"],"result":{"tools":[]}}),
            ),
            other => panic!("unexpected {other}"),
        })
    }
}
fn server(discover: Result<HttpResponse, Error>, initialize: Value) -> Arc<Server> {
    Arc::new(Server {
        discover: Mutex::new(Some(discover)),
        initialize,
        seen: Mutex::new(Vec::new()),
    })
}
fn legacy_initialize() -> Value {
    json!({"protocolVersion":"2025-03-26","serverInfo":{"name":"trakkt","version":"1"},
        "capabilities":{"tools":{"listChanged":true}}})
}
async fn connect(server: &Arc<Server>) -> Result<Result<McpClient, String>, Error> {
    McpClient::connect(
        server.clone(),
        "https://mcp.example.com/mcp".into(),
        None,
        Limits::default(),
    )
    .await
}

#[tokio::test]
async fn a_modern_answer_needs_no_handshake() {
    let server = server(
        Ok(json_response(
            200,
            &json!({"jsonrpc":"2.0","id":1,"result":{"supportedVersions":["2026-07-28"]}}),
        )),
        legacy_initialize(),
    );
    let client = connect(&server).await.unwrap().unwrap();
    assert_eq!(client.revision(), Revision::Modern20260728);
    client.list_tools().await.unwrap();
    client.close().await.unwrap();
    assert_eq!(*server.seen.lock().unwrap(), [DISCOVER, "tools/list"]);
}

#[tokio::test]
async fn an_older_server_is_initialized() {
    let unsupported = json!({"supported":["2025-11-25","2025-03-26"]});
    let answers = [
        // Trakkt's answer: method not found, on HTTP 200.
        rpc_error(200, json!(1), -32601, Value::Null),
        rpc_error(200, json!(1), -32000, Value::Null),
        rpc_error(503, json!(1), -32601, Value::Null),
        rpc_error(400, Value::Null, -32600, Value::Null),
        rpc_error(400, json!(1), -32022, unsupported),
        plain(400, "text/plain", "Bad Request: not initialized"),
        plain(404, "text/html", "<html></html>"),
        plain(405, "", ""),
        plain(422, "application/json", r#"{"detail":"missing session"}"#),
    ];
    for answer in answers {
        let label = format!("{} {}", answer.status, String::from_utf8_lossy(&answer.body));
        let server = server(Ok(answer), legacy_initialize());
        let client = connect(&server).await.unwrap().unwrap();
        assert_eq!(client.revision(), Revision::Legacy20250326, "{label}");
        client.list_tools().await.unwrap();
        client.close().await.unwrap();
        assert_eq!(
            *server.seen.lock().unwrap(),
            [DISCOVER, INITIALIZE, INITIALIZED, "tools/list", "DELETE"],
            "{label}"
        );
    }
}

#[tokio::test]
async fn an_unusable_server_is_not_asked_twice() {
    let status = |status| (Ok(plain(status, "text/plain", "no")), ErrorKind::Http(status));
    let mut cases: Vec<(Result<HttpResponse, Error>, ErrorKind)> =
        [401, 403, 408, 429, 500, 502, 503].map(status).into();
    cases.extend([
        (Ok(rpc_error(400, json!(1), -32020, Value::Null)), ErrorKind::Protocol),
        (Ok(rpc_error(400, Value::Null, -32021, Value::Null)), ErrorKind::Protocol),
        (
            Ok(rpc_error(400, json!(1), -32022, json!({"supported":["2027-01-01"]}))),
            ErrorKind::UnsupportedRevision,
        ),
        (
            Ok(rpc_error(400, json!(1), -32022, json!({"supported":["2026-07-28","2025-03-26"]}))),
            ErrorKind::UnsupportedRevision,
        ),
        (Ok(plain(200, "text/html", "<html></html>")), ErrorKind::Protocol),
        (Err(Error::new(ErrorKind::Dns, DispatchCertainty::NotSent)), ErrorKind::Dns),
        (
            Err(Error::new(ErrorKind::Transport, DispatchCertainty::MayHaveBeenSent)),
            ErrorKind::Transport,
        ),
    ]);
    for (answer, kind) in cases {
        let server = server(answer, legacy_initialize());
        assert_eq!(connect(&server).await.err().unwrap().kind, kind);
        assert_eq!(*server.seen.lock().unwrap(), [DISCOVER], "{kind:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_silent_server_ends_at_the_deadline() {
    struct Silent(Mutex<usize>);
    #[async_trait]
    impl HttpTransport for Silent {
        async fn execute(&self, _: HttpRequest) -> Result<HttpResponse, Error> {
            *self.0.lock().unwrap() += 1;
            std::future::pending().await
        }
    }
    let silent = Arc::new(Silent(Mutex::new(0)));
    let started = tokio::time::Instant::now();
    let error = McpClient::connect(
        silent.clone(),
        "https://mcp.example.com/mcp".into(),
        None,
        Limits::default(),
    )
    .await
    .err()
    .unwrap();
    assert_eq!(error.kind, ErrorKind::Deadline);
    assert_eq!(started.elapsed(), std::time::Duration::from_secs(30));
    assert_eq!(*silent.0.lock().unwrap(), 1);
}

#[tokio::test]
async fn an_initialize_with_another_revision_is_refused_and_its_session_ended() {
    let server = server(
        Ok(plain(400, "text/plain", "no")),
        json!({"protocolVersion":"2025-06-18"}),
    );
    assert_eq!(
        connect(&server).await.err().unwrap().kind,
        ErrorKind::UnsupportedRevision
    );
    assert_eq!(*server.seen.lock().unwrap(), [DISCOVER, INITIALIZE, "DELETE"]);
}
