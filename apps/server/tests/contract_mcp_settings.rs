// SPDX-License-Identifier: AGPL-3.0-or-later
//! The server functions of Settings → MCP connections, called over HTTP on the
//! real server, on both databases. The MCP server and the sign-in provider are
//! fakes behind the HTTP transport.
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use kyomi_auth::mcp_connection_oauth::{OAuthService, OAuthSettings};
use kyomi_core::datasource_registry::Deployment;
use kyomi_mcp_client::{HttpRequest, HttpResponse, HttpTransport};
use kyomi_mcp_test::list_issues_tool;
use kyomi_mcp_test::McpWorld;
use kyomi_test_harness::{TestServer, setup_server_with_mcp};
use kyomi_types::mcp_connection::McpCredentialMode;
use kyomi_types::mcp_connection_oauth::{McpOAuthCallback, StartMcpOAuth};
use kyomi_ui::server_fns::mcp_connections::{McpCreated, McpSettingsConnection, McpTestOutcome};
use serde_json::{Value, json};

const ENDPOINT: &str = "https://mcp.example.com/mcp";
const ISSUER: &str = "https://provider.example.com";
/// Every secret a test stores starts with this.
const SENTINEL: &str = "kyo1036-secret";

struct Client {
    http: reqwest::Client,
    base: String,
    cookie: String,
    /// Every response body this client has received.
    seen: Arc<std::sync::Mutex<Vec<String>>>,
}

fn path(name: &str) -> String {
    let prefix = format!("/leptos-api/{name}");
    leptos::server_fn::axum::server_fn_paths()
        .map(|(path, _)| path.to_string())
        .find(|path| {
            path.strip_prefix(prefix.as_str())
                .is_some_and(|hash| hash.starts_with(|c: char| c.is_ascii_digit()))
        })
        .unwrap_or_else(|| panic!("no server function {name}"))
}

impl Client {
    async fn send(&self, request: reqwest::RequestBuilder) -> Result<Value, String> {
        let response = request
            .header("cookie", &self.cookie)
            .send()
            .await
            .expect("request");
        let ok = response.status().is_success();
        let headers = format!("{:?}", response.headers());
        let body = response.text().await.expect("body");
        self.seen.lock().unwrap().push(format!("{headers}\n{body}"));
        if ok {
            Ok(serde_json::from_str(&body).unwrap_or(Value::Null))
        } else {
            Err(body)
        }
    }

    /// A function whose arguments are form encoded.
    async fn form(&self, name: &str, fields: &[(&str, &str)]) -> Result<Value, String> {
        let url = format!("{}{}", self.base, path(name));
        self.send(self.http.post(url).form(fields)).await
    }

    /// A function whose arguments are JSON.
    async fn json(&self, name: &str, body: Value) -> Result<Value, String> {
        let url = format!("{}{}", self.base, path(name));
        self.send(self.http.post(url).json(&body)).await
    }

    async fn list(&self) -> Vec<McpSettingsConnection> {
        serde_json::from_value(self.form("list_mcp_connections", &[]).await.expect("list"))
            .expect("connections")
    }

    async fn create(&self, name: &str, auth_kind: &str, mode: &str) -> Result<McpCreated, String> {
        let input = json!({"input": {
            "name": name, "slug": null, "endpoint": ENDPOINT,
            "auth_kind": auth_kind, "credential_mode": mode,
        }});
        self.json("create_mcp_connection", input)
            .await
            .map(|value| serde_json::from_value(value).expect("created"))
    }

    async fn id(&self, slug: &str) -> String {
        self.list()
            .await
            .into_iter()
            .find(|connection| connection.slug == slug)
            .expect("listed connection")
            .connection_id
    }

    async fn signed_in(&self, slug: &str) -> bool {
        self.list()
            .await
            .into_iter()
            .find(|connection| connection.slug == slug)
            .expect("listed connection")
            .signed_in
    }

    async fn set_token(&self, id: &str, mode: &str, token: &str) -> Result<Value, String> {
        self.json(
            "set_mcp_token",
            json!({"connection_id": id, "endpoint": ENDPOINT, "mode": mode, "token": token}),
        )
        .await
    }

