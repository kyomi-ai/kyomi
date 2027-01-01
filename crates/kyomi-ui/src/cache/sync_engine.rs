// SPDX-License-Identifier: AGPL-3.0-or-later

//! Client-side sync engine for the KYO-169 offline-first sync protocol.
//!
//! The sync engine manages three sync phases over the shared WebSocket:
//!
//! 1. **Bootstrap** (`sync_bootstrap`): sent on first connect when no local
//!    cursor exists — the server sends the full workspace dataset as a stream
//!    of `sync_action` messages followed by `sync_complete`.
//!
//! 2. **Delta** (`sync_delta`): sent on reconnect when a cursor exists — the
//!    server sends only actions that occurred after `last_sync_id`.
//!
//! 3. **Reset** (`sync_reset`): the server signals that local state is
//!    irrecoverably stale (e.g. cursor too old). The engine nukes IndexedDB,
//!    resets the reactive store, and re-bootstraps.
//!
//! ## Reconnect handling
//!
//! The engine watches the `WebSocketContext::connection_state` signal and
//! re-sends the appropriate request on every transition to `Connected`.
//! Previous subscriptions survive the reconnect (the WS provider keeps the
//! subscriber map across reconnects), so there is no need to re-subscribe.
//!
//! ## Thread safety / `!Send` types
//!
//! This module is `wasm32`-only. All async tasks use `spawn_local` (single-
//! threaded WASM event loop). Cleanup closures that capture `Box<dyn FnOnce()>`
//! (the unsubscribe functions returned by `ws.subscribe`) are wrapped in
//! `SendWrapper` so they satisfy `on_cleanup`'s `Send + 'static` bound.

use std::cell::RefCell;
use std::collections::HashMap;

use leptos::prelude::*;
use leptos::task::spawn_local;
use send_wrapper::SendWrapper;

use crate::browser_data::{SignedInIdentity, WriteFence};
use crate::cache::reconcile::RepairGuard;
use crate::cache::store::SyncStore;
use crate::cache::sync_action::{apply_sync_action, parse_workspace_settings, SyncPersistence};
use crate::components::chat::websocket_client::{ConnectionState, WebSocketContext};
use kyomi_types::sync::entity_types;

// ── Public entry point ────────────────────────────────────────────────────────

