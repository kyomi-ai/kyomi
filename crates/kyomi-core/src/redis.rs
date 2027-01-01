// SPDX-License-Identifier: AGPL-3.0-or-later

//! Redis connection pool built on the `redis` crate.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use futures_util::{FutureExt, StreamExt};
use redis::aio::{ConnectionLike, MultiplexedConnection, PubSubSink, PubSubStream};
use redis::{Cmd, Pipeline, RedisFuture, Value};

/// Upper bound on the *initial* connection attempt made by [`create_pool`].
///
/// Startup against an unreachable Redis must still fail fast (KYO-252), so
/// construction is bounded independently of the steady reconnect loop.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum time for one TCP/TLS connection attempt, including a reconnect.
///
/// A slow TLS handshake on a busy machine must be able to finish; 2 seconds
/// leaves headroom while keeping recovery under the 5-second bound.
const CONNECTION_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(2);

/// Maximum time an ordinary Redis request waits before failing.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(3);

/// Maximum time the health check's PING waits.
pub(crate) const HEALTH_PING_TIMEOUT: Duration = Duration::from_secs(1);

/// Reconnect attempts wait a jittered 1-2 seconds between tries.
const RECONNECT_DELAY_MIN_MS: u64 = 1_000;
const RECONNECT_DELAY_MAX_MS: u64 = 2_000;

/// How often an idle pub/sub connection is checked with PING so a connection
/// that died without closing is noticed and replaced.
const SUBSCRIBE_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);

struct PoolState {
    connection: Option<MultiplexedConnection>,
    generation: u64,
    reconnecting: bool,
    checking: bool,
}

struct PoolInner {
    client: redis::Client,
    config: redis::AsyncConnectionConfig,
    db: i64,
    state: Mutex<PoolState>,
}

/// Shared Redis connection pool.
///
/// One pool owns one live multiplexed connection and one shared reconnect
/// loop. A failed reconnect waits a jittered 1-2 seconds, so many servers
/// together send at most one attempt per 1-2s each — not a flood — while
/// startup remains separately bounded by [`CONNECT_TIMEOUT`]. Every command
/// is bounded; on timeout a single PING on the same connection decides
/// whether to keep it, so one slow request does not cut off everyone.
#[derive(Clone)]
pub struct RedisPool {
    inner: Arc<PoolInner>,
}

fn format_duration(duration: Duration) -> String {
    format!("{}s", duration.as_secs())
}

fn timeout_error(timeout: Duration) -> redis::RedisError {
    std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        format!("redis request timed out after {}", format_duration(timeout)),
    )
    .into()
}

fn reconnecting_error() -> redis::RedisError {
    std::io::Error::new(
        std::io::ErrorKind::NotConnected,
        "Redis is unavailable: reconnecting",
    )
    .into()
}

/// Log a Redis failure detail server-side and return the fixed client-facing
/// `ServiceUnavailable` error, so addresses, credentials and channel names
/// never reach responses.
pub fn unavailable(cause: impl std::fmt::Display) -> crate::Error {
    tracing::warn!(error = %cause, "Redis is unavailable");
    crate::Error::ServiceUnavailable("Redis is unavailable".into())
}

/// Map a Redis failure for callers that return `kyomi_core::Result`.
///
/// I/O errors and timeouts mean the service is unavailable; other server-side
/// errors keep the existing internal-error treatment.
pub(crate) fn map_redis_error(error: redis::RedisError) -> crate::Error {
    if error.is_io_error()
        || error.is_timeout()
        || error.kind() == redis::ErrorKind::BusyLoadingError
    {
        unavailable(error)
    } else {
        crate::Error::Internal(format!("redis error: {error}"))
    }
}

fn is_connection_failure(error: &redis::RedisError) -> bool {
    error.is_io_error() || error.is_timeout() || error.is_unrecoverable_error()
}

