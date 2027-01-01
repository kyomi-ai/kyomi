// SPDX-License-Identifier: AGPL-3.0-or-later

//! Session Management card — security settings section for active sessions.
//!
//! Replaces `apps/frontend/src/components/SessionManagement.jsx` (352 lines).
//!
//! Shows:
//! - List of active sessions with device info, IP, last active time
//! - "Current" badge on the current session
//! - "MCP" badge on OAuth client sessions
//! - Revoke button on each session (except current)
//! - "Log Out from All Devices" button when >1 session
//! - Device icons (Smartphone/Monitor/Plug based on device type)
//! - Security tip alert when sessions exist
//! - Uses Card, Button, Badge, ConfirmDialog

use leptos::prelude::*;
use phosphor_leptos::Icon;
use crate::components::{
    Alert, AlertDescription, AlertVariant, Badge, BadgeVariant, Button, ButtonVariant,
    Card, CardContent, CardDescription, CardHeader, CardTitle, ConfirmDialog, EmptyState,
};
use crate::server_fns::security::{
    get_sessions, logout_all_sessions, revoke_session, SessionEntry,
};

/// Parse a user agent string to extract browser, OS, and mobile status.
///
/// Matches the React `parseUserAgent()` logic exactly.
fn parse_user_agent(user_agent: &str) -> (&'static str, &'static str, bool) {
    let ua = user_agent.to_lowercase();

    // Detect browser
    let browser = if ua.contains("firefox") && !ua.contains("seamonkey") {
        "Firefox"
    } else if ua.contains("seamonkey") {
        "Seamonkey"
    } else if ua.contains("chrome") && !ua.contains("chromium") && !ua.contains("edg") {
        "Chrome"
    } else if ua.contains("chromium") {
        "Chromium"
    } else if ua.contains("safari") && !ua.contains("chrome") {
        "Safari"
    } else if ua.contains("edg") {
        "Edge"
    } else if ua.contains("opera") || ua.contains("opr") {
        "Opera"
    } else {
        "Unknown Browser"
    };

    // Detect OS
    let (os, is_mobile) = if ua.contains("android") {
        ("Android", true)
    } else if ua.contains("ipad") {
        ("iPad", true)
    } else if ua.contains("iphone") {
        ("iPhone", true)
    } else if ua.contains("mac os x") || ua.contains("macintosh") {
        ("macOS", false)
    } else if ua.contains("windows") {
        ("Windows", false)
    } else if ua.contains("linux") {
        ("Linux", false)
    } else {
        ("Unknown OS", false)
    };

    (browser, os, is_mobile)
}

/// Get the display name for a session.
///
/// OAuth sessions show the client name; browser sessions show "Browser on OS".
fn session_display_name(session: &SessionEntry) -> String {
    if let Some(ref name) = session.oauth_client_name {
        return name.clone();
    }
    let (browser, os, _) = match session.user_agent.as_deref() {
        Some(ua) => parse_user_agent(ua),
        None => ("Unknown Browser", "Unknown OS", false),
    };
    format!("{browser} on {os}")
}

