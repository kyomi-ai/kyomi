// SPDX-License-Identifier: AGPL-3.0-or-later

//! Real-Redis restart recovery for the shared Redis connection manager and
//! Redis-backed KV store (KYO-1084).
//!
//! Run with a dedicated throwaway Redis container and a container name that
//! this test may stop and start:
//!
//! ```text
//! KYOMI_TEST_REDIS_URL=redis://127.0.0.1:6399/0 \
//! KYOMI_TEST_REDIS_CONTAINER=kyo1084-redis \
//!     cargo test --locked -p kyomi-core --test redis_restart_recovery -- --ignored --nocapture
//! ```
//!
//! `KYOMI_TEST_REDIS_DOWNTIME_SECS` overrides the outage length (default 4s,
//! long enough that the old exponential backoff reached its second delay);
//! set it to 600 to verify a ten-minute outage.

use std::process::Command;
use std::time::Duration;

use kyomi_core::kv_store::KVStore;
use kyomi_core::{KVPool, RedisPool};
use tokio::time::{Instant, sleep, timeout};

enum ContainerState {
    Running,
    Stopped,
    Paused,
}

struct RedisContainer {
    name: String,
    state: ContainerState,
}

impl RedisContainer {
    fn new(name: String) -> Self {
        Self {
            name,
            state: ContainerState::Running,
        }
    }

    fn stop(&mut self) {
        docker(&["stop", "-t", "0", &self.name]);
        self.state = ContainerState::Stopped;
    }

    fn start(&mut self) {
        docker(&["start", &self.name]);
        self.state = ContainerState::Running;
    }

    fn pause(&mut self) {
        docker(&["pause", &self.name]);
        self.state = ContainerState::Paused;
    }

    fn image(&self) -> String {
        docker(&["inspect", "--format", "{{.Config.Image}}", &self.name])
    }

    /// Remove the (possibly paused) container and start a fresh one of the
    /// same image at the same host address.
    fn replace_at_same_address(&mut self, image: &str, port: u16) {
        let removed = Command::new("docker")
            .args(["rm", "-f", &self.name])
            .output()
            .expect("run docker rm");
        if !removed.status.success() {
            let _ = Command::new("docker")
                .args(["unpause", &self.name])
                .output();
            docker(&["rm", "-f", &self.name]);
        }
        let publish = format!("127.0.0.1:{port}:6379");
        docker(&[
            "run",
            "-d",
            "--name",
            &self.name,
            "--memory",
            "200m",
            "-p",
            &publish,
            image,
        ]);
        self.state = ContainerState::Running;
    }
}

impl Drop for RedisContainer {
    fn drop(&mut self) {
        let cleanup = match self.state {
            ContainerState::Running => None,
            ContainerState::Stopped => Some("start"),
            ContainerState::Paused => Some("unpause"),
        };
        if let Some(action) = cleanup {
            let _ = Command::new("docker")
                .args([action, &self.name])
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
    kyomi_core::env_vars::var(name).unwrap_or_else(|_| panic!("{name} must be set to run this ignored test: {why}"))
}

/// Wait until a fresh, independent client gets a PING answer. That is the
/// moment Redis is accepting connections again, the baseline for the 5s bound.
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
            "Redis at {url} did not accept connections within 30s of container start: {probe:?}"
        );
        sleep(Duration::from_millis(50)).await;
    }
}

async fn pool_recovers_within(pool: &mut RedisPool, deadline: Instant) -> Result<(), String> {
    let mut last_error = String::new();
    loop {
        match timeout(Duration::from_secs(2), kyomi_core::redis::ping(pool)).await {
            Ok(Ok(())) => return Ok(()),
            Ok(Err(error)) => last_error = error.to_string(),
            Err(_) => last_error = "ping timed out after 2s".to_string(),
        }
        if Instant::now() >= deadline {
            return Err(format!("pool did not recover within 5s: {last_error}"));
        }
        sleep(Duration::from_millis(50)).await;
    }
}