/// Start the sync engine for `identity` (person and workspace) under `fence`,
/// from inside a `<WebSocketProvider>` subtree.
///
/// Subscribes to `sync_action`, `sync_complete`, `sync_reset`,
/// `billing_status_changed`, and `error` messages. Sends an immediate
/// bootstrap or delta request based on the stored cursor.
///
/// On every reconnection (transition to `Connected`) the engine re-sends the
/// appropriate request so the client catches up with any events it missed
/// while offline.
///
/// ## Lifetime and re-invocation (KYO-833)
///
/// Called from inside `components::layout::SyncEngineStarter`, whose effect
/// calls this at most once **per distinct person and workspace scope** — never
/// on every effect rerun, and never merely because the reactive scope signal
/// transiently reported the same scope or went briefly empty (see that
/// component's doc comment, and `cache::sync_engine_lifecycle::sync_engine_action`
/// for the exact decision). If the caller switches scope, it disposes
/// the previous call's owner (see below) and calls this again for the new
/// person and workspace scope — this function itself has no "already running"
/// guard of its own; that is entirely the caller's responsibility.
///
/// Every subscription/cleanup this function registers via `on_cleanup` is
/// bound to whichever reactive `Owner` is current when it is called — the
/// caller MUST invoke this from inside a dedicated child `Owner`'s `.with()`
/// (not directly inside its own `Effect`'s closure: an `Effect`'s owner in
/// `reactive_graph` 0.2.14 has its cleanups wiped at the START of every
/// rerun, which would silently unsubscribe everything below on the very next
/// unrelated rerun). Unsubscribe fires when the caller disposes that specific
/// child `Owner` — on an actual workspace switch, or when the component that
/// owns it unmounts — not on every effect rerun.
pub fn start_sync_engine(
    ws: WebSocketContext,
    store: SyncStore,
    identity: SignedInIdentity,
    fence: WriteFence,
) {
    // Per-connection anti-thrash guard for count reconciliation (KYO-480) —
    // see `cache::reconcile::RepairGuard`. `StoredValue` so it's `Copy` and
    // can be captured by both the `sync_complete` subscriber below and the
    // connection-state `Effect` further down, which resets it on every
    // transition to `Connected`. `RefCell` because both sites need mutable
    // access from a plain closure, not a reactive signal — nothing here
    // needs to be reactive, it's read-and-mutated procedurally in response
    // to WebSocket events.
    let repair_guard = StoredValue::new(SendWrapper::new(RefCell::new(RepairGuard::new())));

    // ── Subscribe to sync_action ──────────────────────────────────────────────
    let unsub_action = ws.subscribe("sync_action", {
        let identity = identity.clone();
        let fence = fence.clone();
        move |msg| {
            if !fence.allows() {
                return;
            }
            let persistence = IndexedDbPersistence {
                identity: identity.clone(),
                fence: fence.clone(),
            };
            apply_sync_action(&store, &identity.workspace_id, &msg, &persistence);
        }
    });

    // ── Subscribe to sync_complete ────────────────────────────────────────────
    let unsub_complete = ws.subscribe("sync_complete", {
        let identity = identity.clone();
        let fence = fence.clone();
        let ws_for_repair = ws.clone();
        move |msg| {
            if !fence.allows() {
                return;
            }
            if msg.workspace_id.as_deref() != Some(identity.workspace_id.as_str()) {
                return;
            }
            if let Some(data) = &msg.data
                && let Some(sync_id) = data.get("last_sync_id").and_then(|v| v.as_i64())
            {
                // KYO-480 count reconciliation: decided synchronously,
                // right here, before the cursor persist below — by this
                // point every `sync_action` for this sync cycle has
                // already been applied to `store` (messages are handled
                // in order, synchronously, so the last `sync_action`
                // handler has returned before this `sync_complete`
                // handler runs), so `store.reconciliation_counts()`
                // reflects the fully-caught-up local state.
                let server_counts: HashMap<String, i64> = match data.get("counts") {
                    Some(v) => serde_json::from_value(v.clone()).unwrap_or_else(|e| {
                        tracing::warn!("sync_complete: failed to parse counts field: {e}");
                        HashMap::new()
                    }),
                    // Older server mid-rollout, or the field genuinely
                    // empty — nothing to reconcile against this cycle.
                    None => HashMap::new(),
                };
                let local_counts = store.reconciliation_counts();
                let diverged = crate::cache::reconcile::diverged_types(&local_counts, &server_counts);
                let to_repair: Vec<String> =
                    repair_guard.with_value(|g| g.borrow_mut().admit(diverged));

                // KYO-215/KYO-480: Tier 2 detail caches (`dashboard_detail`,
                // `chat_messages`) are derived state keyed off individual
                // Tier 1 entity ids. Every other path that removes a Tier 1
                // row invalidates its Tier 2 entry (see the `delete` arm of
                // `apply_sync_action` below) — a bulk repair wipe must do
                // the same for the stale-extras direction, or an orphaned
                // Tier 2 entry for an entity that no longer exists locally
                // (or at all, server-side) would keep rendering as cached
                // "instant paint" content on next visit. Capture the ids
                // *before* clearing the store, since after `clear_entity_type`
                // they're gone.
                let mut stale_detail_ids: Vec<(&'static str, String)> = Vec::new();
                for entity_type in &to_repair {
                    tracing::warn!(
                        %entity_type,
                        local_count = local_counts.get(entity_type).copied().unwrap_or(0),
                        server_count = server_counts.get(entity_type).copied().unwrap_or(0),
                        "sync: local cache diverged from server counts — repairing"
                    );
                    match entity_type.as_str() {
                        t if t == entity_types::DASHBOARD => {
                            stale_detail_ids.extend(
                                store.dashboards().get_untracked().into_iter()
                                    .map(|d| (entity_types::DASHBOARD_DETAIL, d.dashboard_id)),
                            );
                        }
                        t if t == entity_types::KNOWLEDGE => {
                            stale_detail_ids.extend(
                                store.knowledge_docs().get_untracked().into_iter()
                                    .map(|d| (entity_types::DASHBOARD_DETAIL, d.dashboard_id)),
                            );
                        }
                        t if t == entity_types::CHAT_SESSION => {
                            stale_detail_ids.extend(
                                store.chat_sessions().get_untracked().into_iter()
                                    .map(|s| (entity_types::CHAT_MESSAGES, s.session_id)),
                            );
                        }
                        // `watch` has no Tier 2 detail cache.
                        _ => {}
                    }
                    // Wipe immediately, in this sync cycle — not queued
                    // behind a user gesture. Clearing the store now (not
                    // only IDB, below, inside the async block) means a
                    // page reading `store.watches()` etc. right now sees
                    // the stale/incomplete list emptied rather than
                    // stuck showing wrong data until the repair
                    // bootstrap's `sync_action` stream lands.
                    store.clear_entity_type(entity_type);
                }

                // Persist the cursor to IDB. The schema hash is written
                // by `init_cache_db` itself at cache-open time (KYO-479) — no
                // need to duplicate that write here.
                let identity_for_write = identity.clone();
                let fence_for_write = fence.clone();
                let repair_types = to_repair.clone();
                let ws_send = ws_for_repair.clone();
                spawn_local(async move {
                    if !fence_for_write.allows() {
                        return;
                    }
                    match crate::cache::db::init_cache_db(&fence_for_write).await {
                        Ok(db) => {
                            match crate::cache::db::set_last_sync_id(
                                &db,
                                &identity_for_write,
                                &sync_id.to_string(),
                                &fence_for_write,
                            )
                            .await
                            {
                                Ok(crate::cache::db::CacheWriteOutcome::Stored) => {}
                                Ok(crate::cache::db::CacheWriteOutcome::Refused) => {
                                    tracing::info!(
                                        "sync_complete: cursor write refused after sign-out"
                                    );
                                    db.close();
                                    return;
                                }
                                Err(e) => {
                                    tracing::warn!("sync_complete: failed to persist cursor: {e}");
                                }
                            }
                            // KYO-480 repair, continued: wipe IDB for
                            // every diverged type. A failed wipe here is
                            // not fatal to correctness — the store was
                            // already cleared above, and the repair
                            // bootstrap below re-inserts fresh rows into
                            // IDB regardless (upsert, not append) — but
                            // it is logged so a persistent IDB failure is
                            // visible rather than silently swallowed.
                            for entity_type in &repair_types {
                                match crate::cache::db::delete_all_of_type(
                                    &db,
                                    &identity_for_write,
                                    entity_type,
                                    &fence_for_write,
                                )
                                .await
                                {
                                    Ok(crate::cache::db::CacheWriteOutcome::Stored) => {}
                                    Ok(crate::cache::db::CacheWriteOutcome::Refused) => {
                                        tracing::info!(
                                            %entity_type,
                                            "sync: repair wipe refused after sign-out"
                                        );
                                        db.close();
                                        return;
                                    }
                                    Err(e) => {
                                        tracing::warn!(
                                            %entity_type,
                                            "sync: repair wipe of IndexedDB failed: {e}"
                                        );
                                    }
                                }
                            }
                            // Tier 2 detail-cache invalidation for the
                            // entities that were wiped (see comment at
                            // the capture site above) — same
                            // best-effort/logged treatment as the Tier 1
                            // wipe just above.
                            for (detail_type, entity_id) in &stale_detail_ids {
                                let detail_type: &str = detail_type;
                                let entity_id: &str = entity_id;
                                match crate::cache::db::delete(
                                    &db,
                                    &identity_for_write,
                                    detail_type,
                                    entity_id,
                                    &fence_for_write,
                                )
                                .await
                                {
                                    Ok(crate::cache::db::CacheWriteOutcome::Stored) => {}
                                    Ok(crate::cache::db::CacheWriteOutcome::Refused) => {
                                        tracing::info!(
                                            detail_type,
                                            entity_id,
                                            "sync: repair Tier 2 invalidation refused after sign-out"
                                        );
                                        db.close();
                                        return;
                                    }
                                    Err(e) => {
                                        tracing::warn!(
                                            detail_type,
                                            entity_id,
                                            "sync: repair Tier 2 invalidation failed: {e}"
                                        );
                                    }
                                }
                            }
                            db.close();
                        }
                        Err(e) => {
                            tracing::warn!("sync_complete: failed to open cache db: {e}");
                        }
                    }

                    if !fence_for_write.allows() {
                        return;
                    }
                    if !repair_types.is_empty() {
                        // Reuses the existing, unmodified bootstrap
                        // pipeline (KYO-169) to repopulate every wiped
                        // type — the same request first visit, a
                        // schema-hash wipe (KYO-479), and `sync_reset`
                        // already send. No new protocol message, no new
                        // insertion logic: the resulting `sync_action`
                        // stream is handled by the same
                        // `apply_sync_action` as any other bootstrap. If
                        // this request or its response never completes
                        // (offline, server error, connection drop), the
                        // affected types stay wiped and diverged; the
                        // *next* successful `sync_complete` — on this
                        // connection if one still arrives, or after a
                        // reconnect once `repair_guard` resets — detects
                        // the same mismatch and retries. Nothing marks a
                        // failed repair as resolved.
                        ws_send.send(serde_json::json!({"type": "sync_bootstrap"}));
                    }

                    store.mark_initialized();
                    tracing::info!(last_sync_id = sync_id, "sync_complete: store initialized");
                });
            }
        }
    });

    // ── Subscribe to sync_reset ───────────────────────────────────────────────
    let unsub_reset = ws.subscribe("sync_reset", {
        let ws = ws.clone();
        let identity = identity.clone();
        let fence = fence.clone();
        move |msg| {
            if !fence.allows() {
                return;
            }
            if msg.workspace_id.as_deref() != Some(identity.workspace_id.as_str()) {
                return;
            }
            tracing::info!("sync_reset: nuking local cache and re-bootstrapping");
            store.reset();
            let identity = identity.clone();
            let fence = fence.clone();
            let ws_clone = ws.clone();
            spawn_local(async move {
                if !fence.allows() {
                    return;
                }
                match crate::cache::db::init_cache_db(&fence).await {
                    Ok(db) => {
                        let mut refused = false;
                        for et in [
                            entity_types::DASHBOARD,
                            entity_types::KNOWLEDGE,
                            entity_types::CHAT_SESSION,
                            entity_types::WATCH,
                            entity_types::WORKSPACE_SETTINGS,
                            // Tier 2 detail caches (KYO-215)
                            entity_types::DASHBOARD_DETAIL,
                            entity_types::CHAT_MESSAGES,
                        ] {
                            match crate::cache::db::delete_all_of_type(
                                &db,
                                &identity,
                                et,
                                &fence,
                            )
                            .await
                            {
                                Ok(crate::cache::db::CacheWriteOutcome::Stored) => {}
                                Ok(crate::cache::db::CacheWriteOutcome::Refused) => {
                                    tracing::info!(
                                        entity_type = et,
                                        "sync_reset: write refused after sign-out"
                                    );
                                    refused = true;
                                    break;
                                }
                                Err(e) => {
                                    tracing::warn!(entity_type = et, "sync_reset: delete_all_of_type failed: {e}");
                                }
                            }
                        }
                        if !refused {
                            match crate::cache::db::set_last_sync_id(
                                &db,
                                &identity,
                                "0",
                                &fence,
                            )
                            .await
                            {
                                Ok(crate::cache::db::CacheWriteOutcome::Stored) => {}
                                Ok(crate::cache::db::CacheWriteOutcome::Refused) => {
                                    tracing::info!(
                                        "sync_reset: cursor reset refused after sign-out"
                                    );
                                    refused = true;
                                }
                                Err(e) => {
                                    tracing::warn!("sync_reset: failed to reset cursor: {e}");
                                }
                            }
                        }
                        db.close();
                        if refused {
                            return;
                        }
                    }
                    Err(e) => {
                        tracing::warn!("sync_reset: failed to open cache db: {e}");
                    }
                }
                if !fence.allows() {
                    return;
                }
                // Request a fresh bootstrap after the cache is cleared.
                ws_clone.send(serde_json::json!({"type": "sync_bootstrap"}));
            });
        }
    });

    // ── Subscribe to billing_status_changed (KYO-807) ────────────────────────
    // `crate::subscription_service`'s billing-state writers
    // (`kyomi_auth::websocket::helpers::broadcast_billing_status_changed`)
    // push this to every workspace member whenever a server-side write
    // changes the workspace's billing state — including a currently-lapsed
    // workspace's members, since `connect` is never billing-gated (only
    // `sync_bootstrap`/`sync_delta` are). On receipt: refetch the billing
    // state that decides the paywall, AND re-send the sync catch-up request
    // — a tab that was lapsed had its bootstrap/delta refused while locked,
    // so once billing unlocks it must catch up exactly the same way a fresh
    // connect would, without waiting for a reload. If the workspace is still
    // lapsed, the server refuses the catch-up request again with
    // `payment_required`, which the `error` subscription below already turns
    // into the paywall — no special-casing needed here.
    let unsub_billing = ws.subscribe("billing_status_changed", {
        let my_workspace_id = identity.workspace_id.clone();
        let ws_for_billing = ws.clone();
        let identity_for_billing = identity.clone();
        let fence_for_billing = fence.clone();
        move |msg| {
            let event_workspace_id = billing_status_changed_workspace_id(msg.data.as_ref());
            if crate::utils::billing_lapse::is_billing_status_change_for_workspace(
                event_workspace_id,
                &my_workspace_id,
            ) {
                crate::utils::billing_lapse::refetch_billing_state();
                let ws_clone = ws_for_billing.clone();
                let identity = identity_for_billing.clone();
                let fence = fence_for_billing.clone();
                spawn_local(async move {
                    request_sync_catchup(&ws_clone, &identity, &fence).await;
                });
            }
        }
    });

    // ── Subscribe to error (KYO-806: payment-required sync refusal) ─────────
    // `handle_sync_bootstrap`/`handle_sync_delta` (apps/server/src/routes/
    // websocket.rs) refuse a lapsed workspace with a `send_error` carrying
    // `error_code == kyomi_types::PAYMENT_REQUIRED_CODE` — the *only* code
    // that must flip this tab into the paywall. The `Unverifiable` refusal
    // ("try again shortly") carries no code at all and must not (see
    // `billing_refusal_message`'s doc comment on the server side), so this
    // checks the code, never just "did an error arrive".
    let error_workspace_id = identity.workspace_id.clone();
    let unsub_error = ws.subscribe("error", move |msg| {
        if msg.workspace_id.as_deref() != Some(error_workspace_id.as_str()) {
            return;
        }
        let error_code = msg
            .data
            .as_ref()
            .and_then(|d| d.get("error_code"))
            .and_then(|v| v.as_str());
        if crate::utils::billing_lapse::is_payment_required_error_code(error_code) {
            crate::utils::billing_lapse::report_payment_required();
        }
    });

    // ── Register cleanup ──────────────────────────────────────────────────────
    // Unsubscribe when the caller's child Owner (see this function's doc
    // comment — KYO-833) is disposed: on a genuine workspace switch, or when
    // the component that owns it unmounts. Registers against whichever Owner
    // is current when this line runs, which is why the caller must invoke
    // this function from inside that Owner's `.with()` rather than directly
    // inside an Effect closure. The unsubscribe closures are `Box<dyn
    // FnOnce()>` which is !Send, so wrap them in SendWrapper to satisfy
    // on_cleanup's `Send + 'static` requirement.
    let unsub_action = SendWrapper::new(unsub_action);
    let unsub_complete = SendWrapper::new(unsub_complete);
    let unsub_reset = SendWrapper::new(unsub_reset);
    let unsub_billing = SendWrapper::new(unsub_billing);
    let unsub_error = SendWrapper::new(unsub_error);
    on_cleanup(move || {
        unsub_action.take()();
        unsub_complete.take()();
        unsub_reset.take()();
        unsub_billing.take()();
        unsub_error.take()();
    });

    // ── Watch connection state to send bootstrap or delta on connect ────────
    //
    // On each connect/reconnect, read the IDB cursor to decide:
    //   cursor == 0 → full bootstrap (first visit or after schema wipe)
    //   cursor > 0  → delta catch-up (return visit or reconnect)
    //
    // Always reads IDB rather than trusting an in-memory cursor — a schema
    // hash wipe clears IDB but cannot reach in-memory state, so the
    // in-memory value can be stale after a deploy.
    let ws_for_state = ws.clone();
    let identity_for_state = identity.clone();
    let fence_for_state = fence.clone();

    Effect::new(move |_| {
        let state = ws_for_state.connection_state.get();
        if state != ConnectionState::Connected {
            return;
        }

        // KYO-480: a new connection is a fresh chance to repair — reset the
        // per-connection anti-thrash guard so a mismatch that survived (or
        // whose repair never completed) on the previous connection gets
        // retried rather than staying permanently blocked.
        repair_guard.with_value(|g| g.borrow_mut().reset());

        let ws_send = ws_for_state.clone();
        let identity = identity_for_state.clone();
        let fence = fence_for_state.clone();

        spawn_local(async move {
            request_sync_catchup(&ws_send, &identity, &fence).await;
        });
    });
}

// ── Internal helpers ──────────────────────────────────────────────────────────

/// Read the IDB cursor for `identity` (person and workspace) and send the
/// appropriate `sync_bootstrap`/`sync_delta` request over `ws`.
///
/// Shared by the connect/reconnect `Effect` above and the
/// `billing_status_changed` subscription (KYO-807): a tab that was lapsed
/// had its bootstrap/delta refused while locked, so once billing unlocks it
/// must catch up exactly the same way a fresh connect would, without a
/// reload.
async fn request_sync_catchup(
    ws: &WebSocketContext,
    identity: &SignedInIdentity,
    fence: &WriteFence,
) {
    if !fence.allows() {
        return;
    }
    let idb_cursor = match crate::cache::db::init_cache_db(fence).await {
        Ok(db) => {
            let cursor = crate::cache::db::get_last_sync_id(&db, identity)
                .await
                .ok()
                .flatten()
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0);
            db.close();
            cursor
        }
        Err(_) => 0,
    };
    if !fence.allows() {
        return;
    }

    if idb_cursor == 0 {
        tracing::info!("sync: no cursor — sending sync_bootstrap");
        ws.send(serde_json::json!({"type": "sync_bootstrap"}));
    } else {
        tracing::info!(idb_cursor, "sync: IDB cursor found — sending sync_delta");
        ws.send(serde_json::json!({
            "type": "sync_delta",
            "last_sync_id": idb_cursor
        }));
    }
}

