// SPDX-License-Identifier: AGPL-3.0-or-later

//! Chats list page — matches `apps/frontend/src/pages/ChatsList.jsx`.
//!
//! Displays a searchable, filterable list of chat sessions with status badges,
//! delete/bulk-delete, and real-time WebSocket updates. Follows the same
//! patterns as `dashboards_list.rs`.
//!
//! ## Features (Tasks 6.1–6.4)
//!
//! - Core layout: header with "New Chat" button, session list with Suspense
//! - Search with 300ms debounce calling `search_chat_messages`
//! - Filter buttons: All / My Conversations / Shared with Me / Slack
//! - Pinned filter toggle (star icon)
//! - Individual delete with confirm dialog
//! - Bulk selection with select-all and bulk delete bar
//! - Real-time WebSocket updates via `shared_conversation_activity`
//! - Custom `sessions-deleted` DOM event dispatch/subscription
//!
//! ## Unified list-page filter skeleton (F-010)
//!
//! Shares the page-header + toolbar skeleton with `dashboards_list.rs` and
//! `knowledge_page.rs`. The toolbar wrapper class
//! (`bg-background px-4 md:px-6 py-3 flex-shrink-0`), full-width
//! `<SearchInput class="flex-1" />`, and chip class strings (`FilterButton`
//! at the bottom of this file) are byte-identical to the dashboards
//! collection-chip implementation. Chats intentionally omits the sort
//! dropdown — chats are always ordered by recency and a sort control would
//! add no real choice. Pinned-toggle takes the slot the sort dropdown
//! occupies on the other two pages. See `dashboards_list.rs` for the full
//! skeleton documentation.

use leptos::prelude::*;

use phosphor_leptos::{Icon, IconWeight};
use crate::components::button::{Button, ButtonLink, ButtonSize, ButtonVariant, ToggleButton};
use crate::components::{Badge, BadgeVariant, Checkbox, ConfirmDialog, EmptyState, SearchInput, Skeleton};
use crate::server_fns::chat::{
    bulk_delete_sessions, delete_chat_session, ChatSessionItem,
};
use crate::server_fns::context::UserContext;

use super::format_relative_time;

// ─────────────────────────────────────────────────────────────────────────────
// Chat status / ownership helpers
// ─────────────────────────────────────────────────────────────────────────────

/// Chat ownership status — matches React `getChatStatus`.
#[derive(Clone, Copy, PartialEq)]
enum ChatStatus {
    Private,
    SharedByMe,
    SharedWithMe,
}

/// Determine the chat status for the current user — matches React `getChatStatus`.
fn get_chat_status(session: &ChatSessionItem, current_user_id: &str) -> ChatStatus {
    let is_owned = is_session_owned(session, current_user_id);

    if is_owned && session.shared {
        ChatStatus::SharedByMe
    } else if is_owned && !session.shared {
        ChatStatus::Private
    } else {
        ChatStatus::SharedWithMe
    }
}

/// Whether the current user owns the session — matches React `isOwned`.
///
/// React also checks `session.user_id === user?.user_id` as a fallback, but
/// `SessionListItem` from `kyomi_auth::chat_service` does not expose a top-level
/// `user_id` field. The `created_by` check is equivalent because the service
/// layer always populates `created_by` for sessions the user owns, so the
/// fallback is unnecessary here.
///
/// The `None` branch below is legacy-data handling, not a live server gap —
/// as of KYO-491 every one of `chat_service`'s three snapshot producers
/// (`write_new_session_sync_entry`'s `sync_log` write for a brand-new
/// session, `fetch_session_snapshot`'s live broadcast,
/// `list_sessions_for_sync`'s bootstrap) routes through
/// `session_snapshot_json`, which always populates `created_by`. It stays
/// because IndexedDB is a *cache*, not a re-derived view: a row a client
/// already has on disk from before this fix — written by the old
/// `create_session` (removed by KYO-494/#402; its replacement,
/// `write_new_session_sync_entry`, carried the identical minimal shape
/// until this fix), which only ever wrote `session_id`/`title`/timestamps
/// to `sync_log` — keeps `created_by: None` until that specific session is
/// re-bootstrapped (full IDB wipe, or the entity ages out), which is not
/// guaranteed to happen on upgrade. Removing this branch would silently
/// misclassify every such cached row the moment a user upgrades without a
/// full re-sync — see PR #400's identical reasoning for keeping the
/// mixed-timestamp tolerance in `sort_sessions_by_recency` above.
fn is_session_owned(session: &ChatSessionItem, current_user_id: &str) -> bool {
    if let Some(ref created_by) = session.created_by {
        created_by.user_id == current_user_id
    } else {
        // Legacy sessions without created_by — owned if not shared
        !session.shared
    }
}

/// Sort sessions most-recently-updated first.
///
/// `updated_at` reaches the client in two incompatible textual formats — RFC
/// 3339 (`sync_log` delta replay, `T` separator) and Postgres's
/// `CAST(... AS TEXT)` rendering (bootstrap and live-broadcast paths, space
/// separator) — so a byte-wise string comparison orders them inconsistently
/// (space `0x20` sorts below `T` `0x54`, see KYO-490). Sort on the value
/// [`parse_timestamp`](crate::utils::time::parse_timestamp) parses instead,
/// which accepts both forms. `Option<DateTime<FixedOffset>>` orders `None`
/// before `Some`, so under `Reverse` a session whose timestamp fails to parse
/// sinks to the bottom rather than floating to the top — the correct failure
/// mode for a list ordered by recency.
///
/// `pub(crate)` (KYO-498): this is the ordering the chats list actually
/// renders, so the cross-module regression test proving a brand-new
/// session's live-insert snapshot sorts to the top
/// (`server_fns::chat::new_session_live_insert_tests`) must call this exact
/// function rather than reimplement it — a copy could drift from what the
/// page renders and pass while the real page stays broken.
pub(crate) fn sort_sessions_by_recency(sessions: &mut [ChatSessionItem]) {
    sessions.sort_by_key(|s| std::cmp::Reverse(crate::utils::time::parse_timestamp(&s.updated_at)));
}

