// SPDX-License-Identifier: AGPL-3.0-or-later

//! WebSocket connection manager with optional Redis pub/sub for multi-replica delivery.
//!
//! Each pod tracks its local WebSocket connections in a `DashMap`.
//!
//! Two operating modes:
//! - **Multi-replica** (`REDIS_URL` set): Cross-pod delivery goes through Redis
//!   PUBLISH/SUBSCRIBE on `ws:user:{user_id}`. Each user with at least one local
//!   connection has a background Redis subscriber. Subscriber delivers incoming
//!   messages to all local WS connections for that user. When the last connection
//!   for a user closes, the subscriber is cancelled.
//! - **Single-instance** (`REDIS_URL` absent): Messages are delivered directly
//!   to local connections — no pub/sub overhead, no external dependency.

use std::collections::HashSet;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use dashmap::DashMap;
use kyomi_core::{DbPool, RedisPool, WebSocketMessage};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

/// Maximum number of WebSocket connections allowed per user.
/// Prevents a single user from exhausting server resources.
const MAX_CONNECTIONS_PER_USER: usize = 10;

/// Capacity of the bounded mpsc channel between the WebSocket manager
/// and each connection's outbound task. If the client can't keep up and
/// the buffer fills, new messages are dropped (back-pressure).
const WS_CHANNEL_CAPACITY: usize = 256;

/// Sender half of an mpsc channel — the WS endpoint writes received
/// `axum::extract::ws::Message` items to this.
pub type WsSender = mpsc::Sender<String>;

/// Monotonically increasing ID for connection deduplication.
static NEXT_CONNECTION_ID: AtomicU64 = AtomicU64::new(1);

/// A tracked WebSocket connection (sender + unique ID).
#[derive(Debug, Clone)]
pub struct TrackedConnection {
    pub id: u64,
    pub sender: WsSender,
}

impl PartialEq for TrackedConnection {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Eq for TrackedConnection {}

impl Hash for TrackedConnection {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.id.hash(state);
    }
}

/// Redis pub/sub channel prefix for user messages.
const REDIS_CHANNEL_PREFIX: &str = "ws:user:";

/// Number of per-user lifecycle lock shards. Same-user connect/disconnect
/// serialize; different users rarely collide.
const USER_LOCK_SHARDS: usize = 64;

/// Internal shared state behind Arc (cheap clones).
struct Inner {
    /// Local WS connections per user_id.
    connections: DashMap<String, HashSet<TrackedConnection>>,
    /// Active Redis subscriber tasks per user_id.
    subscribers: DashMap<String, JoinHandle<()>>,
    /// Serializes `connect`/`disconnect` connection changes with subscriber
    /// start/stop per user (hashed into stripes). Always acquired before
    /// either DashMap, never while a DashMap guard is held; stale-sender
    /// cleanup in `deliver_to_local_user` does not take it.
    user_locks: Vec<Mutex<()>>,
    /// `Some` = multi-replica mode (Redis pub/sub enabled).
    /// `None` = single-instance mode (direct local delivery, no pub/sub).
    /// Tuple is (RedisPool for PUBLISH, redis_url for subscriber connections).
    redis: Option<(RedisPool, String)>,
    /// Database pool (for broadcast_to_workspace — queries workspace_users).
    db: DbPool,
}

/// Unified WebSocket manager. Cheaply cloneable (inner Arc).
#[derive(Clone)]
pub struct WebSocketManager {
    inner: Arc<Inner>,
}

/// Explicit origin for user-targeted workspace events, independent of socket scope.
#[derive(Clone, Copy)]
pub struct WorkspaceMessageContext<'a> {
    manager: &'a WebSocketManager,
    workspace_id: &'a str,
}

impl WorkspaceMessageContext<'_> {
    pub async fn send_to_user(&self, user_id: &str, message: WebSocketMessage) {
        self.manager
            .send_to_user(user_id, message.with_workspace(self.workspace_id))
            .await;
    }
}

impl WebSocketManager {
    /// Bind user-targeted events to their originating workspace.
    pub fn for_workspace<'a>(&'a self, workspace_id: &'a str) -> WorkspaceMessageContext<'a> {
        WorkspaceMessageContext {
            manager: self,
            workspace_id,
        }
    }