fn is_transient_connect_error(error: &redis::RedisError) -> bool {
    error.is_io_error() || error.is_timeout() || error.kind() == redis::ErrorKind::BusyLoadingError
}

/// Sleep the steady, jittered delay before reconnecting or resubscribing.
async fn wait_for_reconnect() {
    use rand::Rng;
    let delay_ms = rand::rng().random_range(RECONNECT_DELAY_MIN_MS..=RECONNECT_DELAY_MAX_MS);
    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
}

async fn reconnect_loop(weak: Weak<PoolInner>) {
    loop {
        let Some(inner) = weak.upgrade() else {
            return;
        };
        match inner
            .client
            .get_multiplexed_async_connection_with_config(&inner.config)
            .await
        {
            Ok(connection) => {
                {
                    let mut state = inner.state.lock().expect("Redis pool state lock poisoned");
                    state.connection = Some(connection);
                    state.generation += 1;
                    state.reconnecting = false;
                    state.checking = false;
                }
                tracing::info!("Redis connection re-established");
                return;
            }
            Err(error) => {
                tracing::debug!(error = %error, "Redis reconnect attempt failed");
            }
        }
        drop(inner);
        wait_for_reconnect().await;
    }
}

fn invalidate_and_reconnect(
    inner: &Arc<PoolInner>,
    generation: u64,
    cause: &redis::RedisError,
) {
    let start_loop = {
        let mut state = inner.state.lock().expect("Redis pool state lock poisoned");
        if state.generation != generation {
            return;
        }
        state.connection = None;
        state.generation += 1;
        state.checking = false;
        if state.reconnecting {
            false
        } else {
            state.reconnecting = true;
            true
        }
    };
    if !start_loop {
        return;
    }
    // redis 0.29.5's `ConnectionManager` only reconnects when a command
    // returns an unrecoverable error; its response_timeout becomes
    // io::ErrorKind::TimedOut (RetryMethod::RetryImmediately), which does
    // not trigger reconnect, and a caller-side timeout drops the call
    // before it sees any error. This pool therefore owns invalidation.
    tracing::warn!(error = %cause, "Redis connection lost; reconnecting");
    let weak = Arc::downgrade(inner);
    tokio::spawn(reconnect_loop(weak));
}

/// One PING check on a connection whose request just timed out. Serialized by
/// `PoolState::checking`; only a missing or connection-level failed answer
/// drops the connection, so a single slow request cannot cut off everyone.
async fn connection_health_check(
    weak: Weak<PoolInner>,
    generation: u64,
    mut connection: MultiplexedConnection,
) {
    let cmd = redis::cmd("PING");
    let outcome = tokio::time::timeout(
        REQUEST_TIMEOUT,
        ConnectionLike::req_packed_command(&mut connection, &cmd),
    )
    .await;
    let result = match outcome {
        Ok(Ok(value)) => value.extract_error().map(|_| ()),
        Ok(Err(error)) => Err(error),
        Err(_) => Err(timeout_error(REQUEST_TIMEOUT)),
    };
    let Some(inner) = weak.upgrade() else {
        return;
    };
    match result {
        Ok(()) => {
            let mut state = inner.state.lock().expect("Redis pool state lock poisoned");
            if state.generation == generation {
                state.checking = false;
            }
        }
        Err(error) if is_connection_failure(&error) => {
            invalidate_and_reconnect(&inner, generation, &error);
        }
        Err(_) => {
            let mut state = inner.state.lock().expect("Redis pool state lock poisoned");
            if state.generation == generation {
                state.checking = false;
            }
        }
    }
}

impl RedisPool {
    fn snapshot(&self) -> Option<(MultiplexedConnection, u64)> {
        let state = self.inner.state.lock().expect("Redis pool state lock poisoned");
        state.connection.clone().map(|conn| (conn, state.generation))
    }

