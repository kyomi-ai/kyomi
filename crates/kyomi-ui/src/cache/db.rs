// SPDX-License-Identifier: AGPL-3.0-or-later

//! IndexedDB-backed local metadata cache for the sync engine (KYO-169).
//!
//! Data is keyed by the signed-in person and workspace. It is a cache: the
//! server remains the source of truth.
//!
//! ## Why IndexedDB instead of rusqlite + sqlite-wasm-vfs?
//!
//! `rusqlite` carries `links = "sqlite3"` which conflicts with `sqlx`'s sqlite
//! feature at the Cargo workspace resolver level.  The resolver checks link key
//! conflicts across **all** target platforms, so the `cfg(target_arch = "wasm32")`
//! guard does not help.  `indexed_db_futures` provides the same persistent
//! key-value semantics with no link conflicts and a clean async Rust API.
//!
//! ## Schema
//!
//! Three IndexedDB object stores inside the `kyomi-sync` database:
//!
//! ### `entity_cache`
//!
//! Out-of-line keys encoded as
//! `"{user_id}\x00{entity_type}\x00{workspace_id}\x00{entity_id}"`.
//!
//! ### `sync_cursors`
//!
//! Out-of-line keys: `"{user_id}\x00{workspace_id}"`. Values: the opaque
//! `last_sync_id` string.
//!
//! ### `_meta`
//!
//! Out-of-line keys: metadata name. Values: the schema hash.
//!
//! ## Thread safety
//!
//! `indexed_db_futures::Database` is `!Send`.  Callers must not share a `CacheDb`
//! across async boundaries — wrap in `send_wrapper::SendWrapper` when storing in
//! a Leptos context value.

use indexed_db_futures::{
    Build,
    BuildPrimitive,
    BuildSerde,
    database::Database,
    prelude::QuerySource,
    transaction::TransactionMode,
    KeyRange,
};
use serde::{Deserialize, Serialize};

use crate::browser_data::{
    SignedInIdentity, WriteFence, sync_cursor_key, sync_entity_key, sync_entity_range,
};

/// Name of the IndexedDB database.
const DB_NAME: &str = "kyomi-sync";

/// Object store for entity metadata.
const STORE_ENTITIES: &str = "entity_cache";

/// Object store for per-person, per-workspace sync cursors.
const STORE_CURSORS: &str = "sync_cursors";

/// Object store for sync metadata (schema hash).
const STORE_META: &str = "_meta";

/// IDB schema version — bump when changing the key layout.
const DB_VERSION: u8 = 4;

/// Schema hash — change this whenever the sync data format changes.
/// A mismatch between the stored hash and this constant triggers a full
/// wipe + re-bootstrap, ensuring clients never run with stale data shapes.
///
/// Bump this when keys or the shape of list item structs change.
pub const SCHEMA_HASH: &str = "2026-12-29-v10-per-person";

/// Handle to the open IndexedDB database.
///
/// All cache operations take `&CacheDb` and are async. Open one handle per
/// logical task via [`init_cache_db`] and hold it for the lifetime of that task.
pub struct CacheDb {
    inner: Database,
}

impl CacheDb {
    /// Close the IndexedDB connection.
    pub fn close(self) {
        self.inner.close();
    }
}

/// Value record stored in the `entity_cache` object store.
#[derive(Serialize, Deserialize)]
struct EntityRecord {
    entity_id: String,
    data: String,
    updated_at: String,
}

/// Outcome of a cache write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheWriteOutcome {
    Stored,
    Refused,
}

// ── Database opening ─────────────────────────────────────────────────────────

async fn open_cache_db() -> Result<Database, CacheDbError> {
    Database::open(DB_NAME)
        .with_version(DB_VERSION)
        .with_on_upgrade_needed(|_event, db| {
            for name in db.object_store_names() {
                db.delete_object_store(&name)
                    .map_err(|e| wasm_bindgen::JsValue::from(e.to_string()))?;
            }

            db.create_object_store(STORE_ENTITIES)
                .build()
                .map_err(|e| wasm_bindgen::JsValue::from(e.to_string()))?;

            db.create_object_store(STORE_CURSORS)
                .build()
                .map_err(|e| wasm_bindgen::JsValue::from(e.to_string()))?;

            db.create_object_store(STORE_META)
                .build()
                .map_err(|e| wasm_bindgen::JsValue::from(e.to_string()))?;

            Ok(())
        })
        .await
        .map_err(CacheDbError::Open)
}