    /// Create a new manager.
    ///
    /// Pass `Some((pool, url))` to enable multi-replica Redis pub/sub mode.
    /// Pass `None` to run in single-instance mode with direct local delivery.
    pub fn new(redis: Option<(RedisPool, String)>, db: DbPool) -> Self {
        Self {
            inner: Arc::new(Inner {
                connections: DashMap::new(),
                subscribers: DashMap::new(),
                user_locks: (0..USER_LOCK_SHARDS).map(|_| Mutex::new(())).collect(),
                redis,
                db,
            }),
        }
    }

    fn lock_user(&self, user_id: &str) -> std::sync::MutexGuard<'_, ()> {
        let mut hasher = DefaultHasher::new();
        user_id.hash(&mut hasher);
        let shard = (hasher.finish() as usize) % self.inner.user_locks.len();
        self.inner.user_locks[shard]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Get a clone of the Redis connection pool, if Redis is configured.
    pub fn redis_pool(&self) -> Option<RedisPool> {
        self.inner.redis.as_ref().map(|(pool, _)| pool.clone())
    }

    /// Register a new WebSocket connection for a user.
    ///
    /// Returns `Ok((connection_id, Receiver))` on success, or `Err(())` if the
    /// user has reached `MAX_CONNECTIONS_PER_USER`. The caller should forward
    /// items from the receiver to the actual WebSocket sink.
    ///
    /// Starts a Redis subscriber if this is the first connection for the user.
    pub fn connect(&self, user_id: &str) -> Result<(u64, mpsc::Receiver<String>), String> {
        // Serialize the connection change and subscriber check/start with
        // disconnect for this user, so a subscriber cannot be started after
        // the last disconnect saw none and cannot be started twice.
        let _user_lock = self.lock_user(user_id);
        // Prune stale connections before checking the limit.
        // A connection is stale when its mpsc sender is closed (the outbound
        // task dropped the receiver — e.g., after a server restart killed the
        // TCP socket). Without this, dead connections count toward the limit
        // and block new connections indefinitely.
        if let Some(mut conns) = self.inner.connections.get_mut(user_id) {
            let before = conns.len();
            conns.retain(|c| !c.sender.is_closed());
            let pruned = before - conns.len();
            if pruned > 0 {
                tracing::info!(
                    user_id,
                    pruned,
                    remaining = conns.len(),
                    "Pruned stale WebSocket connections"
                );
            }
        }

        // Enforce per-user connection limit.
        if let Some(conns) = self.inner.connections.get(user_id)
            && conns.len() >= MAX_CONNECTIONS_PER_USER
        {
            tracing::warn!(
                user_id,
                limit = MAX_CONNECTIONS_PER_USER,
                "WebSocket connection rejected: per-user limit reached"
            );
            return Err("per-user connection limit reached".into());
        }

        let conn_id = NEXT_CONNECTION_ID.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel(WS_CHANNEL_CAPACITY);

        let conn = TrackedConnection {
            id: conn_id,
            sender: tx,
        };

        // Add to local connections.
        self.inner
            .connections
            .entry(user_id.to_string())
            .or_default()
            .insert(conn);

        // Start Redis subscriber if first connection for this user (multi-replica mode only).
        if self.inner.redis.is_some() && !self.inner.subscribers.contains_key(user_id) {
            self.start_redis_subscriber(user_id);
        }

        // Send heartbeat immediately (directly, not via Redis).
        let heartbeat = WebSocketMessage::new(kyomi_core::MessageType::Heartbeat);
        if let Ok(json) = serde_json::to_string(&heartbeat) {
            self.deliver_to_local_user(user_id, &json);
        }

        Ok((conn_id, rx))
    }