/// Format an RFC 3339 date string for display.
///
/// Uses JS `Date.toLocaleDateString()` on the client (matches React exactly),
/// and falls back to a truncated ISO string on the server.
fn format_date(date_str: &str) -> String {
    #[cfg(target_arch = "wasm32")]
    {
        use js_sys::{Date, Intl, Object, Reflect};
        use wasm_bindgen::JsValue;

        let date = Date::new(&JsValue::from_str(date_str));
        if date.get_time().is_nan() {
            return "Unknown".to_string();
        }

        // Build options: { month: "short", day: "numeric", year: "numeric",
        //                   hour: "2-digit", minute: "2-digit" }
        let options = Object::new();
        let _ = Reflect::set(&options, &"month".into(), &"short".into());
        let _ = Reflect::set(&options, &"day".into(), &"numeric".into());
        let _ = Reflect::set(&options, &"year".into(), &"numeric".into());
        let _ = Reflect::set(&options, &"hour".into(), &"2-digit".into());
        let _ = Reflect::set(&options, &"minute".into(), &"2-digit".into());

        let locale = js_sys::Array::of1(&"en-US".into());
        let formatter = Intl::DateTimeFormat::new(&locale, &options);
        let format_fn = formatter.format();
        format_fn
            .call1(&wasm_bindgen::JsValue::NULL, &date)
            .ok()
            .and_then(|v| v.as_string())
            .unwrap_or_else(|| "Unknown".to_string())
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        // Server-side fallback: show "Mar 21, 2026, 02:30 PM"-ish from RFC 3339.
        // Fine for SSR since client will hydrate with the JS version.
        date_str
            .get(..16)
            .unwrap_or("Unknown")
            .replace('T', " ")
            .to_string()
    }
}

/// Sentinel IP value produced by `kyomi_auth::request_meta::extract_client_ip_with_header`
/// when no IP can be determined from headers or the TCP peer address. That
/// crate is `ssr`-gated and unavailable to the wasm32 build this module also
/// compiles for, so the value is duplicated here as a named constant rather
/// than imported — see KYO-276.
///
/// This is deliberately an *extraction-layer* sentinel: it exists so
/// rate-limiting always has an infallible bucket key, not to be shown to a
/// user. `location_label` is the display boundary that must treat it as
/// absent.
const UNKNOWN_IP_SENTINEL: &str = "unknown";

/// Build the "Location" column string for a session row from its stored
/// IP address and country code.
///
/// Matches the React `SessionManagement.jsx` display logic: an IP with a
/// resolved country code renders as `"1.2.3.4 (US)"`, an IP alone renders
/// bare, and a missing IP renders as an em dash.
///
/// Filtering `UNKNOWN_IP_SENTINEL` is an *intentional divergence* from the
/// React original, which rendered the sentinel verbatim — that was the
/// KYO-276 bug. Do not "restore" parity on that clause. A country code must
/// never resurrect the sentinel into a half-real-looking location.
fn location_label(ip: Option<&str>, country: Option<&str>) -> String {
    let ip = ip.filter(|ip| *ip != UNKNOWN_IP_SENTINEL);
    match (ip, country) {
        (Some(ip), Some(cc)) => format!("{ip} ({cc})"),
        (Some(ip), None) => ip.to_string(),
        _ => "\u{2014}".to_string(), // em dash
    }
}