    fn schedule_health_check(&self, generation: u64, connection: MultiplexedConnection) {
        let start = {
            let mut state = self.inner.state.lock().expect("Redis pool state lock poisoned");
            if state.generation == generation && state.connection.is_some() && !state.checking {
                state.checking = true;
                true
            } else {
                false
            }
        };
        if start {
            let weak = Arc::downgrade(&self.inner);
            tokio::spawn(connection_health_check(weak, generation, connection));
        }
    }

    async fn run_packed_command(
        &self,
        cmd: &Cmd,
        limit: Duration,
    ) -> redis::RedisResult<Value> {
        let Some((mut connection, generation)) = self.snapshot() else {
            return Err(reconnecting_error());
        };
        let outcome = tokio::time::timeout(
            limit,
            ConnectionLike::req_packed_command(&mut connection, cmd),
        )
        .await;
        match outcome {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) => {
                if is_connection_failure(&error) {
                    invalidate_and_reconnect(&self.inner, generation, &error);
                }
                Err(error)
            }
            Err(_) => {
                self.schedule_health_check(generation, connection);
                Err(timeout_error(limit))
            }
        }
    }

    async fn run_packed_commands(
        &self,
        pipeline: &Pipeline,
        offset: usize,
        count: usize,
        limit: Duration,
    ) -> redis::RedisResult<Vec<Value>> {
        let Some((mut connection, generation)) = self.snapshot() else {
            return Err(reconnecting_error());
        };
        let outcome = tokio::time::timeout(
            limit,
            ConnectionLike::req_packed_commands(&mut connection, pipeline, offset, count),
        )
        .await;
        match outcome {
            Ok(Ok(values)) => Ok(values),
            Ok(Err(error)) => {
                if is_connection_failure(&error) {
                    invalidate_and_reconnect(&self.inner, generation, &error);
                }
                Err(error)
            }
            Err(_) => {
                self.schedule_health_check(generation, connection);
                Err(timeout_error(limit))
            }
        }
    }
}

impl ConnectionLike for RedisPool {
    fn req_packed_command<'a>(&'a mut self, cmd: &'a Cmd) -> RedisFuture<'a, Value> {
        async move { self.run_packed_command(cmd, REQUEST_TIMEOUT).await }.boxed()
    }

    fn req_packed_commands<'a>(
        &'a mut self,
        cmd: &'a Pipeline,
        offset: usize,
        count: usize,
    ) -> RedisFuture<'a, Vec<Value>> {
        async move {
            self.run_packed_commands(cmd, offset, count, REQUEST_TIMEOUT)
                .await
        }
        .boxed()
    }

    fn get_db(&self) -> i64 {
        self.inner.db
    }
}

/// Create a Redis connection pool from the given URL.
///
/// The pool keeps at most one connection and one reconnect loop, retrying
/// forever at a jittered 1-2 second interval (with a 2-second attempt bound).
/// A request timeout leaves the connection in use unless one follow-up PING
/// times out or fails at the connection level. Startup still fails fast:
/// construction is bounded by [`CONNECT_TIMEOUT`].
pub async fn create_pool(redis_url: &str) -> crate::Result<RedisPool> {
    let client = redis::Client::open(redis_url)
        .map_err(|e| crate::Error::Internal(format!("invalid redis URL: {e}")))?;

    // `ConnectionAddr`'s `Display` is `host:port` (or a unix socket path) and
    // never includes credentials — unlike `redis_url` itself, which may
    // carry `redis://:password@host:port`. Use it in error messages instead
    // of the raw URL so a misconfigured/unreachable Redis never leaks a
    // password into logs or a propagated error.
    let addr = client.get_connection_info().addr.to_string();
    let db = client.get_connection_info().redis.db;
    let config = redis::AsyncConnectionConfig::new()
        .set_connection_timeout(CONNECTION_ATTEMPT_TIMEOUT);

    let connection = tokio::time::timeout(CONNECT_TIMEOUT, async {
        loop {
            match client
                .get_multiplexed_async_connection_with_config(&config)
                .await
            {
                Ok(connection) => return Ok::<_, redis::RedisError>(connection),
                Err(error) if is_transient_connect_error(&error) => {
                    wait_for_reconnect().await;
                }
                Err(error) => return Err(error),
            }
        }
    })
    .await
    .map_err(|_| {
        crate::Error::Internal(format!(
            "redis connection to {addr} timed out after {}s",
            CONNECT_TIMEOUT.as_secs()
        ))
    })?
    .map_err(|error| {
        crate::Error::Internal(format!("redis connection to {addr} failed: {error}"))
    })?;

    tracing::info!("Redis connection pool ready");
    Ok(RedisPool {
        inner: Arc::new(PoolInner {
            client,
            config,
            db,
            state: Mutex::new(PoolState {
                connection: Some(connection),
                generation: 1,
                reconnecting: false,
                checking: false,
            }),
        }),
    })
}

