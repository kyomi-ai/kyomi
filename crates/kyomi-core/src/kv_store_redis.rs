// SPDX-License-Identifier: AGPL-3.0-or-later

//! Redis-backed KVStore implementation.
//!
//! Wraps `redis::aio::ConnectionManager` (aliased as [`crate::RedisPool`])
//! which automatically reconnects on failures and is cheaply cloneable.

use redis::AsyncCommands;

use crate::kv_store::{ExpiringCount, KVStore};
use crate::RedisPool;

/// Redis-backed key-value store.
pub struct RedisKVStore {
    conn: RedisPool,
}

impl RedisKVStore {
    /// Connect to Redis at `redis_url` and return a ready store.
    pub async fn new(redis_url: &str) -> crate::Result<Self> {
        let conn = crate::redis::create_pool(redis_url).await?;
        Ok(Self { conn })
    }
}

// ---------------------------------------------------------------------------
// KVStore implementation
// ---------------------------------------------------------------------------

#[async_trait::async_trait]
impl KVStore for RedisKVStore {
    async fn set(&self, key: &str, value: &str, ttl_secs: Option<u64>) -> crate::Result<()> {
        let mut conn = self.conn.clone();
        match ttl_secs {
            Some(ttl) => conn
                .set_ex(key, value, ttl)
                .await
                .map_err(|e| crate::Error::Internal(format!("redis error: {e}")))?,
            None => conn
                .set(key, value)
                .await
                .map_err(|e| crate::Error::Internal(format!("redis error: {e}")))?,
        }
        Ok(())
    }

    async fn get(&self, key: &str) -> crate::Result<Option<String>> {
        let mut conn = self.conn.clone();
        conn.get(key)
            .await
            .map_err(|e| crate::Error::Internal(format!("redis error: {e}")))
    }

    async fn del(&self, key: &str) -> crate::Result<()> {
        let mut conn = self.conn.clone();
        conn.del::<_, ()>(key)
            .await
            .map_err(|e| crate::Error::Internal(format!("redis error: {e}")))?;
        Ok(())
    }

    async fn getdel(&self, key: &str) -> crate::Result<Option<String>> {
        let mut conn = self.conn.clone();
        redis::cmd("GETDEL")
            .arg(key)
            .query_async(&mut conn)
            .await
            .map_err(|e| crate::Error::Internal(format!("redis error: {e}")))
    }

    async fn incr(&self, key: &str) -> crate::Result<i64> {
        let mut conn = self.conn.clone();
        conn.incr(key, 1_i64)
            .await
            .map_err(|e| crate::Error::Internal(format!("redis error: {e}")))
    }

    async fn expire(&self, key: &str, ttl_secs: u64) -> crate::Result<()> {
        let mut conn = self.conn.clone();
        conn.expire::<_, ()>(key, ttl_secs as i64)
            .await
            .map_err(|e| crate::Error::Internal(format!("redis error: {e}")))?;
        Ok(())
    }

    async fn incr_with_expiry(&self, key: &str, ttl_secs: u64) -> crate::Result<ExpiringCount> {
        let mut conn = self.conn.clone();
        let (count, left_ms): (i64, u64) = redis::Script::new(
            r"local count = redis.call('INCR', KEYS[1])
              if redis.call('PTTL', KEYS[1]) < 0 then redis.call('EXPIRE', KEYS[1], ARGV[1]) end
              return {count, redis.call('PTTL', KEYS[1])}",
        )
        .key(key)
        .arg(ttl_secs)
        .invoke_async(&mut conn)
        .await
        .map_err(|e| crate::Error::Internal(format!("redis error: {e}")))?;
        Ok(ExpiringCount {
            count,
            expires_in_secs: left_ms.div_ceil(1000),
        })
    }

    async fn decr_if_positive(&self, key: &str) -> crate::Result<()> {
        let mut conn = self.conn.clone();
        redis::Script::new(
            r"local count = redis.call('GET', KEYS[1])
              if count and tonumber(count) > 0 then redis.call('DECR', KEYS[1]) end
              return 0",
        )
        .key(key)
        .invoke_async::<i64>(&mut conn)
        .await
        .map_err(|e| crate::Error::Internal(format!("redis error: {e}")))?;
        Ok(())
    }

    async fn sadd(&self, key: &str, member: &str) -> crate::Result<()> {
        let mut conn = self.conn.clone();
        redis::cmd("SADD")
            .arg(key)
            .arg(member)
            .query_async::<i64>(&mut conn)
            .await
            .map_err(|e| crate::Error::Internal(format!("redis error: {e}")))?;
        Ok(())
    }

    async fn srem(&self, key: &str, member: &str) -> crate::Result<()> {
        let mut conn = self.conn.clone();
        redis::cmd("SREM")
            .arg(key)
            .arg(member)
            .query_async::<i64>(&mut conn)
            .await
            .map_err(|e| crate::Error::Internal(format!("redis error: {e}")))?;
        Ok(())
    }

    async fn smembers(&self, key: &str) -> crate::Result<Vec<String>> {
        let mut conn = self.conn.clone();
        redis::cmd("SMEMBERS")
            .arg(key)
            .query_async::<Vec<String>>(&mut conn)
            .await
            .map_err(|e| crate::Error::Internal(format!("redis error: {e}")))
    }

    async fn sdel(&self, key: &str) -> crate::Result<()> {
        self.del(key).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The two counter scripts against a real Redis.
    ///
    /// ```text
    /// KYOMI_TEST_REDIS_URL=redis://localhost:6379/1 cargo test --locked -p kyomi-core \
    ///     redis_counters -- --ignored
    /// ```
    #[tokio::test]
    #[ignore = "requires Redis — set KYOMI_TEST_REDIS_URL, e.g. redis://localhost:6379/1"]
    async fn redis_counters_expire_once_and_never_go_below_zero() {
        let url = crate::env_vars::var(crate::env_name!("KYOMI_TEST_REDIS_URL"))
            .expect("KYOMI_TEST_REDIS_URL must be set to run this ignored test");
        let store = RedisKVStore::new(&url).await.expect("connect");
        let key = format!("test:counter:{}", uuid::Uuid::new_v4());

        store.decr_if_positive(&key).await.expect("decr");
        assert_eq!(store.get(&key).await.expect("get"), None);

        let first = store.incr_with_expiry(&key, 1).await.expect("incr");
        assert_eq!(first, ExpiringCount { count: 1, expires_in_secs: 1 });
        let second = store.incr_with_expiry(&key, 60).await.expect("incr");
        assert_eq!(second, ExpiringCount { count: 2, expires_in_secs: 1 });
        store.decr_if_positive(&key).await.expect("decr");
        store.decr_if_positive(&key).await.expect("decr");
        store.decr_if_positive(&key).await.expect("decr");
        assert_eq!(store.get(&key).await.expect("get"), Some("0".to_string()));

        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        assert_eq!(store.get(&key).await.expect("get"), None);

        // A counter left without a TTL gets one.
        store.incr(&key).await.expect("incr");
        store.incr_with_expiry(&key, 1).await.expect("incr");
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        assert_eq!(store.get(&key).await.expect("get"), None);
    }
}
