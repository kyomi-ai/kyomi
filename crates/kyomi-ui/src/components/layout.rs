// SPDX-License-Identifier: AGPL-3.0-or-later

//! Layout shell — sidebar + content area.
//!
//! React sidebar structure:
//! - Header: collapse toggle (left), logo images (right of toggle)
//! - Nav: New Chat, Chats, Dashboards, Watches, Knowledge, SQL Editor
//! - Recent Chats: scrollable list, hidden when collapsed
//! - User Menu: avatar + name + workspace, dropdown with Settings/Help/Feedback/Logout

use leptos::prelude::*;
use phosphor_leptos::{Icon, IconWeight};
use leptos_router::hooks::use_navigate;
use leptos_router::NavigateOptions;

use crate::components::chat::WebSocketProvider;
use crate::components::empty_state::EmptyStateVariant;
use crate::components::feedback_modal::FeedbackModal;
use crate::components::invitation_status_bar::InvitationStatusBar;
use crate::components::modal::{Modal, ModalSize};
use crate::components::popover::{Placement, Popover};
use crate::components::workspace_switch::{AlertLinkWorkspace, use_workspace_switch};
use crate::components::{Badge, BadgeVariant, EmptyState};
use crate::browser_data::{BrowserScope, CurrentIdentity};
#[cfg(target_arch = "wasm32")]
use crate::browser_data::CurrentWriteFence;
#[cfg(target_arch = "wasm32")]
use crate::query_cache::QueryCache;
use crate::query_cache::{provide_query_cache, use_query};
use crate::server_fns::context::get_user_context;
use crate::server_fns::security::logout;
use crate::server_fns::home::get_landing_config;
use crate::server_fns::sidebar::{SidebarUser, get_recent_sessions, get_sidebar_user};
use crate::server_fns::watches::get_unread_alerts_count;
use crate::server_fns::workspace::list_my_workspaces;

/// Map a workspace's subscription tier to a badge variant for the switcher.
///
/// Matches the React reference exactly: enterprise gets the solid/primary
/// badge, team gets the secondary badge, everything else (free, pro, etc.)
/// gets the outline badge.
fn tier_badge_variant(tier: &str) -> BadgeVariant {
    match tier {
        "enterprise" => BadgeVariant::Default,
        "team" => BadgeVariant::Secondary,
        _ => BadgeVariant::Outline,
    }
}

#[cfg(test)]
mod tier_badge_variant_tests {
    use super::*;

    #[test]
    fn maps_known_and_unknown_tiers_to_expected_variants() {
        assert!(matches!(tier_badge_variant("enterprise"), BadgeVariant::Default));
        assert!(matches!(tier_badge_variant("team"), BadgeVariant::Secondary));
        assert!(matches!(tier_badge_variant("free"), BadgeVariant::Outline));
        assert!(matches!(tier_badge_variant(""), BadgeVariant::Outline));
    }
}

