// SPDX-License-Identifier: AGPL-3.0-or-later

//! Desktop shell state, Tauri commands and menu for mode choice, local
//! startup status and remote-server failures (KYO-1029).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use tauri::webview::NewWindowResponse;
use tauri::{
    AppHandle, Manager, State, WebviewUrl, WebviewWindow, WebviewWindowBuilder,
};

use crate::mode::{AppMode, load_mode, reset_mode, save_mode};

/// The shell page is driven by this small state document, polled by the
/// bundled `shell/app.js`.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct ShellState {
    /// `mode_choice`, `starting`, `server_error`, or `remote_unreachable`.
    pub kind: String,
    pub message: Option<String>,
    pub server_url: Option<String>,
    pub server_form: bool,
}

impl ShellState {
    pub fn mode_choice(server_form: bool, server_url: Option<String>) -> Self {
        Self {
            kind: "mode_choice".into(),
            message: None,
            server_url,
            server_form,
        }
    }

    pub fn starting(message: impl Into<String>) -> Self {
        Self {
            kind: "starting".into(),
            message: Some(message.into()),
            server_url: None,
            server_form: false,
        }
    }

    pub fn server_error(message: impl Into<String>) -> Self {
        Self {
            kind: "server_error".into(),
            message: Some(message.into()),
            server_url: None,
            server_form: false,
        }
    }

    pub fn remote_unreachable(url: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            kind: "remote_unreachable".into(),
            message: Some(message.into()),
            server_url: Some(url.into()),
            server_form: false,
        }
    }
}

/// Everything needed to (re)start the embedded local server on Retry.
#[derive(Clone)]
pub struct PersonalStart {
    pub config: Arc<kyomi_core::Config>,
    pub encryption_key: Arc<[u8; 32]>,
    pub port: u16,
    pub user_env: kyomi_acp::UserEnv,
    pub base_env: Arc<kyomi_acp::env::AgentBaseEnv>,
    pub host_slot: Arc<Mutex<Option<Arc<kyomi_acp::AcpLocalAgentHost>>>>,
}

#[derive(Clone)]
pub struct ShellRuntime {
    state: Arc<Mutex<ShellState>>,
    personal: Arc<Mutex<Option<PersonalStart>>>,
    log_path: PathBuf,
    start_in_progress: Arc<AtomicBool>,
}

