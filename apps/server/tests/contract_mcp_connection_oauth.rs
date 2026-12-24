// SPDX-License-Identifier: AGPL-3.0-or-later
//! Actual production route handlers + auth extractor on both databases, and the
//! desktop app's loopback flow on SQLite. No sockets, browser, UI bundle,
//! external provider or skipped Postgres coverage.
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use kyomi_auth::{
    jwt,
    mcp_connection_oauth::{McpAuthorizationError, McpAuthorizer, OAuthService, OAuthSettings},
    mcp_connection_service::create_connection,
    middleware::{AuthState, AuthUser, WorkspaceContext},
};
use kyomi_core::datasource_registry::Deployment;
use kyomi_core::enums::{SubscriptionStatus, SubscriptionTier, WorkspaceRole};
use kyomi_core::{Config, DbPool, db_execute};
use kyomi_mcp_client::{HttpRequest, HttpResponse, HttpTransport};
use kyomi_server::routes::mcp_connection_oauth::{OAuthRouteState, routes};
use kyomi_types::mcp_connection::{McpAuthKind, McpCredentialMode, NewMcpConnection};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use tower::ServiceExt;

const KEY: [u8; 32] = [43; 32];
const RESOURCE: &str = "https://resource.example.com/mcp";
const ISSUER: &str = "https://provider.example.com";
#[derive(Default)]
struct Provider {
    token_calls: AtomicUsize,
    /// Every request, so a refused start is seen to have done nothing.
    calls: AtomicUsize,
    refuse_token: std::sync::atomic::AtomicBool,
}
#[async_trait::async_trait]
impl HttpTransport for Provider {
    async fn execute(&self, request: HttpRequest) -> Result<HttpResponse, kyomi_mcp_client::Error> {
        assert!(
            request.authorization.is_none(),
            "Kyomi browser bearer must never reach the provider"
        );
        self.calls.fetch_add(1, Ordering::SeqCst);
        let path = url::Url::parse(&request.url).unwrap().path().to_owned();
        let (status,body,challenge)=match path.as_str() {
            "/mcp"=>(401,json!({}),Some("Bearer resource_metadata=\"https://resource.example.com/metadata\", scope=\"read\"".into())),
            "/metadata"=>(200,json!({"resource":RESOURCE,"authorization_servers":[ISSUER],"scopes_supported":["read"]}),None),
            "/.well-known/oauth-authorization-server"=>(200,json!({"issuer":ISSUER,"authorization_endpoint":"https://provider.example.com/authorize","token_endpoint":"https://provider.example.com/token","registration_endpoint":"https://provider.example.com/register","response_types_supported":["code"],"code_challenge_methods_supported":["S256"],"token_endpoint_auth_methods_supported":["none"],"authorization_response_iss_parameter_supported":true}),None),
            "/register"=>(201,json!({"client_id":"test-registered-client","token_endpoint_auth_method":"none"}),None),
            "/token" if self.refuse_token.load(Ordering::SeqCst) => (400,json!({"error":"invalid_grant","error_description":"provider-secret-words"}),None),
            "/token"=> { self.token_calls.fetch_add(1,Ordering::SeqCst);let form=url::form_urlencoded::parse(&request.body).collect::<HashMap<_,_>>();assert_eq!(form.get("resource").unwrap(),RESOURCE);assert!(!form.contains_key("access_token"));(200,json!({"access_token":"test-outgoing-secret","token_type":"Bearer","expires_in":3600,"scope":"read"}),None) },
            _=>(404,json!({}),None)
        };
        Ok(HttpResponse {
            status,
            content_type: "application/json".into(),
            session_id: None,
            body: serde_json::to_vec(&body).unwrap(),
            www_authenticate: challenge,
            retry_after: None,
        })
    }
}
fn request(
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Value,
    origin: Option<&str>,
) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json");
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    if let Some(origin) = origin {
        builder = builder.header("origin", origin);
    }
    builder
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap()
}
fn completion_request(body: &str, token: Option<&str>, origin: &str) -> Request<Body> {
    let mut builder = Request::builder()
        .method("POST")
        .uri("/api/v1/mcp-connections/oauth/callback/complete")
        .header("content-type", "application/x-www-form-urlencoded")
        .header("origin", origin);
    if let Some(token) = token {
        builder = builder.header(
            "cookie",
            format!(
                "{}={token}",
                kyomi_core::constants::get().cookies.access_token_name
            ),
        );
    }
    builder.body(Body::from(body.to_owned())).unwrap()
}
async fn json_body(response: axum::response::Response) -> Value {
    serde_json::from_slice(&to_bytes(response.into_body(), 65536).await.unwrap()).unwrap()
}
struct Members {
    workspace: String,
    admin: String,
    member: String,
}