    /// Unregister a WebSocket connection.
    ///
    /// If this was the last connection for the user, cancels the Redis subscriber.
    /// Serialized with `connect` by the per-user lifecycle lock, so the last
    /// disconnect and subscriber abort cannot interleave with a new first
    /// connection's subscriber start.
    pub fn disconnect(&self, user_id: &str, connection_id: u64) {
        let _user_lock = self.lock_user(user_id);
        // Step 1: Remove the specific connection (holds shard write lock during get_mut).
        if let Some(mut conns) = self.inner.connections.get_mut(user_id) {
            conns.retain(|c| c.id != connection_id);
        }

        // Step 2: Remove the entry only if still empty.
        let removed_last = self
            .inner
            .connections
            .remove_if(user_id, |_, conns| conns.is_empty())
            .is_some();

        if removed_last
            && self.inner.redis.is_some()
            && let Some((_, handle)) = self.inner.subscribers.remove(user_id)
        {
            handle.abort();
        }
    }

    /// Send an account notice or an already scoped message to a user.
    /// Workspace emitters should use `for_workspace` to supply their origin;
    /// the socket outbound boundary rejects workspace messages without it.
    ///
    /// In multi-replica mode (Redis configured): publishes via Redis so all pods receive it.
    /// In single-instance mode (no Redis): delivers directly to local connections.
    pub async fn send_to_user(&self, user_id: &str, message: WebSocketMessage) {
        if let Err(error) = self.try_send_to_user(user_id, message).await {
            tracing::error!(%error, "WebSocket notification failed");
        }
    }

    /// Fallible notification submission for durable callers. A delivery failure never
    /// changes the committed journal; readers can recover from database snapshots.
    pub async fn try_send_to_user(&self, user_id: &str, message: WebSocketMessage) -> Result<(), String> {
        let json = serde_json::to_string(&message).map_err(|error| error.to_string())?;
        if let Some((redis, _)) = &self.inner.redis {
            let channel = format!("{REDIS_CHANNEL_PREFIX}{user_id}");
            let mut conn = redis.clone();
            redis::cmd("PUBLISH").arg(&channel).arg(&json).query_async::<i64>(&mut conn)
                .await.map_err(|error| error.to_string())?;
        } else {
            self.deliver_to_local_user(user_id, &json);
        }
        Ok(())
    }

    /// Broadcast a message to all members of a workspace (via Redis PUBLISH for each).
    ///
    /// Optionally excludes one user (typically the sender).
    pub async fn broadcast_to_workspace(
        &self,
        workspace_id: &str,
        message: WebSocketMessage,
        exclude_user_id: Option<&str>,
    ) {
        let message = message.with_workspace(workspace_id);
        // Query workspace members from DB.
        let members: Vec<(String,)> = match kyomi_core::db_fetch_all!(
            &self.inner.db,
            (String,),
            "SELECT user_id FROM workspace_users WHERE workspace_id = $1",
            workspace_id
        ) {
            Ok(rows) => rows,
            Err(e) => {
                tracing::error!("Failed to query workspace members for broadcast: {e}");
                return;
            }
        };

        for (member_user_id,) in members {
            if exclude_user_id == Some(member_user_id.as_str()) {
                continue;
            }
            self.send_to_user(&member_user_id, message.clone()).await;
        }
    }

    /// Get the count of local connections across all users on this pod.
    pub fn local_connection_count(&self) -> usize {
        self.inner
            .connections
            .iter()
            .map(|entry| entry.value().len())
            .sum()
    }

    /// Start a Redis subscriber for a user. Runs in a background tokio task.
    ///
    /// The subscriber keeps reconnecting and resubscribing on the steady
    /// reconnect schedule while the connection is unavailable, and its
    /// heartbeat replaces a connection that died without closing.
    ///
    /// Only called when `self.inner.redis.is_some()` from `connect` while
    /// holding the user's lifecycle lock.
    fn start_redis_subscriber(&self, user_id: &str) {
        let (_, redis_url) = match &self.inner.redis {
            Some(r) => r,
            None => unreachable!("start_redis_subscriber called without Redis configured"),
        };
        let user_id_owned = user_id.to_string();
        let channel = format!("{REDIS_CHANNEL_PREFIX}{user_id_owned}");
        let redis_url = redis_url.clone();
        let manager = self.clone();

        let handle = tokio::spawn(async move {
            let user_id = user_id_owned;
            loop {
                let mut pubsub =
                    kyomi_core::redis::open_pubsub_with_retry(&redis_url, &[channel.as_str()])
                        .await;
                tracing::debug!("Redis subscriber started for {user_id} on {channel}");
                while let Some(msg) = pubsub.next_message().await {
                    let payload: String = match msg.get_payload() {
                        Ok(p) => p,
                        Err(e) => {
                            tracing::warn!("Bad Redis pub/sub payload for {user_id}: {e}");
                            continue;
                        }
                    };
                    manager.deliver_to_local_user(&user_id, &payload);
                }
                tracing::debug!(
                    user_id,
                    channel = %channel,
                    "Redis subscriber connection ended; reconnecting"
                );
            }
        });

        self.inner.subscribers.insert(user_id.to_string(), handle);
    }