/// Session Management component.
///
/// Loads active sessions on mount. Users can refresh, revoke individual
/// sessions, or log out from all devices.
#[component]
pub fn SessionManagement() -> impl IntoView {
    // ── Server data ──────────────────────────────────────────────────────
    let sessions_resource = Resource::new(|| (), |_| get_sessions());

    // ── UI state ─────────────────────────────────────────────────────────
    let loading = RwSignal::new(true);
    let sessions = RwSignal::new(Vec::<SessionEntry>::new());
    let error = RwSignal::new(Option::<String>::None);
    let revoking_id = RwSignal::new(Option::<String>::None);
    let browser_warning = use_context::<crate::browser_data::BrowserDataWarning>();
    #[cfg(target_arch = "wasm32")]
    let write_fence = use_context::<crate::browser_data::CurrentWriteFence>();

    // ── Confirm dialog state ─────────────────────────────────────────────
    let dialog_open = RwSignal::new(false);
    let dialog_title = RwSignal::new(String::new());
    let dialog_message = RwSignal::new(String::new());
    let dialog_confirm_text = RwSignal::new(String::new());
    // We store the pending action as a signal: None = no pending action,
    // Some("all") = logout all, Some(token_id) = revoke specific session.
    let pending_action = RwSignal::new(Option::<String>::None);

    // ── Sync resource into signals ───────────────────────────────────────
    Effect::new(move || {
        if let Some(result) = sessions_resource.get() {
            loading.set(false);
            match result {
                Ok(data) => {
                    error.set(None);
                    sessions.set(data);
                }
                Err(e) => {
                    error.set(Some(format!("Failed to load sessions: {e}")));
                }
            }
        }
    });

    // ── Refresh handler ──────────────────────────────────────────────────
    let handle_refresh = move |_| {
        loading.set(true);
        sessions_resource.refetch();
    };

    // ── Revoke session flow ──────────────────────────────────────────────
    let open_revoke_dialog = move |session: SessionEntry| {
        let display_name = session_display_name(&session);
        dialog_title.set("Disconnect Session?".to_string());
        dialog_message.set(format!(
            "Are you sure you want to disconnect \"{display_name}\"? That client will need to re-authenticate."
        ));
        dialog_confirm_text.set("Disconnect".to_string());
        pending_action.set(Some(session.token_id.clone()));
        dialog_open.set(true);
    };

    // ── Logout all flow ──────────────────────────────────────────────────
    let open_logout_all_dialog = move |_| {
        dialog_title.set("Log Out From All Devices?".to_string());
        dialog_message.set(
            "Are you sure you want to log out from all devices? You will need to log in again."
                .to_string(),
        );
        dialog_confirm_text.set("Log Out All".to_string());
        pending_action.set(Some("__all__".to_string()));
        dialog_open.set(true);
    };

    // ── Dialog confirm handler ───────────────────────────────────────────
    let on_confirm = Callback::new(move |()| {
        dialog_open.set(false);
        let action = pending_action.get_untracked();
        pending_action.set(None);

        let Some(action_id) = action else { return };

        if action_id == "__all__" {
            // Logout all sessions
            loading.set(true);
            leptos::task::spawn_local(async move {
                match crate::browser_data::sign_out_and_revoke_checked(async {
                    logout_all_sessions().await.map(|_| ())
                })
                .await
                {
                    Ok(destination) => {
                        // Redirect to login page
                        if let Some(window) = web_sys::window() {
                            let _ = window.location().set_href(destination);
                        }
                        #[cfg(not(target_arch = "wasm32"))]
                        let _ = destination;
                    }
                    Err((e, clear_ok)) => {
                        #[cfg(target_arch = "wasm32")]
                        if let Some(fence) = write_fence {
                            fence.refresh();
                        }
                        if !clear_ok {
                            crate::browser_data::set_browser_data_warning(
                                browser_warning,
                                crate::browser_data::SIGN_IN_CLEANUP_FAILED_MESSAGE,
                            );
                        }
                        let cleared_note = if clear_ok {
                            " Saved browser data was cleared from this browser."
                        } else {
                            ""
                        };
                        error.try_set(Some(format!(
                            "Failed to logout from all devices: {e}.{cleared_note}"
                        )));
                        loading.try_set(false);
                    }
                }
            });
        } else {
            // Revoke specific session
            let token_id = action_id.clone();
            revoking_id.set(Some(action_id));
            error.set(None);

            leptos::task::spawn_local(async move {
                match revoke_session(token_id).await {
                    Ok(_) => {
                        revoking_id.try_set(None);
                        // Reload sessions
                        loading.try_set(true);
                        match get_sessions().await {
                            Ok(data) => {
                                sessions.try_set(data);
                                loading.try_set(false);
                            }
                            Err(e) => {
                                error.try_set(Some(format!("Failed to reload sessions: {e}")));
                                loading.try_set(false);
                            }
                        }
                    }
                    Err(e) => {
                        revoking_id.try_set(None);
                        error.try_set(Some(format!("Failed to disconnect session: {e}")));
                    }
                }
            });
        }
    });

    let on_cancel = Callback::new(move |()| {
        dialog_open.set(false);
        pending_action.set(None);
    });

    view! {
        <Card>
            <CardHeader>
                <div class="flex items-center justify-between">
                    <div>
                        <CardTitle>"Active Sessions"</CardTitle>
                        <CardDescription>"Manage your active login sessions across different devices."</CardDescription>
                    </div>
                    <button
                        class="inline-flex items-center justify-center gap-2 whitespace-nowrap rounded-md text-sm font-medium transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:pointer-events-none disabled:opacity-50 border border-input bg-background text-foreground shadow-sm hover:bg-secondary hover:text-accent-foreground h-9 w-9"
                        on:click=handle_refresh
                        disabled=move || loading.get()
                        title="Refresh sessions"
                    >
                        <span class=move || if loading.get() { "animate-spin" } else { "" }>
                            <Icon icon=phosphor_leptos::ARROWS_CLOCKWISE size="16px"/>
                        </span>
                    </button>
                </div>
            </CardHeader>
            <CardContent>
                // Error alert
                <Show when=move || error.get().is_some()>
                    <div class="mb-6">
                        <Alert variant=AlertVariant::Error>
                            <AlertDescription>
                                {move || error.get().unwrap_or_default()}
                            </AlertDescription>
                        </Alert>
                    </div>
                </Show>

                <div class="mb-6">
                    // Loading state (no sessions loaded yet)
                    <Show
                        when=move || !(loading.get() && sessions.get().is_empty())
                        fallback=|| view! {
                            <div class="text-center py-8">
                                <span class="animate-spin h-8 w-8 border-2 border-primary border-t-transparent rounded-full inline-block"/>
                                <p class="text-muted-foreground mt-2">"Loading sessions..."</p>
                            </div>
                        }
                    >
                        // Empty state
                        <Show
                            when=move || !sessions.get().is_empty()
                            fallback=|| view! {
                                <EmptyState
                                    title="No active sessions found"
                                    description="Your active sessions will appear here"
                                    class="border-2 border-dashed bg-muted"
                                />
                            }
                        >
                            // Sessions table
                            <div class="overflow-x-auto">
                                <table class="min-w-full divide-y divide-border">
                                    <thead class="bg-muted">
                                        <tr>
                                            <th class="px-6 py-3 text-left text-xs font-medium text-muted-foreground uppercase tracking-wider">
                                                "Device"
                                            </th>
                                            <th class="px-6 py-3 text-left text-xs font-medium text-muted-foreground uppercase tracking-wider">
                                                "Location"
                                            </th>
                                            <th class="px-6 py-3 text-left text-xs font-medium text-muted-foreground uppercase tracking-wider">
                                                "Last Active"
                                            </th>
                                            <th class="px-6 py-3 text-left text-xs font-medium text-muted-foreground uppercase tracking-wider">
                                                "Created"
                                            </th>
                                            <th class="px-6 py-3 text-right text-xs font-medium text-muted-foreground uppercase tracking-wider">
                                                "Actions"
                                            </th>
                                        </tr>
                                    </thead>
                                    <tbody class="bg-background divide-y divide-border">
                                        <For
                                            each=move || sessions.get()
                                            key=|s| s.token_id.clone()
                                            let:session
                                        >
                                            <SessionRow
                                                session=session
                                                revoking_id=revoking_id
                                                on_revoke=Callback::new(open_revoke_dialog)
                                            />
                                        </For>
                                    </tbody>
                                </table>
                            </div>
                        </Show>
                    </Show>
                </div>

                // Logout all devices section (only when >1 session)
                <Show when=move || { sessions.get().len() > 1 }>
                    <div class="border-t border-border pt-6">
                        <div class="flex items-start justify-between mb-4">
                            <div>
                                <h3 class="text-lg font-semibold text-foreground mb-2">"Sign Out All Devices"</h3>
                                <p class="text-sm text-muted-foreground">
                                    "This will end all active sessions and require you to log in again on all devices."
                                </p>
                            </div>
                        </div>
                        <Button
                            variant=ButtonVariant::Destructive
                            on:click=open_logout_all_dialog
                            disabled=loading
                        >
                            {move || if loading.get() { "Logging out..." } else { "Log Out from All Devices" }}
                        </Button>
                    </div>
                </Show>

                // Security tip
                <Show when=move || !sessions.get().is_empty()>
                    <div class="mt-6">
                        <Alert variant=AlertVariant::Info>
                            <AlertDescription>
                                <strong>"Security tip:"</strong>
                                " If you see any unfamiliar sessions, log out from all devices immediately and change your password."
                            </AlertDescription>
                        </Alert>
                    </div>
                </Show>
            </CardContent>
        </Card>

        // Confirm Dialog
        {move || {
            let title = dialog_title.get();
            let message = dialog_message.get();
            let confirm_text = dialog_confirm_text.get();
            view! {
                <ConfirmDialog
                    open=Signal::from(dialog_open)
                    title=title
                    message=message
                    confirm_text=confirm_text
                    on_confirm=on_confirm
                    on_cancel=on_cancel
                />
            }
        }}
    }
}