impl ShellRuntime {
    pub fn new(initial: ShellState, log_path: PathBuf) -> Self {
        Self {
            state: Arc::new(Mutex::new(initial)),
            personal: Arc::new(Mutex::new(None)),
            log_path,
            start_in_progress: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn with_personal(self, start: PersonalStart) -> Self {
        *self.personal.lock().unwrap_or_else(|p| p.into_inner()) = Some(start);
        self
    }

    pub fn set(&self, state: ShellState) {
        *self.state.lock().unwrap_or_else(|p| p.into_inner()) = state;
    }

    pub fn snapshot(&self) -> ShellState {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub fn personal(&self) -> Option<PersonalStart> {
        self.personal
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub fn log_path(&self) -> &std::path::Path {
        &self.log_path
    }

    pub fn try_begin_start(&self) -> bool {
        !self.start_in_progress.swap(true, Ordering::SeqCst)
    }

    pub fn end_start(&self) {
        self.start_in_progress.store(false, Ordering::SeqCst);
    }
}

fn restart_process(app: &AppHandle) {
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::process::Command::new(exe).spawn();
    }
    app.exit(0);
}

/// Reset the saved mode and show the mode choice again.
pub fn switch_mode(app: &AppHandle) {
    reset_mode();
    restart_process(app);
}

pub fn build_menu(app: &AppHandle<tauri::Wry>) -> tauri::Result<tauri::menu::Menu<tauri::Wry>> {
    use tauri::menu::{MenuBuilder, SubmenuBuilder};
    let kyomi_menu = SubmenuBuilder::new(app, "Kyomi")
        .text("switch-mode", "Switch mode…")
        .separator()
        .about(None)
        .separator()
        .services()
        .separator()
        .hide()
        .hide_others()
        .show_all()
        .separator()
        .quit()
        .build()?;
    let edit_menu = SubmenuBuilder::new(app, "Edit")
        .undo()
        .redo()
        .separator()
        .cut()
        .copy()
        .paste()
        .select_all()
        .build()?;
    let window_menu = SubmenuBuilder::new(app, "Window")
        .minimize()
        .maximize()
        .separator()
        .close_window()
        .build()?;
    MenuBuilder::new(app)
        .item(&kyomi_menu)
        .item(&edit_menu)
        .item(&window_menu)
        .build()
}

/// Only the OAuth connect endpoints the settings UI opens may create a popup
/// window, and only on the same origin as the app's own server. Every other
/// `window.open` target is denied (KYO-1029).
fn oauth_popup_allowed(opener: &url::Url, requested: &url::Url) -> bool {
    if !matches!(opener.scheme(), "http" | "https") {
        return false;
    }
    if requested.scheme() != opener.scheme()
        || requested.host_str() != opener.host_str()
        || requested.port_or_known_default() != opener.port_or_known_default()
        || !requested.username().is_empty()
        || requested.password().is_some()
    {
        return false;
    }
    let path = requested.path();
    if path == "/api/v1/auth/google-oauth/connect" {
        return true;
    }
    // The sign-in window of an MCP connection (KYO-1036).
    if let Some(connection) = path
        .strip_prefix("/api/v1/mcp-connections/oauth/")
        .and_then(|rest| rest.strip_suffix("/connect"))
    {
        return !connection.is_empty()
            && connection
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-');
    }
    let Some(rest) = path.strip_prefix("/api/v1/auth/oauth/") else {
        return false;
    };
    let Some(provider) = rest.strip_suffix("/connect") else {
        return false;
    };
    !provider.is_empty()
        && provider
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Title sentinel used by an OAuth popup to ask the desktop shell to close its
/// native window. WKWebView does not close the NSWindow itself when page script
/// calls `window.close()`, so the popup's injected close shim sets this title
/// and `on_document_title_changed` closes the `WebviewWindow`.
const OAUTH_POPUP_CLOSE_TITLE: &str = "__kyomi_oauth_popup_close__";

/// Overrides `window.close` in OAuth popup windows so the callback page's
/// existing close/monitor flow actually closes the popup window.
const OAUTH_POPUP_CLOSE_SCRIPT: &str = r#"
(() => {
  window.close = () => {
    document.title = "__kyomi_oauth_popup_close__";
  };
})();
"#;

/// Create the app's main window with the OAuth-popup new-window handler.
///
/// The child window must share the opener's webview configuration on macOS so
/// `window.opener.postMessage` keeps working; Tauri's `window_features` applies
/// that configuration and the requested size/position.
pub fn build_main_window(
    app: &AppHandle<tauri::Wry>,
    popup_counter: Arc<AtomicU64>,
) -> tauri::Result<WebviewWindow<tauri::Wry>> {
    let popup_app = app.clone();
    WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
        .title("Kyomi")
        .inner_size(1280.0, 900.0)
        .min_inner_size(800.0, 600.0)
        .resizable(true)
        .on_download(crate::download::handle)
        .on_new_window(move |url, features| {
            let Some(opener_url) = popup_app
                .get_webview_window("main")
                .and_then(|window| window.url().ok())
            else {
                return NewWindowResponse::Deny;
            };
            if !oauth_popup_allowed(&opener_url, &url) {
                return NewWindowResponse::Deny;
            }
            let label = format!(
                "oauth-popup-{}",
                popup_counter.fetch_add(1, Ordering::SeqCst)
            );
            let blank = url::Url::parse("about:blank").expect("about:blank is a valid URL");
            let builder = WebviewWindowBuilder::new(
                &popup_app,
                label,
                WebviewUrl::External(blank),
            )
            .title("Kyomi")
            .initialization_script(OAUTH_POPUP_CLOSE_SCRIPT)
            .on_document_title_changed(|window, title| {
                if title == OAUTH_POPUP_CLOSE_TITLE {
                    let _ = window.close();
                }
            })
            .window_features(features);
            match builder.build() {
                Ok(window) => NewWindowResponse::Create { window },
                Err(error) => {
                    tracing::warn!(%error, "could not open an OAuth popup window");
                    NewWindowResponse::Deny
                }
            }
        })
        .build()
}

/// Validate and normalise a remote Kyomi server URL by requesting its
/// `/api/health` and checking the response shape before it is saved.
pub async fn validate_kyomi_server_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err("Enter a server URL.".to_string());
    }
    let parsed = url::Url::parse(trimmed)
        .map_err(|_| "Enter a valid http:// or https:// server URL.".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err("Enter a valid http:// or https:// server URL.".to_string());
    }
    let health_url = format!("{trimmed}/api/health");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(6))
        .build()
        .map_err(|e| format!("Could not create the health-check client: {e}"))?;
    let response = client
        .get(&health_url)
        .send()
        .await
        .map_err(|e| format!("Could not reach {trimmed}: {e}"))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!(
            "{trimmed} returned HTTP {} for /api/health.",
            status.as_u16()
        ));
    }
    let wrong_shape = || {
        format!(
            "{trimmed} is not a Kyomi server (its /api/health response has the wrong shape)."
        )
    };
    let health: kyomi_server::health::HealthResponse = response
        .json()
        .await
        .map_err(|_| wrong_shape())?;
    let status_ok = matches!(health.status.as_str(), "healthy" | "degraded");
    let version_ok = !health.version.is_empty();
    if !(status_ok && version_ok) {
        return Err(wrong_shape());
    }
    Ok(trimmed.to_string())
}

