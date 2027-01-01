// SPDX-License-Identifier: AGPL-3.0-or-later

//! Shared auth token refresh utility.
//!
//! When the access_token cookie expires (15min lifetime), server functions
//! return "Authentication required" / "Unauthorized" errors. This module
//! provides a centralized refresh mechanism that calls `/api/v1/auth/refresh`
//! using the still-valid refresh_token cookie, then reloads the page so all
//! Resources retry with fresh cookies.

/// Whether `target` is an address on Kyomi itself, safe to send a signed-in
/// person to. Browsers treat `//host` and `/\host` as another site, and ignore
/// tabs and newlines inside an address.
pub fn is_local_path(target: &str) -> bool {
    let mut chars = target.chars();
    chars.next() == Some('/')
        && !matches!(chars.next(), Some('/' | '\\'))
        && !target.contains(|c: char| c.is_control() || c == '\\')
}

/// Where to go after a sign-in that left Kyomi (Google) and came back: the
/// server only knows to send the person home, so the page they had asked for
/// is remembered in the tab.
pub fn after_external_sign_in(destination: String, remembered: Option<String>) -> String {
    match remembered {
        Some(page) if destination == "/" && is_local_path(&page) => page,
        _ => destination,
    }
}

/// Where to go after a password or passkey sign-in started from the login
/// page. `oauth_continue` takes precedence over the requested local page.
pub fn login_destination(oauth_continue: Option<&str>, redirect: Option<&str>) -> String {
    if let Some(state) = oauth_continue.filter(|state| !state.is_empty()) {
        return format!("/api/v1/oauth/authorize/continue?state={state}");
    }
    redirect
        .filter(|target| is_local_path(target))
        .unwrap_or("/")
        .to_string()
}

#[cfg(target_arch = "wasm32")]
const RETURN_TO_KEY: &str = crate::browser_data::RETURN_TO_SESSION_KEY;

/// Keeps `page` for [`take_return_page`], replacing anything kept before.
#[cfg(target_arch = "wasm32")]
pub fn remember_return_page(window: &web_sys::Window, page: &str) -> Result<(), wasm_bindgen::JsValue> {
    let Some(storage) = window.session_storage()? else { return Ok(()) };
    if page == "/" {
        storage.remove_item(RETURN_TO_KEY)
    } else {
        storage.set_item(RETURN_TO_KEY, page)
    }
}

/// Forget any remembered page without reading it.
#[cfg(target_arch = "wasm32")]
pub fn forget_return_page(window: &web_sys::Window) {
    if let Ok(Some(storage)) = window.session_storage() {
        let _ = storage.remove_item(RETURN_TO_KEY);
    }
}

/// The page kept by [`remember_return_page`], forgotten once read.
#[cfg(target_arch = "wasm32")]
pub fn take_return_page(window: &web_sys::Window) -> Option<String> {
    let storage = window.session_storage().ok().flatten()?;
    let page = storage.get_item(RETURN_TO_KEY).ok().flatten()?;
    let _ = storage.remove_item(RETURN_TO_KEY);
    Some(page)
}

/// Returns `true` if the error message indicates an expired/missing access token
/// that can potentially be fixed by refreshing.
pub fn is_auth_error(msg: &str) -> bool {
    msg.contains("Authentication required") || msg.contains("Unauthorized")
}

/// The login page address that returns the person to where they are now,
/// query included (an alert link is `/inbox?alert=N&workspace=W`).
#[cfg(target_arch = "wasm32")]
pub fn login_url(window: &web_sys::Window) -> String {
    let location = window.location();
    let path = location.pathname().unwrap_or_default();
    if path.is_empty() || path == "/" {
        return "/login".to_string();
    }
    let here = format!("{path}{}", location.search().unwrap_or_default());
    format!("/login?redirect={}", js_sys::encode_uri_component(&here))
}