async fn open_cache_db_current() -> Result<Database, CacheDbError> {
    Database::open(DB_NAME).await.map_err(CacheDbError::Open)
}

// ── Initialisation ────────────────────────────────────────────────────────────

pub async fn init_cache_db(fence: &WriteFence) -> Result<CacheDb, CacheDbError> {
    if !fence.allows() {
        return Err(CacheDbError::Fenced);
    }
    let db = open_cache_db().await?;
    if !fence.allows() {
        db.close();
        return Err(CacheDbError::Fenced);
    }

    let cache_db = CacheDb { inner: db };

    let stored_hash = get_meta_raw(&cache_db.inner, "schemaHash").await;
    if !fence.allows() {
        cache_db.close();
        return Err(CacheDbError::Fenced);
    }
    let needs_wipe = crate::cache::schema_hash::cache_needs_wipe(stored_hash.as_deref(), SCHEMA_HASH);

    if needs_wipe {
        tracing::info!("schema hash missing or mismatched — wiping cache for re-bootstrap");
        if let Err(e) = wipe_all_data(&cache_db.inner, fence).await {
            cache_db.close();
            return Err(e);
        }
    }

    // Record the current schema hash at cache-open time (KYO-479), not only
    // on sync_complete. This must run *after* the wipe decision/wipe above:
    // writing it first would make the comparison on the *next* open compare
    // the current hash against itself, so a real mismatch could never be
    // detected again.
    if stored_hash.as_deref() != Some(SCHEMA_HASH) {
        if !fence.allows() {
            cache_db.close();
            return Err(CacheDbError::Fenced);
        }
        match set_meta(&cache_db, "schemaHash", SCHEMA_HASH, fence).await {
            Ok(()) => {}
            Err(CacheDbError::Fenced) => {
                cache_db.close();
                return Err(CacheDbError::Fenced);
            }
            Err(e) => {
                tracing::warn!("init_cache_db: failed to persist schema hash: {e}");
            }
        }
    }

    Ok(cache_db)
}

/// Bring the IndexedDB database to its current version, deleting any legacy
/// shared object stores on upgrade.
pub async fn purge_legacy_cache() -> Result<(), CacheDbError> {
    let db = open_cache_db().await?;
    db.close();
    Ok(())
}

/// Clear all cached entities and cursors in this browser.
pub async fn clear_all_cached_data() -> Result<(), CacheDbError> {
    let db = open_cache_db_current().await?;
    let names: Vec<String> = db.object_store_names().collect();
    let present: Vec<&str> = [STORE_ENTITIES, STORE_CURSORS, STORE_META]
        .into_iter()
        .filter(|store| names.iter().any(|name| name.as_str() == *store))
        .collect();
    if present.is_empty() {
        let name = db.name();
        db.close();
        Database::delete_by_name(&name)
            .map_err(CacheDbError::Open)?
            .await
            .map_err(CacheDbError::Transaction)?;
        return Ok(());
    }
    let result: Result<(), CacheDbError> = async {
        let tx = db
            .transaction(present.as_slice())
            .with_mode(TransactionMode::Readwrite)
            .build()
            .map_err(CacheDbError::Transaction)?;
        for store_name in present.iter().copied() {
            let store = tx.object_store(store_name).map_err(CacheDbError::Transaction)?;
            store.clear().map_err(CacheDbError::Transaction)?;
        }
        tx.commit().await.map_err(CacheDbError::Transaction)?;
        Ok(())
    }
    .await;
    db.close();
    result
}

