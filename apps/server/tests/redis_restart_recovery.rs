// SPDX-License-Identifier: AGPL-3.0-or-later

//! End-to-end Redis restart recovery for two Kyomi replicas (KYO-1084).
//!
//! Requires a dedicated throwaway Redis container that this test may stop and
//! start:
//!
//! ```text
//! KYOMI_TEST_REDIS_URL=redis://127.0.0.1:6399/0 \
//! KYOMI_TEST_REDIS_CONTAINER=kyo1084-redis \
//!     cargo test --locked -p kyomi-server --test redis_restart_recovery -- --ignored --nocapture
//! ```
//!
//! `KYOMI_TEST_REDIS_DOWNTIME_SECS` overrides the outage length (default 4s;
//! set 600 to verify a ten-minute outage).

use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use kyomi_core::DbPool;
use kyomi_core::kv_store::KVStore;
use kyomi_server::state::AppState;
use serde_json::{Value, json};
use tokio::time::{Instant, sleep, timeout};

const PASSWORD: &str = "correct-horse-battery-staple";

fn random_ip_octet() -> u8 {
    use rand::Rng;
    rand::rng().random_range(1..=200)
}

struct RedisContainer {
    name: String,
    stopped: bool,
}

impl RedisContainer {
    fn stop(&mut self) {
        docker(&["stop", "-t", "0", self.name.as_str()]);
        self.stopped = true;
    }

    fn start(&mut self) {
        docker(&["start", self.name.as_str()]);
        self.stopped = false;
    }
}

impl Drop for RedisContainer {
    fn drop(&mut self) {
        if self.stopped {
            let _ = Command::new("docker")
                .args(["start", self.name.as_str()])
                .output();
        }
    }
}

fn docker(args: &[&str]) -> String {
    let output = Command::new("docker")
        .args(args)
        .output()
        .unwrap_or_else(|error| panic!("failed to run docker {args:?}: {error}"));
    assert!(
        output.status.success(),
        "docker {args:?} failed with {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn required_var(name: kyomi_core::env_vars::EnvName, why: &str) -> String {
    kyomi_core::env_vars::var(name)
        .unwrap_or_else(|_| panic!("{name} must be set to run this ignored test: {why}"))
}

fn downtime_secs() -> u64 {
    kyomi_core::env_vars::var(kyomi_core::env_name!("KYOMI_TEST_REDIS_DOWNTIME_SECS"))
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(4)
}

async fn wait_until_redis_accepts(url: &str) -> Instant {
    let client = redis::Client::open(url).expect("valid Redis URL");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let probe = timeout(Duration::from_millis(500), async {
            let config = redis::AsyncConnectionConfig::new()
                .set_connection_timeout(Duration::from_millis(400));
            let mut conn = client
                .get_multiplexed_async_connection_with_config(&config)
                .await?;
            let pong: String = redis::cmd("PING").query_async(&mut conn).await?;
            Ok::<_, redis::RedisError>(pong)
        })
        .await;
        if matches!(probe, Ok(Ok(ref pong)) if pong == "PONG") {
            return Instant::now();
        }
        assert!(
            Instant::now() < deadline,
            "Redis at {url} did not accept connections within 30s of start: {probe:?}"
        );
        sleep(Duration::from_millis(50)).await;
    }
}