/// Main layout shell wrapping all Leptos pages.
///
/// Matches React Sidebar.jsx mobile behaviour:
/// - Mobile (<768px): sidebar hidden by default, hamburger header bar at top
/// - Desktop (768px+): sidebar always visible (collapsed/expanded)
#[component]
pub fn Layout(children: ChildrenFn) -> impl IntoView {
    // Restore collapsed state from localStorage so it persists across navigation.
    // Each route creates its own Layout instance, so without persistence the
    // sidebar always resets to expanded on page change.
    let initial_collapsed = {
        #[cfg(target_arch = "wasm32")]
        {
            web_sys::window()
                .and_then(|w| w.local_storage().ok().flatten())
                .and_then(|s| s.get_item("sidebar_collapsed").ok().flatten())
                .map(|v| v == "true")
                .unwrap_or(false)
        }
        #[cfg(not(target_arch = "wasm32"))]
        { false }
    };
    let (collapsed, set_collapsed) = signal(initial_collapsed);
    let (is_mobile, set_is_mobile) = signal(false);
    #[cfg(not(target_arch = "wasm32"))]
    let _ = set_is_mobile;
    let (mobile_open, set_mobile_open) = signal(false);

    // Trigger signal to refetch sidebar user info after a token refresh.
    // Bumping this value causes the LocalResource to re-execute without a page reload.
    let (auth_retry, set_auth_retry) = signal(0u32);
    #[cfg(not(target_arch = "wasm32"))]
    let _ = &set_auth_retry;

    // Fetch sidebar user info — used for both the sidebar UI and WebSocket auth signals.
    // Uses LocalResource to avoid "reading resource outside Suspense" warnings —
    // this resource is read in Memo closures which run outside Suspense.
    // Depends on `auth_retry` so we can refetch after a silent token refresh.
    let user_info = LocalResource::new(move || {
        let _retry = auth_retry.get(); // track the trigger signal
        get_sidebar_user()
    });

    // Fetch the full UserContext once at the Layout level and provide it via
    // Leptos context. Pages read this with `expect_context` instead of each
    // creating their own resource — which eliminates the `get_user_context`
    // network request (and the accompanying skeleton flash) on every
    // navigation. The Layout is a parent route and mounts once for the whole
    // authed session, so this resource survives page changes.
    let (user_ctx_version, set_user_ctx_version) = signal(0u32);
    #[cfg(not(target_arch = "wasm32"))]
    let _ = &set_user_ctx_version;

    // Register these two triggers with the KYO-806 billing-lapse module so
    // `report_payment_required()` (called from `PaywallAwareClient`, the
    // raw-fetch 402 helper, and the sync engine's WS error handler — none of
    // which run inside this reactive owner) can force a refetch of both
    // `get_sidebar_user` and `get_user_context` without duplicating this
    // Layout's own token-refresh retry plumbing. Also used by KYO-807:
    // `cache::sync_engine`'s `billing_status_changed` WebSocket subscription
    // calls `refetch_billing_state()` directly once a billing-status push
    // arrives over an already-open connection, so every open tab locks or
    // unlocks without a reload.
    #[cfg(target_arch = "wasm32")]
    {
        crate::utils::billing_lapse::register_refetch_triggers(set_auth_retry, set_user_ctx_version);
        // Undo the registration above when THIS Layout instance unmounts —
        // which happens whenever navigation leaves the authed shell this
        // instance covers (e.g. to /login, /onboarding, /billing/return —
        // see app.rs's route tree) — so a `refetch_billing_state()` call
        // that lands after unmount but before the next Layout instance
        // registers its own triggers can't bump this instance's now-
        // disposed `WriteSignal`s. See
        // `utils::billing_lapse::unregister_refetch_triggers`'s doc comment
        // for the full reasoning.
        on_cleanup(crate::utils::billing_lapse::unregister_refetch_triggers);
    }

    let user_ctx = LocalResource::new(move || {
        let _v = user_ctx_version.get();
        get_user_context()
    });
    provide_context(user_ctx);

    // Install the list-query cache (KYO-22 Part 2). Lives at the Layout
    // level so cached list data survives navigation between authed pages.
    provide_query_cache();

    // The sidebar's single user-info resource is also available to pages
    // (Settings' datasource form reads is_personal_mode from it; KYO-1029).
    provide_context(user_info);

    // Setup completion/dismissal writes happen in server functions/background
    // turns; refetch the one Layout-owned sidebar-user resource and
    // invalidate the sidebar's cached landing link when either surface
    // announces a setup-state change (KYO-1029).
    #[cfg(target_arch = "wasm32")]
    {
        use send_wrapper::SendWrapper;
        use wasm_bindgen::prelude::*;

        let user_info_for_setup = user_info;
        let cache_for_setup = expect_context::<QueryCache>();
        let window = web_sys::window().expect("window");
        let cb = Closure::<dyn Fn(web_sys::Event)>::new(move |_: web_sys::Event| {
            cache_for_setup.try_invalidate("landing_config");
            user_info_for_setup.refetch();
        });
        let _ = window.add_event_listener_with_callback(
            "setup-state-changed",
            cb.as_ref().unchecked_ref(),
        );
        let cb_ref: js_sys::Function =
            cb.as_ref().unchecked_ref::<js_sys::Function>().clone();
        let cb_wrapper = SendWrapper::new(cb);
        let window_clone = window;
        on_cleanup(move || {
            let _ = window_clone
                .remove_event_listener_with_callback("setup-state-changed", &cb_ref);
            drop(cb_wrapper);
        });
    }

    // Create and provide the reactive in-memory sync store (KYO-169).
    // Lives at the Layout level alongside the query cache so all authed pages
    // share a single store instance that survives navigation.
    let sync_store = crate::cache::store::SyncStore::new();
    provide_context(sync_store);
    #[cfg(target_arch = "wasm32")]
    let write_fence =
        CurrentWriteFence(RwSignal::new(crate::browser_data::current_write_fence()));

    // Auth guard: tracks whether the user has been authenticated and browser
    // data preparation has completed. Starts as `false`; set to `true` once
    // `user_info` resolves and `prepare_signed_in_browser_session` finishes.
    // While `false`, the layout renders a loading state instead of the full
    // app shell, preventing unauthenticated users from seeing protected pages.
    // Matches React's `<ProtectedRoute>` in App.jsx.
    #[cfg(target_arch = "wasm32")]
    let (auth_confirmed, set_auth_confirmed) = signal(false);
    #[cfg(not(target_arch = "wasm32"))]
    let (auth_confirmed, _) = signal(false);

    // Tracks whether a token refresh is already in-flight (prevents duplicate refreshes).
    #[cfg(target_arch = "wasm32")]
    let (refreshing, set_refreshing) = signal(false);

    // Retry budget: tracks timestamps (ms since epoch) of each refresh attempt
    // within a sliding window. Prevents infinite refresh loops when the server
    // keeps returning auth errors even after a successful /auth/refresh call.
    // Separate concern from `refreshing` — that guards concurrency, this guards
    // total attempts over time.
    #[cfg(target_arch = "wasm32")]
    const REFRESH_BUDGET_WINDOW_MS: f64 = 30_000.0; // 30 seconds
    #[cfg(target_arch = "wasm32")]
    const REFRESH_BUDGET_MAX_ATTEMPTS: usize = 3;
    #[cfg(target_arch = "wasm32")]
    let refresh_timestamps: RwSignal<Vec<f64>> = RwSignal::new(Vec::new());

    // Auth guard: when user_info resolves, either confirm auth or redirect to /login.
    // On WASM: if auth fails, try a silent token refresh and refetch the resource
    // (no page reload). If refresh also fails, redirect to /login.
    // On SSR/native: just gate rendering — the client will handle the redirect.
    #[cfg(target_arch = "wasm32")]
    {
        use crate::utils::auth_refresh;
        let user_info_for_effect = user_info;
        let browser_warning = expect_context::<crate::browser_data::BrowserDataWarning>();
        Effect::new(move || {
            match user_info_for_effect.get() {
                Some(Ok(user)) => {
                    // Apply the user's saved theme preference and sync to localStorage.
                    // Server is source of truth for cross-device consistency.
                    crate::components::theme::set_theme(&user.theme_preference);
                    crate::components::theme::save_theme_to_local_storage(&user.theme_preference);
                    // Auth succeeded — reset the retry budget so future token
                    // expirations start with a fresh allowance.
                    refresh_timestamps.set(Vec::new());
                    let personal_mode = user.is_personal_mode;
                    let workspace_id = user.workspace_id;
                    let user_id = user.user_id;
                    leptos::task::spawn_local(async move {
                        match crate::browser_data::prepare_signed_in_browser_session(
                            user_id,
                            workspace_id,
                            personal_mode,
                        )
                        .await
                        {
                            Ok(crate::browser_data::SignedInSessionPreparation::Ready) => {
                                crate::browser_data::clear_browser_data_warning(Some(
                                    browser_warning,
                                ));
                                write_fence.refresh();
                                set_auth_confirmed.try_set(true);
                            }
                            Ok(crate::browser_data::SignedInSessionPreparation::SignOutCompleted) => {}
                            Err(error) => {
                                tracing::error!(%error, "browser data cleanup after sign-in failed");
                                crate::browser_data::set_browser_data_warning(
                                    Some(browser_warning),
                                    crate::browser_data::SIGN_IN_CLEANUP_FAILED_MESSAGE,
                                );
                                write_fence.refresh();
                                set_auth_confirmed.try_set(true);
                            }
                        }
                    });
                }
                Some(Err(e)) => {
                    let msg = e.to_string();
                    if auth_refresh::is_auth_error(&msg) {
                        // Don't start a second refresh while one is in-flight
                        if refreshing.get_untracked() {
                            return;
                        }

                        // Check the sliding-window retry budget before attempting
                        // another refresh. If the budget is exhausted, redirect to
                        // /login immediately instead of looping forever.
                        let now = js_sys::Date::now();
                        let window_start = now - REFRESH_BUDGET_WINDOW_MS;
                        let recent: Vec<f64> = refresh_timestamps
                            .get_untracked()
                            .into_iter()
                            .filter(|&t| t >= window_start)
                            .collect();

                        if recent.len() >= REFRESH_BUDGET_MAX_ATTEMPTS {
                            // Budget exhausted — stop retrying and send the user
                            // back to /login to re-authenticate from scratch.
                            if let Some(win) = web_sys::window() {
                                let _ = win.location().set_href(&auth_refresh::login_url(&win));
                            }
                            return;
                        }

                        // Record this attempt and proceed with the refresh.
                        let mut updated = recent;
                        updated.push(now);
                        refresh_timestamps.set(updated);

                        set_refreshing.set(true);
                        // Silent token refresh: call /api/v1/auth/refresh, then
                        // bump the trigger signal to refetch get_sidebar_user —
                        // no visible page reload.
                        leptos::task::spawn_local(async move {
                            let ok = auth_refresh::try_refresh().await;
                            set_refreshing.try_set(false);
                            if ok {
                                // Cookies refreshed — refetch the resource
                                set_auth_retry.try_update(|n| *n += 1);
                            } else {
                                // Refresh token also invalid — redirect to login
                                if let Some(win) = web_sys::window() {
                                    let _ = win.location().set_href(&auth_refresh::login_url(&win));
                                }
                            }
                        });
                    } else {
                        if let Some(window) = web_sys::window() {
                            let _ = window.location().set_href("/login");
                        }
                    }
                }
                None => {
                    // Resource still loading — keep waiting
                }
            }
        });
    }

    // On SSR, auth_confirmed stays `false` intentionally — SSR always renders
    // the "Loading..." placeholder. Effects do not run during Leptos SSR, so
    // there is no server-side auth confirmation. The WASM Effect above handles
    // auth confirmation and redirect after hydration. (This is also a CSR-only
    // app served via trunk, so the SSR path is academic.)

    let ws_user_id = Memo::new(move |_| {
        user_info
            .get()
            .and_then(|r| r.ok())
            .map(|u| u.user_id)
    });
    let ws_workspace_id = Memo::new(move |_| {
        user_info
            .get()
            .and_then(|r| r.ok())
            .and_then(|u| u.workspace_id)
    });
    let ws_scope = Memo::new(move |_| {
        let Some(Some(Ok(u))) = user_info.try_get() else {
            return None;
        };
        crate::browser_data::browser_scope(
            u.user_id,
            u.workspace_id.as_deref(),
            u.is_personal_mode,
        )
    });
    provide_context(CurrentIdentity(ws_scope));
    #[cfg(target_arch = "wasm32")]
    provide_context(write_fence);

    let is_routing = expect_context::<ReadSignal<bool>>();

    // Keep browser entries scoped to the signed-in person once the identity
    // is known, and hydrate the SyncStore from IndexedDB for this person and
    // workspace (WASM only).
    #[cfg(target_arch = "wasm32")]
    {
        use leptos::task::spawn_local;
        let sync_store_for_hydrate = sync_store;
        let scope_for_hydrate = ws_scope;
        let fence_for_hydrate = write_fence;

        Effect::new(move |_| {
            if !auth_confirmed.get() {
                return;
            }
            let Some(scope) = scope_for_hydrate.get() else {
                return;
            };
            let store = sync_store_for_hydrate;
            store.reset();
            let identity = scope.identity.clone();
            let scope_for_check = scope_for_hydrate;
            let fence = fence_for_hydrate.current();
            spawn_local(async move {
                if let Ok(cache_db) = crate::cache::db::init_cache_db(&fence).await {
                    let still_current = || {
                        fence.allows()
                            && scope_for_check
                                .try_get_untracked()
                                .flatten()
                                .is_some_and(|current| current.identity == identity)
                    };
                    if still_current() {
                        crate::cache::sync_engine::hydrate_store_from_db(
                            &cache_db,
                            &identity,
                            &store,
                            &still_current,
                        )
                        .await;
                    }
                    cache_db.close();
                }
            });
        });

    }

    // Persist collapsed state to localStorage whenever it changes.
    #[cfg(target_arch = "wasm32")]
    {
        Effect::new(move |_| {
            let val = collapsed.get();
            if let Some(storage) = web_sys::window()
                .and_then(|w| w.local_storage().ok().flatten())
            {
                let _ = storage.set_item("sidebar_collapsed", if val { "true" } else { "false" });
            }
        });
    }

    // Detect mobile on mount + resize
    #[cfg(target_arch = "wasm32")]
    {
        use send_wrapper::SendWrapper;
        use wasm_bindgen::prelude::*;

        // Check initial viewport width on mount
        Effect::new(move |_| {
            let window = web_sys::window().expect("window");
            let width = window
                .inner_width()
                .ok()
                .and_then(|v| v.as_f64())
                .unwrap_or(1024.0);
            let mobile = width < 768.0;
            set_is_mobile.set(mobile);
        });

        // Listen for resize — attached once, cleaned up on unmount
        {
            let window = web_sys::window().expect("window");
            let cb = Closure::<dyn Fn()>::new(move || {
                let Some(w) = web_sys::window() else { return };
                let width = w
                    .inner_width()
                    .ok()
                    .and_then(|v| v.as_f64())
                    .unwrap_or(1024.0);
                let mobile = width < 768.0;
                set_is_mobile.set(mobile);
                if mobile {
                    set_mobile_open.set(false);
                }
            });
            let _ = window.add_event_listener_with_callback(
                "resize",
                cb.as_ref().unchecked_ref(),
            );
            let cb_ref: js_sys::Function =
                cb.as_ref().unchecked_ref::<js_sys::Function>().clone();
            let cb_wrapper = SendWrapper::new(cb);
            let window_clone = window;
            on_cleanup(move || {
                let _ =
                    window_clone.remove_event_listener_with_callback("resize", &cb_ref);
                drop(cb_wrapper);
            });
        }
    }

    // Close mobile sidebar on navigation
    let location = leptos_router::hooks::use_location();
    Effect::new(move |_| {
        let _ = location.pathname.get();
        if is_mobile.get_untracked() {
            set_mobile_open.set(false);
        }
    });

    // Billing paywall gate (KYO-806) — replaces the old redirect-to-
    // /settings/billing Effect. A lapsed SaaS workspace now renders the
    // full-screen paywall INSTEAD of the sidebar + page content (below,
    // where `show_paywall` gates the `<Show>`), rather than being redirected
    // to a settings page while the rest of the app shell (and the URL) stay
    // untouched — that redirect also fought `DashboardsListPage`'s own
    // URL-sync effect, and left read-only app access reachable via back/
    // forward navigation.
    //
    // `user.billing_lapsed` is computed server-side by the one definition of
    // this rule, `kyomi_core::capability::is_billing_lapsed` (see its doc
    // comment) — this must never re-derive the rule by string-matching
    // `subscription_status` itself, since the predicate already handles
    // cases a naive status match gets wrong, e.g. a scheduled cancellation
    // (`cancel_at_period_end`) that still has paid-up time remaining
    // (KYO-811). `optimistic_lapsed` is ORed in so an already-open tab locks
    // into the paywall the instant a 402/`payment_required` arrives, before
    // the refetch that same report kicks off has resolved — see
    // `utils::billing_lapse::should_show_paywall`'s doc comment.
    //
    // Stripe manages trial expiry via webhooks for subscriptions it owns.
    // With the default `missing_payment_method` behaviour
    // (`create_subscription` in kyomi-auth's stripe_service.rs never
    // overrides it), trial end does NOT go straight to "past_due": Stripe
    // moves the subscription to "active" and creates a draft invoice, which
    // finalizes roughly 72 hours later — only once that charge actually
    // fails does the status become "past_due". That ~3-day window before
    // this gate fires is accepted — it's also why `is_billing_lapsed` treats
    // `Trialing` with a live Stripe subscription as never lapsed: Stripe,
    // not our cached status, governs that transition.
    #[cfg(target_arch = "wasm32")]
    let show_paywall = {
        let user_info_for_paywall = user_info;
        Memo::new(move |_| {
            let Some(Some(Ok(user))) = user_info_for_paywall.try_get() else { return false };
            let is_saas = !user.is_personal_mode && !user.is_self_hosted;
            crate::utils::billing_lapse::should_show_paywall(
                is_saas,
                user.billing_lapsed,
                crate::utils::billing_lapse::optimistic_lapsed().try_get().unwrap_or(false),
            )
        })
    };
    // KYO-806 F1: once the server's own `billing_lapsed` (via `user_info`,
    // the same `get_sidebar_user` resource `show_paywall` above reads)
    // confirms the workspace is no longer lapsed, drop the optimistic flag
    // `report_payment_required()` set on an earlier 402 — otherwise it would
    // keep `should_show_paywall` locked to `true` until a full page reload,
    // even after the owner pays. Deliberately a separate Effect from the
    // auth-confirmation one above rather than folded into it: this is a
    // billing concern, not an auth one, and keeping them apart matches
    // `utils::billing_lapse`'s own separation of "decision" from
    // "plumbing". Runs on `user_info`, not `user_ctx` — see
    // `utils::billing_lapse::clear_optimistic_lapsed`'s doc comment.
    #[cfg(target_arch = "wasm32")]
    {
        let user_info_for_clear = user_info;
        Effect::new(move |_| {
            if let Some(Ok(user)) = user_info_for_clear.get()
                && !user.billing_lapsed
            {
                crate::utils::billing_lapse::clear_optimistic_lapsed();
            }
        });
    }
    // Layout is never server-rendered: the only SSR route is `/login`
    // (`login_ssr_handler` in `apps/server/src/leptos_frontend.rs`), which
    // renders `kyomi_ui::app::App` directly and never mounts `Layout`. So
    // the non-wasm32 branch below only exists to make this crate compile
    // under `ssr`/native targets at all (`cargo check --features ssr`);
    // it is never actually reached by a real request, and always `false`.
    #[cfg(not(target_arch = "wasm32"))]
    let show_paywall = Memo::new(move |_| false);

    // ── Feedback modal state ──────────────────────────────────────────────
    // Owned here and threaded down to `Sidebar` as props — `Sidebar` renders
    // both the "Send Feedback" nav item and the single `FeedbackModal`
    // instance.
    let (feedback_open, set_feedback_open) = signal(false);

    let children_render = StoredValue::new(children);

    view! {
        <Show
            when=move || auth_confirmed.get()
            fallback=|| view! { <div class="min-h-screen flex items-center justify-center">"Loading..."</div> }
        >
            <WebSocketProvider user_id=ws_user_id.into() workspace_id=ws_workspace_id.into()>
                <crate::components::chat::chat_run_store::ChatRunStoreProvider workspace_id=ws_workspace_id.into()>
                // Bridges Layout-level QueryCache to the WS `dashboard_update`
                // channel so list pages stay fresh without each page owning
                // its own subscription. See [KYO-9].
                <QueryCacheWsBridge refresh_user_info=set_auth_retry/>
                // Drives the bootstrap/delta/live sync protocol over WebSocket
                // and keeps SyncStore + IndexedDB current. See [KYO-169].
                <SyncEngineStarter identity=ws_scope.into()/>
                <AlertLinkWorkspace/>
                // Billing paywall gate (KYO-806) — when the workspace is
                // lapsed, render the full-screen paywall INSTEAD of the
                // sidebar + page content. `<Show>` never invokes the "true"
                // branch's children when `when()` is false, so
                // `children_render` (the page component tree) is never
                // constructed and none of its effects — including
                // `DashboardsListPage`'s URL-sync effect — ever run; the
                // address bar stays exactly where the user was. WS/sync
                // infrastructure above (`QueryCacheWsBridge`,
                // `SyncEngineStarter`) stays mounted either way — KYO-807's
                // `billing_status_changed` subscription (in
                // `cache::sync_engine`) needs the live WebSocket connection
                // regardless of which branch renders, since it's exactly how
                // a lapsed workspace's own tab learns it's been unlocked.
                <Show
                    when=move || !show_paywall.get()
                    fallback=|| view! { <crate::components::BillingPaywall/> }
                >
                <div class="h-dvh flex flex-col bg-background app-shell">
                    // ── Mobile header bar (md:hidden) — matches React Sidebar.jsx line 266 ──
                    <div class="mobile-header md:hidden fixed top-0 left-0 right-0 h-16 bg-background border-b border-border z-40 flex items-center px-4">
                        <button
                            on:click=move |_| set_mobile_open.update(|o| *o = !*o)
                            class="p-2 hover:bg-secondary rounded-lg transition-colors relative z-10"
                            aria-label="Toggle menu"
                        >
                            <svg class="w-5 h-5 text-foreground" fill="none" stroke="currentColor" viewBox="0 0 24 24">
                                <path stroke-linecap="round" stroke-linejoin="round" stroke-width="2" d="M4 6h16M4 12h16M4 18h16"/>
                            </svg>
                        </button>
                        <div class="absolute left-1/2 -translate-x-1/2">
                            <img src="/kyomi_full_logo.svg" alt="Kyomi" class="h-10 dark:hidden"/>
                            <img src="/kyomi_full_logo_white.svg" alt="Kyomi" class="h-10 hidden dark:block"/>
                        </div>
                    </div>

                    // ── Mobile overlay (matches React line 283) ─────────────────
                    <Show when=move || is_mobile.get() && mobile_open.get()>
                        <div
                            class="fixed inset-0 z-20 md:hidden"
                            style="background-color: var(--color-overlay)"
                            on:click=move |_| set_mobile_open.set(false)
                        />
                    </Show>

                    <div class="flex relative flex-1 overflow-hidden">
                        <Sidebar
                            collapsed=collapsed
                            set_collapsed=set_collapsed
                            is_mobile=is_mobile
                            mobile_open=mobile_open
                            feedback_open=feedback_open
                            set_feedback_open=set_feedback_open
                            user_info=user_info
                        />
                        <main
                            class=move || format!(
                                "flex-1 overflow-y-auto transition-[margin,opacity] duration-300 ease-in-out {}",
                                if is_routing.get() { "opacity-60 pointer-events-none" } else { "" }
                            )
                            style=move || {
                                if is_mobile.get() {
                                    // Mobile: no sidebar margin, top padding for the fixed header
                                    "padding-top: 4rem".to_string()
                                } else if collapsed.get() {
                                    "margin-left: 4rem".to_string()
                                } else {
                                    "margin-left: 20rem".to_string()
                                }
                            }
                        >
                            {children_render.with_value(|c| c())}
                        </main>
                    </div>
                    <InvitationStatusBar/>
                </div>
                </Show>
                </crate::components::chat::chat_run_store::ChatRunStoreProvider>
            </WebSocketProvider>
        </Show>
    }
}