/// KYO-807: `broadcast_billing_status_changed`
/// (`kyomi_auth::websocket::helpers`) writes the workspace id under the
/// top-level key `"workspace_id"` — this reads that same key. The match
/// decision itself (`billing_lapse::is_billing_status_change_for_workspace`)
/// is unit-tested on the host; this extraction only exists because
/// `sync_engine` itself is `wasm32`-only and cannot compile into the host
/// test binary.
fn billing_status_changed_workspace_id(data: Option<&serde_json::Value>) -> Option<&str> {
    data.and_then(|d| d.get("workspace_id")).and_then(|v| v.as_str())
}

/// Read all entity types from IndexedDB and populate the store.
pub async fn hydrate_store_from_db(
    db: &crate::cache::db::CacheDb,
    identity: &SignedInIdentity,
    store: &SyncStore,
    still_current: &impl Fn() -> bool,
) {
    use crate::server_fns::chat::ChatSessionItem;
    use crate::server_fns::dashboards::DashboardListItem;
    use crate::types::WatchListItem;
    use kyomi_types::sync::entity_types;

    fn deser<T: serde::de::DeserializeOwned>(
        entries: &[(String, String, String)],
        entity_type: &str,
    ) -> Vec<T> {
        let mut items = Vec::with_capacity(entries.len());
        for (id, json, _ts) in entries {
            match serde_json::from_str(json) {
                Ok(item) => items.push(item),
                Err(e) => tracing::warn!(
                    entity_type,
                    entity_id = %id,
                    "hydration deser failed: {e}"
                ),
            }
        }
        items
    }

    if !still_current() {
        return;
    }
    if let Ok(entries) = crate::cache::db::read_all(db, identity, entity_types::DASHBOARD).await
        && still_current()
    {
        store.set_dashboards(deser::<DashboardListItem>(&entries, entity_types::DASHBOARD));
    }
    if !still_current() {
        return;
    }
    if let Ok(entries) = crate::cache::db::read_all(db, identity, entity_types::KNOWLEDGE).await
        && still_current()
    {
        store.set_knowledge_docs(deser::<DashboardListItem>(&entries, entity_types::KNOWLEDGE));
    }
    if !still_current() {
        return;
    }
    if let Ok(entries) = crate::cache::db::read_all(db, identity, entity_types::CHAT_SESSION).await
        && still_current()
    {
        store.set_chat_sessions(deser::<ChatSessionItem>(&entries, entity_types::CHAT_SESSION));
    }
    if !still_current() {
        return;
    }
    if let Ok(entries) = crate::cache::db::read_all(db, identity, entity_types::WATCH).await
        && still_current()
    {
        store.set_watches(deser::<WatchListItem>(&entries, entity_types::WATCH));
    }
    if !still_current() {
        return;
    }
    if let Ok(entries) = crate::cache::db::read_all(db, identity, entity_types::WORKSPACE_SETTINGS).await
        && let Some((_id, json, _ts)) = entries.first()
        && still_current()
    {
        match serde_json::from_str::<serde_json::Value>(json) {
            Ok(v) => store.set_workspace_settings(Some(parse_workspace_settings(&v))),
            Err(e) => tracing::warn!(
                entity_type = entity_types::WORKSPACE_SETTINGS,
                "hydration: failed to parse workspace settings JSON: {e}"
            ),
        }
    }

    if still_current()
        && let Ok(Some(_cursor)) = crate::cache::db::get_last_sync_id(db, identity).await
        && still_current()
    {
        store.mark_initialized();
    }
}