    async fn test(&self, slug: &str) -> McpTestOutcome {
        serde_json::from_value(
            self.form("test_mcp_connection", &[("slug", slug)])
                .await
                .expect("test"),
        )
        .expect("outcome")
    }
}

struct Setup {
    server: TestServer,
    admin: Client,
    a: Client,
    b: Client,
    world: McpWorld,
}

async fn setup(world: McpWorld) -> Setup {
    let server = setup_server_with_mcp(world.db.clone(), world.authorizer.clone(), &|config| {
        config.self_hosted = true;
    })
    .await;
    let seen = Arc::default();
    let secret = server.jwt_secret.clone().expect("jwt secret");
    let client = |user: &str| {
        let token = kyomi_auth::jwt::create_access_token_str(
            user,
            &secret,
            60,
            std::collections::HashMap::from([("workspace_id".to_string(), json!(world.ws))]),
        )
        .expect("token");
        Client {
            http: reqwest::Client::new(),
            base: server.base_url.clone(),
            cookie: format!(
                "{}={token}",
                kyomi_core::constants::get().cookies.access_token_name
            ),
            seen: Arc::clone(&seen),
        }
    };
    let (admin, a, b) = (
        client(&world.admin.user_id),
        client(&world.a.user_id),
        client(&world.b.user_id),
    );
    Setup {
        server,
        admin,
        a,
        b,
        world,
    }
}

macro_rules! on_both_databases {
    ($body:ident) => {
        mod $body {
            #[tokio::test]
            async fn sqlite() {
                let s = super::setup(super::McpWorld::sqlite().await).await;
                super::$body(&s).await;
                s.world.cleanup().await;
            }
            #[tokio::test]
            async fn postgres() {
                if let Some(world) = super::McpWorld::postgres(stringify!($body)).await {
                    let s = super::setup(world).await;
                    super::$body(&s).await;
                    s.world.cleanup().await;
                }
            }
        }
    };
}

async fn a_workspace_without_connections_lists_none(s: &Setup) {
    assert!(s.admin.list().await.is_empty());
    assert!(s.a.list().await.is_empty());
}
on_both_databases!(a_workspace_without_connections_lists_none);

async fn a_member_cannot_manage_connections(s: &Setup) {
    s.admin
        .create("Shared one", "bearer", "shared")
        .await
        .expect("create");
    let id = s.admin.id("shared-one").await;
    s.admin
        .set_token(&id, "shared", "kyo1036-secret-shared")
        .await
        .expect("shared token");

    let refused = s.a.create("Mine", "bearer", "private").await;
    assert!(refused.is_err(), "{refused:?}");

    let loaded = json!({"endpoint": ENDPOINT, "auth_kind": "bearer", "credential_mode": "shared"});
    let edit = |name: &str, mode: &str| {
        json!({"connection_id": id, "input": {
            "name": name, "slug": null, "endpoint": ENDPOINT,
            "auth_kind": "bearer", "credential_mode": mode, "loaded": loaded,
        }})
    };
    // Renaming, and switching the mode.
    for body in [edit("Renamed", "shared"), edit("Shared one", "private")] {
        assert!(s.a.json("update_mcp_connection", body).await.is_err());
    }
    assert!(
        s.a.form("delete_mcp_connection", &[("connection_id", id.as_str())])
            .await
            .is_err()
    );
    assert!(s.a.set_token(&id, "shared", "kyo1036-secret-member").await.is_err());
    // Signing out touches only what is the caller's own.
    let _ =
        s.a.form("sign_out_mcp", &[("connection_id", id.as_str())])
            .await;

    let listed = s.admin.list().await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].name, "Shared one");
    assert_eq!(listed[0].credential_mode.as_str(), "shared");
    assert!(listed[0].signed_in);
}
on_both_databases!(a_member_cannot_manage_connections);