// Hydration from IndexedDB is handled by sync_engine::hydrate_store_from_db,
// called from the Layout hydration Effect above.

/// Bridges the Layout-level [`QueryCache`] to relevant WebSocket channels.
///
/// Hoists non-sync subscriptions up to the Layout so they survive navigation.
/// Subscriptions for entity types managed by the sync engine
/// (`dashboard_update` → dashboards/knowledge, `watch_update` → watches,
/// `chat_sessions` → chat session list) have been removed — the sync engine
/// keeps those stores current via `SyncStore` and IndexedDB (KYO-169).
///
/// Remaining subscriptions:
/// - `session_created`, `title_update`, `shared_conversation_activity`:
///   invalidate the sidebar's `recent_sessions` cache (KYO-23).
/// - `watch_alert`, `watch_state_update`: invalidate the unread alerts badge.
/// - `datasource_update`: invalidate the datasources list and chat's
///   `chat_sources` answer.
/// - `mcp_connection_update`: invalidate `chat_sources`.
///
/// Rendered as a child of `<WebSocketProvider>` (not directly in `Layout`)
/// so that `use_context::<WebSocketContext>()` resolves — the provider
/// installs its context into its own subtree, not its parent's scope.
#[component]
fn QueryCacheWsBridge(refresh_user_info: WriteSignal<u32>) -> impl IntoView {
    #[cfg(not(target_arch = "wasm32"))]
    let _ = refresh_user_info;
    // The whole effect is WASM-only because `WebSocketContext` is never
    // installed on SSR/native targets — mirrors the per-page pattern that
    // this replaces.
    #[cfg(target_arch = "wasm32")]
    {
        use crate::components::chat::websocket_client::{ConnectionState, WebSocketContext};
        use crate::query_cache::use_optional_query;

        let query_cache = expect_context::<QueryCache>();
        let ws_ctx = use_context::<WebSocketContext>();

        // Ask whether chat has a source before anyone opens it, so that a
        // first visit does not show the message box and then take it away
        // (KYO-1061). Not for a lapsed workspace, which only sees the paywall.
        let user_ctx = expect_context::<
            LocalResource<Result<crate::server_fns::context::UserContext, ServerFnError>>,
        >();
        let _ = use_optional_query(
            "chat_sources",
            move || {
                user_ctx
                    .try_get()
                    .flatten()
                    .and_then(|result| result.ok())
                    .filter(|ctx| !ctx.billing_lapsed)
                    .map(|_| ())
            },
            |_: ()| crate::server_fns::context::get_chat_has_sources(),
        );

        // A change notice sent while the socket was down is not replayed, so
        // every (re)connection asks again whether chat has a source (KYO-1061).
        if let Some(connection_state) = ws_ctx.as_ref().map(|ws| ws.connection_state) {
            Effect::new(move |_| {
                if connection_state.get() == ConnectionState::Connected {
                    query_cache.invalidate("chat_sources");
                }
            });
        }

        Effect::new(move |_| {
            let Some(ws) = ws_ctx.as_ref().cloned() else {
                return;
            };

            // ── Recent sessions cache invalidation (KYO-23) ──────────
            // New chat created — sidebar should show it.
            let cache_sessions_1 = query_cache;
            let session_created_unsub = ws.subscribe("session_created", move |_msg| {
                cache_sessions_1.invalidate("recent_sessions");
            });

            // Chat title changed — sidebar should reflect the new title.
            let cache_sessions_2 = query_cache;
            let title_update_unsub = ws.subscribe("title_update", move |_msg| {
                cache_sessions_2.invalidate("recent_sessions");
            });

            // New message in a shared conversation — sidebar list may
            // reorder by recency.
            let cache_sessions_3 = query_cache;
            let shared_activity_unsub = ws.subscribe("shared_conversation_activity", move |_msg| {
                cache_sessions_3.invalidate("recent_sessions");
            });

            // ── Unread alerts cache invalidation (KYO-23) ────────────
            // Alert triggered — badge count should increase.
            let cache_alerts_1 = query_cache;
            let watch_alert_unsub = ws.subscribe("watch_alert", move |_msg| {
                cache_alerts_1.invalidate("unread_alerts");
            });

            // Watch execution status changed — badge count may change
            // (e.g. execution completed, alert triggered or cleared).
            let cache_alerts_2 = query_cache;
            let watch_state_unsub = ws.subscribe("watch_state_update", move |_msg| {
                cache_alerts_2.invalidate("unread_alerts");
            });

            // Datasource CRUD mutation — create/delete of a datasource by
            // this user or another workspace member. Refresh the datasources list.
            let cache_datasources = query_cache;
            let datasource_update_unsub = ws.subscribe("datasource_update", move |_msg| {
                cache_datasources.invalidate("datasources");
                cache_datasources.invalidate("chat_sources");
            });

            // An MCP connection was created or deleted, which can open or
            // close chat (KYO-1061).
            let cache_mcp = query_cache;
            let mcp_connection_update_unsub =
                ws.subscribe("mcp_connection_update", move |_msg| {
                    cache_mcp.invalidate("chat_sources");
                });

            // Any chat answer can complete guided setup server-side (the
            // Try-it worker marks workspace setup completed even if the chat
            // page was unmounted). Re-derive the sidebar setup entry and the
            // cached landing link when a answer finishes.
            let cache_chat_complete = query_cache;
            let chat_complete_unsub = ws.subscribe("chat_complete", move |_msg| {
                cache_chat_complete.try_invalidate("landing_config");
                let _ = refresh_user_info.try_update(|v| *v = v.wrapping_add(1));
            });

            let session_created_unsub = send_wrapper::SendWrapper::new(session_created_unsub);
            let title_update_unsub = send_wrapper::SendWrapper::new(title_update_unsub);
            let shared_activity_unsub = send_wrapper::SendWrapper::new(shared_activity_unsub);
            let watch_alert_unsub = send_wrapper::SendWrapper::new(watch_alert_unsub);
            let watch_state_unsub = send_wrapper::SendWrapper::new(watch_state_unsub);
            let datasource_update_unsub = send_wrapper::SendWrapper::new(datasource_update_unsub);
            let chat_complete_unsub = send_wrapper::SendWrapper::new(chat_complete_unsub);
            let mcp_connection_update_unsub =
                send_wrapper::SendWrapper::new(mcp_connection_update_unsub);
            on_cleanup(move || {
                session_created_unsub.take()();
                title_update_unsub.take()();
                shared_activity_unsub.take()();
                watch_alert_unsub.take()();
                watch_state_unsub.take()();
                datasource_update_unsub.take()();
                chat_complete_unsub.take()();
                mcp_connection_update_unsub.take()();
            });
        });
    }

    view! { <></> }
}