async fn kv_recovers_within(kv: &KVPool, deadline: Instant) -> Result<(), String> {
    let mut last_error = String::new();
    loop {
        match timeout(Duration::from_secs(2), kv.ping()).await {
            Ok(Ok(())) => return Ok(()),
            Ok(Err(error)) => last_error = error.to_string(),
            Err(_) => last_error = "kv ping timed out after 2s".to_string(),
        }
        if Instant::now() >= deadline {
            return Err(format!("kv store did not recover within 5s: {last_error}"));
        }
        sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
#[ignore = "requires a real Redis container; set KYOMI_TEST_REDIS_URL and KYOMI_TEST_REDIS_CONTAINER"]
async fn redis_restart_fails_fast_and_recovers_on_two_pools_within_five_seconds() {
    let url = required_var(
        kyomi_core::env_name!("KYOMI_TEST_REDIS_URL"),
        "e.g. redis://127.0.0.1:6399/0",
    );
    let container = required_var(
        kyomi_core::env_name!("KYOMI_TEST_REDIS_CONTAINER"),
        "the throwaway Redis container this test may stop and start",
    );
    let downtime_secs: u64 = kyomi_core::env_vars::var(kyomi_core::env_name!(
        "KYOMI_TEST_REDIS_DOWNTIME_SECS"
    ))
    .ok()
    .and_then(|value| value.parse().ok())
    .unwrap_or(4);

    let parsed_url = url::Url::parse(&url).expect("valid Redis URL");
    let redis_port = parsed_url.port().unwrap_or(6379);
    let mut container = RedisContainer::new(container);
    let image = container.image();

    // Two independent raw pools and two independent KV stores stand in for
    // two server replicas: each owns its own Redis pool and must recover
    // without help from the other.
    let mut pool_a = kyomi_core::redis::create_pool(&url).await.expect("pool A");
    let mut pool_b = kyomi_core::redis::create_pool(&url).await.expect("pool B");
    let kv_a = kyomi_core::kv_store::create_kv_store(Some(&url))
        .await
        .expect("kv A");
    let kv_b = kyomi_core::kv_store::create_kv_store(Some(&url))
        .await
        .expect("kv B");

    kyomi_core::redis::ping(&mut pool_a).await.expect("warm pool A");
    kyomi_core::redis::ping(&mut pool_b).await.expect("warm pool B");
    kv_a.ping().await.expect("warm kv A");
    kv_b.ping().await.expect("warm kv B");
    let key = format!("kyo1084:restart:{}", uuid::Uuid::new_v4());
    kv_a.set(&key, "before", Some(30)).await.expect("kv A set before");
    assert_eq!(kv_a.get(&key).await.expect("kv A get before"), Some("before".into()));

    container.stop();
    let stopped_at = Instant::now();

    // The health-check ping on the first replica must answer within 2s while
    // Redis is away, with a clear message, and keep doing so on the next call
    // while the reconnect is in progress. The old code let the second call
    // wait through the 60-120s backoff delay.
    for attempt in 0..2 {
        let started = Instant::now();
        let result = timeout(Duration::from_secs(2), kv_a.ping()).await.unwrap_or_else(|_| {
            panic!("kv ping attempt {attempt} hung for more than 2s while Redis was away")
        });
        let error = result.expect_err("kv ping must fail while Redis is down");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "kv ping attempt {attempt} took {:?}",
            started.elapsed()
        );
        assert!(
            error.user_message().contains("Redis is unavailable"),
            "kv ping error must name the unavailable Redis, got: {error}",
        );
    }

    // Ordinary Redis commands on both pools must also fail within the
    // ordinary 3s request limit while away, including while a reconnect
    // attempt is pending.
    for (label, pool) in [("A", &mut pool_a), ("B", &mut pool_b)] {
        let started = Instant::now();
        let result = timeout(
            Duration::from_secs(4),
            kyomi_core::redis::ping(pool),
        )
        .await
        .unwrap_or_else(|_| panic!("pool {label} ping hung for more than 4s while Redis was away"));
        assert!(result.is_err(), "pool {label} ping must fail while Redis is down");
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "pool {label} ping took {:?} while Redis was away",
            started.elapsed()
        );
    }

    // Hold Redis down for the configured outage before starting it again.
    let elapsed = stopped_at.elapsed();
    if let Some(remaining) = Duration::from_secs(downtime_secs).checked_sub(elapsed) {
        sleep(remaining).await;
    }

    container.start();
    let accepted_at = wait_until_redis_accepts(&url).await;

    let deadline = accepted_at + Duration::from_secs(5);
    pool_recovers_within(&mut pool_a, deadline)
        .await
        .unwrap_or_else(|error| panic!("pool A: {error}"));
    pool_recovers_within(&mut pool_b, deadline)
        .await
        .unwrap_or_else(|error| panic!("pool B: {error}"));
    kv_recovers_within(&kv_a, deadline)
        .await
        .unwrap_or_else(|error| panic!("kv A: {error}"));
    kv_recovers_within(&kv_b, deadline)
        .await
        .unwrap_or_else(|error| panic!("kv B: {error}"));

    assert!(
        accepted_at.elapsed() < Duration::from_secs(5),
        "recovery took {:?} after Redis accepted connections",
        accepted_at.elapsed()
    );

    // Existing KV data path works again without restarting anything.
    kv_a.set(&key, "after", Some(30)).await.expect("kv A set after");
    assert_eq!(kv_a.get(&key).await.expect("kv A get after"), Some("after".into()));
    kv_b.set(&key, "after-b", Some(30)).await.expect("kv B set after");
    assert_eq!(kv_b.get(&key).await.expect("kv B get after"), Some("after-b".into()));

    // Silent death: pause freezes Redis without closing any TCP connection,
    // so a connection manager that only reacts to socket errors would keep
    // using the dead socket. A bounded command must discard it and start
    // reconnecting; replacing the container at the same address must then
    // recover through new connections on every pool/counterpart.
    container.pause();
    let started = Instant::now();
    let error = timeout(Duration::from_secs(2), kv_a.ping())
        .await
        .expect("health ping must time out and answer within 2s while Redis is paused")
        .expect_err("health ping must fail while Redis is paused");
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(error.user_message().contains("Redis is unavailable"), "{error}");
    // The dead connection was dropped, so the next health ping answers
    // immediately from the reconnecting state instead of waiting again.
    let started = Instant::now();
    let error = timeout(Duration::from_secs(2), kv_a.ping())
        .await
        .expect("second health ping must answer within 2s while reconnecting")
        .expect_err("health ping must keep failing while Redis is paused");
    assert!(started.elapsed() < Duration::from_millis(500), "second health ping took {:?}", started.elapsed());
    assert!(error.user_message().contains("Redis is unavailable"), "{error}");

    // Trigger the same bounded-timeout invalidation on the other raw pool and
    // KV store so all four independent connections are waiting to reconnect.
    for (label, pool) in [("A", &mut pool_a), ("B", &mut pool_b)] {
        let result = timeout(Duration::from_secs(4), kyomi_core::redis::ping(pool))
            .await
            .unwrap_or_else(|_| panic!("pool {label} ping hung while Redis was paused"));
        assert!(result.is_err(), "pool {label} ping must fail while Redis is paused");
    }
    let result = timeout(Duration::from_secs(2), kv_b.ping())
        .await
        .expect("kv B health ping must answer within 2s while Redis is paused");
    assert!(result.is_err(), "kv B ping must fail while Redis is paused");

    container.replace_at_same_address(&image, redis_port);
    let replaced_accepted_at = wait_until_redis_accepts(&url).await;

    let replaced_deadline = replaced_accepted_at + Duration::from_secs(5);
    pool_recovers_within(&mut pool_a, replaced_deadline)
        .await
        .unwrap_or_else(|error| panic!("pool A after silent death: {error}"));
    pool_recovers_within(&mut pool_b, replaced_deadline)
        .await
        .unwrap_or_else(|error| panic!("pool B after silent death: {error}"));
    kv_recovers_within(&kv_a, replaced_deadline)
        .await
        .unwrap_or_else(|error| panic!("kv A after silent death: {error}"));
    kv_recovers_within(&kv_b, replaced_deadline)
        .await
        .unwrap_or_else(|error| panic!("kv B after silent death: {error}"));
    assert!(
        replaced_accepted_at.elapsed() < Duration::from_secs(5),
        "silent-death recovery took {:?} after replacement accepted connections",
        replaced_accepted_at.elapsed()
    );

    kv_a.set(&key, "replaced", Some(30)).await.expect("kv A set after replacement");
    assert_eq!(
        kv_a.get(&key).await.expect("kv A get after replacement"),
        Some("replaced".into())
    );
}