/// Run a PING command with an explicit timeout — useful for health endpoints.
pub(crate) async fn ping_with_timeout(
    conn: &mut RedisPool,
    timeout: Duration,
) -> crate::Result<()> {
    let cmd = redis::cmd("PING");
    let value = conn
        .run_packed_command(&cmd, timeout)
        .await
        .map_err(map_redis_error)?;
    let _: String = redis::from_owned_redis_value(value.extract_error().map_err(map_redis_error)?)
        .map_err(map_redis_error)?;
    Ok(())
}

/// Run a PING command — useful for health endpoints and tests.
pub async fn ping(conn: &mut RedisPool) -> crate::Result<()> {
    ping_with_timeout(conn, REQUEST_TIMEOUT).await
}

/// PING reply on a pub/sub connection: RESP2 returns `["pong", ""]`, RESP3
/// returns `"PONG"`. Accept both shapes.
struct Pong;

impl redis::FromRedisValue for Pong {
    fn from_redis_value(value: &Value) -> redis::RedisResult<Self> {
        let invalid = || {
            redis::RedisError::from((
                redis::ErrorKind::TypeError,
                "unexpected Redis PING reply",
            ))
        };
        let is_pong = |value: &Value| match value {
            Value::SimpleString(reply) => reply.eq_ignore_ascii_case("pong"),
            Value::BulkString(bytes) => bytes.as_slice().eq_ignore_ascii_case(b"pong"),
            _ => false,
        };
        match value {
            Value::Array(items) => match items.first() {
                Some(first) if is_pong(first) => Ok(Self),
                _ => Err(invalid()),
            },
            _ if is_pong(value) => Ok(Self),
            _ => Err(invalid()),
        }
    }
}

/// A pub/sub connection that notices a connection which died without closing.
///
/// The heartbeat is an ordinary PING on the same connection, bounded by the
/// ordinary request timeout. A plain `PubSub` stream only ends when its driver
/// sees a closed socket; if the Redis machine disappears the socket can stay
/// open and idle forever, so the periodic PING is what turns that silent death
/// into a reconnect.
pub struct RedisPubSub {
    sink: PubSubSink,
    stream: PubSubStream,
    heartbeat: tokio::time::Interval,
}

impl RedisPubSub {
    /// Return the next message, or `None` when the connection closed or its
    /// heartbeat timed out and the caller should reconnect and resubscribe.
    pub async fn next_message(&mut self) -> Option<redis::Msg> {
        let Self {
            sink,
            stream,
            heartbeat,
        } = self;
        loop {
            tokio::select! {
                message = stream.next() => return message,
                _ = heartbeat.tick() => {
                    match tokio::time::timeout(REQUEST_TIMEOUT, sink.ping::<Pong>()).await {
                        Ok(Ok(_)) => {}
                        Ok(Err(error)) if is_connection_failure(&error) => {
                            tracing::warn!(error = %error, "Redis pub/sub heartbeat failed");
                            return None;
                        }
                        Ok(Err(error)) => {
                            // A server error such as LOADING proves the
                            // connection is alive; keep it and try next tick.
                            tracing::debug!(
                                error = %error,
                                "Redis pub/sub heartbeat returned a server error; keeping connection"
                            );
                        }
                        Err(_) => {
                            tracing::warn!(
                                timeout_secs = REQUEST_TIMEOUT.as_secs(),
                                "Redis pub/sub heartbeat timed out"
                            );
                            return None;
                        }
                    }
                }
            }
        }
    }
}