#[cfg(test)]
mod sort_sessions_by_recency_tests {
    use super::*;

    /// A minimal `ChatSessionItem` with only `session_id` and `updated_at`
    /// set — the two fields the sort under test reads.
    fn make_session(id: &str, updated_at: &str) -> ChatSessionItem {
        ChatSessionItem {
            session_id: id.to_string(),
            title: None,
            model: None,
            session_type: None,
            shared: false,
            shared_at: None,
            created_at: updated_at.to_string(),
            updated_at: updated_at.to_string(),
            message_count: 0,
            pinned_count: 0,
            unread_count: 0,
            created_by: None,
            slack_channel_id: None,
            chat_backend: None,
        }
    }

    fn session_ids(sessions: &[ChatSessionItem]) -> Vec<&str> {
        sessions.iter().map(|s| s.session_id.as_str()).collect()
    }

    /// KYO-490: RFC3339 (`T` separator, delta-replay path) and Postgres
    /// `CAST(... AS TEXT)` (space separator, bootstrap/broadcast paths) must
    /// sort by parsed instant, not by byte value. Space (0x20) sorts below
    /// `T` (0x54), so a raw string compare would place "10:15" (T-format)
    /// above "10:20" (space-format) despite being five minutes older — this
    /// is the exact mixed-format case from the ticket.
    #[test]
    fn sorts_mixed_rfc3339_and_postgres_formats_by_parsed_instant() {
        let mut sessions = vec![
            make_session("rfc3339-10-15", "2026-08-23T10:15:00+00:00"),
            make_session("postgres-10-20", "2026-08-23 10:20:00+00"),
            make_session("postgres-09-00", "2026-08-23 09:00:00+00"),
        ];

        sort_sessions_by_recency(&mut sessions);

        assert_eq!(
            session_ids(&sessions),
            vec!["postgres-10-20", "rfc3339-10-15", "postgres-09-00"],
        );
    }