#[tauri::command]
pub fn get_shell_state(runtime: State<'_, ShellRuntime>) -> ShellState {
    runtime.snapshot()
}

#[tauri::command]
pub fn choose_local(app: AppHandle) -> Result<(), String> {
    save_mode(&AppMode::Personal);
    restart_process(&app);
    Ok(())
}

#[tauri::command]
pub async fn connect_remote(url: String, app: AppHandle) -> Result<(), String> {
    let normalised = validate_kyomi_server_url(&url).await?;
    save_mode(&AppMode::Remote { url: normalised });
    restart_process(&app);
    Ok(())
}

#[tauri::command]
pub fn retry_start(app: AppHandle, runtime: State<'_, ShellRuntime>) -> Result<(), String> {
    if let Some(personal) = runtime.personal() {
        runtime.set(ShellState::starting("Starting Kyomi…"));
        crate::spawn_personal_start(app, runtime.inner().clone(), personal);
        return Ok(());
    }
    let saved = load_mode();
    match saved {
        AppMode::Remote { url } => {
            runtime.set(ShellState::starting(format!("Connecting to {url}…")));
            crate::spawn_remote_probe(app, runtime.inner().clone(), url);
            Ok(())
        }
        _ => {
            restart_process(&app);
            Ok(())
        }
    }
}

#[tauri::command]
pub fn open_logs(runtime: State<'_, ShellRuntime>) -> Result<(), String> {
    let path = runtime.log_path();
    if !path.exists() {
        return Err(format!("The log file {} does not exist yet.", path.display()));
    }
    #[cfg(target_os = "macos")]
    let status = std::process::Command::new("open").arg(path).status();
    #[cfg(target_os = "windows")]
    let status = std::process::Command::new("notepad").arg(path).status();
    #[cfg(all(unix, not(target_os = "macos")))]
    let status = std::process::Command::new("xdg-open").arg(path).status();
    match status {
        Ok(s) if s.success() => Ok(()),
        Ok(s) => Err(format!("Could not open the log file (exit status {s}).")),
        Err(e) => Err(format!("Could not open the log file: {e}")),
    }
}

#[tauri::command]
pub fn change_server(runtime: State<'_, ShellRuntime>) -> Result<(), String> {
    let saved_url = match load_mode() {
        AppMode::Remote { url } => Some(url),
        _ => None,
    };
    reset_mode();
    runtime.set(ShellState::mode_choice(true, saved_url));
    Ok(())
}