async fn seed(pool: &DbPool, admin: &str, member: &str, workspace: &str) -> Members {
    let _ = kyomi_core::constants::load_with_fallback();
    for user in [admin, member] {
        db_execute!(
            pool,
            "INSERT INTO users (user_id,email) VALUES ($1,$2)",
            user,
            format!("{user}@example.com")
        )
        .unwrap();
    }
    db_execute!(
        pool,
        "INSERT INTO workspaces (workspace_id, name, owner_user_id) VALUES ($1, $2, $3)",
        workspace,
        workspace,
        admin
    )
    .unwrap();
    for (user, role) in [(admin, "workspace_admin"), (member, "workspace_user")] {
        db_execute!(
            pool,
            "INSERT INTO workspace_users (workspace_id, user_id, role, active) VALUES ($1, $2, $3, TRUE)",
            workspace,
            user,
            role
        )
        .unwrap();
    }
    Members {
        workspace: workspace.into(),
        admin: admin.into(),
        member: member.into(),
    }
}

async fn connection(
    pool: &DbPool,
    members: &Members,
    name: &str,
    mode: McpCredentialMode,
) -> String {
    let admin = AuthUser {
        user_id: members.admin.clone(),
        email: format!("{}@example.com", members.admin),
        name: None,
        roles: Vec::new(),
        active: true,
        verified: true,
        workspace: WorkspaceContext {
            workspace_id: Some(members.workspace.clone()),
            workspace_name: None,
            workspace_roles: vec![WorkspaceRole::WorkspaceAdmin],
            workspace_status: None,
            subscription_tier: SubscriptionTier::Free,
            subscription_status: SubscriptionStatus::Active,
            trial_ends_at: None,
            is_owner: true,
            billing_lapsed: false,
        },
        token_exp: None,
        token_jti: None,
    };
    create_connection(
        pool,
        &admin,
        Deployment::SelfHosted,
        NewMcpConnection {
            name: name.into(),
            slug: None,
            endpoint: RESOURCE.into(),
            auth_kind: McpAuthKind::Oauth,
            credential_mode: mode,
        },
    )
    .await
    .unwrap()
    .connection_id
}

/// The header `user` would send, or `None` without a stored credential.
async fn credential(pool: &DbPool, members: &Members, user: &str, id: &str) -> Option<String> {
    // The stored tokens are fresh, so nothing is asked of the provider.
    let authorizer = McpAuthorizer::production(Deployment::KyomiCloud).unwrap();
    match authorizer
        .authorization(pool, &members.workspace, user, id, &KEY)
        .await
    {
        Ok(authorization) => authorization.header,
        Err(McpAuthorizationError::NotSignedIn) => None,
        Err(error) => panic!("{error}"),
    }
}

