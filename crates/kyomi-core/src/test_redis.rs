// SPDX-License-Identifier: AGPL-3.0-or-later

//! Shared throwaway-Redis container support for the KYO-1084 restart tests.
//!
//! Only compiled for tests and the `test-helpers` feature. Tests opt in with
//! `KYOMI_TEST_REDIS_URL` and `KYOMI_TEST_REDIS_CONTAINER` and must point at
//! their own disposable container (never a shared dev Redis): these helpers
//! stop, pause, unpause, remove and recreate that container.

use std::process::Command;
use std::time::Duration;

use tokio::time::{Instant, sleep, timeout};

const REUSE_MSG: &str =
    "set KYOMI_TEST_REDIS_URL and KYOMI_TEST_REDIS_CONTAINER to a disposable Redis container";

pub fn redis_url() -> String {
    crate::env_vars::var(crate::env_name!("KYOMI_TEST_REDIS_URL"))
        .unwrap_or_else(|_| panic!("KYOMI_TEST_REDIS_URL must be set: {REUSE_MSG}"))
}

pub fn downtime_secs() -> u64 {
    crate::env_vars::var(crate::env_name!("KYOMI_TEST_REDIS_DOWNTIME_SECS"))
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(4)
}

pub fn redis_port(url: &str) -> u16 {
    url::Url::parse(url)
        .ok()
        .and_then(|parsed| parsed.port())
        .unwrap_or(6379)
}

#[derive(Clone, Copy)]
enum ContainerState {
    Running,
    Stopped,
    Paused,
    Removed,
}

pub struct RedisContainer {
    name: String,
    state: ContainerState,
}

impl RedisContainer {
    pub fn from_env() -> Self {
        let name = crate::env_vars::var(crate::env_name!("KYOMI_TEST_REDIS_CONTAINER"))
            .unwrap_or_else(|_| panic!("KYOMI_TEST_REDIS_CONTAINER must be set: {REUSE_MSG}"));
        Self::new(name)
    }

    pub fn new(name: String) -> Self {
        Self {
            name,
            state: ContainerState::Running,
        }
    }

    pub fn stop(&mut self) {
        docker(&["stop", "-t", "0", self.name.as_str()]);
        self.state = ContainerState::Stopped;
    }

    pub fn start(&mut self) {
        docker(&["start", self.name.as_str()]);
        self.state = ContainerState::Running;
    }

    pub fn pause(&mut self) {
        docker(&["pause", self.name.as_str()]);
        self.state = ContainerState::Paused;
    }

    pub fn unpause(&mut self) {
        docker(&["unpause", self.name.as_str()]);
        self.state = ContainerState::Running;
    }

    pub fn image(&self) -> String {
        docker(&[
            "inspect",
            "--format",
            "{{.Config.Image}}",
            self.name.as_str(),
        ])
    }

    /// Remove the (possibly paused) container and start a fresh one of the
    /// same image at the same host address.
    pub fn replace_at_same_address(&mut self, image: &str, port: u16) {
        let removed = Command::new("docker")
            .args(["rm", "-f", self.name.as_str()])
            .output()
            .expect("run docker rm");
        if !removed.status.success() {
            let _ = Command::new("docker")
                .args(["unpause", self.name.as_str()])
                .output();
            docker(&["rm", "-f", self.name.as_str()]);
        }
        self.state = ContainerState::Removed;
        let publish = format!("127.0.0.1:{port}:6379");
        docker(&[
            "run",
            "-d",
            "--name",
            self.name.as_str(),
            "--memory",
            "200m",
            "-p",
            publish.as_str(),
            image,
        ]);
        self.state = ContainerState::Running;
    }
}

impl Drop for RedisContainer {
    fn drop(&mut self) {
        let cleanup = match self.state {
            ContainerState::Running | ContainerState::Removed => None,
            ContainerState::Stopped => Some("start"),
            ContainerState::Paused => Some("unpause"),
        };
        if let Some(action) = cleanup {
            let _ = Command::new("docker")
                .args([action, self.name.as_str()])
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

/// Number of pub/sub subscribers on `channel`, queried through a fresh
/// short-lived connection; returns 0 while Redis is unreachable.
pub async fn pubsub_numsub(redis_url: &str, channel: &str) -> i64 {
    let Ok(client) = redis::Client::open(redis_url) else {
        return 0;
    };
    let probe = timeout(Duration::from_secs(1), async {
        let mut conn = client
            .get_multiplexed_async_connection_with_config(
                &redis::AsyncConnectionConfig::new()
                    .set_connection_timeout(Duration::from_millis(500)),
            )
            .await?;
        let counts: Vec<redis::Value> = redis::cmd("PUBSUB")
            .arg("NUMSUB")
            .arg(channel)
            .query_async(&mut conn)
            .await?;
        Ok::<_, redis::RedisError>(counts)
    })
    .await;
    match probe {
        Ok(Ok(counts)) => match counts.get(1) {
            Some(redis::Value::Int(n)) => *n,
            _ => 0,
        },
        _ => 0,
    }
}

/// Wait until a fresh, independent client gets a PING answer. That is the
/// moment Redis is accepting connections again, the baseline for the 5s bound.
pub async fn wait_until_redis_accepts(url: &str) -> Instant {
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