/// Open a bounded pub/sub connection and subscribe it to `channels`.
///
/// The connection attempt (including TLS) is limited by
/// [`CONNECTION_ATTEMPT_TIMEOUT`], and each SUBSCRIBE by [`REQUEST_TIMEOUT`],
/// so requests that need Redis fail fast while it is away and background
/// subscribers can retry on a steady schedule.
pub async fn open_pubsub(redis_url: &str, channels: &[&str]) -> crate::Result<RedisPubSub> {
    let client = redis::Client::open(redis_url)
        .map_err(|e| crate::Error::Internal(format!("invalid redis URL: {e}")))?;
    let addr = client.get_connection_info().addr.to_string();

    let mut pubsub = tokio::time::timeout(CONNECTION_ATTEMPT_TIMEOUT, client.get_async_pubsub())
        .await
        .map_err(|_| {
            unavailable(format!(
                "pub/sub connection to {addr} timed out after {}",
                format_duration(CONNECTION_ATTEMPT_TIMEOUT)
            ))
        })?
        .map_err(|error| unavailable(format!("pub/sub connection to {addr} failed: {error}")))?;

    for channel in channels {
        tokio::time::timeout(REQUEST_TIMEOUT, pubsub.subscribe(*channel))
            .await
            .map_err(|_| {
                unavailable(format!(
                    "SUBSCRIBE to {channel} timed out after {}",
                    format_duration(REQUEST_TIMEOUT)
                ))
            })?
            .map_err(|error| unavailable(format!("SUBSCRIBE to {channel} failed: {error}")))?;
    }

    let (sink, stream) = pubsub.split();
    let heartbeat = tokio::time::interval_at(
        tokio::time::Instant::now() + SUBSCRIBE_HEARTBEAT_INTERVAL,
        SUBSCRIBE_HEARTBEAT_INTERVAL,
    );
    Ok(RedisPubSub {
        sink,
        stream,
        heartbeat,
    })
}

/// Held by the one subscriber per process that is watching for Redis.
static SUBSCRIBE_PROBE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// How many times a watch has found Redis answering.
static SUBSCRIBE_RECOVERIES: AtomicU64 = AtomicU64::new(0);

/// Whether Redis answers a PING on a new connection.
async fn answers(redis_url: &str) -> bool {
    let Ok(client) = redis::Client::open(redis_url) else {
        return false;
    };
    let ping = async {
        let mut connection = client.get_multiplexed_async_connection().await?;
        redis::cmd("PING").query_async::<String>(&mut connection).await
    };
    matches!(tokio::time::timeout(CONNECTION_ATTEMPT_TIMEOUT, ping).await, Ok(Ok(_)))
}

/// Return once Redis answers again. However many subscribers are waiting,
/// one of them asks, on the jittered 1-2s delay; the rest queue behind it
/// and all leave as soon as it gets an answer.
async fn wait_until_redis_answers(redis_url: &str, recoveries_seen: u64) {
    let _probe = SUBSCRIBE_PROBE.lock().await;
    if SUBSCRIBE_RECOVERIES.load(Ordering::Acquire) != recoveries_seen {
        return;
    }
    loop {
        wait_for_reconnect().await;
        if answers(redis_url).await {
            break;
        }
    }
    SUBSCRIBE_RECOVERIES.fetch_add(1, Ordering::Release);
}