fn router(auth: AuthState, provider: Arc<Provider>, origin: &str) -> axum::Router {
    let mut settings = OAuthSettings::new(origin, Deployment::SelfHosted).unwrap();
    if origin.starts_with("https://") {
        settings.client_metadata_url = Some(format!(
            "{origin}/api/v1/mcp-connections/oauth/client-metadata.json"
        ));
    }
    // Mount at the same prefix as production: OriginalUri/auth audience checks
    // see the outbound route, never the inbound /mcp bearer-token resource.
    axum::Router::new()
        .nest(
            "/api/v1/mcp-connections/oauth",
            routes::<()>(OAuthRouteState {
                auth,
                key: Arc::new(KEY),
                service: Some(Arc::new(OAuthService::new(provider, settings))),
            }),
        )
        .layer(axum::middleware::from_fn(
            kyomi_server::middleware::security_headers,
        ))
}

/// The sign-in window's first request, as the browser sends it from Kyomi.
fn connect_request(
    id: &str,
    mode: McpCredentialMode,
    token: Option<&str>,
    fetch_site: Option<&str>,
) -> Request<Body> {
    let consent = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs([("resource", RESOURCE), ("issuer", ISSUER), ("scope", "read"), ("mode", mode.as_str())])
        .finish();
    let mut builder = Request::builder()
        .method("GET")
        .uri(format!("/api/v1/mcp-connections/oauth/{id}/connect?{consent}"));
    if let Some(token) = token {
        builder = builder.header(
            "cookie",
            format!(
                "{}={token}",
                kyomi_core::constants::get().cookies.access_token_name
            ),
        );
    }
    if let Some(fetch_site) = fetch_site {
        builder = builder.header("sec-fetch-site", fetch_site);
    }
    builder.body(Body::empty()).unwrap()
}

fn state_of(redirect: &axum::response::Response) -> String {
    let location = redirect.headers()["location"].to_str().unwrap();
    assert!(location.starts_with("https://provider.example.com/authorize?"), "{location}");
    url::Url::parse(location)
        .unwrap()
        .query_pairs()
        .find(|(key, _)| key == "state")
        .unwrap()
        .1
        .into_owned()
}

/// A readable page in the sign-in window, never JSON, with `status`.
async fn readable_page(response: axum::response::Response, status: StatusCode) -> String {
    assert_eq!(response.status(), status);
    assert!(
        response.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/html")
    );
    let csp = response.headers()["content-security-policy"].to_str().unwrap();
    assert!(csp.contains("default-src 'none'") && csp.contains("style-src"), "{csp}");
    let html = String::from_utf8(to_bytes(response.into_body(), 65536).await.unwrap().to_vec())
        .unwrap();
    assert!(html.contains("Sign-in did not finish"), "{html}");
    assert!(!html.contains("<script"));
    html
}

fn completion_query(state: &str, code: &str, issuer: &str) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs([("state", state), ("code", code), ("iss", issuer)])
        .finish()
}