/// Delete every cached row that does not belong to `current_user`.
pub async fn delete_other_users_data(
    current_user: &str,
    fence: &WriteFence,
) -> Result<(), CacheDbError> {
    if !fence.allows() {
        return Ok(());
    }
    let db = open_cache_db().await?;
    let result: Result<(), CacheDbError> = async {
        let prefix = format!("{current_user}\0");
        for store_name in [STORE_ENTITIES, STORE_CURSORS] {
            if !fence.allows() {
                return Ok(());
            }
            let keys: Vec<String> = {
                let tx = db
                    .transaction(store_name)
                    .with_mode(TransactionMode::Readonly)
                    .build()
                    .map_err(CacheDbError::Transaction)?;
                let store = tx.object_store(store_name).map_err(CacheDbError::Transaction)?;
                let records = store
                    .get_all_keys::<String>()
                    .primitive()
                    .map_err(CacheDbError::Serde)?
                    .await
                    .map_err(CacheDbError::Transaction)?;
                records
                    .filter_map(|key| key.ok())
                    .filter(|key| !key.starts_with(prefix.as_str()))
                    .collect()
            };
            if keys.is_empty() {
                continue;
            }
            if !fence.allows() {
                return Ok(());
            }
            let tx = db
                .transaction(store_name)
                .with_mode(TransactionMode::Readwrite)
                .build()
                .map_err(CacheDbError::Transaction)?;
            let store = tx.object_store(store_name).map_err(CacheDbError::Transaction)?;
            let mut requests = Vec::with_capacity(keys.len());
            for key in keys {
                requests.push(
                    store
                        .delete::<String, KeyRange<String>>(KeyRange::Only(key))
                        .primitive()
                        .map_err(CacheDbError::Serde)?,
                );
            }
            for request in requests {
                request.await.map_err(CacheDbError::Transaction)?;
            }
            if !fence.allows() {
                drop(tx);
                return Ok(());
            }
            tx.commit().await.map_err(CacheDbError::Transaction)?;
        }
        Ok(())
    }
    .await;
    db.close();
    result
}

/// Wipe all cached data and cursors, then reload the page.
/// Used by the "Clear local data" UI action.
pub async fn force_wipe_and_reload(fence: &WriteFence) {
    if let Ok(db) = init_cache_db(fence).await {
        if fence.allows() {
            match wipe_all_data(&db.inner, fence).await {
                Ok(()) => {}
                Err(CacheDbError::Fenced) => {
                    db.close();
                    return;
                }
                Err(e) => {
                    tracing::warn!("force_wipe_and_reload: failed to wipe cache: {e}");
                }
            }
        }
        db.close();
    } else {
        return;
    }
    if fence.allows()
        && let Some(window) = web_sys::window()
    {
        let _ = window.location().reload();
    }
}

async fn get_meta_raw(db: &Database, key: &str) -> Option<String> {
    let tx = db
        .transaction(STORE_META)
        .with_mode(TransactionMode::Readonly)
        .build()
        .ok()?;
    let store = tx.object_store(STORE_META).ok()?;
    store
        .get::<String, String, KeyRange<String>>(KeyRange::Only(key.to_owned()))
        .primitive()
        .ok()?
        .await
        .ok()?
}

/// Store a metadata key-value pair.
pub async fn set_meta(
    db: &CacheDb,
    key: &str,
    value: &str,
    fence: &WriteFence,
) -> Result<(), CacheDbError> {
    if !fence.allows() {
        return Err(CacheDbError::Fenced);
    }
    let tx = db.inner
        .transaction(STORE_META)
        .with_mode(TransactionMode::Readwrite)
        .build()
        .map_err(CacheDbError::Transaction)?;
    let store = tx.object_store(STORE_META).map_err(CacheDbError::Transaction)?;
    store
        .put::<String>(value.to_owned())
        .with_key::<String>(key.to_owned())
        .primitive()
        .map_err(CacheDbError::Serde)?
        .await
        .map_err(CacheDbError::Transaction)?;
    if !fence.allows() {
        drop(tx);
        return Err(CacheDbError::Fenced);
    }
    tx.commit().await.map_err(CacheDbError::Transaction)?;
    Ok(())
}

