// SPDX-License-Identifier: AGPL-3.0-or-later

//! Per-session async locks shared by chat deletion and new-chat creation.
//!
//! Local-agent delete/restart/sign-in and a new chat reusing the same
//! client-supplied session id must not interleave their ownership/identity
//! check with the row's deletion or creation. The lock map holds weak
//! references so entries disappear once no request is using a session id.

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
