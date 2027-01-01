// SPDX-License-Identifier: AGPL-3.0-or-later

//! Client-side persistent cache and reactive in-memory store for the sync
//! engine (KYO-169).
//!
//! ### `store` — reactive in-memory store (all targets)
//!
//! [`store::SyncStore`] is the single source of truth for list pages. It is
//! available on both SSR and WASM targets so page components that read from it
//! compile on both. On SSR the store is empty; pages show a loading state until
//! `initialized()` becomes `true` on the client after IDB hydration.
//!
//! ### `db` — IndexedDB persistence (WASM only)
//!
//! On WASM targets the persistent cache is backed by three IndexedDB object
//! stores (via `indexed_db_futures`) keyed per person and workspace that
//! survive page reloads without round-tripping to the server on startup. See
//! [`db`] for the full schema and API.
//!
//! ### `schema_hash` — wipe decision (all targets)
//!
//! [`schema_hash::cache_needs_wipe`] is the pure predicate `db::init_cache_db`
//! uses to decide whether to wipe the cache on open. It lives in its own
//! ungated module — with no `indexed_db_futures`/`web_sys` dependency — so it
//! can be unit-tested on the host target even though `db` itself cannot
//! (KYO-479).
//!
//! ### `reconcile` — count reconciliation decision (all targets)
//!
//! [`reconcile::diverged_types`] and [`reconcile::RepairGuard`] are the pure
//! divergence-detection and anti-thrash logic `sync_engine` uses to decide
//! when a local entity type must be wiped and re-fetched (KYO-480). Same
//! split as `schema_hash`, for the same reason: unit-testable on the host
//! target even though the wiring that calls it (`sync_engine`) cannot be.
//!
//! ### `sync_engine_lifecycle` — engine (re)start decision (all targets)
//!
//! [`sync_engine_lifecycle::sync_engine_action`] is the pure "keep / start /
//! restart" decision `components::layout::SyncEngineStarter` uses to decide
//! what to do with the running sync engine scope on every effect run (KYO-833).
//! Same split as `schema_hash`/`reconcile`, for the same reason.

pub mod reconcile;
pub mod schema_hash;
pub mod store;
#[cfg(any(target_arch = "wasm32", test))]
mod sync_action;
pub mod sync_engine_lifecycle;

#[cfg(target_arch = "wasm32")]
pub mod db;

#[cfg(target_arch = "wasm32")]
pub mod sync_engine;

#[cfg(target_arch = "wasm32")]
pub use db::*;