/// Open a pub/sub connection, retrying until it succeeds.
///
/// A first attempt never waits for anyone, so a slow one delays no other
/// subscriber. After a failure the subscribers of this server share one
/// watch on Redis, so an outage is not met with one retry per subscriber.
pub async fn open_pubsub_with_retry(redis_url: &str, channels: &[&str]) -> RedisPubSub {
    loop {
        let recoveries_seen = SUBSCRIBE_RECOVERIES.load(Ordering::Acquire);
        match open_pubsub(redis_url, channels).await {
            Ok(pubsub) => return pubsub,
            Err(error) => {
                tracing::warn!(error = %error, "Redis pub/sub subscribe failed; retrying");
                wait_until_redis_answers(redis_url, recoveries_seen).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::response::IntoResponse;

    use super::*;
    use crate::config::Config;

    #[test]
    fn loading_reply_is_service_unavailable_and_does_not_drop_the_connection() {
        let error = redis::RedisError::from((
            redis::ErrorKind::BusyLoadingError,
            "LOADING Redis is loading the dataset in memory",
        ));
        assert!(
            !is_connection_failure(&error),
            "a LOADING reply proves the connection is alive and must keep it"
        );
        let mapped = map_redis_error(error);
        assert!(matches!(&mapped, crate::Error::ServiceUnavailable(_)));
        assert_eq!(mapped.user_message(), "Redis is unavailable");
        assert_eq!(
            mapped.into_response().status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn a_stuck_subscribe_does_not_delay_other_subscribers() {
        // Accepts connections and never answers, so each attempt runs to its
        // time limit.
        let stuck = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind to port 0");
        let stuck_url = format!("redis://{}/0", stuck.local_addr().expect("read local_addr"));
        let blocked =
            tokio::spawn(async move { open_pubsub_with_retry(&stuck_url, &["kyo1084-stuck"]).await });
        let _held = stuck.accept().await.expect("the stuck attempt connects");

        let url = Config::test_config()
            .redis_url
            .unwrap_or_else(|| "redis://localhost:6380".into());
        tokio::time::timeout(
            Duration::from_secs(1),
            open_pubsub_with_retry(&url, &["kyo1084-healthy"]),
        )
        .await
        .expect("a healthy subscribe must not wait for a stuck one");
        blocked.abort();
    }

    #[tokio::test]
    async fn an_outage_is_watched_once_however_many_subscribers_wait() {
        use std::sync::atomic::{AtomicBool, AtomicUsize};
        const SUBSCRIBERS: usize = 50;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind to port 0");
        let url = format!("redis://{}/0", listener.local_addr().expect("read local_addr"));
        let upstream_url = Config::test_config()
            .redis_url
            .unwrap_or_else(|| "redis://localhost:6380".into());
        let upstream = redis::Client::open(upstream_url.as_str())
            .expect("test Redis URL")
            .get_connection_info()
            .addr
            .to_string();
        // Drops every connection until `up`, then passes them to Redis.
        let up = Arc::new(AtomicBool::new(false));
        let attempts = Arc::new(AtomicUsize::new(0));
        let (redis_up, seen) = (up.clone(), attempts.clone());
        let proxy = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                let (mut client, _) = listener.accept().await.expect("accept");
                seen.fetch_add(1, Ordering::SeqCst);
                if !redis_up.load(Ordering::SeqCst) {
                    continue;
                }
                let upstream = upstream.clone();
                connections.spawn(async move {
                    let mut server = tokio::net::TcpStream::connect(upstream)
                        .await
                        .expect("connect to test Redis");
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
                });
            }
        });

        let mut subscribers = tokio::task::JoinSet::new();
        for _ in 0..SUBSCRIBERS {
            let url = url.clone();
            subscribers
                .spawn(async move { open_pubsub_with_retry(&url, &["kyo1084-shared"]).await });
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
        let during_outage = attempts.load(Ordering::SeqCst);
        assert!(
            during_outage <= SUBSCRIBERS + 5,
            "one attempt each, then one shared watch; saw {during_outage}"
        );

        up.store(true, Ordering::SeqCst);
        tokio::time::timeout(Duration::from_secs(4), async {
            while let Some(joined) = subscribers.join_next().await {
                joined.expect("subscriber task");
            }
        })
        .await
        .expect("every subscriber reconnects once Redis is back");
        proxy.abort();
    }

    #[tokio::test]
    async fn open_pubsub_dead_port_hides_address_and_port() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind to port 0");
        let port = listener.local_addr().expect("read local_addr").port();
        drop(listener);

        let url = format!("redis://127.0.0.1:{port}/0");
        let error = open_pubsub(&url, &["kyo1084-channel"])
            .await
            .err()
            .expect("open_pubsub must fail against a dead port");
        assert!(matches!(&error, crate::Error::ServiceUnavailable(_)));
        assert_eq!(error.user_message(), "Redis is unavailable");
        let message = error.to_string();
        assert!(!message.contains("127.0.0.1"), "{message}");
        assert!(!message.contains(&port.to_string()), "{message}");
    }

    #[test]
    fn pubsub_pong_accepts_resp2_and_resp3_replies() {
        let accepts = |value: redis::Value| {
            <Pong as redis::FromRedisValue>::from_redis_value(&value).is_ok()
        };
        assert!(accepts(redis::Value::SimpleString("PONG".into())));
        assert!(accepts(redis::Value::BulkString(b"PONG".to_vec())));
        assert!(accepts(redis::Value::Array(vec![
            redis::Value::BulkString(b"pong".to_vec()),
            redis::Value::BulkString(Vec::new()),
        ])));
        assert!(accepts(redis::Value::Array(vec![
            redis::Value::SimpleString("pong".into()),
            redis::Value::SimpleString(String::new()),
        ])));
        assert!(!accepts(redis::Value::SimpleString("NOPE".into())));
    }

    #[tokio::test]
    async fn test_redis_connects() {
        let cfg = Config::test_config();
        let url = cfg.redis_url.as_deref().unwrap_or("redis://localhost:6381");
        let pool = create_pool(url).await;
        if pool.is_err() {
            eprintln!("skipping redis test — no Redis at {url}");
            return;
        }
        let mut pool = pool.unwrap();
        ping(&mut pool).await.expect("ping should succeed");
    }

    /// KYO-252: `create_pool()` against an unreachable Redis used to hang for
    /// ~473s — the old `ConnectionManager::new` retry strategy slept through
    /// ~301s of exponential backoff before giving up, on top of per-attempt
    /// time. This asserts `CONNECT_TIMEOUT` bounds wall-clock time, not just
    /// that the call eventually errors — that's the whole bug.
    #[tokio::test]
    async fn test_create_pool_fails_fast_against_unreachable_redis() {
        // Bind port 0 to get an OS-assigned free port, then drop the
        // listener so nothing is listening there. This is a reliable way to
        // get a definitely-dead port without hardcoding one that might
        // collide with something else on the box — and without touching
        // 6380, which is the live dev Redis instance.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind to port 0");
        let port = listener.local_addr().expect("read local_addr").port();
        drop(listener);

        let url = format!("redis://127.0.0.1:{port}/0");
        let start = std::time::Instant::now();
        let result = create_pool(&url).await;
        let elapsed = start.elapsed();

        assert!(
            result.is_err(),
            "expected create_pool to fail against a port nothing listens on"
        );
        assert!(
            elapsed < Duration::from_secs(10),
            "create_pool took {elapsed:?} to fail against a dead port — \
             should be bounded by CONNECT_TIMEOUT ({CONNECT_TIMEOUT:?}), \
             well under the 10s acceptance bound (was ~473s before KYO-252)"
        );
    }
}
