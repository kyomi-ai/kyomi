// SPDX-License-Identifier: AGPL-3.0-or-later

//! The request log and the probing alert, through the server's real routes and
//! middleware, on SQLite and on Postgres.

use std::sync::Arc;

use kyomi_auth::email_service::EmailService;
use kyomi_auth::notifications::AdminNoticeRoute;
use kyomi_core::{db_execute, DbPool};
use kyomi_server::request_log::RequestMonitor;
use kyomi_server::state::AppState;
use kyomi_test_harness::on_both_databases;
use kyomi_test_tracing::capture_tracing;
use reqwest::{redirect::Policy, Client, StatusCode};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn state(db: DbPool, edit_config: impl FnOnce(&mut kyomi_core::Config)) -> AppState {
    let mut config = kyomi_core::Config::test_config();
    edit_config(&mut config);
    let kv = kyomi_core::kv_store_memory::InMemoryKVStore::new_pool();
    let encryption_key = kyomi_auth::encryption::derive_key(&config.encryption_key).expect("key");
    let origin = url::Url::parse(&config.frontend_url).expect("frontend url");
    let webauthn = kyomi_auth::webauthn::build_webauthn(
        &config.webauthn_rp_id,
        &config.webauthn_rp_name,
        &origin,
    )
    .expect("webauthn");
    AppState {
        db: db.clone(),
        kv: kv.clone(),
        redis: None,
        config: Arc::new(config),
        encryption_key: Arc::new(encryption_key),
        webauthn: Arc::new(webauthn),
        embedding: kyomi_embed::LazyEmbedding::loaded(
            kyomi_embed::EmbeddingService::new().expect("embedding model"),
        ),
        ws_manager: kyomi_auth::websocket::WebSocketManager::new(None, db),
        stripe: None,
        mcp_sessions: kyomi_auth::mcp_session_manager::MCPSessionManager::new(kv),
        cancel_registry: kyomi_server::cancel_registry::CancelRegistry::default(),
        connect_token: None,
        connect_registry: kyomi_server::connect::registry::ConnectRegistry::new_local(),
        mcp: std::sync::Arc::new(
            kyomi_auth::mcp_connection_oauth::McpAuthorizer::production(
                kyomi_core::datasource_registry::Deployment::KyomiCloud,
            )
            .expect("MCP transport"),
        ),
        local_agents: None,
        platforms: Arc::new(kyomi_core::platform::PlatformRegistry::new()),
        schema_drift: kyomi_server::schema_drift::SchemaDriftStatus::default(),
        process_instance: "test-instance:0".to_string(),
    }
}

struct Server {
    base: String,
    state: AppState,
    monitor: RequestMonitor,
    slack: MockServer,
    client: Client,
}

impl Server {
    async fn start(db: DbPool) -> Self {
        Self::start_with_config(db, |_| {}).await
    }