async fn wipe_all_data(db: &Database, fence: &WriteFence) -> Result<(), CacheDbError> {
    let tx = db
        .transaction([STORE_ENTITIES, STORE_CURSORS, STORE_META].as_slice())
        .with_mode(TransactionMode::Readwrite)
        .build()
        .map_err(CacheDbError::Transaction)?;
    {
        let entities = tx.object_store(STORE_ENTITIES).map_err(CacheDbError::Transaction)?;
        entities.clear().map_err(CacheDbError::Transaction)?;
        let cursors = tx.object_store(STORE_CURSORS).map_err(CacheDbError::Transaction)?;
        cursors.clear().map_err(CacheDbError::Transaction)?;
        let meta = tx.object_store(STORE_META).map_err(CacheDbError::Transaction)?;
        meta.clear().map_err(CacheDbError::Transaction)?;
    }
    if !fence.allows() {
        drop(tx);
        return Err(CacheDbError::Fenced);
    }
    tx.commit().await.map_err(CacheDbError::Transaction)?;
    Ok(())
}

// ── Read operations ───────────────────────────────────────────────────────────

pub async fn read_all(
    db: &CacheDb,
    identity: &SignedInIdentity,
    entity_type: &str,
) -> Result<Vec<(String, String, String)>, CacheDbError> {
    let tx = db
        .inner
        .transaction(STORE_ENTITIES)
        .with_mode(TransactionMode::Readonly)
        .build()
        .map_err(CacheDbError::Transaction)?;

    let store = tx.object_store(STORE_ENTITIES).map_err(CacheDbError::Transaction)?;

    let (lower, upper) = sync_entity_range(identity, entity_type);
    let range = KeyRange::Bound(lower, false, upper, true);
    let records = store
        .get_all::<EntityRecord>()
        .with_query::<String, KeyRange<String>>(range)
        .serde()
        .map_err(CacheDbError::Serde)?
        .await
        .map_err(CacheDbError::Transaction)?;

    Ok(records
        .filter_map(|r| r.ok())
        .map(|r| (r.entity_id, r.data, r.updated_at))
        .collect())
}

// ── Write operations ──────────────────────────────────────────────────────────

pub async fn upsert(
    db: &CacheDb,
    identity: &SignedInIdentity,
    entity_type: &str,
    entity_id: &str,
    data: &str,
    updated_at: &str,
    fence: &WriteFence,
) -> Result<CacheWriteOutcome, CacheDbError> {
    if !fence.allows() {
        return Ok(CacheWriteOutcome::Refused);
    }
    let tx = db
        .inner
        .transaction(STORE_ENTITIES)
        .with_mode(TransactionMode::Readwrite)
        .build()
        .map_err(CacheDbError::Transaction)?;

    let store = tx.object_store(STORE_ENTITIES).map_err(CacheDbError::Transaction)?;

    let key = sync_entity_key(identity, entity_type, entity_id);
    let record = EntityRecord {
        entity_id: entity_id.to_owned(),
        data: data.to_owned(),
        updated_at: updated_at.to_owned(),
    };

    store
        .put(record)
        .with_key(key)
        .serde()
        .map_err(CacheDbError::Serde)?
        .await
        .map_err(CacheDbError::Transaction)?;

    if !fence.allows() {
        drop(tx);
        return Ok(CacheWriteOutcome::Refused);
    }
    tx.commit().await.map_err(CacheDbError::Transaction)?;

    Ok(CacheWriteOutcome::Stored)
}

pub async fn delete(
    db: &CacheDb,
    identity: &SignedInIdentity,
    entity_type: &str,
    entity_id: &str,
    fence: &WriteFence,
) -> Result<CacheWriteOutcome, CacheDbError> {
    if !fence.allows() {
        return Ok(CacheWriteOutcome::Refused);
    }
    let tx = db
        .inner
        .transaction(STORE_ENTITIES)
        .with_mode(TransactionMode::Readwrite)
        .build()
        .map_err(CacheDbError::Transaction)?;

    let store = tx.object_store(STORE_ENTITIES).map_err(CacheDbError::Transaction)?;

    let key = sync_entity_key(identity, entity_type, entity_id);
    store
        .delete::<String, KeyRange<String>>(KeyRange::Only(key))
        .primitive()
        .map_err(CacheDbError::Serde)?
        .await
        .map_err(CacheDbError::Transaction)?;

    if !fence.allows() {
        drop(tx);
        return Ok(CacheWriteOutcome::Refused);
    }
    tx.commit().await.map_err(CacheDbError::Transaction)?;

    Ok(CacheWriteOutcome::Stored)
}