async fn a_member_signs_only_themselves_in_and_out_of_a_private_connection(s: &Setup) {
    s.admin
        .create("Own", "bearer", "private")
        .await
        .expect("create");
    let id = s.admin.id("own").await;

    assert_eq!(
        s.a.test("own").await,
        McpTestOutcome::Failed("Sign in to own".into())
    );
    s.a.set_token(&id, "private", "kyo1036-secret-a").await.expect("a");
    assert!(s.a.signed_in("own").await);
    assert!(!s.b.signed_in("own").await);
    assert_eq!(s.a.test("own").await, McpTestOutcome::Tools(1));
    assert_eq!(
        s.b.test("own").await,
        McpTestOutcome::Failed("Sign in to own".into())
    );
    // Each call carried the tester's own credential.
    let sent: Vec<_> = s
        .world
        .server
        .seen()
        .into_iter()
        .filter_map(|request| request.authorization)
        .collect();
    assert!(
        !sent.is_empty()
            && sent
                .iter()
                .all(|header| header == "Bearer kyo1036-secret-a")
    );

    s.b.set_token(&id, "private", "kyo1036-secret-b").await.expect("b");
    s.b.form("sign_out_mcp", &[("connection_id", id.as_str())])
        .await
        .expect("sign out");
    assert!(!s.b.signed_in("own").await);
    assert!(
        s.a.signed_in("own").await,
        "a's sign-in is not b's to remove"
    );
}
on_both_databases!(a_member_signs_only_themselves_in_and_out_of_a_private_connection);

async fn test_says_who_can_sign_in_to_a_shared_connection(s: &Setup) {
    s.admin
        .create("Team", "bearer", "shared")
        .await
        .expect("create");
    assert_eq!(
        s.a.test("team").await,
        McpTestOutcome::Failed("An admin must sign in to team".into())
    );
    let id = s.admin.id("team").await;
    s.admin
        .set_token(&id, "shared", "kyo1036-secret-team")
        .await
        .expect("token");
    assert_eq!(s.a.test("team").await, McpTestOutcome::Tools(1));
    // A tool an agent cannot call is not counted.
    s.world.server.set_tools(vec![
        list_issues_tool(),
        json!({"name": "broken", "inputSchema": {
            "type": "object",
            "properties": {"a": {"type": "object", "x-mcp-header": "A"}},
        }}),
    ]);
    assert_eq!(s.a.test("team").await, McpTestOutcome::Tools(1));
}
on_both_databases!(test_says_who_can_sign_in_to_a_shared_connection);

/// A token is stored as what the person was shown: their own, or everyone's.
async fn a_token_for_the_other_mode_is_refused(s: &Setup) {
    s.admin
        .create("Team", "bearer", "shared")
        .await
        .expect("create");
    let id = s.admin.id("team").await;
    // An admin who was shown "your own token" must not set everyone's.
    let refused = s
        .admin
        .set_token(&id, "private", "kyo1036-secret-mine")
        .await
        .expect_err("shown another mode");
    assert!(refused.contains("shared"), "{refused}");
    assert!(!s.admin.signed_in("team").await);
    assert!(!s.a.signed_in("team").await);
}
on_both_databases!(a_token_for_the_other_mode_is_refused);

/// A server that repeats what it was sent must not show the credential on the
/// page.
async fn test_never_shows_the_credential_sent(s: &Setup) {
    s.admin
        .create("Team", "bearer", "shared")
        .await
        .expect("team");
    s.admin
        .create("Signed", "oauth", "private")
        .await
        .expect("signed");
    let team = s.admin.id("team").await;
    s.admin
        .set_token(&team, "shared", "kyo1036-secret-team")
        .await
        .expect("token");
    let signed = s.admin.id("signed").await;
    sign_in_with_oauth(s, &signed).await;
    for (slug, token) in [
        ("team", "kyo1036-secret-team"),
        ("signed", "kyo1036-secret-access"),
    ] {
        s.world
            .server
            .set_error("tools/list", &format!("you sent Bearer {token}"));
        assert_eq!(
            s.a.test(slug).await,
            McpTestOutcome::Failed(
                "The server answered with an error: you sent Bearer [hidden]".into()
            ),
            "{slug}"
        );
    }
}
on_both_databases!(test_never_shows_the_credential_sent);

/// The provider a private OAuth sign-in is completed against.
struct Provider;