/// Starts the KYO-169 sync engine once the WebSocket is connected and the
/// signed-in person's workspace scope is available.
///
/// Rendered as a sibling of `<QueryCacheWsBridge/>` — both must sit inside
/// `<WebSocketProvider>` so that `use_context::<WebSocketContext>()` resolves.
///
/// The component is invisible (returns an empty fragment). Its only job is to
/// call [`crate::cache::sync_engine::start_sync_engine`] at the right moment
/// and keep the resulting engine scope alive for exactly as long as it is
/// still the right one for the current workspace.
///
/// ## Ownership (KYO-833)
///
/// The engine's subscriptions are NOT owned by this component's `Effect`
/// itself. An `Effect`'s owner (`reactive_graph` 0.2.14) runs `cleanup()` —
/// disposing every child `Owner` and running every `on_cleanup` registered
/// during the previous run — at the START of every subsequent run of its
/// closure, not only when the effect is finally dropped. If
/// `start_sync_engine` (and the `on_cleanup` its subscriptions register) ran
/// directly inside this component's `Effect` closure, ANY re-run of that
/// effect for ANY reason — not just a genuine workspace switch, e.g.
/// `workspace_id` transiently going `None` while an upstream resource
/// re-fetches — would silently tear down every sync-engine subscription,
/// including the `billing_status_changed` unlock listener, with nothing to
/// ever re-register them. That was the KYO-833 bug.
///
/// Instead, the engine lives in a child `Owner` of THIS COMPONENT's own
/// owner (captured once, via `Owner::current()`, when `SyncEngineStarter` is
/// first instantiated — not re-captured per effect run), and that child
/// owner is disposed and replaced only when
/// [`crate::cache::sync_engine_lifecycle::sync_engine_action`] says the
/// workspace id has genuinely, meaningfully changed. A `None`/empty signal
/// value or a repeat of the same workspace id leaves the running engine
/// completely untouched, regardless of how many times the effect reruns.
#[component]
fn SyncEngineStarter(
    /// Reactive signal with the signed-in person and workspace, or `None` if
    /// not yet authenticated. The engine starts as soon as this becomes `Some`.
    identity: Signal<Option<BrowserScope>>,
) -> impl IntoView {
    // The whole effect is WASM-only: IndexedDB and WebSocket are browser APIs.
    // On SSR, identity is unused — mark it explicitly so the compiler
    // doesn't emit an `unused_variables` warning (lint suppressions are banned).
    #[cfg(not(target_arch = "wasm32"))]
    let _ = identity;

    #[cfg(target_arch = "wasm32")]
    {
        use crate::cache::store::SyncStore;
        use crate::cache::sync_engine::start_sync_engine;
        use crate::cache::sync_engine_lifecycle::{SyncEngineAction, sync_engine_action};
        use crate::components::chat::websocket_client::WebSocketContext;

        let store = expect_context::<SyncStore>();
        let write_fence = expect_context::<CurrentWriteFence>();
        let ws_ctx = use_context::<WebSocketContext>();

        // The Owner active when THIS component is instantiated — the parent
        // scope that mounts `SyncEngineStarter` (inside `<WebSocketProvider>`
        // in `Layout`). Captured exactly once, NOT inside the `Effect` below:
        // see this component's doc comment for why an effect's own owner
        // cannot be used to hold anything that must survive the effect's own
        // reruns.
        let component_owner = Owner::current()
            .expect("SyncEngineStarter must be mounted inside a live reactive Owner");

        // The scope key the currently-running engine belongs to, paired with
        // the child `Owner` its subscriptions/cleanups are registered against.
        // `None` until the first real identity arrives. See
        // `cache::sync_engine_lifecycle` for the decision this drives.
        let engine_scope: StoredValue<Option<(String, Owner)>> = StoredValue::new(None);

        Effect::new(move |_| {
            let new_scope = identity.get();
            let new_key = new_scope.as_ref().map(|s| s.identity.storage_scope());
            let current = engine_scope.with_value(|s| s.as_ref().map(|(id, _)| id.clone()));

            match sync_engine_action(current.as_deref(), new_key.as_deref()) {
                SyncEngineAction::Keep => {}
                SyncEngineAction::Start | SyncEngineAction::Restart => {
                    let Some(ws) = ws_ctx.as_ref().cloned() else {
                        return;
                    };
                    // `sync_engine_action` only returns `Start`/`Restart` for
                    // `Some(non-empty key)`.
                    let key = new_key.expect("Start/Restart implies Some(scope key)");
                    let scope = new_scope.expect("Start/Restart implies Some(scope)");

                    // Dispose the previous engine scope (if any) BEFORE
                    // starting the new one, so its subscriptions unsubscribe
                    // first.
                    if let Some((_, old_owner)) = engine_scope.get_value() {
                        old_owner.cleanup();
                    }

                    // `component_owner.child()` pushes a `Weak` onto
                    // `component_owner`'s own `children` Vec (reactive_graph
                    // 0.2.14 `owner.rs`, `Owner::child`) and nothing ever
                    // removes it: `Owner::cleanup`/`OwnerInner::drop` walk
                    // and clear a Vec of children, but only the owner being
                    // disposed's own — a disposed child's entry lingers as a
                    // dead `Weak` in the parent's Vec until `component_owner`
                    // itself is disposed. So each scope switch leaves one
                    // dead `Weak` behind here; bounded by switch count for
                    // this component's lifetime and reclaimed when
                    // `SyncEngineStarter` unmounts.
                    let child_owner = component_owner.child();
                    engine_scope.set_value(Some((key.clone(), child_owner.clone())));
                    let fence = write_fence.current();
                    child_owner.with(|| {
                        tracing::info!(scope = %key, "SyncEngineStarter: starting sync engine");
                        start_sync_engine(ws, store, scope.identity, fence);
                    });
                }
            }
        });

        // If `SyncEngineStarter` itself unmounts (the authed shell goes away
        // — see `Layout`'s doc comments on when that happens), dispose
        // whatever engine scope is still running rather than leaking it.
        on_cleanup(move || {
            if let Some((_, owner)) = engine_scope.get_value() {
                owner.cleanup();
            }
        });
    }

    view! { <></> }
}