    /// Deliver a JSON-encoded message to all local WebSocket connections for a user.
    ///
    /// Uses `try_send` — if a connection's bounded channel is full (client can't
    /// keep up), the message is dropped for that connection rather than blocking.
    /// Cleans up stale (closed) connections.
    fn deliver_to_local_user(&self, user_id: &str, json: &str) {
        let mut stale_ids: Vec<u64> = Vec::new();

        if let Some(conns) = self.inner.connections.get(user_id) {
            for conn in conns.value().iter() {
                match conn.sender.try_send(json.to_string()) {
                    Ok(()) => {}
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        stale_ids.push(conn.id);
                    }
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        tracing::warn!(
                            user_id,
                            connection_id = conn.id,
                            "WebSocket send buffer full, dropping message"
                        );
                    }
                }
            }
        }

        // Clean up stale connections.
        if !stale_ids.is_empty()
            && let Some(mut conns) = self.inner.connections.get_mut(user_id)
        {
            conns.retain(|c| !stale_ids.contains(&c.id));
        }
    }
}

impl std::fmt::Debug for WebSocketManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebSocketManager")
            .field("local_users", &self.inner.connections.len())
            .field("local_connections", &self.local_connection_count())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::test_pool;
    use std::sync::mpsc as std_mpsc;
    use std::time::Duration;

    /// Run `operation` on another thread and assert it does not finish until
    /// the caller releases the user's lifecycle lock.
    fn assert_waits_for_lifecycle_lock(
        manager: &WebSocketManager,
        user_id: &str,
        operation: impl FnOnce() + Send + 'static,
    ) {
        let guard = manager.lock_user(user_id);
        let (started_tx, started_rx) = std_mpsc::channel();
        let (done_tx, done_rx) = std_mpsc::channel();
        let handle = std::thread::spawn(move || {
            started_tx.send(()).expect("signal worker start");
            operation();
            done_tx.send(()).expect("signal worker completion");
        });
        started_rx.recv().expect("worker started");
        assert!(
            matches!(
                done_rx.recv_timeout(Duration::from_millis(200)),
                Err(std_mpsc::RecvTimeoutError::Timeout)
            ),
            "operation completed while the per-user lifecycle lock was held"
        );
        drop(guard);
        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("operation completes after the lifecycle lock is released");
        handle.join().expect("worker thread");
    }

    /// KYO-1084: connect and disconnect must serialize on the same per-user
    /// lifecycle lock so the last disconnect cannot abort a subscriber a new
    /// connect is starting, and two first connects cannot start duplicates.
    #[test]
    fn connect_and_disconnect_wait_for_user_lifecycle_lock() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build test runtime");
        let db = runtime.block_on(test_pool());
        let manager = WebSocketManager::new(None, db);
        let user_id = "lifecycle-lock-user";

        let connect_manager = manager.clone();
        assert_waits_for_lifecycle_lock(&manager, user_id, move || {
            connect_manager.connect(user_id).expect("connect");
        });
        assert_eq!(manager.local_connection_count(), 1);
        let connection_id = {
            let connections = manager
                .inner
                .connections
                .get(user_id)
                .expect("connection entry");
            connections.iter().next().expect("connection").id
        };

        let disconnect_manager = manager.clone();
        assert_waits_for_lifecycle_lock(&manager, user_id, move || {
            disconnect_manager.disconnect(user_id, connection_id);
        });
        assert_eq!(manager.local_connection_count(), 0);
    }
}