struct Replica {
    base_url: String,
    state: AppState,
    email: String,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Replica {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn start_replica(redis_url: &str, label: &str) -> Replica {
    let db = DbPool::connect("sqlite::memory:")
        .await
        .expect("in-memory SQLite database");

    let mut config = kyomi_core::Config::test_config();
    config.database_url = "sqlite::memory:".into();
    config.redis_url = Some(redis_url.to_string());
    config.jwt_secret = "kyo1084-test-jwt-secret".into();
    config.frontend_url = "http://localhost".into();
    config.self_hosted = false;

    let email = format!("kyo1084-{label}-{}@example.com", uuid::Uuid::new_v4());
    let user = kyomi_auth::user_service::create_user(&db, &email, Some("Test User"), true)
        .await
        .expect("create test user");
    let hash = kyomi_auth::password::hash_password(PASSWORD).expect("hash password");
    kyomi_auth::user_service::upsert_auth_method(
        &db,
        &user.user_id,
        "password",
        &json!({ "hash": hash }),
    )
    .await
    .expect("seed password auth method");
    kyomi_auth::user_service::create_workspace_for_user(
        &db,
        &user.user_id,
        Some("Workspace"),
        &email,
        Some(&config),
    )
    .await
    .expect("create workspace");

    let kv = kyomi_core::kv_store::create_kv_store(Some(redis_url))
        .await
        .expect("Redis KV store");
    let mcp_kv = kv.clone();
    let redis = kyomi_core::redis::create_pool(redis_url)
        .await
        .expect("Redis pool");
    let ws_manager = kyomi_auth::websocket::WebSocketManager::new(
        Some((redis.clone(), redis_url.to_string())),
        db.clone(),
    );
    let encryption_key =
        kyomi_auth::encryption::derive_key(&config.encryption_key).expect("derive key");
    let rp_origin = url::Url::parse("http://localhost").expect("origin URL");
    let webauthn =
        kyomi_auth::webauthn::build_webauthn("localhost", "Kyomi Test", &rp_origin)
            .expect("webauthn");

    let state = AppState {
        db: db.clone(),
        kv,
        redis: Some(redis),
        config: Arc::new(config),
        encryption_key: Arc::new(encryption_key),
        webauthn: Arc::new(webauthn),
        embedding: kyomi_embed::LazyEmbedding::new(),
        ws_manager,
        stripe: None,
        mcp_sessions: kyomi_auth::mcp_session_manager::MCPSessionManager::new(mcp_kv),
        cancel_registry: kyomi_server::cancel_registry::CancelRegistry::default(),
        connect_token: None,
        connect_registry: kyomi_server::connect::registry::ConnectRegistry::new_local(),
        mcp: Arc::new(
            kyomi_auth::mcp_connection_oauth::McpAuthorizer::production(
                kyomi_core::datasource_registry::Deployment::KyomiCloud,
            )
            .expect("MCP transport"),
        ),
        local_agents: None,
        platforms: Arc::new(kyomi_core::platform::PlatformRegistry::new()),
        schema_drift: kyomi_server::schema_drift::SchemaDriftStatus::default(),
        process_instance: format!("kyo1084-{label}:0"),
    };

    let app = kyomi_server::build_service(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test server");
    let addr = listener.local_addr().expect("local addr");
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve test replica");
    });

    Replica {
        base_url: format!("http://{addr}"),
        state,
        email,
        server,
    }
}

async fn get_health(client: &reqwest::Client, base_url: &str) -> (Duration, Value) {
    let started = Instant::now();
    let response = timeout(
        Duration::from_secs(2),
        client
            .get(format!("{base_url}/api/health"))
            .send(),
    )
    .await
    .unwrap_or_else(|_| panic!("GET /api/health on {base_url} took longer than 2s"))
    .expect("health request");
    let elapsed = started.elapsed();
    assert_eq!(response.status(), 200, "health must stay HTTP 200 while degraded");
    let body: Value = response.json().await.expect("health JSON");
    (elapsed, body)
}

async fn wait_for_healthy(client: &reqwest::Client, base_url: &str, deadline: Instant) -> Duration {
    let mut last = String::new();
    loop {
        let started = Instant::now();
        let probe = timeout(
            Duration::from_secs(2),
            client
                .get(format!("{base_url}/api/health"))
                .send(),
        )
        .await;
        match probe {
            Ok(Ok(response)) if response.status() == 200 => {
                match response.json::<Value>().await {
                    Ok(body) if body["status"] == "healthy" => return started.elapsed(),
                    Ok(body) => last = format!("status was {}", body["status"]),
                    Err(error) => last = format!("bad JSON: {error}"),
                }
            }
            Ok(Ok(response)) => last = format!("HTTP {}", response.status()),
            Ok(Err(error)) => last = format!("request failed: {error}"),
            Err(_) => last = "health request timed out".to_string(),
        }
        assert!(
            Instant::now() < deadline,
            "replica {base_url} did not report healthy within 5s of Redis accepting connections: {last}"
        );
        sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
#[ignore = "requires a real Redis container; set KYOMI_TEST_REDIS_URL and KYOMI_TEST_REDIS_CONTAINER"]
async fn two_replicas_stay_degraded_without_restart_and_recover_after_redis_restart() {
    let _ = kyomi_core::constants::load_with_fallback();
    let redis_url = required_var(
        kyomi_core::env_name!("KYOMI_TEST_REDIS_URL"),
        "e.g. redis://127.0.0.1:6399/0",
    );
    let container_name = required_var(
        kyomi_core::env_name!("KYOMI_TEST_REDIS_CONTAINER"),
        "the throwaway Redis container this test may stop and start",
    );
    let downtime = Duration::from_secs(downtime_secs());

    let mut container = RedisContainer {
        name: container_name,
        stopped: false,
    };
    let replica_a = start_replica(&redis_url, "a").await;
    let replica_b = start_replica(&redis_url, "b").await;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .expect("HTTP client");

    // Both replicas report healthy before the outage.
    for replica in [&replica_a, &replica_b] {
        let (elapsed, body) = get_health(&client, &replica.base_url).await;
        assert!(elapsed < Duration::from_secs(2), "baseline health took {elapsed:?}");
        assert_eq!(body["status"], "healthy", "{body}");
        assert_eq!(body["services"]["kv_store"], "connected", "{body}");
    }

    // Warm the KV-backed rate limiter on replica A before the outage.
    let before_ip = format!("203.0.113.{}", random_ip_octet());
    let before = kyomi_auth::rate_limiter::check_rate_limit(
        &replica_a.state.kv,
        &before_ip,
        "login",
    )
    .await
    .expect("rate limit before outage");
    assert!(before.allowed);

    container.stop();
    let stopped_at = Instant::now();

    // Health on both replicas answers within 2s and reports degraded while
    // the database is still connected. This is what lets the same endpoint
    // serve as the startup, readiness and liveness probe without a restart.
    for replica in [&replica_a, &replica_b] {
        let (elapsed, body) = get_health(&client, &replica.base_url).await;
        assert!(
            elapsed < Duration::from_secs(2),
            "degraded health on {} took {elapsed:?}",
            replica.base_url
        );
        assert_eq!(body["status"], "degraded", "{body}");
        assert_eq!(body["services"]["kv_store"], "unavailable", "{body}");
        assert!(
            body["services"]["database"]
                .as_str()
                .is_some_and(|value| value.contains("connected")),
            "database must still report connected: {body}"
        );
    }

    // Rate limits fail closed, quickly, with a clear message while Redis is
    // away; they do not bypass limiting or use an in-memory substitute.
    let down_ip = format!("203.0.113.{}", random_ip_octet());
    let started = Instant::now();
    let rate_error = timeout(
        Duration::from_secs(4),
        kyomi_auth::rate_limiter::check_rate_limit(&replica_a.state.kv, &down_ip, "login"),
    )
    .await
    .expect("rate-limit check must fail within the 3s Redis request limit")
    .expect_err("rate-limit check must fail closed while Redis is away");
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "rate-limit failure took {:?}",
        started.elapsed()
    );
    assert!(
        rate_error.user_message().contains("Redis is unavailable"),
        "rate-limit error must name unavailable Redis, got: {rate_error}"
    );

    // Password sign-in goes through the real service and must fail quickly
    // rather than hang while Redis is away.
    let device = kyomi_auth::token_service::DeviceInfo {
        user_agent: Some("kyo1084-test".into()),
        ip_address: Some(down_ip.clone()),
        country_code: None,
        oauth_client_id: None,
    };
    let started = Instant::now();
    let login_error = timeout(
        Duration::from_secs(4),
        kyomi_auth::auth_service::login_with_password_service(
            kyomi_auth::auth_service::LoginWithPasswordParams {
                db: &replica_a.state.db,
                kv: &replica_a.state.kv,
                jwt_secret: &replica_a.state.config.jwt_secret,
                email: &replica_a.email,
                password: PASSWORD,
                totp_code: None,
                ip: &down_ip,
                device: &device,
            },
        ),
    )
    .await
    .expect("password login must fail within the 3s Redis request limit")
    .expect_err("password login must fail closed while Redis is away");
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "login failure took {:?}",
        started.elapsed()
    );
    assert!(
        login_error.user_message().contains("Redis is unavailable"),
        "login error must name unavailable Redis, got: {login_error}"
    );

    // The real HTTP refresh endpoint returns 503 with the clear message
    // instead of hanging when the rate limiter cannot reach Redis.
    let cookie_name = kyomi_core::constants::get().cookies.refresh_token_name.as_str();
    let started = Instant::now();
    let response = timeout(
        Duration::from_secs(4),
        client
            .post(format!("{}/api/v1/auth/refresh", replica_a.base_url))
            .header("cookie", format!("{cookie_name}=dummy"))
            .send(),
    )
    .await
    .expect("refresh endpoint must answer within the 3s Redis request limit")
    .expect("refresh request");
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "refresh error took {:?}",
        started.elapsed()
    );
    assert_eq!(response.status(), 503, "Redis outage must be 503 Service Unavailable");
    let refresh_body: Value = response.json().await.expect("refresh error JSON");
    assert!(
        refresh_body["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("Redis is unavailable")),
        "refresh error detail must be clear: {refresh_body}"
    );

    // Keep Redis down for the configured outage before restoring it.
    if let Some(remaining) = downtime.checked_sub(stopped_at.elapsed()) {
        sleep(remaining).await;
    }
    container.start();
    let accepted_at = wait_until_redis_accepts(&redis_url).await;
    let deadline = accepted_at + Duration::from_secs(5);

    // Both replicas report healthy within 5s of Redis accepting connections.
    for replica in [&replica_a, &replica_b] {
        let elapsed = wait_for_healthy(&client, &replica.base_url, deadline).await;
        assert!(
            elapsed < Duration::from_secs(2),
            "recovery health on {} took {elapsed:?}",
            replica.base_url
        );
        let (_, body) = get_health(&client, &replica.base_url).await;
        assert_eq!(body["status"], "healthy", "{body}");
        assert_eq!(body["services"]["kv_store"], "connected", "{body}");
    }
    assert!(
        accepted_at.elapsed() < Duration::from_secs(5),
        "replicas recovered {:?} after Redis accepted connections",
        accepted_at.elapsed()
    );

    // Rate-limit counters work again on both replicas without restarting.
    for replica in [&replica_a, &replica_b] {
        let ip = format!("203.0.113.{}", random_ip_octet());
        let result = kyomi_auth::rate_limiter::check_rate_limit(
            &replica.state.kv,
            &ip,
            "login",
        )
        .await
        .expect("rate limit after recovery");
        assert!(result.allowed, "rate limit must work after recovery");
    }

    // Password sign-in succeeds on the existing replica without a restart.
    let after = kyomi_auth::auth_service::login_with_password_service(
        kyomi_auth::auth_service::LoginWithPasswordParams {
            db: &replica_a.state.db,
            kv: &replica_a.state.kv,
            jwt_secret: &replica_a.state.config.jwt_secret,
            email: &replica_a.email,
            password: PASSWORD,
            totp_code: None,
            ip: &format!("203.0.113.{}", random_ip_octet()),
            device: &device,
        },
    )
    .await
    .expect("login service after recovery");
    assert!(
        matches!(
            after,
            kyomi_auth::auth_service::LoginServiceResult::Success(_)
        ),
        "sign-in must succeed after Redis recovers"
    );

    // KV writes round-trip again on the existing store.
    let key = format!("kyo1084:server:{}", uuid::Uuid::new_v4());
    replica_a
        .state
        .kv
        .set(&key, "ok", Some(30))
        .await
        .expect("kv set after recovery");
    assert_eq!(
        replica_a.state.kv.get(&key).await.expect("kv get after recovery"),
        Some("ok".into())
    );
}