struct IndexedDbPersistence {
    identity: SignedInIdentity,
    fence: WriteFence,
}

impl SyncPersistence for IndexedDbPersistence {
    fn upsert(
        &self,
        entity_type: &str,
        entity_id: &str,
        _workspace_id: &str,
        json: &str,
        timestamp: &str,
    ) {
        if !self.fence.allows() {
            return;
        }
        let et = entity_type.to_string();
        let eid = entity_id.to_string();
        let json_str = json.to_string();
        let ts = timestamp.to_string();
        let identity = self.identity.clone();
        let fence = self.fence.clone();
        spawn_local(async move {
            if !fence.allows() {
                return;
            }
            match crate::cache::db::init_cache_db(&fence).await {
                Ok(db) => {
                    match crate::cache::db::upsert(
                        &db,
                        &identity,
                        &et,
                        &eid,
                        &json_str,
                        &ts,
                        &fence,
                    )
                    .await
                    {
                        Ok(crate::cache::db::CacheWriteOutcome::Stored) => {}
                        Ok(crate::cache::db::CacheWriteOutcome::Refused) => {
                            tracing::info!(
                                entity_type = %et,
                                entity_id = %eid,
                                "sync_action upsert refused after sign-out"
                            );
                        }
                        Err(e) => {
                            tracing::warn!(
                                entity_type = %et,
                                entity_id = %eid,
                                "sync_action upsert to IDB failed: {e}"
                            );
                        }
                    }
                    db.close();
                }
                Err(e) => {
                    tracing::warn!("sync_action: failed to open cache db: {e}");
                }
            }
        });
    }
    fn delete(&self, entity_type: &str, entity_id: &str, _workspace_id: &str) {
        if !self.fence.allows() {
            return;
        }
        let et = entity_type.to_string();
        let eid = entity_id.to_string();
        let identity = self.identity.clone();
        let fence = self.fence.clone();
        spawn_local(async move {
            if !fence.allows() {
                return;
            }
            match crate::cache::db::init_cache_db(&fence).await {
                Ok(db) => {
                    match crate::cache::db::delete(&db, &identity, &et, &eid, &fence).await {
                        Ok(crate::cache::db::CacheWriteOutcome::Stored) => {}
                        Ok(crate::cache::db::CacheWriteOutcome::Refused) => {
                            tracing::info!(
                                entity_type = %et,
                                entity_id = %eid,
                                "sync_action delete refused after sign-out"
                            );
                        }
                        Err(e) => {
                            tracing::warn!(
                                entity_type = %et,
                                entity_id = %eid,
                                "sync_action delete from IDB failed: {e}"
                            );
                        }
                    }
                    db.close();
                }
                Err(e) => {
                    tracing::warn!("sync_action delete: failed to open cache db: {e}");
                }
            }
        });
    }
}