pub async fn delete_all_of_type(
    db: &CacheDb,
    identity: &SignedInIdentity,
    entity_type: &str,
    fence: &WriteFence,
) -> Result<CacheWriteOutcome, CacheDbError> {
    if !fence.allows() {
        return Ok(CacheWriteOutcome::Refused);
    }
    let tx = db
        .inner
        .transaction(STORE_ENTITIES)
        .with_mode(TransactionMode::Readwrite)
        .build()
        .map_err(CacheDbError::Transaction)?;

    let store = tx.object_store(STORE_ENTITIES).map_err(CacheDbError::Transaction)?;

    let (lower, upper) = sync_entity_range(identity, entity_type);
    let range = KeyRange::Bound(lower, false, upper, true);
    store
        .delete::<String, KeyRange<String>>(range)
        .primitive()
        .map_err(CacheDbError::Serde)?
        .await
        .map_err(CacheDbError::Transaction)?;

    if !fence.allows() {
        drop(tx);
        return Ok(CacheWriteOutcome::Refused);
    }
    tx.commit().await.map_err(CacheDbError::Transaction)?;

    Ok(CacheWriteOutcome::Stored)
}

// ── Sync cursor ───────────────────────────────────────────────────────────────

pub async fn get_last_sync_id(
    db: &CacheDb,
    identity: &SignedInIdentity,
) -> Result<Option<String>, CacheDbError> {
    let tx = db
        .inner
        .transaction(STORE_CURSORS)
        .with_mode(TransactionMode::Readonly)
        .build()
        .map_err(CacheDbError::Transaction)?;

    let store = tx.object_store(STORE_CURSORS).map_err(CacheDbError::Transaction)?;

    let value: Option<String> = store
        .get::<String, String, KeyRange<String>>(KeyRange::Only(sync_cursor_key(identity)))
        .primitive()
        .map_err(CacheDbError::Serde)?
        .await
        .map_err(CacheDbError::Transaction)?;

    Ok(value)
}

pub async fn set_last_sync_id(
    db: &CacheDb,
    identity: &SignedInIdentity,
    sync_id: &str,
    fence: &WriteFence,
) -> Result<CacheWriteOutcome, CacheDbError> {
    if !fence.allows() {
        return Ok(CacheWriteOutcome::Refused);
    }
    let tx = db
        .inner
        .transaction(STORE_CURSORS)
        .with_mode(TransactionMode::Readwrite)
        .build()
        .map_err(CacheDbError::Transaction)?;

    let store = tx.object_store(STORE_CURSORS).map_err(CacheDbError::Transaction)?;

    store
        .put::<String>(sync_id.to_owned())
        .with_key::<String>(sync_cursor_key(identity))
        .primitive()
        .map_err(CacheDbError::Serde)?
        .await
        .map_err(CacheDbError::Transaction)?;

    if !fence.allows() {
        drop(tx);
        return Ok(CacheWriteOutcome::Refused);
    }
    tx.commit().await.map_err(CacheDbError::Transaction)?;

    Ok(CacheWriteOutcome::Stored)
}

// ── Error type ────────────────────────────────────────────────────────────────

#[derive(Debug)]
pub enum CacheDbError {
    Open(indexed_db_futures::error::OpenDbError),
    Transaction(indexed_db_futures::error::Error),
    Serde(indexed_db_futures::error::Error),
    Fenced,
}

impl std::fmt::Display for CacheDbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CacheDbError::Open(e) => write!(f, "IndexedDB open failed: {e}"),
            CacheDbError::Transaction(e) => write!(f, "IndexedDB transaction failed: {e}"),
            CacheDbError::Serde(e) => write!(f, "IndexedDB serde error: {e}"),
            CacheDbError::Fenced => write!(f, "IndexedDB write refused after sign-out"),
        }
    }
}

impl std::error::Error for CacheDbError {}