    async fn start_with_config(
        db: DbPool,
        edit_config: impl FnOnce(&mut kyomi_core::Config),
    ) -> Self {
        let _ = kyomi_core::constants::load_with_fallback();
        let state = state(db, edit_config);
        let monitor = RequestMonitor::new(&state);
        // As main does with platform routes: merged after build_router.
        let router = kyomi_server::build_router(state.clone(), Default::default()).nest(
            "/api/v1/added-later",
            axum::Router::new().route("/ping", axum::routing::get(|| async { "pong" })),
        );
        let app = kyomi_server::wrap_service(router, monitor.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let base = format!("http://{}", listener.local_addr().expect("address"));
        tokio::spawn(async move { axum::serve(listener, app).await.expect("serve") });

        let slack = MockServer::start().await;
        Mock::given(wiremock::matchers::method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&slack)
            .await;
        let client = Client::builder()
            .redirect(Policy::none())
            .build()
            .expect("client");
        Self {
            base,
            state,
            monitor,
            slack,
            client,
        }
    }

    async fn get(&self, path: &str, ip: &str, headers: &[(&str, &str)]) -> StatusCode {
        self.send(reqwest::Method::GET, path, ip, headers).await
    }

    async fn send(
        &self,
        method: reqwest::Method,
        path: &str,
        ip: &str,
        headers: &[(&str, &str)],
    ) -> StatusCode {
        let mut request = self
            .client
            .request(method, format!("{}{path}", self.base))
            .header("x-real-ip", ip);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        request.send().await.expect("request").status()
    }

    /// Write the counts and run an evaluation; return the Slack messages so far.
    async fn alerts(&self) -> Vec<String> {
        self.monitor.tally().flush(&self.state.db).await;
        let mut config = (*self.state.config).clone();
        config.slack_feedback_webhook_url = Some(format!("{}/hook", self.slack.uri()));
        config.self_hosted = true;
        kyomi_auth::security_alerts::evaluate(
            &self.state.db,
            &AdminNoticeRoute::from_config(&config),
            &EmailService::from_env(),
            "replica-a",
        )
        .await
        .expect("evaluate");
        self.slack
            .received_requests()
            .await
            .expect("recording")
            .iter()
            .map(|r| String::from_utf8_lossy(&r.body).into_owned())
            .collect()
    }
}

async fn each_request_is_logged_once_with_its_address_and_no_query(db: DbPool) {
    let server = Server::start(db).await;
    let logs = capture_tracing();

    server.get("/.well-known/glama.json?token=SECRET-QUERY", "203.0.113.20", &[]).await;
    server.get("/api/v1/added-later/ping?code=SECRET-CODE", "203.0.113.21", &[]).await;
    for health in ["/api/health", "/health", "/api/v1/health"] {
        server.get(health, "203.0.113.22", &[]).await;
    }

    let lines: Vec<String> = logs
        .events()
        .into_iter()
        .map(|(_, line)| line)
        .filter(|line| line.starts_with("request "))
        .collect();
    assert_eq!(lines.len(), 2, "{lines:?}");
    for expected in [
        "method=GET",
        "path=/.well-known/glama.json",
        "status=200",
        "duration_ms=",
        "client_ip=203.0.113.20",
    ] {
        assert!(lines[0].contains(expected), "{expected} missing from {}", lines[0]);
    }
    assert!(lines[1].contains("path=/api/v1/added-later/ping"), "{}", lines[1]);
    assert!(lines[1].contains("client_ip=203.0.113.21"), "{}", lines[1]);
    for (_, line) in logs.events() {
        assert!(!line.contains("SECRET"), "{line}");
    }
}
on_both_databases!(each_request_is_logged_once_with_its_address_and_no_query);

async fn a_scan_of_made_up_addresses_sends_one_alert(db: DbPool) {
    let server = Server::start(db).await;
    for n in 0..299 {
        let status = server.get(&format!("/no-such-page-{n}"), "203.0.113.30", &[]).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
    }
    assert!(server.alerts().await.is_empty());

    server.get("/no-such-page-last", "203.0.113.30", &[]).await;
    let alerts = server.alerts().await;
    assert_eq!(alerts.len(), 1);
    assert!(alerts[0].contains("203.0.113.30: 300 refused requests"), "{}", alerts[0]);
    for n in 0..30 {
        server.get(&format!("/more-{n}"), "203.0.113.30", &[]).await;
    }
    assert_eq!(server.alerts().await.len(), 1);
}
on_both_databases!(a_scan_of_made_up_addresses_sends_one_alert);

/// Connected apps retry tokens that expired or were revoked all day.
async fn retries_with_a_genuine_token_send_nothing(db: DbPool) {
    let server = Server::start(db.clone()).await;
    let secret = server.state.config.jwt_secret.clone();
    let user = kyomi_auth::user_service::create_user(&db, "app@example.com", None, true)
        .await
        .expect("user");
    let expired = kyomi_auth::jwt::create_mcp_access_token_str(
        &user.user_id,
        &secret,
        -60,
        Default::default(),
    )
    .expect("token");
    let bearer = format!("Bearer {expired}");
    let session = kyomi_auth::session::create_authenticated_session(
        &db,
        &server.state.kv,
        &secret,
        &user,
        &kyomi_auth::request_meta::extract_device_info(&Default::default(), None, None),
    )
    .await
    .expect("session");
    db_execute!(
        &db,
        "UPDATE refresh_tokens SET is_active = $1",
        false
    )
    .expect("revoke");
    let refresh_cookie = format!("refresh_token={}", session.refresh_token);

    for _ in 0..320 {
        let status = server
            .send(
                reqwest::Method::POST,
                "/mcp",
                "203.0.113.40",
                &[("authorization", &bearer), ("content-type", "application/json")],
            )
            .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
    // A refresh token alone, revoked, against a route that needs a sign-in.
    for _ in 0..320 {
        let status = server
            .send(
                reqwest::Method::POST,
                "/mcp",
                "203.0.113.41",
                &[("cookie", &refresh_cookie), ("content-type", "application/json")],
            )
            .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
    let alerts = server.alerts().await;
    assert!(alerts.is_empty(), "{alerts:?}");
}
on_both_databases!(retries_with_a_genuine_token_send_nothing);

async fn made_up_tokens_send_one_alert(db: DbPool) {
    let server = Server::start(db).await;
    let forged = kyomi_auth::jwt::create_mcp_access_token_str(
        "someone",
        "not-the-server-secret",
        60,
        Default::default(),
    )
    .expect("token");
    let bearer = format!("Bearer {forged}");
    for _ in 0..300 {
        server
            .send(
                reqwest::Method::POST,
                "/mcp",
                "203.0.113.50",
                &[("authorization", &bearer), ("content-type", "application/json")],
            )
            .await;
    }
    let alerts = server.alerts().await;
    assert_eq!(alerts.len(), 1);
    assert!(alerts[0].contains("203.0.113.50: 300 refused requests"), "{}", alerts[0]);
}
on_both_databases!(made_up_tokens_send_one_alert);

/// The REST routes' own login paths record and refuse like the pages' ones.
async fn the_rest_google_routes_record_refusals(db: DbPool) {
    let server = Server::start(db.clone()).await;
    let user = kyomi_auth::user_service::create_user(&db, "gone@example.com", None, true)
        .await
        .expect("user");
    db_execute!(&db, "UPDATE users SET active = $1", false).expect("deactivate");
    let token = kyomi_auth::redis_ops::generate_token();
    kyomi_auth::redis_ops::store_pending_terms(
        &server.state.kv,
        &token,
        &serde_json::json!({ "user_id": user.user_id, "email": "gone@example.com" }),
    )
    .await
    .expect("pending terms");

    let response = server
        .client
        .post(format!("{}/api/v1/auth/accept-terms", server.base))
        .header("x-real-ip", "203.0.113.60")
        .json(&serde_json::json!({ "temp_token": token, "accepted": true }))
        .send()
        .await
        .expect("request");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    // Google refuses the made-up code, or cannot be reached.
    let response = server
        .client
        .post(format!("{}/api/v1/auth/google/callback", server.base))
        .header("x-real-ip", "203.0.113.61")
        .json(&serde_json::json!({ "code": "not-a-real-code" }))
        .send()
        .await
        .expect("request");
    assert!(!response.status().is_success());

    for (ip, reason) in [
        ("203.0.113.60", "inactive_account"),
        ("203.0.113.61", "google_code_rejected"),
    ] {
        let mut recorded = String::new();
        for _ in 0..500 {
            recorded = kyomi_core::db_fetch_scalar!(
                &db,
                i64,
                "SELECT COUNT(*) FROM auth_failures WHERE ip_address = $1 AND reason = $2",
                ip,
                reason
            )
            .expect("count")
            .to_string();
            if recorded == "1" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(recorded, "1", "{reason} from {ip}");
    }
    let response = server
        .client
        .post(format!("{}/api/v1/auth/accept-terms", server.base))
        .header("x-real-ip", "203.0.113.62")
        .json(&serde_json::json!({ "temp_token": "not-a-token", "accepted": true }))
        .send()
        .await
        .expect("request");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    wait_until(
        &db,
        "SELECT COUNT(*) FROM auth_failures WHERE ip_address = '203.0.113.62' \
         AND reason = 'invalid_challenge'",
        1,
    )
    .await;
    let sessions = kyomi_core::db_fetch_scalar!(&db, i64, "SELECT COUNT(*) FROM refresh_tokens")
        .expect("sessions");
    assert_eq!(sessions, 0);
}
on_both_databases!(the_rest_google_routes_record_refusals);

fn server_fn_path(name: &str) -> String {
    let prefix = format!("/leptos-api/{name}");
    leptos::server_fn::axum::server_fn_paths()
        .map(|(path, _)| path.to_string())
        .find(|path| {
            path.strip_prefix(prefix.as_str())
                .is_some_and(|hash| hash.starts_with(|c: char| c.is_ascii_digit()))
        })
        .expect("a registered server function")
}

/// With no proxy header, the pages' login knows the visitor by the
/// connection's own address; with one, the header still wins.
async fn a_server_function_login_is_known_by_its_address(db: DbPool) {
    let server = Server::start(db.clone()).await;
    let url = format!("{}{}", server.base, server_fn_path("login_with_password"));
    let form = [("email", "nobody@example.com"), ("password", "a-made-up-password")];

    for (header, ip) in [(None, "127.0.0.1"), (Some("203.0.113.80"), "203.0.113.80")] {
        let mut request = server.client.post(&url).form(&form);
        if let Some(header) = header {
            request = request.header("x-real-ip", header);
        }
        let response = request.send().await.expect("request");
        assert_eq!(response.status(), StatusCode::OK);
        wait_until(
            &db,
            &format!(
                "SELECT COUNT(*) FROM auth_failures WHERE ip_address = '{ip}' \
                 AND reason = 'unknown_email'"
            ),
            1,
        )
        .await;
    }
}
on_both_databases!(a_server_function_login_is_known_by_its_address);

/// With no proxy header, the REST routes know the visitor by the connection's
/// own address too: in the records, and on the sessions they re-mint.
async fn the_rest_routes_know_a_visitor_by_their_address(db: DbPool) {
    let server = Server::start(db.clone()).await;
    let response = server
        .client
        .post(format!("{}/api/v1/auth/google/callback", server.base))
        .json(&serde_json::json!({ "code": "not-a-real-code" }))
        .send()
        .await
        .expect("request");
    assert!(!response.status().is_success());
    wait_until(
        &db,
        "SELECT COUNT(*) FROM auth_failures WHERE ip_address = '127.0.0.1'",
        1,
    )
    .await;

    let user = kyomi_auth::user_service::create_user(&db, "here@example.com", None, true)
        .await
        .expect("user");
    let session = kyomi_auth::session::create_authenticated_session(
        &db,
        &server.state.kv,
        &server.state.config.jwt_secret,
        &user,
        &kyomi_auth::request_meta::extract_device_info(&Default::default(), None, None),
    )
    .await
    .expect("session");
    let cookie = format!(
        "{}={}",
        kyomi_core::constants::get().cookies.refresh_token_name,
        session.refresh_token
    );
    let response = server
        .client
        .post(format!("{}/api/v1/auth/refresh", server.base))
        .header("cookie", &cookie)
        .send()
        .await
        .expect("request");
    assert_eq!(response.status(), StatusCode::OK);
    wait_until(
        &db,
        "SELECT COUNT(DISTINCT ip_address) FROM refresh_tokens WHERE ip_address = '127.0.0.1'",
        1,
    )
    .await;
}
on_both_databases!(the_rest_routes_know_a_visitor_by_their_address);

/// A page request that renews its own session records the connection's address.
async fn a_renewed_page_session_records_the_address(db: DbPool) {
    let server = Server::start(db.clone()).await;
    let user = kyomi_auth::user_service::create_user(&db, "here@example.com", None, true)
        .await
        .expect("user");
    let session = kyomi_auth::session::create_authenticated_session(
        &db,
        &server.state.kv,
        &server.state.config.jwt_secret,
        &user,
        &kyomi_auth::request_meta::extract_device_info(&Default::default(), None, None),
    )
    .await
    .expect("session");
    let cookie = format!(
        "{}={}",
        kyomi_core::constants::get().cookies.refresh_token_name,
        session.refresh_token
    );
    server
        .client
        .get(format!("{}/api/v1/oauth/authorize", server.base))
        .header("cookie", &cookie)
        .send()
        .await
        .expect("request");
    wait_until(
        &db,
        "SELECT COUNT(DISTINCT ip_address) FROM refresh_tokens WHERE ip_address = '127.0.0.1'",
        1,
    )
    .await;
}
on_both_databases!(a_renewed_page_session_records_the_address);

/// The login page's own function refuses a sixth guess at one account,
/// whatever address each came from.
async fn the_login_function_limits_an_account_across_addresses(db: DbPool) {
    let server = Server::start(db.clone()).await;
    let url = format!("{}{}", server.base, server_fn_path("login_with_password"));
    let form = [("email", " Nobody@Example.com "), ("password", "a-made-up-password")];
    let mut answers = Vec::new();
    for n in 1..=6 {
        let response = server
            .client
            .post(&url)
            .header("x-real-ip", format!("203.0.113.{n}"))
            .form(&form)
            .send()
            .await
            .expect("request");
        answers.push(response.text().await.expect("body"));
    }
    for answer in &answers[..5] {
        assert!(answer.contains("Invalid credentials"), "{answer}");
    }
    assert!(answers[5].contains("AccountRateLimited"), "{}", answers[5]);
}
on_both_databases!(the_login_function_limits_an_account_across_addresses);

/// A refused app registration counts towards the probing alert like any other
/// 429.
async fn a_refused_registration_is_counted(db: DbPool) {
    let server = Server::start(db.clone()).await;
    let mut statuses = Vec::new();
    for _ in 0..21 {
        let response = server
            .client
            .post(format!("{}/api/v1/oauth/register", server.base))
            .header("x-real-ip", "203.0.113.80")
            .json(&serde_json::json!({ "redirect_uris": ["https://example.com/callback"] }))
            .send()
            .await
            .expect("request");
        statuses.push(response.status());
    }
    assert_eq!(statuses[20], StatusCode::TOO_MANY_REQUESTS, "{statuses:?}");
    server.monitor.tally().flush(&db).await;
    assert_eq!(
        kyomi_core::db_fetch_scalar!(
            &db,
            i64,
            "SELECT CAST(COALESCE(SUM(request_count), 0) AS BIGINT) FROM refused_requests \
             WHERE ip_address = $1",
            "203.0.113.80"
        )
        .expect("count"),
        1
    );
}
on_both_databases!(a_refused_registration_is_counted);

/// The task a server starts sends what is due, writes the counts while it
/// runs, and writes the last ones before it ends.
async fn the_running_task_sends_alerts_and_keeps_every_count(db: DbPool) {
    let server = Server::start(db.clone()).await;
    for _ in 0..10 {
        kyomi_auth::security_events::record_failed_login(
            &db,
            kyomi_auth::security_events::LoginMethod::Password,
            kyomi_auth::security_events::FailureReason::WrongPassword,
            kyomi_auth::security_events::Account::Id("attacked-account"),
            &kyomi_auth::request_meta::extract_device_info(&Default::default(), None, None),
        );
    }
    wait_until(&db, "SELECT COUNT(*) FROM auth_failures", 10).await;

    let mut state = server.state.clone();
    let mut config = (*state.config).clone();
    config.slack_feedback_webhook_url = Some(format!("{}/hook", server.slack.uri()));
    // No email address of its own, so only Slack is used.
    config.self_hosted = true;
    state.config = Arc::new(config);
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let task = server.monitor.spawn_alerting(&state, async move {
        let _ = stopped.await;
    });

    for _ in 0..500 {
        if !server.slack.received_requests().await.expect("recording").is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(server.slack.received_requests().await.expect("recording").len(), 1);

    let refused = "SELECT CAST(COALESCE(SUM(request_count), 0) AS BIGINT) FROM refused_requests";
    server.get("/api/v1/no-such-thing", "203.0.113.70", &[]).await;
    wait_until(&db, refused, 1).await;
    server.get("/api/v1/no-such-thing", "203.0.113.70", &[]).await;
    stop.send(()).expect("the task is running");
    task.await.expect("the task ends");
    assert_eq!(
        kyomi_core::db_fetch_scalar!(&db, i64, refused).expect("count"),
        2
    );
}
on_both_databases!(the_running_task_sends_alerts_and_keeps_every_count);

fn configured_header(config: &mut kyomi_core::Config) {
    config.client_ip_header = Some(axum::http::HeaderName::from_static("cf-connecting-ip"));
}

/// With `CLIENT_IP_HEADER` set, the named header names the visitor in the
/// request log and refused-request alerts. Forged X-Real-IP and X-Forwarded-For
/// values are ignored, and IPv4 and IPv6 both work.
async fn the_configured_header_names_the_visitor_in_logs_and_alerts(db: DbPool) {
    let server = Server::start_with_config(db.clone(), configured_header).await;
    let logs = capture_tracing();

    for n in 0..300 {
        let status = server
            .get(
                &format!("/no-such-page-{n}"),
                "198.51.100.1",
                &[
                    ("cf-connecting-ip", "203.0.113.90"),
                    ("x-forwarded-for", "198.51.100.2"),
                ],
            )
            .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
    }
    server
        .get(
            "/no-such-page-v6",
            "198.51.100.3",
            &[
                ("cf-connecting-ip", "2001:db8::1"),
                ("x-forwarded-for", "198.51.100.4"),
            ],
        )
        .await;

    let lines: Vec<String> = logs
        .events()
        .into_iter()
        .map(|(_, line)| line)
        .filter(|line| line.starts_with("request "))
        .collect();
    assert_eq!(lines.len(), 301, "{lines:?}");
    for line in &lines[..300] {
        assert!(line.contains("client_ip=203.0.113.90"), "{line}");
        assert!(!line.contains("198.51.100"), "{line}");
    }
    assert!(lines[300].contains("client_ip=2001:db8::1"), "{}", lines[300]);
    assert!(!lines[300].contains("198.51.100"), "{}", lines[300]);

    let alerts = server.alerts().await;
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert!(
        alerts[0].contains("203.0.113.90: 300 refused requests"),
        "{}",
        alerts[0]
    );
    assert!(!alerts[0].contains("198.51.100"), "{}", alerts[0]);

    let stored: i64 = kyomi_core::db_fetch_scalar!(
        &db,
        i64,
        "SELECT CAST(COALESCE(SUM(request_count), 0) AS BIGINT) FROM refused_requests \
         WHERE ip_address IN ('203.0.113.90', '2001:db8::1')"
    )
    .expect("count");
    assert_eq!(stored, 301);
    let forged: i64 = kyomi_core::db_fetch_scalar!(
        &db,
        i64,
        "SELECT COUNT(*) FROM refused_requests WHERE ip_address LIKE '198.51.100.%'"
    )
    .expect("count");
    assert_eq!(forged, 0);
}
on_both_databases!(the_configured_header_names_the_visitor_in_logs_and_alerts);

/// With `CLIENT_IP_HEADER` set, sign-in limits and recorded sign-in failures
/// use that address, not a forged X-Real-IP.
async fn the_configured_header_limits_and_records_failed_sign_ins(db: DbPool) {
    let server = Server::start_with_config(db.clone(), configured_header).await;
    let url = format!("{}{}", server.base, server_fn_path("login_with_password"));
    let mut answers = Vec::new();
    for n in 1..=11 {
        let email = format!("nobody-{n}@example.com");
        let response = server
            .client
            .post(&url)
            .header("cf-connecting-ip", "203.0.113.91")
            .header("x-real-ip", format!("198.51.100.{n}"))
            .header("x-forwarded-for", format!("198.51.100.{n}"))
            .form(&[("email", email.as_str()), ("password", "a-made-up-password")])
            .send()
            .await
            .expect("request");
        assert_eq!(response.status(), StatusCode::OK);
        answers.push(response.text().await.expect("body"));
    }
    for answer in &answers[..10] {
        assert!(answer.contains("Invalid credentials"), "{answer}");
    }
    assert!(answers[10].contains("RateLimited"), "{}", answers[10]);

    wait_until(
        &db,
        "SELECT COUNT(*) FROM auth_failures WHERE ip_address = '203.0.113.91'",
        11,
    )
    .await;
    let limited: i64 = kyomi_core::db_fetch_scalar!(
        &db,
        i64,
        "SELECT COUNT(*) FROM auth_failures \
         WHERE ip_address = '203.0.113.91' AND reason = 'rate_limited'"
    )
    .expect("count");
    assert_eq!(limited, 1);
    let forged: i64 = kyomi_core::db_fetch_scalar!(
        &db,
        i64,
        "SELECT COUNT(*) FROM auth_failures WHERE ip_address LIKE '198.51.100.%'"
    )
    .expect("count");
    assert_eq!(forged, 0);
}
on_both_databases!(the_configured_header_limits_and_records_failed_sign_ins);

/// Successful sign-in and session re-minting record the configured header's
/// address on the new session rows.
async fn sessions_record_the_configured_header(db: DbPool) {
    let server = Server::start_with_config(db.clone(), configured_header).await;

    let user = kyomi_auth::user_service::create_user(&db, "configured@example.com", None, true)
        .await
        .expect("user");
    kyomi_auth::security_service::set_password(&db, &user.user_id, "Password123!")
        .await
        .expect("password");
    let url = format!("{}{}", server.base, server_fn_path("login_with_password"));
    let response = server
        .client
        .post(&url)
        .header("cf-connecting-ip", "203.0.113.92")
        .header("x-real-ip", "198.51.100.40")
        .header("x-forwarded-for", "198.51.100.41")
        .form(&[
            ("email", "configured@example.com"),
            ("password", "Password123!"),
        ])
        .send()
        .await
        .expect("request");
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.expect("body");
    assert!(body.contains("Success"), "{body}");
    wait_until(
        &db,
        "SELECT COUNT(*) FROM refresh_tokens WHERE ip_address = '203.0.113.92'",
        1,
    )
    .await;

    let user2 = kyomi_auth::user_service::create_user(&db, "configured2@example.com", None, true)
        .await
        .expect("user");
    let session = kyomi_auth::session::create_authenticated_session(
        &db,
        &server.state.kv,
        &server.state.config.jwt_secret,
        &user2,
        &kyomi_auth::request_meta::extract_device_info(&Default::default(), None, None),
    )
    .await
    .expect("session");
    let cookie = format!(
        "{}={}",
        kyomi_core::constants::get().cookies.refresh_token_name,
        session.refresh_token
    );
    let response = server
        .client
        .post(format!("{}/api/v1/auth/refresh", server.base))
        .header("cookie", &cookie)
        .header("cf-connecting-ip", "203.0.113.93")
        .header("x-real-ip", "198.51.100.42")
        .header("x-forwarded-for", "198.51.100.43")
        .send()
        .await
        .expect("request");
    assert_eq!(response.status(), StatusCode::OK);
    wait_until(
        &db,
        "SELECT COUNT(DISTINCT ip_address) FROM refresh_tokens WHERE ip_address = '203.0.113.93'",
        1,
    )
    .await;

    let forged: i64 = kyomi_core::db_fetch_scalar!(
        &db,
        i64,
        "SELECT COUNT(*) FROM refresh_tokens WHERE ip_address IN \
         ('198.51.100.40', '198.51.100.41', '198.51.100.42', '198.51.100.43')"
    )
    .expect("count");
    assert_eq!(forged, 0);
}
on_both_databases!(sessions_record_the_configured_header);

/// With `CLIENT_IP_HEADER` set, a missing, invalid or list-valued header uses
/// the connection's address and never falls back to another header.
async fn a_missing_or_invalid_configured_header_uses_the_connection(db: DbPool) {
    let server = Server::start_with_config(db.clone(), configured_header).await;
    let logs = capture_tracing();
    let url = format!("{}{}", server.base, server_fn_path("login_with_password"));
    let values = [None, Some("not-an-ip"), Some("203.0.113.94, 203.0.113.95")];

    for (n, value) in values.into_iter().enumerate() {
        let email = format!("missing-{n}@example.com");
        let mut request = server
            .client
            .post(&url)
            .header("x-real-ip", format!("198.51.100.{}", 60 + n))
            .header("x-forwarded-for", format!("198.51.100.{}", 70 + n))
            .form(&[("email", email.as_str()), ("password", "a-made-up-password")]);
        if let Some(value) = value {
            request = request.header("cf-connecting-ip", value);
        }
        let response = request.send().await.expect("request");
        assert_eq!(response.status(), StatusCode::OK);
        let expected = (n + 1) as i64;
        wait_until(
            &db,
            "SELECT COUNT(*) FROM auth_failures WHERE ip_address = '127.0.0.1'",
            expected,
        )
        .await;
    }

    let lines: Vec<String> = logs
        .events()
        .into_iter()
        .map(|(_, line)| line)
        .filter(|line| line.starts_with("request "))
        .collect();
    assert_eq!(lines.len(), 3, "{lines:?}");
    for line in &lines {
        assert!(line.contains("client_ip=127.0.0.1"), "{line}");
        assert!(!line.contains("198.51.100"), "{line}");
    }
    let forged: i64 = kyomi_core::db_fetch_scalar!(
        &db,
        i64,
        "SELECT COUNT(*) FROM auth_failures WHERE ip_address LIKE '198.51.100.%'"
    )
    .expect("count");
    assert_eq!(forged, 0);
}
on_both_databases!(a_missing_or_invalid_configured_header_uses_the_connection);

/// Longer than the interval at which counts are written.
async fn wait_until(db: &DbPool, sql: &str, expected: i64) {
    let mut last = -1;
    for _ in 0..1500 {
        last = kyomi_core::db_fetch_scalar!(db, i64, sqlx::AssertSqlSafe(sql.to_string())).expect("count");
        if last == expected {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("expected {expected} from `{sql}`, last saw {last}");
}