// KYO-833 — proves the *mechanism* `SyncEngineStarter`'s ownership fix relies
// on, directly against `reactive_graph` 0.2.14 (pinned via `Cargo.lock`;
// leptos 0.8.20) — same technique and same justification as
// `pages::chat::chat_page::tests_disposal_scope` (KYO-548): a synthetic
// `Owner` hierarchy, not a live reproduction through a real mounted `Effect`.
// Driving an actual `reactive_graph::effect::Effect` rerun end-to-end would
// require pulling in `any_spawner`'s executor plus a `tokio::task::LocalSet`
// purely for this test (neither is wired up anywhere else in this crate's
// test suite); the property that actually matters — "does disposing this
// specific Owner tear down that specific child" — is exactly what
// `Owner::cleanup()` decides, with or without a real Effect driving it. Using
// it directly, on a hand-built stand-in for the Effect's own internal owner
// (`reactive_graph::effect::render_effect::effect_base` creates exactly one
// `Owner::new()` for the life of the effect, and calls `owner.with_cleanup`
// on every rerun — see `cache::sync_engine::start_sync_engine`'s doc comment
// for the citation) reproduces the disposal timing with certainty, rather
// than hoping a particular signal transition schedules a rerun before the
// test's assertions run.
#[cfg(all(test, feature = "ssr"))]
mod sync_engine_starter_owner_lifetime_tests {
    use leptos::prelude::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// The bug (pre-KYO-833): the running engine's scope was a child of the
    /// Effect's OWN owner, created fresh inside the effect closure on every
    /// run. Reproduces `Owner::with_cleanup`'s documented behaviour —
    /// "1) Runs `cleanup` on all children" — firing on an unrelated rerun
    /// (stood in for here by calling `.cleanup()` on the effect-owner
    /// stand-in directly, exactly what `with_cleanup` does before invoking
    /// the closure again).
    #[test]
    fn engine_scope_owned_by_the_effect_itself_is_torn_down_by_an_unrelated_rerun() {
        let component_owner = Owner::new();
        component_owner.set();

        // Stand-in for the `Owner` reactive_graph's `Effect` allocates once,
        // internally, for its own lifetime (`effect_base`'s `Owner::new()`) —
        // a child of whatever owner was current when `Effect::new` was
        // called, i.e. a child of `component_owner` here.
        let effect_owner = component_owner.child();

        let torn_down = Arc::new(AtomicBool::new(false));
        // The pre-fix shape: the engine scope is a child of the EFFECT's own
        // owner, created directly inside what stands in for the effect
        // closure's first "Some(a)" run. Bound here (not dropped at the end
        // of a nested block) — `Owner` disposes its arena state when its last
        // strong reference drops (`impl Drop for OwnerInner`), so an
        // `Owner` that is never stored anywhere is not a meaningful stand-in
        // for a value `SyncEngineStarter` keeps alive in a `StoredValue`.
        let engine_owner = effect_owner.child();
        {
            let torn_down = torn_down.clone();
            engine_owner.with(|| {
                on_cleanup(move || torn_down.store(true, Ordering::SeqCst));
            });
        }
        assert!(
            !torn_down.load(Ordering::SeqCst),
            "must start alive, before any rerun"
        );

        // Simulate the effect rerunning for an UNRELATED reason (e.g.
        // `workspace_id` transiently reporting `None` then `Some(a)` again) —
        // `with_cleanup` calls exactly this before invoking the closure body
        // again.
        effect_owner.cleanup();

        assert!(
            torn_down.load(Ordering::SeqCst),
            "a KYO-833-shaped bug: an engine scope parented under the \
             Effect's own owner is torn down by ANY rerun of that effect, \
             not just a genuine workspace switch"
        );
    }

    /// The fix: the running engine's scope is a child of the COMPONENT's
    /// owner (captured once, before the Effect is even created), never of
    /// the effect's own owner. It must survive the exact same
    /// `effect_owner.cleanup()` call the previous test used to tear down the
    /// buggy shape, and must be disposed only when the component owner
    /// itself is cleaned up (component unmount).
    #[test]
    fn engine_scope_owned_by_the_component_survives_effect_reruns_and_is_disposed_on_unmount() {
        let component_owner = Owner::new();
        component_owner.set();

        // Same effect-owner stand-in as the previous test, present here only
        // to prove it is now IRRELEVANT to the engine scope's lifetime.
        let effect_owner = component_owner.child();

        let torn_down = Arc::new(AtomicBool::new(false));
        // The fixed shape: `component_owner.child()`, exactly as
        // `SyncEngineStarter` now does — NOT `effect_owner.child()`.
        let engine_owner = component_owner.child();
        {
            let torn_down = torn_down.clone();
            engine_owner.with(|| {
                on_cleanup(move || torn_down.store(true, Ordering::SeqCst));
            });
        }

        // Simulate the value going `Some(a)` -> `None` -> `Some(a)`: one or
        // more unrelated reruns of the effect. Each would call
        // `effect_owner.cleanup()` under the real mechanism.
        effect_owner.cleanup();
        effect_owner.cleanup();
        assert!(
            !torn_down.load(Ordering::SeqCst),
            "the engine scope must survive effect reruns that do not represent \
             a genuine workspace change — this is the KYO-833 fix"
        );

        // Now simulate the component itself unmounting (the authed shell
        // goes away) — this must dispose the engine scope, matching
        // `SyncEngineStarter`'s own `on_cleanup`.
        component_owner.cleanup();
        assert!(
            torn_down.load(Ordering::SeqCst),
            "the engine scope must still be disposed when the component that \
             owns it unmounts, so it is never leaked"
        );
    }
}