/// A single row in the sessions table.
#[component]
fn SessionRow(
    session: SessionEntry,
    revoking_id: RwSignal<Option<String>>,
    on_revoke: Callback<SessionEntry>,
) -> impl IntoView {
    let is_oauth = session.oauth_client_name.is_some();
    let is_current = session.is_current;
    let token_id = session.token_id.clone();
    let display_name = session_display_name(&session);

    // Determine device icon
    let is_mobile = session
        .user_agent
        .as_deref()
        .map(|ua| parse_user_agent(ua).2)
        .unwrap_or(false);

    // Location display
    let location = location_label(session.ip_address.as_deref(), session.country_code.as_deref());

    // Date formatting
    let last_active = session
        .last_used
        .as_deref()
        .or(Some(session.created_at.as_str()))
        .map(format_date)
        .unwrap_or_else(|| "Unknown".to_string());
    let created = format_date(&session.created_at);

    // User agent for display under device name (browser sessions only)
    let user_agent_display = if !is_oauth {
        session
            .user_agent
            .clone()
            .unwrap_or_else(|| "No user agent".to_string())
    } else {
        String::new()
    };

    let session_for_revoke = session.clone();

    let is_revoking = {
        let tid = token_id.clone();
        Memo::new(move |_| revoking_id.get().as_deref() == Some(tid.as_str()))
    };

    view! {
        <tr>
            // Device column
            <td class="px-6 py-4 whitespace-nowrap">
                <div class="flex items-center">
                    <div class="flex-shrink-0">
                        {if is_oauth {
                            view! { <span class="text-muted-foreground"><Icon icon=phosphor_leptos::PLUG size="20px"/></span> }.into_any()
                        } else if is_mobile {
                            view! { <span class="text-muted-foreground"><Icon icon=phosphor_leptos::DEVICE_MOBILE size="20px"/></span> }.into_any()
                        } else {
                            view! { <span class="text-muted-foreground"><Icon icon=phosphor_leptos::MONITOR size="20px"/></span> }.into_any()
                        }}
                    </div>
                    <div class="ml-3">
                        <div class="flex items-center gap-2">
                            <div class="text-sm font-medium text-foreground">
                                {display_name}
                            </div>
                            {is_current.then(|| view! {
                                <Badge variant=BadgeVariant::Default>"Current"</Badge>
                            })}
                            {is_oauth.then(|| view! {
                                <Badge variant=BadgeVariant::Secondary>"MCP"</Badge>
                            })}
                        </div>
                        {(!is_oauth).then(|| view! {
                            <div class="text-xs text-muted-foreground truncate max-w-xs mt-2">
                                {user_agent_display.clone()}
                            </div>
                        })}
                    </div>
                </div>
            </td>

            // Location column
            <td class="px-6 py-4 whitespace-nowrap text-sm text-muted-foreground">
                {location}
            </td>

            // Last Active column
            <td class="px-6 py-4 whitespace-nowrap text-sm text-muted-foreground">
                {last_active}
            </td>

            // Created column
            <td class="px-6 py-4 whitespace-nowrap text-sm text-muted-foreground">
                {created}
            </td>

            // Actions column
            <td class="px-6 py-4 whitespace-nowrap text-right">
                {(!is_current).then(|| {
                    let session_clone = session_for_revoke.clone();
                    view! {
                        <button
                            class="inline-flex items-center justify-center gap-2 whitespace-nowrap rounded-md text-sm font-medium transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:pointer-events-none disabled:opacity-50 text-foreground hover:bg-secondary hover:text-accent-foreground h-8 rounded-md px-3 text-xs"
                            on:click=move |_| on_revoke.run(session_clone.clone())
                            disabled=move || is_revoking.get()
                            title="Disconnect this session"
                        >
                            <Show
                                when=move || !is_revoking.get()
                                fallback=|| view! {
                                    <span class="animate-spin h-4 w-4 border-2 border-current border-t-transparent rounded-full"/>
                                }
                            >
                                <span class="text-muted-foreground transition-colors hover:text-destructive"><Icon icon=phosphor_leptos::X size="16px"/></span>
                            </Show>
                        </button>
                    }
                })}
            </td>
        </tr>
    }
}