async fn matrix(pool: DbPool) {
    let suffix = uuid::Uuid::new_v4().simple();
    let members = seed(
        &pool,
        &format!("adm-{suffix}"),
        &format!("mem-{suffix}"),
        &format!("ws-{suffix}"),
    )
    .await;
    let config = Config::test_config();
    let auth = AuthState {
        jwt_secret: config.jwt_secret.clone(),
        db: pool.clone(),
        is_personal: false,
        self_hosted: true,
    };
    let token = |user: &str| {
        jwt::create_access_token_str(
            user,
            &config.jwt_secret,
            15,
            HashMap::from([("workspace_id".to_string(), json!(members.workspace))]),
        )
        .unwrap()
    };
    let admin_token = token(&members.admin);
    let member_token = token(&members.member);
    let origin = "https://kyomi.example.com";
    let provider = Arc::new(Provider::default());
    let app = router(auth, provider.clone(), origin);
    let metadata = app
        .clone()
        .oneshot(request(
            "GET",
            "/api/v1/mcp-connections/oauth/client-metadata.json",
            None,
            json!(null),
            None,
        ))
        .await
        .unwrap();
    assert_eq!(metadata.status(), StatusCode::OK);
    let metadata = json_body(metadata).await;
    assert_eq!(
        metadata["client_id"],
        "https://kyomi.example.com/api/v1/mcp-connections/oauth/client-metadata.json"
    );
    assert_eq!(
        metadata["redirect_uris"],
        json!(["https://kyomi.example.com/api/v1/mcp-connections/oauth/callback"])
    );
    assert_eq!(metadata["client_name"], "Kyomi");
    assert!(metadata.get("client_secret").is_none());
    let shared = connection(&pool, &members, "shared account", McpCredentialMode::Shared).await;
    let connect = |token: Option<&str>, fetch_site: Option<&str>| {
        app.clone().oneshot(connect_request(
            &shared,
            McpCredentialMode::Shared,
            token,
            fetch_site,
        ))
    };
    // Only a navigation from Kyomi's own pages starts anything.
    for fetch_site in [Some("cross-site"), Some("same-site"), Some("none"), None] {
        let response = connect(Some(&admin_token), fetch_site).await.unwrap();
        assert_eq!(response.headers()["cache-control"], "no-store");
        readable_page(response, StatusCode::FORBIDDEN).await;
    }
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    let unauth = connect(None, Some("same-origin")).await.unwrap();
    readable_page(unauth, StatusCode::UNAUTHORIZED).await;
    let not_manager = connect(Some(&member_token), Some("same-origin")).await.unwrap();
    readable_page(not_manager, StatusCode::FORBIDDEN).await;
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    // Consent for someone's own sign-in starts nothing on a shared connection.
    let stale = app
        .clone()
        .oneshot(connect_request(
            &shared,
            McpCredentialMode::Private,
            Some(&admin_token),
            Some("same-origin"),
        ))
        .await
        .unwrap();
    readable_page(stale, StatusCode::CONFLICT).await;
    // The routes this window replaced are gone.
    for (method, path) in [("POST", "start"), ("GET", "discover")] {
        let gone = app
            .clone()
            .oneshot(request(
                method,
                &format!("/api/v1/mcp-connections/oauth/{shared}/{path}"),
                Some(&admin_token),
                json!(null),
                Some(origin),
            ))
            .await
            .unwrap();
        assert_eq!(gone.status(), StatusCode::NOT_FOUND, "{path}");
    }
    let started = connect(Some(&admin_token), Some("same-origin")).await.unwrap();
    assert_eq!(started.status(), StatusCode::SEE_OTHER);
    assert_eq!(started.headers()["cache-control"], "no-store");
    assert_eq!(started.headers()["referrer-policy"], "strict-origin");
    let state = state_of(&started);
    let query = completion_query(&state, "test-provider-code", ISSUER);
    let callback = format!("/api/v1/mcp-connections/oauth/callback?{query}");
    let landing = app
        .clone()
        .oneshot(request("GET", &callback, None, json!(null), None))
        .await
        .unwrap();
    assert_eq!(landing.status(), StatusCode::OK);
    assert_eq!(landing.headers()["cache-control"], "no-store");
    // A browser sends `Origin: null` with a form POST from a `no-referrer` page,
    // which the completion route refuses. The page must keep its origin, and
    // still never send its query (the code and state) in a Referer.
    assert_eq!(landing.headers()["referrer-policy"], "strict-origin");
    let csp = landing.headers()["content-security-policy"]
        .to_str()
        .unwrap();
    assert!(csp.contains("form-action 'self'"));
    assert!(csp.contains("default-src 'none'"));
    let html =
        String::from_utf8(to_bytes(landing.into_body(), 65536).await.unwrap().to_vec()).unwrap();
    assert!(html.contains("/api/v1/mcp-connections/oauth/callback/complete"));
    assert!(html.contains("method=\"post\""));
    assert!(html.contains("<title>Complete MCP connection · Kyomi</title>"));
    assert!(html.contains("auth-brand-panel"));
    assert!(html.contains("<meta name=\"referrer\" content=\"strict-origin\">"));
    assert!(!html.contains("no-referrer"));
    assert!(html.contains("Complete connection"));
    assert!(html.contains("type=\"submit\""));
    assert!(!html.contains("data-ssr"));
    assert!(!html.contains("<script"));
    assert_eq!(provider.token_calls.load(Ordering::SeqCst), 0);
    let escaped_query = completion_query(&state, "\"><script>alert(1)</script>", ISSUER);
    let escaped = app
        .clone()
        .oneshot(request(
            "GET",
            &format!("/api/v1/mcp-connections/oauth/callback?{escaped_query}"),
            None,
            json!(null),
            None,
        ))
        .await
        .unwrap();
    assert_eq!(escaped.status(), StatusCode::OK);
    let escaped =
        String::from_utf8(to_bytes(escaped.into_body(), 65536).await.unwrap().to_vec()).unwrap();
    assert!(!escaped.contains("<script>"));
    assert!(escaped.contains("&lt;script&gt;"));
    let complete = |query: String, token: Option<String>, origin: &str| {
        app.clone()
            .oneshot(completion_request(&query, token.as_deref(), origin))
    };
    let unauth = complete(query.clone(), None, origin).await.unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);
    let wrong_user = complete(query.clone(), Some(member_token.clone()), origin)
        .await
        .unwrap();
    readable_page(wrong_user, StatusCode::BAD_REQUEST).await;
    assert_eq!(provider.token_calls.load(Ordering::SeqCst), 0);
    let wrong_origin = complete(
        query.clone(),
        Some(admin_token.clone()),
        "https://evil.example.com",
    )
    .await
    .unwrap();
    readable_page(wrong_origin, StatusCode::FORBIDDEN).await;
    let wrong_issuer = completion_query(&state, "test-provider-code", "https://evil.example.com");
    let wrong = complete(wrong_issuer, Some(admin_token.clone()), origin)
        .await
        .unwrap();
    readable_page(wrong, StatusCode::BAD_REQUEST).await;
    assert_eq!(provider.token_calls.load(Ordering::SeqCst), 0);
    let success = complete(query.clone(), Some(admin_token.clone()), origin)
        .await
        .unwrap();
    assert_eq!(success.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        success.headers()["location"],
        "/settings/mcp?open=shared-account&sign_in=done"
    );
    assert_eq!(success.headers()["cache-control"], "no-store");
    assert_eq!(success.headers()["referrer-policy"], "strict-origin");
    assert!(
        to_bytes(success.into_body(), 65536)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(provider.token_calls.load(Ordering::SeqCst), 1);
    let replay = complete(query, Some(admin_token), origin).await.unwrap();
    let replay_body = readable_page(replay, StatusCode::BAD_REQUEST).await;
    assert!(!replay_body.contains("test-provider-code"));
    assert!(!replay_body.contains("test-outgoing-secret"));
    assert_eq!(provider.token_calls.load(Ordering::SeqCst), 1);
    assert!(
        credential(&pool, &members, &members.member, &shared)
            .await
            .unwrap()
            .contains("test-outgoing-secret")
    );

    // A member signs in to a private connection for themselves only. A provider
    // that says no, or will not exchange its code, sends them back to Settings,
    // which says the sign-in did not finish; its words go nowhere.
    let private = connection(&pool, &members, "own account", McpCredentialMode::Private).await;
    let begin = || {
        app.clone()
            .oneshot(connect_request(
                &private,
                McpCredentialMode::Private,
                Some(&member_token),
                Some("same-origin"),
            ))
    };
    let denied = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs([
            ("state", state_of(&begin().await.unwrap()).as_str()),
            ("error", "access_denied"),
            ("error_description", "provider-secret-words"),
            ("iss", ISSUER),
        ])
        .finish();
    // The second start replaced the first, whose state is now unknown.
    state_of(&begin().await.unwrap());
    let replaced = complete(denied, Some(member_token.clone()), origin)
        .await
        .unwrap();
    readable_page(replaced, StatusCode::BAD_REQUEST).await;
    let denied = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs([
            ("state", state_of(&begin().await.unwrap()).as_str()),
            ("error", "access_denied"),
            ("iss", ISSUER),
        ])
        .finish();
    let failed_back = |query: String| async {
        let failed = complete(query, Some(member_token.clone()), origin)
            .await
            .unwrap();
        assert_eq!(failed.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            failed.headers()["location"],
            "/settings/mcp?open=own-account&sign_in=failed"
        );
        assert!(to_bytes(failed.into_body(), 65536).await.unwrap().is_empty());
        assert!(
            credential(&pool, &members, &members.member, &private)
                .await
                .is_none()
        );
    };
    failed_back(denied).await;
    provider.refuse_token.store(true, Ordering::SeqCst);
    failed_back(completion_query(
        &state_of(&begin().await.unwrap()),
        "test-provider-code",
        ISSUER,
    ))
    .await;
    provider.refuse_token.store(false, Ordering::SeqCst);
    let query = completion_query(
        &state_of(&begin().await.unwrap()),
        "test-provider-code",
        ISSUER,
    );
    let success = complete(query, Some(member_token.clone()), origin)
        .await
        .unwrap();
    assert_eq!(success.status(), StatusCode::SEE_OTHER);
    assert!(
        credential(&pool, &members, &members.member, &private)
            .await
            .is_some()
    );
    assert!(
        credential(&pool, &members, &members.admin, &private)
            .await
            .is_none()
    );
    cleanup(&pool, &members).await;
}