#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;
    use axum::{Json, Router};
    use serde_json::json;

    async fn serve_once(status: u16, body: serde_json::Value) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test server");
        let addr = listener.local_addr().expect("local addr");
        let app = Router::new().route(
            "/api/health",
            get(move || {
                let body = body.clone();
                async move { (axum::http::StatusCode::from_u16(status).expect("status"), Json(body)) }
            }),
        );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://127.0.0.1:{}", addr.port())
    }

    #[tokio::test]
    async fn a_valid_kyomi_health_response_is_accepted_and_normalised() {
        let base = serve_once(
            200,
            json!({
                "status": "healthy",
                "version": "0.1.0",
                "services": {"database": "connected (sqlite)", "kv_store": "connected"}
            }),
        )
        .await;
        let with_slash = format!("{base}/");
        assert_eq!(
            validate_kyomi_server_url(&with_slash)
                .await
                .expect("valid server"),
            base,
            "a trailing slash is removed before saving"
        );
    }

    #[tokio::test]
    async fn non_kyomi_and_error_responses_are_rejected_with_a_reason() {
        let wrong_shape = serve_once(200, json!({"hello": "world"})).await;
        let error = validate_kyomi_server_url(&wrong_shape)
            .await
            .expect_err("not a Kyomi health response");
        assert!(error.contains("not a Kyomi server"), "{error}");

        let http_error = serve_once(503, json!({"status": "healthy"})).await;
        let error = validate_kyomi_server_url(&http_error)
            .await
            .expect_err("HTTP 503 is rejected");
        assert!(error.contains("HTTP 503"), "{error}");
    }

    #[tokio::test]
    async fn unreachable_and_malformed_urls_are_rejected() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind listener");
        let port = listener.local_addr().expect("addr").port();
        drop(listener);
        let error = validate_kyomi_server_url(&format!("http://127.0.0.1:{port}"))
            .await
            .expect_err("closed port is unreachable");
        assert!(error.contains("Could not reach"), "{error}");

        let error = validate_kyomi_server_url("not a url")
            .await
            .expect_err("malformed URL is rejected");
        assert!(error.contains("valid http:// or https://"), "{error}");
    }

    #[test]
    fn oauth_popup_allows_only_same_origin_oauth_connect_paths() {
        use super::oauth_popup_allowed;
        let opener = url::Url::parse("http://localhost:3000/setup").unwrap();
        for allowed in [
            "http://localhost:3000/api/v1/auth/oauth/snowflake/connect?datasource_slug=x",
            "http://localhost:3000/api/v1/auth/oauth/databricks/connect?datasource_slug=x",
            "http://localhost:3000/api/v1/auth/oauth/bigquery-enterprise/connect?datasource_slug=x",
            "http://localhost:3000/api/v1/auth/oauth/microsoft-enterprise/connect?datasource_slug=x",
            "http://localhost:3000/api/v1/auth/google-oauth/connect",
            "http://localhost:3000/api/v1/mcp-connections/oauth/mcp-1a2b/connect?issuer=https%3A%2F%2Fa.example",
        ] {
            let url = url::Url::parse(allowed).unwrap();
            assert!(oauth_popup_allowed(&opener, &url), "{allowed}");
        }
        for denied in [
            "http://localhost:3000/settings",
            "http://localhost:3000/api/v1/auth/oauth/snowflake/callback?code=x",
            "http://localhost:3000/api/v1/auth/oauth/snowflake/connect/extra",
            "http://localhost:3000/api/v1/auth/oauth/../settings/connect",
            "http://evil.example/api/v1/auth/oauth/snowflake/connect",
            "http://localhost:3001/api/v1/auth/oauth/snowflake/connect",
            "https://localhost:3000/api/v1/auth/oauth/snowflake/connect",
            "http://user@localhost:3000/api/v1/auth/oauth/snowflake/connect",
            "javascript:alert(1)",
            "http://localhost:3000/api/v1/mcp-connections/oauth/mcp-1a2b/connect/extra",
            "http://localhost:3000/api/v1/mcp-connections/oauth//connect",
            "http://localhost:3000/api/v1/mcp-connections/oauth/a/b/connect",
            "http://localhost:3000/api/v1/mcp-connections/oauth/mcp-1a2b/discover",
            "http://localhost:3000/api/v1/mcp-connections/oauth/callback",
            "http://evil.example/api/v1/mcp-connections/oauth/mcp-1a2b/connect",
        ] {
            let url = url::Url::parse(denied).unwrap();
            assert!(!oauth_popup_allowed(&opener, &url), "{denied}");
        }
        let tauri = url::Url::parse("tauri://localhost/index.html").unwrap();
        let oauth = url::Url::parse("http://localhost:3000/api/v1/auth/oauth/snowflake/connect").unwrap();
        assert!(!oauth_popup_allowed(&tauri, &oauth), "only http(s) servers may open OAuth popups");
    }

}