#[async_trait::async_trait]
impl HttpTransport for Provider {
    async fn execute(&self, request: HttpRequest) -> Result<HttpResponse, kyomi_mcp_client::Error> {
        let url = url::Url::parse(&request.url).expect("url");
        let (status, body, challenge) = match url.path() {
            "/mcp" => (
                401,
                json!({}),
                Some("Bearer resource_metadata=\"https://mcp.example.com/metadata\"".to_string()),
            ),
            "/metadata" => (
                200,
                json!({"resource": ENDPOINT, "authorization_servers": [ISSUER]}),
                None,
            ),
            "/.well-known/oauth-authorization-server" => (
                200,
                json!({
                    "issuer": ISSUER,
                    "authorization_endpoint": format!("{ISSUER}/authorize"),
                    "token_endpoint": format!("{ISSUER}/token"),
                    "registration_endpoint": format!("{ISSUER}/register"),
                    "response_types_supported": ["code"],
                    "code_challenge_methods_supported": ["S256"],
                    "token_endpoint_auth_methods_supported": ["none"],
                    "authorization_response_iss_parameter_supported": true,
                }),
                None,
            ),
            "/register" => (
                201,
                json!({"client_id": "client", "token_endpoint_auth_method": "none"}),
                None,
            ),
            "/token" => (
                200,
                json!({
                    "access_token": "kyo1036-secret-access",
                    "refresh_token": "kyo1036-secret-refresh",
                    "token_type": "Bearer",
                    "expires_in": 3600,
                }),
                None,
            ),
            _ => (404, json!({}), None),
        };
        Ok(HttpResponse {
            status,
            content_type: "application/json".into(),
            session_id: None,
            body: serde_json::to_vec(&body).expect("JSON"),
            www_authenticate: challenge,
            retry_after: None,
        })
    }
}

async fn sign_in_with_oauth(s: &Setup, connection_id: &str) {
    let service = OAuthService::new(
        Arc::new(Provider),
        OAuthSettings::new("http://localhost:5173", Deployment::SelfHosted).expect("settings"),
    );
    let key = s.server.encryption_key.clone().expect("key");
    let started = service
        .start(
            &s.world.db,
            &s.world.a,
            connection_id,
            StartMcpOAuth {
                resource: ENDPOINT.into(),
                issuer: ISSUER.into(),
                scopes: Vec::new(),
                credential_mode: McpCredentialMode::Private,
                consent: true,
                return_to: "/settings/mcp".into(),
            },
            &key,
        )
        .await
        .expect("start");
    let state = url::Url::parse(&started.authorization_url)
        .expect("authorization url")
        .query_pairs()
        .find(|(name, _)| name == "state")
        .expect("state")
        .1
        .into_owned();
    service
        .callback(
            &s.world.db,
            &s.world.a,
            McpOAuthCallback {
                state,
                code: Some("code".into()),
                iss: Some(ISSUER.into()),
                error: None,
            },
            &key,
        )
        .await
        .expect("callback");
}

