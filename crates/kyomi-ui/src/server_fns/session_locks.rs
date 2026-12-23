// SPDX-License-Identifier: AGPL-3.0-or-later

//! Per-session async locks guarding short ownership/identity decisions around
//! chat deletion, new-chat creation, and local-agent restart/sign-in.
//!
//! Deletion and bulk deletion hold the lock across their DB delete/hold commit.
//! Restart/sign-in take it only to capture one stable owned row identity, then
//! release it before awaiting the long host RPC so a delete can still stop an
//! in-progress sign-in/restart (the host revalidates that identity). The lock
//! map holds weak references so entries disappear once no request uses an id.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, Weak};

use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

static LOCKS: LazyLock<Mutex<HashMap<String, Weak<AsyncMutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Lock one session id, returning an owned guard that holds the lock until dropped.
pub(crate) async fn lock(session_id: &str) -> OwnedMutexGuard<()> {
    let lock = {
        let mut map = LOCKS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.retain(|_, weak| weak.strong_count() > 0);
        match map.get(session_id).and_then(Weak::upgrade) {
            Some(existing) => existing,
            None => {
                let fresh = Arc::new(AsyncMutex::new(()));
                map.insert(session_id.to_string(), Arc::downgrade(&fresh));
                fresh
            }
        }
    };
    lock.lock_owned().await
}

/// Lock several session ids in sorted order so concurrent multi-session
/// operations cannot deadlock.
pub(crate) async fn lock_many(session_ids: &[String]) -> Vec<OwnedMutexGuard<()>> {
    let mut unique = session_ids.to_vec();
    unique.sort();
    unique.dedup();
    let mut guards = Vec::with_capacity(unique.len());
    for session_id in unique {
        guards.push(lock(&session_id).await);
    }
    guards
}

/// How many requests hold or wait for `session_id`'s lock.
pub(crate) fn users(session_id: &str) -> usize {
    LOCKS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(session_id)
        .map_or(0, Weak::strong_count)
}

#[cfg(all(test, feature = "ssr"))]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn lock_many_serializes_overlapping_sets_in_sorted_order() {
        let first = tokio::spawn(async {
            let _guards = lock_many(&["b".to_string(), "a".to_string()]).await;
            tokio::time::sleep(Duration::from_millis(80)).await;
        });
        let second = tokio::spawn(async {
            let _guards = lock_many(&["a".to_string(), "b".to_string()]).await;
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            first.await.expect("first lock task");
            second.await.expect("second lock task");
        })
        .await
        .expect("overlapping lock_many calls must serialize, not deadlock");
    }
}