async fn cleanup(pool: &DbPool, members: &Members) {
    db_execute!(
        pool,
        "DELETE FROM workspace_users WHERE workspace_id = $1",
        &members.workspace
    )
    .unwrap();
    db_execute!(
        pool,
        "DELETE FROM workspaces WHERE workspace_id = $1",
        &members.workspace
    )
    .unwrap();
    for user in [&members.admin, &members.member] {
        assert!(
            kyomi_auth::user_service::delete_user(pool, user)
                .await
                .unwrap()
        );
    }
}

#[tokio::test]
async fn mcp_connection_oauth_routes_sqlite() {
    matrix(DbPool::connect("sqlite::memory:").await.unwrap()).await;
}
#[tokio::test]
async fn mcp_connection_oauth_routes_postgres() {
    matrix(
        kyomi_core::test_db::connect_test_pool()
            .await
            .expect("Postgres is required for OAuth route parity"),
    )
    .await;
}

/// The desktop app: personal mode, its local user, and its own `http` loopback
/// address. No cookie or token is involved.
#[tokio::test]
async fn the_desktop_app_signs_in_over_its_loopback_address() {
    let pool = DbPool::connect("sqlite::memory:").await.unwrap();
    let members = seed(&pool, "user-local", "someone-else", "workspace-local").await;
    let auth = AuthState {
        jwt_secret: Config::test_config().jwt_secret,
        db: pool.clone(),
        is_personal: true,
        self_hosted: true,
    };
    let origin = "http://localhost:3000";
    let app = router(auth, Arc::new(Provider::default()), origin);
    for (name, mode) in [
        ("shared", McpCredentialMode::Shared),
        ("private", McpCredentialMode::Private),
    ] {
        let id = connection(&pool, &members, name, mode).await;
        let started = app
            .clone()
            .oneshot(connect_request(&id, mode, None, Some("same-origin")))
            .await
            .unwrap();
        assert_eq!(started.status(), StatusCode::SEE_OTHER, "{name}");
        let query = completion_query(
            &state_of(&started),
            "test-provider-code",
            ISSUER,
        );
        let success = app
            .clone()
            .oneshot(completion_request(&query, None, origin))
            .await
            .unwrap();
        assert_eq!(success.status(), StatusCode::SEE_OTHER, "{name}");
        assert!(
            credential(&pool, &members, "user-local", &id)
                .await
                .is_some()
        );
    }
}