/// Navigation sidebar matching React `Sidebar.jsx`.
///
/// On mobile: hidden by default, shown as overlay when `mobile_open` is true.
/// On desktop: always visible, collapsible.
#[component]
fn Sidebar(
    collapsed: ReadSignal<bool>,
    set_collapsed: WriteSignal<bool>,
    is_mobile: ReadSignal<bool>,
    mobile_open: ReadSignal<bool>,
    /// Owned by `Layout`, not `Sidebar` — see `Layout`'s body.
    feedback_open: ReadSignal<bool>,
    set_feedback_open: WriteSignal<bool>,
    /// Layout's single `get_sidebar_user` resource (KYO-1029), shared so the
    /// sidebar does not issue a second request.
    user_info: LocalResource<Result<SidebarUser, ServerFnError>>,
) -> impl IntoView {
    // Recent sessions — cached at the Layout level via QueryCache (KYO-23).
    // Stale-while-revalidate: on re-mount the sidebar shows the last-known
    // list instantly (no skeleton flash) and refreshes in the background.
    // WS events (session_created, title_update, shared_conversation_activity)
    // invalidate the cache via QueryCacheWsBridge.
    let sessions = use_query("recent_sessions", || (), |()| get_recent_sessions());
    let show_setup_entry = Signal::derive(move || match user_info.try_get().flatten() {
        Some(Ok(user)) => user.show_setup_entry,
        _ => false,
    });
    // Unread alerts count — cached at the Layout level via QueryCache (KYO-23).
    // use_query initialises with None and fetches via spawn_local, so it is
    // safe from hydration mismatch (same guarantee as the old LocalResource).
    // WS events (watch_alert, watch_state_update) invalidate via QueryCacheWsBridge.
    let unread_alerts = use_query("unread_alerts", || (), |()| get_unread_alerts_count());
    // Landing page preference — powers the sidebar logo link (KYO-66) so
    // clicking the logo jumps straight to the user's configured landing
    // page. Cached via use_query: HomePage reads the same key on its own
    // resolver run, so navigating `/` after a logo click is a cache hit.
    let landing_config = use_query("landing_config", || (), |()| get_landing_config());
    let landing_href = Signal::derive(move || match landing_config.get() {
        Some(Ok(cfg)) => crate::pages::home::resolve_home_target(&cfg),
        // Config not yet loaded or server error — fall back to /chat, which
        // matches the default-landing behaviour in `resolve_home_target`
        // when no preference is set.
        Some(Err(_)) | None => "/chat".to_string(),
    });
    // Dashboards nav href — personal default > workspace default > list.
    // Independent of `landing_page`: even when the user's landing page is
    // `chat`, the Dashboards nav item should still deep-link to their
    // configured default dashboard. See `resolve_dashboards_nav_href` for
    // the priority rationale.
    let dashboards_href = Signal::derive(move || match landing_config.get() {
        Some(Ok(cfg)) => crate::pages::home::resolve_dashboards_nav_href(&cfg),
        // Fetch in flight or error — go to the list, same as if no default
        // were configured. Do NOT fall back to `/chat` here (that's the
        // landing-page fallback, wrong for a nav link).
        Some(Err(_)) | None => "/dashboards".to_string(),
    });
    let (user_menu_open, set_user_menu_open) = signal(false);
    // `feedback_open` is owned by `Layout` (passed in as a prop), not
    // created here — see `Layout`'s own body.
    let (about_open, set_about_open) = signal(false);
    let (about_version, set_about_version) = signal(String::new());
    #[cfg(not(target_arch = "wasm32"))]
    let _ = set_about_version;

    // Active state for "New Chat" — exact match on /chat only (not /chats or /chat/xxx).
    let pathname = leptos_router::hooks::use_location().pathname;
    let new_chat_active = Memo::new(move |_| pathname.get() == "/chat");

    // Effective collapsed state: the persisted desktop preference is ignored
    // when the mobile overlay is showing — the overlay is full-width and must
    // render labels and expanded spacing.
    let effective_collapsed = Signal::derive(move || collapsed.get() && !is_mobile.get());

    // Logout action — calls POST /leptos-api/logout to revoke the current session
    // and clear HTTPOnly cookies, then navigates to /login.
    // Matches React: AuthContext.jsx `logout()` + Sidebar.jsx `handleLogout()`.
    let navigate = use_navigate();
    let browser_warning = use_context::<crate::browser_data::BrowserDataWarning>();
    let logout_action = Action::new(move |_: &()| {
        let nav = navigate.clone();
        async move {
            let destination = crate::browser_data::sign_out_and_revoke(async {
                // Best-effort: clear the session server-side even if the call fails.
                let _ = logout().await;
            })
            .await;
            crate::browser_data::clear_browser_data_warning(browser_warning);
            nav(destination, NavigateOptions { replace: true, ..Default::default() });
        }
    });

    // Workspace switcher — list of workspaces the user belongs to, plus the
    // action that switches the active one. See `list_my_workspaces` /
    // `switch_workspace` in `server_fns::workspace`.
    let my_workspaces = Resource::new(|| (), |_| list_my_workspaces());

    let switch_action = use_workspace_switch();

    // Listen for 'sessions-deleted' custom events to refresh the recent sessions list.
    // Matches React: Sidebar.jsx lines 171-173.
    // Uses QueryCache invalidation instead of Resource::refetch (KYO-23).
    #[cfg(target_arch = "wasm32")]
    {
        use send_wrapper::SendWrapper;
        use wasm_bindgen::prelude::*;

        let query_cache = expect_context::<QueryCache>();
        let window = web_sys::window().expect("window");
        let cb = Closure::<dyn Fn(web_sys::Event)>::new(move |_: web_sys::Event| {
            query_cache.invalidate("recent_sessions");
        });
        let _ = window.add_event_listener_with_callback(
            "sessions-deleted",
            cb.as_ref().unchecked_ref(),
        );
        let cb_ref: js_sys::Function =
            cb.as_ref().unchecked_ref::<js_sys::Function>().clone();
        let cb_wrapper = SendWrapper::new(cb);
        let window_clone = window;
        on_cleanup(move || {
            let _ =
                window_clone.remove_event_listener_with_callback("sessions-deleted", &cb_ref);
            drop(cb_wrapper);
        });
    }

    // Matches React: isMobile && isSidebarCollapsed ? 'hidden' : 'flex'
    // + isMobile ? 'top-16 bottom-0' : 'inset-y-0'
    view! {
        <div
            class="bg-[var(--color-sidebar)] border-r border-[var(--color-sidebar-border)] text-[var(--color-sidebar-foreground)] flex-col z-30 absolute left-0 shadow-lg transition-[width,transform] duration-300 ease-in-out"
            style=move || {
                let width = if is_mobile.get() {
                    "width: 20rem"
                } else if collapsed.get() {
                    "width: 4rem"
                } else {
                    "width: 20rem"
                };
                let display = if is_mobile.get() && !mobile_open.get() {
                    "display: none"
                } else {
                    "display: flex; flex-direction: column"
                };
                let pos = if is_mobile.get() {
                    "top: 4rem; bottom: 0"
                } else {
                    "top: 0; bottom: 0"
                };
                format!("{width}; {display}; {pos}")
            }
        >
            // ── Header: collapse toggle + logo (hidden on mobile) ──────────
            // React: "hidden md:flex px-3 h-16 border-b border-border items-center justify-between"
            <div class="hidden md:flex px-3 h-16 border-b border-[var(--color-sidebar-border)] items-center justify-between">
                <div class="flex items-center">
                    // Collapse toggle — React places this FIRST (left side)
                    <button
                        on:click=move |_| set_collapsed.update(|c| *c = !*c)
                        class="p-3 hover:bg-[var(--color-sidebar-hover)] rounded-md transition-colors flex-shrink-0 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                    >
                        <span class="text-[var(--color-sidebar-foreground-secondary)]"><Icon icon=phosphor_leptos::SIDEBAR weight=IconWeight::Light size="20px"/></span>
                    </button>
                    // Logo — full logo to the right of the toggle, fades when collapsed.
                    // React: kyomi_full_logo_white.svg at h-12 in expanded mode.
                    // KYO-66: logo links to the user's configured landing page.
                    // `landing_href` is derived from `get_landing_config` via
                    // `resolve_home_target` (shared with HomePage), so the
                    // href reflects both the setup redirect and the user's
                    // preference without duplicating the resolver.
                    <div
                        class="flex items-center overflow-hidden transition-[width,opacity] duration-300"
                        style=move || {
                            if collapsed.get() { "opacity: 0; width: 0; margin-left: 0" } else { "opacity: 1; margin-left: 0.5rem" }
                        }
                    >
                        <a
                            href=move || landing_href.get()
                            aria-label="Go to home"
                            class="flex items-center hover:opacity-80 transition-opacity duration-200 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring rounded-md"
                        >
                            <img src="/kyomi_full_logo_white.svg" alt="Kyomi" class="h-12"/>
                        </a>
                    </div>
                </div>
            </div>

            // ── Navigation ─────────────────────────────────────────────────
            // React: "flex-1 flex flex-col px-3 py-4 min-h-0"
            <div class="flex-1 flex flex-col px-3 py-4 min-h-0 overflow-hidden">
                <div class="space-y-1 mb-4">
                    // New Chat — special styling with amber circle + plus icon
                    // Active state: amber accent when path is exactly /chat
                    <a
                        href="/chat"
                        class=move || {
                            let spacing = if effective_collapsed.get() { "gap-3 px-2.5" } else { "gap-3 pl-2.5 pr-3 py-2.5" };
                            if new_chat_active.get() {
                                format!("w-full min-h-[44px] flex items-center rounded-lg transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring bg-[rgba(217,119,6,0.12)] text-primary {spacing}")
                            } else {
                                format!("w-full min-h-[44px] flex items-center rounded-lg hover:bg-[var(--color-sidebar-hover)] transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring {spacing}")
                            }
                        }
                    >
                        <div class="w-5 h-5 rounded-full flex items-center justify-center bg-primary flex-shrink-0">
                            <span class="text-primary-foreground"><Icon icon=phosphor_leptos::PLUS weight=IconWeight::Bold size="12px"/></span>
                        </div>
                        <span
                            class="text-sm font-medium text-[var(--color-sidebar-foreground)] whitespace-nowrap overflow-hidden transition-opacity duration-300"
                            style=move || if effective_collapsed.get() { "opacity: 0" } else { "opacity: 1" }
                        >
                            "New chat"
                        </span>
                    </a>

                    {move || show_setup_entry.get().then(|| view! {
                        <NavItem href=Signal::stored("/setup".to_string()) icon=phosphor_leptos::CHECK_CIRCLE label="Setup" collapsed=effective_collapsed/>
                    })}
                    <NavItem href=Signal::stored("/chats".to_string()) icon=phosphor_leptos::CHATS label="Chats" collapsed=effective_collapsed also_matches="/chat/"/>
                    <NavItem
                        href=Signal::stored("/inbox".to_string())
                        icon=phosphor_leptos::TRAY
                        label="Inbox"
                        collapsed=effective_collapsed
                        badge_count=Signal::derive(move || {
                            match unread_alerts.get() {
                                Some(Ok(count)) => count,
                                // Resource not yet loaded, or server fn error — show no badge
                                Some(Err(_)) | None => 0,
                            }
                        })
                    />
                    // `also_matches="/dashboard"` (no trailing slash) covers
                    // the list `/dashboards`, detail `/dashboard/:id`, and
                    // editor `/dashboard/:id/edit` in one prefix. Needed
                    // because `href` is now dynamic — when it resolves to
                    // `/dashboard/<user-default-id>` the list path no longer
                    // satisfies `starts_with(href)`, so `also_matches` is the
                    // one that keeps the nav item active on the list page.
                    <NavItem href=dashboards_href icon=phosphor_leptos::CHART_BAR label="Dashboards" collapsed=effective_collapsed also_matches="/dashboard"/>
                    <NavItem href=Signal::stored("/watches".to_string()) icon=phosphor_leptos::EYE label="Watches" collapsed=effective_collapsed/>
                    <NavItem href=Signal::stored("/knowledge".to_string()) icon=phosphor_leptos::BOOK_OPEN label="Knowledge" collapsed=effective_collapsed/>
                    <NavItem href=Signal::stored("/sql-editor".to_string()) icon=phosphor_leptos::DATABASE label="SQL Editor" collapsed=effective_collapsed/>
                </div>

                // ── Recent Chats ───────────────────────────────────────────
                // React: "border-t border-border pt-4 flex-1 flex flex-col min-h-0"
                <div
                    class="border-t border-[var(--color-sidebar-border)] pt-4 flex-1 flex flex-col min-h-0 transition-opacity duration-300"
                    style=move || if effective_collapsed.get() { "opacity: 0; pointer-events: none" } else { "opacity: 1" }
                >
                    <div class="flex items-center justify-between px-3 mb-2">
                        <div class="text-xs text-[var(--color-sidebar-foreground-secondary)] font-medium">"Recent Chats"</div>
                    </div>
                    <div class="space-y-1 overflow-y-auto scrollbar-sidebar">
                        // sessions is a use_query Signal (not a Resource), so
                        // Transition/Suspense won't track it. Handle the None
                        // (loading) state explicitly in the match below.
                        {move || match sessions.get() {
                            None => view! {
                                <div class="text-xs text-[var(--color-sidebar-foreground-secondary)] px-3 py-2 italic">"Loading..."</div>
                            }.into_any(),
                            Some(Ok(sessions)) if sessions.is_empty() => view! {
                                <EmptyState
                                    variant=EmptyStateVariant::Sidebar
                                    title="No chats yet"
                                    description="Start a conversation to see it here"
                                    class="py-4 px-2 border-0"
                                />
                            }.into_any(),
                            Some(Ok(sessions)) => {
                                let current_path = pathname;
                                view! {
                                    <For
                                        each=move || sessions.clone()
                                        key=|s| s.session_id.clone()
                                        let:session
                                    >
                                        {
                                            let session_href = format!("/chat/{}", session.session_id);
                                            let session_href_cmp = session_href.clone();
                                            let title = session.title.clone();
                                            view! {
                                                <a
                                                    href=session_href
                                                    class=move || {
                                                        let active = current_path.get() == session_href_cmp;
                                                        if active {
                                                            "block px-3 py-2.5 rounded-lg cursor-pointer transition-colors text-sm text-primary bg-[rgba(217,119,6,0.12)] truncate focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                                                        } else {
                                                            "block px-3 py-2.5 rounded-lg cursor-pointer transition-colors text-sm text-[var(--color-sidebar-foreground)] hover:bg-[var(--color-sidebar-hover)] truncate focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                                                        }
                                                    }
                                                >
                                                    {title}
                                                </a>
                                            }
                                        }
                                    </For>
                                }
                            }.into_any(),
                            Some(Err(_)) => view! {
                                <EmptyState
                                    variant=EmptyStateVariant::Sidebar
                                    title="No chats yet"
                                    description="Start a conversation to see it here"
                                    class="py-4 px-2 border-0"
                                />
                            }.into_any(),
                        }}
                    </div>
                </div>
            </div>

            // ── User Account Section ───────────────────────────────────────
            // React: "border-t border-border px-3 py-4 relative"
            // py-2 (not py-4) — button has min-h-[44px] for touch targets, reduced padding compensates
            <div class="border-t border-[var(--color-sidebar-border)] px-3 py-2 relative">
                <Transition fallback=|| ()>
                    {move || user_info.get().map(|result| {
                        let user = match result {
                            Ok(u) => u,
                            Err(_) => return view! { <span></span> }.into_any(),
                        };

                        let initial = if user.is_personal_mode {
                            None
                        } else {
                            Some(user.name.as_deref()
                                .or(Some(&user.email))
                                .map(|s| s.chars().next().unwrap_or('U').to_string())
                                .unwrap_or_else(|| "U".to_string()))
                        };
                        let is_personal_avatar = user.is_personal_mode;

                        let display_name = if user.is_personal_mode {
                            "Settings".to_string()
                        } else {
                            user.name.clone().unwrap_or_else(|| user.email.clone())
                        };

                        let workspace = user.workspace_name.clone().unwrap_or_else(|| "My Workspace".to_string());
                        let is_personal = user.is_personal_mode;
                        let show_feedback = !user.is_personal_mode && !user.is_self_hosted;
                        let email = user.email.clone();
                        let trigger_ref = NodeRef::<leptos::html::Div>::new();

                        view! {
                            <div node_ref=trigger_ref>
                                <button
                                    on:click=move |_| set_user_menu_open.update(|o| *o = !*o)
                                    class=move || format!(
                                        "flex items-center w-full min-h-[44px] hover:bg-[var(--color-sidebar-hover)] rounded-lg transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring {}",
                                        if effective_collapsed.get() { "gap-3 px-2" } else { "gap-3 pl-2 pr-3 py-1" }
                                    )
                                >
                                    <div class="w-6 h-6 bg-primary rounded-full flex items-center justify-center flex-shrink-0">
                                        {if is_personal_avatar {
                                            view! { <span class="text-primary-foreground"><Icon icon=phosphor_leptos::GEAR weight=IconWeight::Fill size="14px"/></span> }.into_any()
                                        } else {
                                            view! { <span class="text-xs font-medium text-primary-foreground">{initial.clone()}</span> }.into_any()
                                        }}
                                    </div>
                                    <div
                                        class="flex-1 min-w-0 text-left overflow-hidden transition-[width,opacity] duration-300"
                                        style=move || if effective_collapsed.get() { "opacity: 0; width: 0" } else { "opacity: 1" }
                                    >
                                        <div class="text-sm font-medium text-[var(--color-sidebar-foreground)] truncate">{display_name.clone()}</div>
                                        {if !is_personal {
                                            Some(view! { <div class="text-xs text-[var(--color-sidebar-foreground-secondary)] truncate">{workspace.clone()}</div> })
                                        } else {
                                            None
                                        }}
                                    </div>
                                    <span
                                        class="text-[var(--color-sidebar-foreground-secondary)] flex-shrink-0 transition-[opacity,width,transform] duration-300"
                                        style=move || {
                                            let visibility = if effective_collapsed.get() { "opacity: 0; width: 0" } else { "opacity: 1" };
                                            let rotation = if user_menu_open.get() { "; transform: rotate(180deg)" } else { "; transform: rotate(0deg)" };
                                            format!("{visibility}{rotation}")
                                        }
                                    >
                                        <Icon icon=phosphor_leptos::CARET_DOWN weight=IconWeight::Regular size="16px"/>
                                    </span>
                                </button>

                                <Popover
                                    trigger_ref=trigger_ref
                                    open=Signal::derive(move || user_menu_open.get())
                                    on_close=Callback::new(move |()| set_user_menu_open.set(false))
                                    placement=Placement::TOP_START
                                    class="bg-[var(--color-sidebar)] border border-[var(--color-sidebar-border)] rounded-lg shadow-[0_8px_24px_rgba(0,0,0,0.3)] py-1 min-w-48"
                                >
                                    // User info header — hide in personal mode
                                    {if !is_personal {
                                        Some(view! {
                                            <div class="px-4 py-3 border-b border-[var(--color-sidebar-border)]">
                                                <div class="text-sm font-medium text-[var(--color-sidebar-foreground)]">{display_name.clone()}</div>
                                                <div class="text-xs text-[var(--color-sidebar-foreground-secondary)] truncate">{email.clone()}</div>
                                            </div>
                                        })
                                    } else {
                                        None
                                    }}
                                    // Workspace switcher — only rendered for non-personal accounts
                                    // that belong to more than one workspace. Design note: this
                                    // lives inside the sidebar-themed Popover, so it uses the same
                                    // `var(--color-sidebar-*)` tokens as the sibling menu items
                                    // (Settings/Help/Logout) rather than the React reference's raw
                                    // `bg-accent` classes — keeps it visually coherent with its
                                    // container while preserving the React structure (checkmark,
                                    // name, member count, tier badge, active highlight).
                                    {(!is_personal).then(|| view! {
                                        {move || {
                                            match my_workspaces.get() {
                                                Some(Ok(list)) if list.len() > 1 => {
                                                    let mut sorted = list.clone();
                                                    sorted.sort_by_key(|a| a.name.to_lowercase());
                                                    let rows = sorted.into_iter().map(|ws| {
                                                        let ws_id = ws.workspace_id.clone();
                                                        let is_active = ws.is_active;
                                                        let variant = tier_badge_variant(&ws.subscription_tier);
                                                        let members = format!("{} member{}", ws.member_count, if ws.member_count == 1 { "" } else { "s" });
                                                        view! {
                                                            <button
                                                                on:click={
                                                                    let ws_id = ws_id.clone();
                                                                    move |_| {
                                                                        if is_active { return; }
                                                                        set_user_menu_open.set(false);
                                                                        if !switch_action.pending().get_untracked() {
                                                                            switch_action.dispatch(ws_id.clone());
                                                                        }
                                                                    }
                                                                }
                                                                class=move || format!(
                                                                    "w-full px-4 py-2 text-left transition-colors flex items-center justify-between gap-2 {}",
                                                                    if is_active { "bg-[var(--color-sidebar-hover)]" } else { "hover:bg-[var(--color-sidebar-hover)]" }
                                                                )
                                                            >
                                                                <div class="flex items-center gap-2 min-w-0 flex-1">
                                                                    {if is_active {
                                                                        view!{ <span class="text-primary flex-shrink-0"><Icon icon=phosphor_leptos::CHECK weight=IconWeight::Bold size="16px"/></span> }.into_any()
                                                                    } else {
                                                                        view!{ <span class="w-4 h-4 flex-shrink-0"></span> }.into_any()
                                                                    }}
                                                                    <div class="min-w-0 flex-1">
                                                                        <div class="text-sm font-medium text-[var(--color-sidebar-foreground)] truncate">{ws.name.clone()}</div>
                                                                        <div class="text-xs text-[var(--color-sidebar-foreground-secondary)] truncate">{members}</div>
                                                                    </div>
                                                                </div>
                                                                <Badge variant=variant class="text-xs flex-shrink-0">{ws.subscription_tier.clone()}</Badge>
                                                            </button>
                                                        }
                                                    }).collect_view();
                                                    view! {
                                                        <div>
                                                            {rows}
                                                            <div class="border-b border-[var(--color-sidebar-border)] my-1"></div>
                                                        </div>
                                                    }.into_any()
                                                }
                                                _ => ().into_any(),
                                            }
                                        }}
                                    })}
                                    <a
                                        href="/settings"
                                        on:click=move |_| set_user_menu_open.set(false)
                                        class="w-full text-left px-4 py-2 text-sm text-[var(--color-sidebar-foreground)] transition-colors hover:bg-[var(--color-sidebar-hover)] flex items-center space-x-3"
                                    >
                                        <Icon icon=phosphor_leptos::GEAR weight=IconWeight::Light size="16px"/>
                                        <span>"Settings"</span>
                                    </a>
                                    <a
                                        href="https://kyomi.ai/docs"
                                        target="_blank"
                                        rel="noopener noreferrer"
                                        class="w-full text-left px-4 py-2 text-sm text-[var(--color-sidebar-foreground)] transition-colors hover:bg-[var(--color-sidebar-hover)] flex items-center space-x-3"
                                    >
                                        <Icon icon=phosphor_leptos::BOOK_OPEN weight=IconWeight::Light size="16px"/>
                                        <span>"Help & Docs"</span>
                                    </a>
                                    {if show_feedback {
                                        Some(view! {
                                            <button
                                                on:click=move |_| {
                                                    set_user_menu_open.set(false);
                                                    set_feedback_open.set(true);
                                                }
                                                class="w-full text-left px-4 py-2 text-sm text-[var(--color-sidebar-foreground)] transition-colors hover:bg-[var(--color-sidebar-hover)] flex items-center space-x-3"
                                            >
                                                <Icon icon=phosphor_leptos::CHAT_CIRCLE_DOTS weight=IconWeight::Light size="16px"/>
                                                <span>"Send Feedback"</span>
                                            </button>
                                        })
                                    } else {
                                        None
                                    }}
                                    <button
                                        on:click=move |_| {
                                            set_user_menu_open.set(false);
                                            set_about_open.set(true);
                                            #[cfg(target_arch = "wasm32")]
                                            {
                                                use wasm_bindgen::JsCast;
                                                let set_ver = set_about_version;
                                                leptos::task::spawn_local(async move {
                                                    let window = web_sys::window().expect("window");
                                                    let Ok(resp_val) = wasm_bindgen_futures::JsFuture::from(
                                                        window.fetch_with_str("/api/health"),
                                                    ).await else { return };
                                                    let Ok(resp): Result<web_sys::Response, _> = resp_val.dyn_into() else { return };
                                                    let Ok(text_promise) = resp.text() else { return };
                                                    let Ok(text_val) = wasm_bindgen_futures::JsFuture::from(text_promise).await else { return };
                                                    let Some(text) = text_val.as_string() else { return };
                                                    if let Ok(json) = serde_json::from_str::<serde_json::Value>(&text)
                                                        && let Some(v) = json.get("version").and_then(|v| v.as_str())
                                                    {
                                                        let _ = set_ver.try_set(format!("v{v}"));
                                                    }
                                                });
                                            }
                                        }
                                        class="w-full text-left px-4 py-2 text-sm text-[var(--color-sidebar-foreground)] transition-colors hover:bg-[var(--color-sidebar-hover)] flex items-center space-x-3"
                                    >
                                        <Icon icon=phosphor_leptos::INFO weight=IconWeight::Light size="16px"/>
                                        <span>"About Kyomi"</span>
                                    </button>
                                    {if !is_personal {
                                        Some(view! {
                                            <button
                                                on:click=move |_| {
                                                    set_user_menu_open.set(false);
                                                    logout_action.dispatch(());
                                                }
                                                class="w-full text-left px-4 py-2 text-sm text-error-foreground transition-colors hover:bg-error/10 flex items-center space-x-3"
                                            >
                                                <Icon icon=phosphor_leptos::SIGN_OUT weight=IconWeight::Light size="16px"/>
                                                <span>"Logout"</span>
                                            </button>
                                        })
                                    } else {
                                        None
                                    }}
                                </Popover>
                            </div>
                        }.into_any()
                    })}
                </Transition>
            </div>
        </div>

        // Feedback modal — rendered outside the sidebar div so it uses the
        // standard app theme (Modal component handles bg-background).
        <FeedbackModal
            open=feedback_open
            on_open_change=Callback::new(move |open: bool| { let _ = set_feedback_open.try_set(open); })
        />

        // About modal
        <Modal
            show=Signal::derive(move || about_open.get())
            on_close=Callback::new(move |()| set_about_open.set(false))
            title="About Kyomi"
            size=ModalSize::Sm
        >
            <div class="flex flex-col items-center text-center py-4 space-y-4">
                <div>
                    <h2 class="text-xl font-semibold text-foreground font-[family-name:var(--font-display)]">"Kyomi"</h2>
                    <p class="text-sm text-muted-foreground mt-1">"Your data, your questions, your insights."</p>
                </div>
                <div class="text-sm text-muted-foreground">
                    {move || {
                        let v = about_version.get();
                        if v.is_empty() {
                            view! { <span class="text-muted-foreground/50">"Loading..."</span> }.into_any()
                        } else {
                            view! { <span class="font-mono text-foreground">{v}</span> }.into_any()
                        }
                    }}
                </div>
                <div class="flex flex-col space-y-2 text-sm">
                    <a
                        href="https://kyomi.ai/docs"
                        target="_blank"
                        rel="noopener noreferrer"
                        class="text-primary hover:underline"
                    >
                        "Documentation"
                    </a>
                    <a
                        href="https://github.com/kyomi-ai/kyomi"
                        target="_blank"
                        rel="noopener noreferrer"
                        class="text-primary hover:underline"
                    >
                        "GitHub"
                    </a>
                    <a
                        href="https://github.com/kyomi-ai/kyomi/blob/main/LICENSE"
                        target="_blank"
                        rel="noopener noreferrer"
                        class="text-primary hover:underline"
                    >
                        "License (AGPL-3.0)"
                    </a>
                </div>
                <p class="text-xs text-muted-foreground">{"\u{00A9} 2025-2026 Alytic Pty Ltd"}</p>
            </div>
        </Modal>
    }
}

/// A single navigation item in the sidebar.
///
/// Navy sidebar styling:
/// - Default: `text-[var(--color-sidebar-foreground)]`, `hover:bg-[var(--color-sidebar-hover)]`
/// - Active: amber accent background `bg-[rgba(217,119,6,0.12)]` with `text-primary`
/// - Collapsed: `gap-3 px-2.5`, Expanded: `gap-3 pl-2.5 pr-3 py-2.5`
/// - Icon: inherits text color from parent `<a>`
/// - Label: `text-sm font-medium whitespace-nowrap overflow-hidden transition-opacity duration-300`
#[component]
fn NavItem(
    /// Destination URL. Reactive so nav items like "Dashboards" can track
    /// per-user defaults (personal > workspace > list) from `landing_config`
    /// without the Sidebar having to special-case each one.
    href: Signal<String>,
    icon: phosphor_leptos::IconData,
    label: &'static str,
    collapsed: Signal<bool>,
    /// Optional badge count (e.g. unread alerts). When > 0, shows a count badge
    /// (expanded) or a dot indicator (collapsed). Mirrors React Sidebar.jsx badge.
    #[prop(optional, into)]
    badge_count: Option<Signal<i64>>,
    /// Additional path prefix that should also activate this nav item.
    /// Used when detail routes differ from list routes (e.g. `/dashboards` list
    /// vs `/dashboard/:id` detail).
    #[prop(optional)]
    also_matches: Option<&'static str>,
) -> impl IntoView {
    let count = badge_count.unwrap_or_else(|| Signal::derive(|| 0));
    let pathname = leptos_router::hooks::use_location().pathname;

    let is_active = Memo::new(move |_| {
        let path = pathname.get();
        let h = href.get();
        path.starts_with(h.as_str())
            || also_matches.is_some_and(|prefix| path.starts_with(prefix))
    });

    // Phosphor weight convention: Light when inactive, Fill when active.
    // The state change is at the shape level, not just color — amber outline + amber fill
    // makes Dashboards/Chats/etc unmistakable even when you squint.
    let icon_weight = Memo::new(move |_| {
        if is_active.get() { IconWeight::Fill } else { IconWeight::Light }
    });

    view! {
        <a
            href=move || href.get()
            class=move || {
                let active = is_active.get();
                let spacing = if collapsed.get() { "gap-3 px-2.5" } else { "gap-3 pl-2.5 pr-3 py-2.5" };
                if active {
                    format!("w-full min-h-[44px] flex items-center rounded-lg transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring bg-[rgba(217,119,6,0.12)] text-primary {spacing}")
                } else {
                    format!("w-full min-h-[44px] flex items-center rounded-lg transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring hover:bg-[var(--color-sidebar-hover)] text-[var(--color-sidebar-foreground)] {spacing}")
                }
            }
        >
            <div class="relative flex-shrink-0">
                <span class="w-5 h-5 flex items-center justify-center">
                    <Icon icon=icon weight=icon_weight size="20px"/>
                </span>
                // Collapsed dot indicator — React: "absolute -top-1 -right-1 h-2 w-2 rounded-full bg-primary"
                {move || (count.get() > 0 && collapsed.get()).then(|| view! {
                    <span class="absolute -top-1 -right-1 h-2 w-2 rounded-full bg-primary"/>
                })}
            </div>
            <span
                class="text-sm font-medium whitespace-nowrap overflow-hidden transition-opacity duration-300"
                style=move || if collapsed.get() { "opacity: 0" } else { "opacity: 1" }
            >
                {label}
            </span>
            // Expanded badge — React: "ml-auto px-1.5 py-0.5 text-xs font-medium rounded-full bg-primary text-primary-foreground"
            {move || (count.get() > 0 && !collapsed.get()).then(|| {
                let n = count.get();
                let display = if n > 99 { "99+".to_string() } else { n.to_string() };
                view! {
                    <span class="ml-auto px-1.5 py-0.5 text-xs font-medium rounded-full bg-primary text-primary-foreground">
                        {display}
                    </span>
                }
            })}
        </a>
    }
}