// `location_label` is a pure function (no reactive graph, no I/O), so it runs
// under plain `#[cfg(test)]` — same convention as `format_uuid_v4` in
// `pages/chat/chat_page.rs` and the memoized-signal tests in
// `pages/settings/team.rs`. Unlike the server_fns tests in this crate, this
// does NOT need `--features ssr`: nothing here touches a DB pool, an axum
// handler, or the Leptos reactive graph.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_ip_sentinel_renders_as_em_dash() {
        assert_eq!(location_label(Some("unknown"), None), "\u{2014}");
    }

    #[test]
    fn unknown_ip_sentinel_with_country_code_still_renders_as_em_dash() {
        // A country header (e.g. `cf-ipcountry`) can resolve even when the
        // IP itself could not be determined — the sentinel must win, not
        // get papered over by a real-looking country code.
        assert_eq!(location_label(Some("unknown"), Some("US")), "\u{2014}");
    }

    #[test]
    fn real_ip_with_country_code_renders_both() {
        assert_eq!(location_label(Some("1.2.3.4"), Some("US")), "1.2.3.4 (US)");
    }

    #[test]
    fn real_ip_without_country_code_renders_ip_alone() {
        assert_eq!(location_label(Some("1.2.3.4"), None), "1.2.3.4");
    }

    #[test]
    fn missing_ip_renders_as_em_dash() {
        assert_eq!(location_label(None, None), "\u{2014}");
        assert_eq!(location_label(None, Some("US")), "\u{2014}");
    }
}

/// Pins this module's copy of the extraction-layer sentinel against the
/// producer in `kyomi-auth`. The constant is duplicated across a crate
/// boundary out of necessity (see `UNKNOWN_IP_SENTINEL`), and a doc comment
/// is not enforcement: `kyomi-auth`'s own test pins the value *within* that
/// crate, so changing it there goes green after a single in-place edit and
/// gives no signal that this second copy exists. Without this test the
/// KYO-276 bug returns silently.
///
/// `ssr`-gated because that is what makes `axum::http::HeaderMap` nameable.
/// `kyomi-auth` is an unconditional dev-dependency, and dev-dependencies
/// never enter the wasm32 lib build, so the client build is unaffected.
#[cfg(all(test, feature = "ssr"))]
mod sentinel_agreement {
    use super::UNKNOWN_IP_SENTINEL;
    use axum::http::HeaderMap;

    #[test]
    fn sentinel_matches_extract_client_ip_fallback() {
        assert_eq!(
            kyomi_auth::request_meta::extract_client_ip_with_header(&HeaderMap::new(), None, None),
            UNKNOWN_IP_SENTINEL,
        );
    }
}