/// Every server function's response, with every kind of stored secret behind it.
async fn no_response_carries_a_secret(s: &Setup) {
    s.admin
        .create("Team", "bearer", "shared")
        .await
        .expect("team");
    s.admin
        .create("Own", "bearer", "private")
        .await
        .expect("own");
    s.admin
        .create("Signed", "oauth", "private")
        .await
        .expect("signed");
    let team = s.admin.id("team").await;
    let own = s.admin.id("own").await;
    let signed = s.admin.id("signed").await;
    s.admin
        .set_token(&team, "shared", "kyo1036-secret-team")
        .await
        .expect("shared");
    s.a.set_token(&own, "private", "kyo1036-secret-own")
        .await
        .expect("own");
    // The one response that needs a provider is built by the same service and
    // sent as is, so scan what it serializes to.
    let discovered = OAuthService::new(
        Arc::new(Provider),
        OAuthSettings::new("http://localhost:5173", Deployment::SelfHosted).expect("settings"),
    )
    .discover(&s.world.db, &s.world.a, &signed)
    .await
    .expect("discover");
    s.a.seen
        .lock()
        .unwrap()
        .push(serde_json::to_string(&discovered).expect("serializes"));
    sign_in_with_oauth(s, &signed).await;
    assert!(s.a.signed_in("signed").await);

    for client in [&s.admin, &s.a] {
        client.list().await;
        for slug in ["team", "own", "signed"] {
            client.test(slug).await;
        }
    }
    for (id, name, mode) in [(&team, "Team", "shared"), (&own, "Own", "private")] {
        let body = json!({"connection_id": id, "input": {
            "name": name, "slug": null, "endpoint": ENDPOINT,
            "auth_kind": "bearer", "credential_mode": mode,
            "loaded": {"endpoint": ENDPOINT, "auth_kind": "bearer", "credential_mode": mode},
        }});
        s.admin
            .json("update_mcp_connection", body)
            .await
            .expect("update");
    }
    // A refusal is a response too.
    assert!(
        s.a.set_token(&team, "shared", "kyo1036-secret-refused")
            .await
            .is_err()
    );
    s.a.form("sign_out_mcp", &[("connection_id", own.as_str())])
        .await
        .expect("sign out");
    s.admin
        .form("delete_mcp_connection", &[("connection_id", team.as_str())])
        .await
        .expect("delete");

    let seen = s.admin.seen.lock().unwrap().clone();
    assert!(seen.len() > 20);
    for response in seen {
        let lower = response.to_lowercase();
        for forbidden in [
            SENTINEL,
            "bearer kyo",
            "authorization:",
            "access_token",
            "refresh_token",
        ] {
            assert!(!lower.contains(forbidden), "{forbidden}: {response}");
        }
    }
}
on_both_databases!(no_response_carries_a_secret);

/// The words a person acts on reach the browser.
async fn errors_say_what_to_change(s: &Setup) {
    s.admin
        .create("Tracker", "none", "shared")
        .await
        .expect("create");
    let duplicate = s
        .admin
        .create("TRACKER!", "none", "shared")
        .await
        .expect_err("same slug");
    assert!(duplicate.contains("Choose a different name"), "{duplicate}");
    let unreadable = s
        .admin
        .create("日本", "none", "shared")
        .await
        .expect_err("no slug");
    assert!(
        unreadable.contains("at least one letter from a to z"),
        "{unreadable}"
    );
}
on_both_databases!(errors_say_what_to_change);

/// The MCP tools come and go with a workspace's first and last connection, so
/// connected `/mcp` clients are told then.
async fn connected_clients_are_told_when_the_tools_change(s: &Setup) {
    let response = s
        .admin
        .http
        .get(format!("{}/mcp", s.server.base_url))
        .header("cookie", &s.admin.cookie)
        .header("accept", "text/event-stream")
        .header("mcp-session-id", "not-yet-known")
        .send()
        .await
        .expect("open stream");
    assert!(response.status().is_success(), "{}", response.status());
    let mut stream = response.bytes_stream();
    let mut next = async |wait: u64| {
        tokio::time::timeout(Duration::from_secs(wait), stream.next())
            .await
            .ok()
            .flatten()
            .map(|chunk| String::from_utf8_lossy(&chunk.expect("chunk")).into_owned())
    };

    assert!(
        s.admin
            .create("First", "none", "shared")
            .await
            .expect("first")
            .first_in_workspace
    );
    let told = next(10).await.expect("told of the first connection");
    assert!(told.contains("tools/list_changed"), "{told}");

    assert!(
        !s.admin
            .create("Second", "none", "shared")
            .await
            .expect("second")
            .first_in_workspace
    );
    let first = s.admin.id("first").await;
    s.admin
        .form(
            "delete_mcp_connection",
            &[("connection_id", first.as_str())],
        )
        .await
        .expect("delete");
    assert_eq!(next(1).await, None, "the tools are still there");

    let second = s.admin.id("second").await;
    s.admin
        .form(
            "delete_mcp_connection",
            &[("connection_id", second.as_str())],
        )
        .await
        .expect("delete last");
    let told = next(10).await.expect("told of the last connection going");
    assert!(told.contains("tools/list_changed"), "{told}");
}
on_both_databases!(connected_clients_are_told_when_the_tools_change);