/// Attempt to refresh the access token by calling the REST refresh endpoint.
///
/// On success, reloads the page so all server function Resources re-execute
/// with the fresh access_token cookie. On failure (e.g. refresh_token also
/// expired), redirects to the login page.
///
/// This is a client-only operation (JS fetch + window.location).
#[cfg(target_arch = "wasm32")]
pub fn refresh_and_reload() {
    leptos::task::spawn_local(async {
        let refreshed = try_refresh().await;

        if let Some(window) = web_sys::window() {
            if refreshed {
                // Reload the current page — fresh cookies will be sent automatically
                let _ = window.location().reload();
            } else {
                // Refresh token is also invalid — redirect to login.
                let _ = window.location().set_href(&login_url(&window));
            }
        }
    });
}

/// Call `/api/v1/auth/refresh` and return whether it succeeded.
///
/// This must NOT build JavaScript from a string (`js_sys::Function::new_*`,
/// `js_sys::eval`): the frontend Content-Security-Policy deliberately omits
/// `'unsafe-eval'` (KYO-849), so the browser throws an uncatchable
/// `EvalError` and the page dies instead of redirecting to `/login`. Use the
/// typed `fetch` API like every other client request. Enforced by
/// `scripts/lint/check-client-eval.sh`.
#[cfg(target_arch = "wasm32")]
pub async fn try_refresh() -> bool {
    use wasm_bindgen::JsCast;
    use wasm_bindgen_futures::JsFuture;

    let Some(window) = web_sys::window() else {
        return false;
    };

    let opts = web_sys::RequestInit::new();
    opts.set_method("POST");
    opts.set_credentials(web_sys::RequestCredentials::Include);

    let Ok(response) =
        JsFuture::from(window.fetch_with_str_and_init("/api/v1/auth/refresh", &opts)).await
    else {
        return false;
    };

    response
        .dyn_into::<web_sys::Response>()
        .map(|resp| resp.ok())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::{after_external_sign_in, is_local_path, login_destination};

    #[test]
    fn password_sign_in_goes_to_the_requested_local_page() {
        assert_eq!(
            login_destination(None, Some("/inbox?alert=5&workspace=ws-1")),
            "/inbox?alert=5&workspace=ws-1"
        );
        assert_eq!(login_destination(None, Some("/chats")), "/chats");
        assert_eq!(login_destination(None, None), "/");
    }

    #[test]
    fn password_sign_in_refuses_an_outside_page_and_keeps_oauth_continue() {
        assert_eq!(
            login_destination(None, Some("//evil.example/x")),
            "/"
        );
        assert_eq!(
            login_destination(Some("state-1"), Some("/chats")),
            "/api/v1/oauth/authorize/continue?state=state-1"
        );
        assert_eq!(login_destination(Some(""), Some("/chats")), "/chats");
    }

    #[test]
    fn a_path_on_kyomi_is_accepted() {
        assert!(is_local_path("/inbox?alert=5&workspace=ws-1"));
        assert!(is_local_path("/"));
    }

    #[test]
    fn an_outside_address_is_refused() {
        for target in [
            "https://evil.example/x",
            "//evil.example/x",
            "/\\evil.example/x",
            "/\t/evil.example",
            "/a\\b",
            "javascript:alert(1)",
            "evil.example",
            "",
        ] {
            assert!(!is_local_path(target), "{target:?}");
        }
    }

    #[test]
    fn the_remembered_page_replaces_only_the_home_page() {
        let alert = "/inbox?alert=5&workspace=ws-1";
        let after = |to: &str, kept: Option<&str>| {
            after_external_sign_in(to.to_string(), kept.map(str::to_string))
        };
        assert_eq!(after("/", Some(alert)), alert);
        assert_eq!(after("/welcome", Some(alert)), "/welcome");
        assert_eq!(after("/", Some("//evil.example")), "/");
        assert_eq!(after("/", None), "/");
    }
}