    /// A session with an unparseable `updated_at` must sink to the bottom of
    /// the list, not float to the top — floating to the top is what the
    /// pre-fix byte-wise compare produced for any string that happened to
    /// start with a byte greater than a real timestamp's leading digit.
    #[test]
    fn unparseable_timestamp_sorts_last() {
        let mut sessions = vec![
            make_session("valid-newer", "2026-08-23T10:15:00+00:00"),
            make_session("garbage", "not-a-timestamp"),
            make_session("valid-older", "2026-08-23T09:00:00+00:00"),
        ];

        sort_sessions_by_recency(&mut sessions);

        assert_eq!(
            session_ids(&sessions),
            vec!["valid-newer", "valid-older", "garbage"],
        );
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// KYO-500 — disposal-safety regression test for `filtered_sessions`
// ─────────────────────────────────────────────────────────────────────────────

/// Reproduces the exact disposal race `filtered_sessions` (below, in
/// `ChatsListPage`) is exposed to, without needing a full page render.
///
/// `ChatsListPage::filtered_sessions` cannot be called directly in a unit
/// test — it is a closure captured inside the component body, not a
/// standalone function, and constructing a real `ChatsListPage` needs a
/// router, a `SyncStore` in context, and a `UserContext` `LocalResource`
/// fetched over a server function. Per KYO-500's own guidance ("if this
/// proves hard to trigger deterministically, a unit test that disposes an
/// owner and then re-runs the derive is acceptable"), this test instead
/// builds a minimal `Owner` hierarchy that reproduces the same *shape*:
///
/// - `layout_signal` stands in for `all_sessions_from_store` /
///   `user_ctx_resource` — owned by a parent `Owner` (the Layout), which is
///   never disposed by page navigation.
/// - `page_signal` stands in for `sessions` (itself a page-owned
///   `Signal::derive` over the SyncStore, per `filtered_sessions`'s own
///   comment) — owned by a child `Owner` (the page), which navigation DOES
///   dispose.
/// - `mixed_derive` stands in for `filtered_sessions` itself: it reads the
///   page-scoped signal with `.try_get()` (the KYO-500 fix) and the
///   Layout-scoped signal with a bare `.get()` (left unchanged, per the
///   ticket's rule against mechanically converting every `.get()`).
///
/// Dropping `page_owner` disposes `page_signal` exactly as navigating away
/// from `/chats` disposes the real page's signals. Updating `layout_signal`
/// afterwards models the Layout-scoped `SyncStore` receiving a
/// `sync_action` WebSocket update — the trigger the ticket names — and
/// reading `mixed_derive.get()` at that point is what would panic pre-fix.
#[cfg(test)]
mod filtered_sessions_disposal_tests {
    use leptos::prelude::*;

    /// Reading a mixed-lifetime derive after its page-scoped side is
    /// disposed must not panic, as long as the page-scoped read uses
    /// `.try_get()` — the KYO-500 fix applied to `filtered_sessions`.
    ///
    /// Mutation coverage (see PR description): reverting the `try_get()`
    /// call below to a bare `.get()` — exactly the pre-fix shape of
    /// `filtered_sessions`'s `sessions.get()` read — makes this test panic
    /// with "signal cannot be accessed: it has already been disposed",
    /// proving the assertion is load-bearing rather than vacuous.
    #[test]
    fn mixed_derive_survives_page_disposal_after_layout_update() {
        // Layout: outlives every page, exactly like the parent `Layout`
        // route's `SyncStore` / `UserContext` LocalResource.
        let layout_owner = Owner::new();
        layout_owner.set();
        let (layout_signal, set_layout_signal) = signal(vec![1_i32]);

        // Page: a child scope, exactly like `ChatsListPage`'s own signals
        // (and its `sessions` derive) nested under the Layout route.
        let page_owner = layout_owner.child();
        let page_signal = page_owner.with(|| signal(vec![10_i32, 20_i32]).0);

        // Mirrors `filtered_sessions`: page-scoped read via try_get() with a
        // neutral default (empty vec, same as the real fix), Layout-scoped
        // read via bare .get() (never disposed, so always safe).
        let mixed_derive = Signal::derive(move || {
            let mut items = page_signal.try_get().unwrap_or_default();
            items.extend(layout_signal.get());
            items
        });

        assert_eq!(mixed_derive.get(), vec![10, 20, 1], "sanity check before disposal");

        // Simulate navigating away from /chats: the page's reactive scope
        // (and everything owned by it, including `page_signal`) is disposed.
        drop(page_owner);

        // Simulate the Layout-scoped SyncStore updating after the page is
        // gone (e.g. a `sync_action` WebSocket message) — the trigger named
        // in the ticket. This must not panic.
        set_layout_signal.set(vec![2_i32, 3_i32]);

        // The actual regression assertion: reading the derive post-disposal
        // must not panic, and must fall back to the empty-vec default for
        // the disposed page-scoped side while still reflecting the live
        // Layout-scoped side.
        assert_eq!(mixed_derive.get(), vec![2, 3]);
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Chat filter enum
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq)]
enum ChatFilter {
    All,
    Mine,
    SharedWithMe,
    Slack,
}

// ─────────────────────────────────────────────────────────────────────────────
// Main page component
// ─────────────────────────────────────────────────────────────────────────────

/// Chats list page with search, filters, delete, bulk operations, and
/// real-time WebSocket updates.
#[component]
pub fn ChatsListPage() -> impl IntoView {
    // ── User context (for ownership checks + multi_user_enabled) ─────────
    // Provided by the parent Layout.
    let user_ctx_resource =
        expect_context::<LocalResource<Result<UserContext, ServerFnError>>>();

    // ── Sessions state ───────────────────────────────────────────────────
    // Base list from SyncStore — populated from IndexedDB on startup and kept
    // current by the sync engine (KYO-169). A separate override signal holds
    // server search results when the user types in the search box (Tier 2).
    let sync_store = expect_context::<crate::cache::store::SyncStore>();
    let store_initialized = sync_store.initialized();
    let all_sessions_from_store = sync_store.chat_sessions();

    // `search_results` holds server-side search hits when a search is active.
    // When None, the page renders from the SyncStore.
    let (search_results, set_search_results) = signal(Option::<Vec<ChatSessionItem>>::None);

    // ── Search (with 300ms debounce) ─────────────────────────────────────
    let (search_input, set_search_input) = signal(String::new());
    let (is_searching, set_is_searching) = signal(false);

    // ── Pinned filter ────────────────────────────────────────────────────
    let (show_pinned_only, set_show_pinned_only) = signal(false);

    // ── Chat filter ──────────────────────────────────────────────────────
    let (chat_filter, set_chat_filter) = signal(ChatFilter::All);

    // ── Selection state ──────────────────────────────────────────────────
    let (selected_chats, set_selected_chats) = signal(Vec::<String>::new());
    let (is_bulk_deleting, set_is_bulk_deleting) = signal(false);

    // ── Delete confirmation ──────────────────────────────────────────────
    let (confirm_open, set_confirm_open) = signal(false);
    let (confirm_title, set_confirm_title) = signal(String::new());
    let (confirm_message, set_confirm_message) = signal(String::new());
    // Stores the action to execute on confirm: single delete ID or bulk flag
    let (pending_delete, set_pending_delete) = signal(Option::<PendingDelete>::None);

    // ── Derived: current session list ────────────────────────────────────
    // When a text search is active, use the server search results.
    // Otherwise, use the SyncStore (with client-side pinned filter).
    let sessions = Signal::derive(move || {
        if let Some(results) = search_results.try_get().flatten() {
            if show_pinned_only.try_get().unwrap_or(false) {
                results.into_iter().filter(|s| s.pinned_count > 0).collect()
            } else {
                results
            }
        } else {
            // Mixed-lifetime derive (KYO-500): all_sessions_from_store comes
            // from the Layout-scoped SyncStore and is never disposed with
            // this page, so a bare .get() here is safe — show_pinned_only
            // just above is the page-scoped side and already uses try_get().
            let mut items = all_sessions_from_store.get(); // lint-allow: disposal-safe=Layout-scoped SyncStore signal, never disposed with this page
            if show_pinned_only.try_get().unwrap_or(false) {
                items.retain(|s| s.pinned_count > 0);
            }
            items
        }
    });

    // ── Debounced search ─────────────────────────────────────────────────
    // Tier 2 search: when the user types, call `search_chat_messages` on the
    // server (searches message *content*, not just session titles). The results
    // override the SyncStore view. When the query is cleared, revert to the
    // SyncStore (KYO-169).
    #[cfg(target_arch = "wasm32")]
    {
        use crate::server_fns::chat::search_chat_messages;
        use send_wrapper::SendWrapper;

        let timeout_handle: StoredValue<Option<SendWrapper<gloo_timers::callback::Timeout>>> =
            StoredValue::new(None);

        Effect::new(move |_| {
            let value = search_input.get();

            // Cancel any pending timeout
            timeout_handle.update_value(|h| {
                drop(h.take());
            });

            if value.trim().is_empty() {
                // No search — revert to SyncStore view
                set_is_searching.set(false);
                set_search_results.set(None);
                return;
            }

            let handle = gloo_timers::callback::Timeout::new(300, move || {
                set_is_searching.try_set(true);
                leptos::task::spawn_local(async move {
                    match search_chat_messages(value).await {
                        Ok(results) => {
                            set_search_results.try_set(Some(results));
                        }
                        Err(_) => {
                            set_search_results.try_set(Some(Vec::new()));
                        }
                    }
                    set_is_searching.try_set(false);
                });
            });

            timeout_handle.set_value(Some(SendWrapper::new(handle)));
        });

        on_cleanup(move || {
            timeout_handle.update_value(|h| {
                drop(h.take());
            });
        });
    }

    // SSR: no debounce needed — store is empty on SSR, search is client-only
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = set_search_results;
        Effect::new(move |_| {
            let value = search_input.get();
            if value.trim().is_empty() {
                set_is_searching.set(false);
            }
            // On SSR, search happens on next page load — no async calls
        });
    }

    // ── Clear selection when filter/search/pinned changes ────────────────
    Effect::new(move |_| {
        // Track all three signals
        let _ = chat_filter.get();
        let _ = search_input.get();
        let _ = show_pinned_only.get();
        set_selected_chats.set(Vec::new());
    });

    // ── Task 6.4: WebSocket subscription for shared_conversation_activity ─
    // Optimistically increments unread_count and updates updated_at in the
    // SyncStore when a message arrives in a shared session. The sync engine
    // handles structural changes (new sessions, deletes) — this subscription
    // handles the real-time activity indicator only (KYO-169).
    #[cfg(target_arch = "wasm32")]
    {
        use crate::components::chat::websocket_client::WebSocketContext;
        if let Some(ws_ctx) = use_context::<WebSocketContext>() {
            let store_for_ws = sync_store;
            let store_sessions_signal = sync_store.chat_sessions();
            let unsub = ws_ctx.subscribe("shared_conversation_activity", move |msg| {
                let Some(ref session_id) = msg.session_id else { return };
                // Find the affected session in the store, apply the activity
                // update, and upsert it back so the change propagates reactively.
                let mut current = store_sessions_signal.get_untracked();
                if let Some(session) = current.iter_mut().find(|s| s.session_id == *session_id) {
                    if !msg.timestamp.is_empty() {
                        session.updated_at = msg.timestamp.clone();
                    }
                    session.unread_count += 1;
                    store_for_ws.upsert_chat_session(session.clone());
                }
            });

            let unsub = send_wrapper::SendWrapper::new(unsub);
            on_cleanup(move || {
                unsub.take()();
            });
        }
    }

    // ── Task 6.4: Listen for sessions-deleted DOM event ──────────────────
    // NOTE: This Effect::new closure only runs once despite being inside an
    // effect, because all captured signals (`sync_store`, `set_selected_chats`)
    // are write-only — no reactive reads trigger re-execution. The `on_cleanup`
    // inside correctly removes the listener when the component unmounts.
    #[cfg(target_arch = "wasm32")]
    {
        use send_wrapper::SendWrapper;
        use wasm_bindgen::prelude::*;

        let store_for_delete = sync_store;
        Effect::new(move |_| {
            let window = web_sys::window().expect("window");

            let cb = Closure::<dyn Fn(web_sys::CustomEvent)>::new(move |event: web_sys::CustomEvent| {
                // Parse the detail
                if let Ok(detail) = js_sys::Reflect::get(&event.detail(), &"source".into())
                    && let Some(source) = detail.as_string()
                        && source == "chatsList" {
                            return; // Ignore our own events
                        }

                if let Ok(ids_val) = js_sys::Reflect::get(&event.detail(), &"sessionIds".into())
                    && let Some(ids_array) = ids_val.dyn_ref::<js_sys::Array>() {
                        let deleted_ids: Vec<String> = ids_array
                            .iter()
                            .filter_map(|v| v.as_string())
                            .collect();

                        if !deleted_ids.is_empty() {
                            for id in &deleted_ids {
                                store_for_delete.remove_chat_session(id);
                            }
                            set_selected_chats.try_update(|selected| {
                                selected.retain(|id| !deleted_ids.contains(id));
                            });
                        }
                    }
            });

            let _ = window.add_event_listener_with_callback(
                "sessions-deleted",
                cb.as_ref().unchecked_ref(),
            );

            // Store closure reference for cleanup
            let cleanup_cb = SendWrapper::new(cb);
            on_cleanup(move || {
                if let Some(window) = web_sys::window() {
                    let _ = window.remove_event_listener_with_callback(
                        "sessions-deleted",
                        cleanup_cb.as_ref().unchecked_ref(),
                    );
                }
            });
        });
    }

    // ── Dispatch sessions-deleted custom event ───────────────────────────
    #[cfg(target_arch = "wasm32")]
    fn dispatch_sessions_deleted(session_ids: &[String]) {
        if let Some(window) = web_sys::window() {
            let ids_array = js_sys::Array::new();
            for id in session_ids {
                ids_array.push(&wasm_bindgen::JsValue::from_str(id));
            }

            let detail = js_sys::Object::new();
            let _ = js_sys::Reflect::set(&detail, &"sessionIds".into(), &ids_array);
            let _ = js_sys::Reflect::set(
                &detail,
                &"source".into(),
                &wasm_bindgen::JsValue::from_str("chatsList"),
            );

            let init = web_sys::CustomEventInit::new();
            init.set_detail(&detail);

            if let Ok(event) = web_sys::CustomEvent::new_with_event_init_dict("sessions-deleted", &init)
            {
                let _ = window.dispatch_event(&event);
            }
        }
    }

    // ── Confirm dialog callbacks ─────────────────────────────────────────
    let store_for_confirm = sync_store;
    let on_confirm = Callback::new(move |()| {
        set_confirm_open.set(false);
        let pending = pending_delete.get_untracked();
        match pending {
            Some(PendingDelete::Single(session_id)) => {
                let store = store_for_confirm;
                leptos::task::spawn_local(async move {
                    if delete_chat_session(session_id.clone()).await.is_ok() {
                        store.remove_chat_session(&session_id);
                        #[cfg(target_arch = "wasm32")]
                        dispatch_sessions_deleted(&[session_id]);
                    }
                });
            }
            Some(PendingDelete::Bulk) => {
                let ids = selected_chats.get_untracked();
                if ids.is_empty() {
                    return;
                }
                set_is_bulk_deleting.set(true);
                let store = store_for_confirm;
                leptos::task::spawn_local(async move {
                    if bulk_delete_sessions(ids.clone()).await.is_ok() {
                        for id in &ids {
                            store.remove_chat_session(id);
                        }
                        set_selected_chats.try_set(Vec::new());
                        #[cfg(target_arch = "wasm32")]
                        dispatch_sessions_deleted(&ids);
                    }
                    set_is_bulk_deleting.try_set(false);
                });
            }
            None => {}
        }
        set_pending_delete.set(None);
    });

    let on_cancel = Callback::new(move |()| {
        set_confirm_open.set(false);
        set_pending_delete.set(None);
    });

    // ── Derived: filtered + sorted sessions ──────────────────────────────
    // Signal::derive so filter/sort changes DON'T force a <Transition>
    // re-render (which disposes child reactive scopes mid-evaluation).
    let filtered_sessions = Signal::derive(move || {
        // KYO-500: `sessions` is the page-scoped derive defined above (it
        // lives in this page's reactive scope even though it reads the
        // Layout-scoped SyncStore internally), so it can be disposed by a
        // navigation the Layout-scoped `user_ctx_resource` below survives.
        // try_get() with an empty-list fallback avoids the disposal panic;
        // `chat_filter` just below is the same page-scoped hazard and was
        // already treated this way.
        let current_sessions = sessions.try_get().unwrap_or_default();
        let filter = chat_filter.try_get().unwrap_or(ChatFilter::All);

        // Layout-scoped (`expect_context` LocalResource from the parent
        // Layout) — outlives this page, so a bare .get() here is safe.
        let user_id = user_ctx_resource
            .get() // lint-allow: disposal-safe=Layout-scoped user_ctx_resource, safe side of this mixed derive
            .and_then(|r| r.ok())
            .map(|ctx| ctx.user_id.clone())
            .unwrap_or_default();

        let mut filtered: Vec<ChatSessionItem> = match filter {
            ChatFilter::All => current_sessions,
            ChatFilter::Mine => current_sessions
                .into_iter()
                .filter(|s| {
                    let status = get_chat_status(s, &user_id);
                    status == ChatStatus::Private || status == ChatStatus::SharedByMe
                })
                .collect(),
            ChatFilter::SharedWithMe => current_sessions
                .into_iter()
                .filter(|s| get_chat_status(s, &user_id) == ChatStatus::SharedWithMe)
                .collect(),
            ChatFilter::Slack => current_sessions
                .into_iter()
                .filter(|s| s.slack_channel_id.is_some() && s.shared)
                .collect(),
        };

        sort_sessions_by_recency(&mut filtered);
        filtered
    });

    // ── Derived: multi_user_enabled capability ───────────────────────────
    // KYO-548: what this derive reads (Layout-scoped user_ctx_resource) does
    // not establish disposal safety by itself -- `Signal::derive` registers
    // against whatever Owner is current at CONSTRUCTION, which is this
    // page's Owner regardless of what the closure reads (see
    // docs/standards/leptos-frontend-patterns/derive-disposal-scope-is-where-it-was-created.md).
    // This derive is page-owned and safe because every read of it
    // (chat_list.rs:785, 900) is inside this page's own view tree -- a
    // descendant reactive scope of the same page Owner -- so the derive and
    // its readers are disposed together.
    let multi_user_enabled = Signal::derive(move || {
        user_ctx_resource
            .get() // lint-allow: disposal-safe=page-owned derive, all reads confined to this page's own view tree (chat_list.rs:785,900); see KYO-548
            .and_then(|r| r.ok())
            .and_then(|ctx| ctx.capabilities.get("multi_user_enabled").copied())
            .unwrap_or(false)
    });

    // ── Derived: current user_id ─────────────────────────────────────────
    // KYO-548: page-owned derive (created here, in this page component
    // body), safe on the same grounds as multi_user_enabled above -- every
    // read of it (chat_list.rs:676 via selectable_session_ids, 899) is
    // inside this page's own view/closure tree, a descendant scope of the
    // same page Owner. See
    // docs/standards/leptos-frontend-patterns/derive-disposal-scope-is-where-it-was-created.md.
    let current_user_id = Signal::derive(move || {
        user_ctx_resource
            .get() // lint-allow: disposal-safe=page-owned derive, all reads confined to this page's own view tree (chat_list.rs:676,899); see KYO-548
            .and_then(|r| r.ok())
            .map(|ctx| ctx.user_id.clone())
            .unwrap_or_default()
    });

    // ── Derived: selectable sessions (owned by current user) ─────────────
    let selectable_session_ids = move || -> Vec<String> {
        let uid = current_user_id.get();
        filtered_sessions.get()
            .iter()
            .filter(|s| is_session_owned(s, &uid))
            .map(|s| s.session_id.clone())
            .collect()
    };

    let has_selection = move || !selected_chats.get().is_empty();
    let selection_count = move || selected_chats.get().len();
    let is_all_selected = move || {
        let selectable = selectable_session_ids();
        let selected = selected_chats.get();
        !selectable.is_empty() && selected.len() == selectable.len()
    };

    // ── Handlers ─────────────────────────────────────────────────────────

    let handle_delete_click = move |session_id: String| {
        set_pending_delete.set(Some(PendingDelete::Single(session_id)));
        set_confirm_title.set("Delete Chat?".to_string());
        set_confirm_message
            .set("Are you sure you want to delete this chat? This action cannot be undone.".to_string());
        set_confirm_open.set(true);
    };

    let handle_bulk_delete = move |_| {
        let count = selection_count();
        if count == 0 {
            return;
        }
        set_pending_delete.set(Some(PendingDelete::Bulk));
        let suffix = if count != 1 { "s" } else { "" };
        set_confirm_title.set(format!("Delete {count} chat{suffix}?"));
        set_confirm_message
            .set("Are you sure you want to delete these chats? This action cannot be undone.".to_string());
        set_confirm_open.set(true);
    };

    let toggle_select_all = move |_| {
        if is_all_selected() {
            set_selected_chats.set(Vec::new());
        } else {
            set_selected_chats.set(selectable_session_ids());
        }
    };

    let toggle_chat_selection = move |session_id: String| {
        set_selected_chats.update(|selected| {
            if let Some(pos) = selected.iter().position(|id| *id == session_id) {
                selected.remove(pos);
            } else {
                selected.push(session_id);
            }
        });
    };

    view! {
        <div class="flex flex-col h-full bg-background" style="flex-direction: column;">
            // Header
            <div class="page-header h-16 px-4 md:px-6 flex-shrink-0 flex items-center justify-between">
                <h1 class="text-3xl font-display text-foreground">"Chats"</h1>

                // New Chat Button
                <ButtonLink href="/chat" size=ButtonSize::Sm>
                    <Icon icon=phosphor_leptos::PLUS size="14px" />
                    "New Chat"
                </ButtonLink>
            </div>

            // Search and Filter Toolbar
            <div class="bg-background px-4 md:px-6 py-3 flex-shrink-0">
                // Search Bar and Pinned Filter
                <div class="flex items-center gap-3">
                    // Select-all checkbox
                    <Show when=move || !selectable_session_ids().is_empty()>
                        <div class="flex items-center shrink-0">
                            <Checkbox
                                checked=Signal::derive(is_all_selected)
                                on_change=Callback::new(move |_: bool| toggle_select_all(()))
                            />
                        </div>
                    </Show>

                    <SearchInput
                        // Single-source derive (page-scoped search_input only) — no
                        // Layout-scoped signal mixed in, so no disposal hazard (KYO-500).
                        value=Signal::derive(move || search_input.get()) // lint-allow: disposal-safe=single-source derive, page-scoped search_input only
                        on_input=Callback::new(move |val: String| set_search_input.set(val))
                        placeholder="Search chats..."
                        searching=MaybeProp::derive(move || Some(is_searching.get()))
                        class="flex-1"
                    />

                    // Pinned Filter Toggle
                    <ToggleButton
                        variant=Signal::derive(move || if show_pinned_only.get() { ButtonVariant::Active } else { ButtonVariant::Secondary })
                        size=ButtonSize::Icon
                        aria_label=MaybeProp::derive(move || Some(if show_pinned_only.get() { "Show all chats".to_string() } else { "Show only pinned chats".to_string() }))
                        on:click=move |_| set_show_pinned_only.update(|v| *v = !*v)
                    >
                        <Icon icon=phosphor_leptos::STAR attr:class=move || if show_pinned_only.get() { "fill-current" } else { "" } size="16px" />
                    </ToggleButton>
                </div>

                // Filter Buttons OR Bulk Action Bar
                <Show
                    when=has_selection
                    fallback=move || {
                        let multi = multi_user_enabled.get();
                        view! {
                            <div class="flex items-center gap-2 mt-3">
                                // The four FilterButton `active` derives below each read
                                // only the page-scoped `chat_filter` signal — no Layout-scoped
                                // signal mixed in, so no disposal hazard (KYO-500).
                                <FilterButton
                                    label="All"
                                    active=Signal::derive(move || chat_filter.get() == ChatFilter::All) // lint-allow: disposal-safe=single-source derive, page-scoped chat_filter only
                                    on_click=Callback::new(move |()| set_chat_filter.set(ChatFilter::All))
                                />
                                <Show when=move || multi>
                                    <FilterButton
                                        label="My Conversations"
                                        active=Signal::derive(move || chat_filter.get() == ChatFilter::Mine) // lint-allow: disposal-safe=single-source derive, page-scoped chat_filter only
                                        on_click=Callback::new(move |()| set_chat_filter.set(ChatFilter::Mine))
                                    />
                                    <FilterButton
                                        label="Shared with Me"
                                        active=Signal::derive(move || chat_filter.get() == ChatFilter::SharedWithMe) // lint-allow: disposal-safe=single-source derive, page-scoped chat_filter only
                                        on_click=Callback::new(move |()| set_chat_filter.set(ChatFilter::SharedWithMe))
                                    />
                                </Show>
                                <FilterButton
                                    label="Slack"
                                    active=Signal::derive(move || chat_filter.get() == ChatFilter::Slack) // lint-allow: disposal-safe=single-source derive, page-scoped chat_filter only
                                    on_click=Callback::new(move |()| set_chat_filter.set(ChatFilter::Slack))
                                    icon=std::sync::Arc::new(|| view! {
                                        <svg class="w-3.5 h-3.5" viewBox="0 0 24 24" fill="currentColor">
                                            <path d="M6 15a2 2 0 0 1-2 2a2 2 0 0 1-2-2a2 2 0 0 1 2-2h2v2zm1 0a2 2 0 0 1 2-2a2 2 0 0 1 2 2v5a2 2 0 0 1-2 2a2 2 0 0 1-2-2v-5zm2-8a2 2 0 0 1-2-2a2 2 0 0 1 2-2a2 2 0 0 1 2 2v2H9zm0 1a2 2 0 0 1 2 2a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2a2 2 0 0 1 2-2h5zm8 2a2 2 0 0 1 2-2a2 2 0 0 1 2 2a2 2 0 0 1-2 2h-2v-2zm-1 0a2 2 0 0 1-2 2a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2a2 2 0 0 1 2 2v5zm-2 8a2 2 0 0 1 2 2a2 2 0 0 1-2 2a2 2 0 0 1-2-2v-2h2zm0-1a2 2 0 0 1-2-2a2 2 0 0 1 2-2h5a2 2 0 0 1 2 2a2 2 0 0 1-2 2h-5z"/>
                                        </svg>
                                    }.into_any())
                                />
                            </div>
                        }
                    }
                >
                    <div class="flex items-center gap-3 mt-3">
                        <span class="text-sm font-medium text-foreground">
                            {move || format!("{} selected", selection_count())}
                        </span>
                        <Button
                            variant=ButtonVariant::GhostDestructive
                            size=ButtonSize::Sm
                            disabled=is_bulk_deleting.get()
                            on:click=handle_bulk_delete
                        >
                            <Icon icon=phosphor_leptos::TRASH attr:class="h-4 w-4 sm:mr-1.5" />
                            <span class="hidden sm:inline">
                                {move || if is_bulk_deleting.get() { "Deleting..." } else { "Delete" }}
                            </span>
                        </Button>
                        <Button
                            variant=ButtonVariant::GhostMuted
                            size=ButtonSize::Sm
                            class="ml-auto"
                            on:click=move |_| set_selected_chats.set(Vec::new())
                        >
                            "Cancel"
                        </Button>
                    </div>
                </Show>

                // Results Count
                <Show when=move || !search_input.get().is_empty()>
                    <div class="text-sm text-muted-foreground mt-2">
                        {move || {
                            let count = sessions.get().len();
                            let query = search_input.get();
                            let label = if count == 1 { "chat" } else { "chats" };
                            format!("{count} {label} matching \"{query}\"")
                        }}
                    </div>
                </Show>
            </div>

            // Chats List — uses Show instead of Transition+Suspend to avoid
            // disposing child reactive scopes when filter/search signals change.
            <div class="flex-1 overflow-y-auto p-4 md:p-6">
                <Show
                    when=move || user_ctx_resource.get().is_some() && store_initialized.get()
                    fallback=move || view! { <ChatsLoadingSkeleton /> }
                >
                    {move || {
                        let current_sessions = sessions.get();

                        if current_sessions.is_empty() {
                            let searching = !search_input.get().is_empty();
                            return if searching {
                                view! {
                                    <EmptyState
                                        icon=std::sync::Arc::new(|| view! { <Icon icon=phosphor_leptos::CHATS weight=IconWeight::Duotone size="64px" /> }.into_any())
                                        title="No chats found"
                                        description="Try a different search term"
                                    />
                                }.into_any()
                            } else {
                                view! {
                                    <EmptyState
                                        icon=std::sync::Arc::new(|| view! { <Icon icon=phosphor_leptos::CHATS weight=IconWeight::Duotone size="64px" /> }.into_any())
                                        title="No chats yet"
                                        description="Start a new conversation to get started"
                                        action=std::sync::Arc::new(|| view! {
                                            <ButtonLink href="/chat">
                                                <Icon icon=phosphor_leptos::PLUS size="14px" />
                                                "Start New Chat"
                                            </ButtonLink>
                                        }.into_any())
                                    />
                                }.into_any()
                            };
                        }

                        let filtered = filtered_sessions.get();
                        let uid = current_user_id.get();
                        let multi = multi_user_enabled.get();

                        if filtered.is_empty() {
                            return view! {
                                <EmptyState
                                    icon=std::sync::Arc::new(|| view! { <Icon icon=phosphor_leptos::CHATS weight=IconWeight::Duotone size="64px" /> }.into_any())
                                    title="No conversations found"
                                    description="Try adjusting your filters or start a new chat"
                                />
                            }.into_any();
                        }

                        let items = filtered
                            .into_iter()
                            .map(|session| {
                                let session_id = session.session_id.clone();
                                let session_id_nav = session.session_id.clone();
                                let session_id_delete = session.session_id.clone();
                                let session_id_select = session.session_id.clone();
                                let title = session.title.clone().unwrap_or_else(|| "Untitled Chat".to_string());
                                let relative_time = format_relative_time(&session.updated_at);
                                let status = get_chat_status(&session, &uid);
                                let owned = is_session_owned(&session, &uid);
                                let is_slack = session.slack_channel_id.is_some() && session.shared;
                                let unread_count = session.unread_count;
                                let created_by_name = session
                                    .created_by
                                    .as_ref()
                                    .map(|cb| cb.display_name.clone());

                                let session_id_check = session_id.clone();
                                let session_id_check2 = session_id.clone();
                                let is_selected = move || {
                                    selected_chats.get().contains(&session_id_check)
                                };
                                let is_selected_class = move || {
                                    selected_chats.get().contains(&session_id_check2)
                                };

                                let handle_delete = handle_delete_click;
                                let toggle_select = toggle_chat_selection;

                                view! {
                                    <div class=move || {
                                        let base = "group flex items-center gap-3 bg-card border rounded-lg hover:border-border hover:shadow-sm transition-all";
                                        if is_selected_class() {
                                            format!("{base} border-primary/50 ring-2 ring-primary/20")
                                        } else {
                                            format!("{base} border-border")
                                        }
                                    }>
                                        // Checkbox for owned sessions
                                        {if owned {
                                            let sid = session_id_select.clone();
                                            Some(view! {
                                                <div class="pl-4 flex items-center shrink-0">
                                                    <Checkbox
                                                        checked=Signal::derive(is_selected)
                                                        on_change=Callback::new(move |_: bool| {
                                                            toggle_select(sid.clone());
                                                        })
                                                    />
                                                </div>
                                            })
                                        } else {
                                            None
                                        }}

                                        <a
                                            href=format!("/chat/{session_id_nav}")
                                            class=move || {
                                                if owned {
                                                    "flex-1 min-w-0 p-4 cursor-pointer pl-0"
                                                } else {
                                                    "flex-1 min-w-0 p-4 cursor-pointer"
                                                }
                                            }
                                        >
                                            <div class="flex items-start justify-between gap-4">
                                                <div class="flex-1 min-w-0">
                                                    <div class="flex items-center gap-2 mb-1">
                                                        <h3 class="text-base font-display text-foreground truncate">
                                                            {title.clone()}
                                                        </h3>

                                                        // Status badges
                                                        {if is_slack {
                                                            Some(view! {
                                                                <Badge variant=BadgeVariant::Outline class="flex items-center gap-1">
                                                                    <svg class="w-3 h-3" viewBox="0 0 24 24" fill="currentColor">
                                                                        <path d="M6 15a2 2 0 0 1-2 2a2 2 0 0 1-2-2a2 2 0 0 1 2-2h2v2zm1 0a2 2 0 0 1 2-2a2 2 0 0 1 2 2v5a2 2 0 0 1-2 2a2 2 0 0 1-2-2v-5zm2-8a2 2 0 0 1-2-2a2 2 0 0 1 2-2a2 2 0 0 1 2 2v2H9zm0 1a2 2 0 0 1 2 2a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2a2 2 0 0 1 2-2h5zm8 2a2 2 0 0 1 2-2a2 2 0 0 1 2 2a2 2 0 0 1-2 2h-2v-2zm-1 0a2 2 0 0 1-2 2a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2a2 2 0 0 1 2 2v5zm-2 8a2 2 0 0 1 2 2a2 2 0 0 1-2 2a2 2 0 0 1-2-2v-2h2zm0-1a2 2 0 0 1-2-2a2 2 0 0 1 2-2h5a2 2 0 0 1 2 2a2 2 0 0 1-2 2h-5z"/>
                                                                    </svg>
                                                                    "Slack"
                                                                </Badge>
                                                            }.into_any())
                                                        } else if multi {
                                                            match status {
                                                                ChatStatus::Private => Some(view! {
                                                                    <Badge variant=BadgeVariant::Secondary>"Private"</Badge>
                                                                }.into_any()),
                                                                ChatStatus::SharedByMe => Some(view! {
                                                                    <Badge variant=BadgeVariant::Default>"Shared"</Badge>
                                                                }.into_any()),
                                                                ChatStatus::SharedWithMe => Some(view! {
                                                                    <Badge variant=BadgeVariant::Default>
                                                                        {created_by_name.clone().unwrap_or_else(|| "Shared".to_string())}
                                                                    </Badge>
                                                                }.into_any()),
                                                            }
                                                        } else {
                                                            None
                                                        }}

                                                        // Unread count badge
                                                        {if unread_count > 0 {
                                                            Some(view! {
                                                                <Badge variant=BadgeVariant::Warning>
                                                                    {format!("{unread_count} new")}
                                                                </Badge>
                                                            })
                                                        } else {
                                                            None
                                                        }}
                                                    </div>
                                                    <p class="text-sm text-muted-foreground">
                                                        {relative_time}
                                                    </p>
                                                </div>

                                                <div class="flex items-center gap-2">
                                                    // Delete button (only for owned sessions)
                                                    {if owned {
                                                        let sid = session_id_delete.clone();
                                                        Some(view! {
                                                            <Button
                                                                variant=ButtonVariant::Ghost
                                                                size=ButtonSize::Icon
                                                                aria_label="Delete chat"
                                                                class="flex-shrink-0"
                                                                on:click=move |ev: leptos::ev::MouseEvent| {
                                                                    ev.prevent_default();
                                                                    ev.stop_propagation();
                                                                    handle_delete(sid.clone());
                                                                }
                                                            >
                                                                <Icon icon=phosphor_leptos::TRASH size="14px" attr:class="text-destructive" />
                                                            </Button>
                                                        })
                                                    } else {
                                                        None
                                                    }}
                                                </div>
                                            </div>
                                        </a>
                                    </div>
                                }
                            })
                            .collect_view();

                        view! {
                            <div class="max-w-4xl mx-auto" style="display: block;">
                                <div class="space-y-2">
                                    {items}
                                </div>
                            </div>
                        }.into_any()
                    }}
                </Show>
            </div>

            // Confirm Dialog
            {move || {
                let title = confirm_title.get();
                let message = confirm_message.get();
                view! {
                    <ConfirmDialog
                        // Single-source derive (page-scoped confirm_open only) — no
                        // Layout-scoped signal mixed in, so no disposal hazard (KYO-500).
                        open=Signal::derive(move || confirm_open.get()) // lint-allow: disposal-safe=single-source derive, page-scoped confirm_open only
                        title=title
                        message=message
                        confirm_text="Delete"
                        on_confirm=on_confirm
                        on_cancel=on_cancel
                    />
                }
            }}
        </div>
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Sub-components
// ─────────────────────────────────────────────────────────────────────────────

/// What kind of delete is pending confirmation.
#[derive(Clone)]
enum PendingDelete {
    Single(String),
    Bulk,
}

/// Loading skeleton matching chat list card layout.
#[component]
fn ChatsLoadingSkeleton() -> impl IntoView {
    view! {
        <div class="max-w-4xl mx-auto space-y-2">
            {(0..6).map(|_| view! {
                <div class="flex items-center gap-3 bg-card border border-border rounded-lg p-4">
                    <div class="flex-1 min-w-0">
                        <Skeleton class="h-5 w-2/5 mb-2" />
                        <Skeleton class="h-4 w-1/4" />
                    </div>
                </div>
            }).collect_view()}
        </div>
    }
}

/// A filter button in the toolbar — matches React's filter button styling.
#[component]
fn FilterButton(
    /// Button label text.
    #[prop(into)]
    label: String,
    /// Whether this filter is currently active.
    active: Signal<bool>,
    /// Called when clicked.
    on_click: Callback<()>,
    /// Optional icon rendered before the label.
    #[prop(optional)]
    icon: Option<ChildrenFn>,
) -> impl IntoView {
    view! {
        <button
            on:click=move |_| on_click.run(())
            class=move || {
                if active.get() {
                    "px-3 py-1.5 text-sm rounded-lg transition-colors flex items-center gap-1.5 bg-primary text-primary-foreground"
                } else {
                    "px-3 py-1.5 text-sm rounded-lg transition-colors flex items-center gap-1.5 bg-secondary text-foreground border border-border hover:bg-secondary/80"
                }
            }
        >
            {icon.map(|i| i())}
            {label}
        </button>
    }
}
