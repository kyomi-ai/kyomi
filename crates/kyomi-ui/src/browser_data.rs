// SPDX-License-Identifier: AGPL-3.0-or-later

//! Browser data kept per person and workspace.
//!
//! Personal browser data is keyed by the signed-in person and workspace, and
//! cleared from the browser at sign-out. Desktop personal mode keeps the
//! existing SQL editor keys.

use leptos::prelude::*;
use crate::components::{Alert, AlertDescription, AlertTitle, AlertVariant};

/// Storage key used by the desktop (personal-mode) SQL editor.
pub const SQL_EDITOR_STORAGE_KEY: &str = "sql-editor-storage";

/// Storage key used by the desktop (personal-mode) last selected datasource.
pub const SQL_DATASOURCE_STORAGE_KEY: &str = "kyomi:sqlEditor:lastDatasourceSlug";

/// Prefix for the per-person SQL editor storage keys.
pub const PERSONAL_SQL_KEY_PREFIX: &str = "kyomi:sql-editor:";

/// Local-storage key holding the opaque value that fences writes after
/// sign-out. It holds no personal data.
pub const WRITE_FENCE_STORAGE_KEY: &str = "kyomi:data:fence";

/// Local-storage key holding the person whose browser data is current.
pub const ACTIVE_USER_STORAGE_KEY: &str = "kyomi:data:owner";

/// Local-storage key marking a restored writable fence value.
pub const FENCE_RESTORE_STORAGE_KEY: &str = "kyomi:data:fence-restore";

/// Local-storage key a running sign-out keeps current.
pub const SIGN_OUT_HEARTBEAT_STORAGE_KEY: &str = "kyomi:data:sign-out-heartbeat";

/// Session-storage key carrying a cleanup warning across a hard navigation.
pub const BROWSER_DATA_WARNING_SESSION_KEY: &str = "kyomi.browser_warning";

/// Session-storage key remembering the page to return to after an external
/// sign-in.
pub const RETURN_TO_SESSION_KEY: &str = "kyomi.return_to";

/// Fence value prefix written when a sign-out starts.
pub const FENCE_SIGN_OUT_BEGIN_PREFIX: &str = "signout-begin:";

/// Fence value prefix written when a sign-out has finished.
pub const FENCE_SIGN_OUT_DONE_PREFIX: &str = "signout-done:";

/// Fence value prefix written when a sign-out finished but clearing failed.
pub const FENCE_SIGN_OUT_DONE_FAILED_PREFIX: &str = "signout-done-failed:";

/// Fence value prefix written when a different person signs in.
pub const FENCE_SIGN_IN_PREFIX: &str = "signin:";

/// Warning title shown when browser data could not be cleared.
pub const BROWSER_DATA_WARNING_TITLE: &str = "Some browser data not cleared";

/// Warning title shown on the sign-in page after a sign-out clear failed.
pub const SIGN_OUT_WARNING_TITLE: &str = "Browser data may remain";

/// Message shown when sign-out could not clear all browser data.
pub const SIGN_OUT_CLEAR_FAILED_MESSAGE: &str =
    "Kyomi could not remove all saved browser data from this browser when you signed out. \
     Clear this site's data in your browser settings to remove it.";

/// Message shown when sign-in could not clear saved browser data.
pub const SIGN_IN_CLEANUP_FAILED_MESSAGE: &str =
    "Some saved browser data could not be cleared and may remain in this browser. Clear this \
     site's data in your browser settings to remove it.";

/// Reactive browser-data warning shared across the app shell and standalone
/// signed-in pages.
#[derive(Clone, Copy)]
pub struct BrowserDataWarning(pub RwSignal<Option<String>>);

/// Result of preparing the browser session after sign-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignedInSessionPreparation {
    /// Browser data is scoped to this person and the fence allows writes.
    Ready,
    /// A sign-out completed while waiting; the tab is returning to sign-in.
    SignOutCompleted,
}

/// The signed-in person and workspace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignedInIdentity {
    pub user_id: String,
    pub workspace_id: String,
}

impl SignedInIdentity {
    pub fn new(user_id: impl Into<String>, workspace_id: Option<&str>) -> Self {
        Self {
            user_id: user_id.into(),
            workspace_id: workspace_id.unwrap_or_default().to_string(),
        }
    }

    /// Storage scope for this person in this workspace.
    pub fn storage_scope(&self) -> String {
        format!("{}|{}", self.workspace_id, self.user_id)
    }
}

/// The signed-in person, workspace, and whether this is the desktop
/// (personal-mode) app.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrowserScope {
    pub identity: SignedInIdentity,
    pub personal_mode: bool,
}

impl BrowserScope {
    pub fn new(user_id: impl Into<String>, workspace_id: Option<&str>, personal_mode: bool) -> Self {
        Self {
            identity: SignedInIdentity::new(user_id, workspace_id),
            personal_mode,
        }
    }

    /// Storage key for the SQL editor's saved state.
    pub fn sql_editor_state_key(&self) -> String {
        sql_editor_state_key(&self.identity, self.personal_mode)
    }

    /// Storage key for the SQL editor's selected datasource.
    pub fn sql_editor_datasource_key(&self) -> String {
        sql_editor_datasource_key(&self.identity, self.personal_mode)
    }
}

/// The scope used for per-person browser entries. A signed-in person without
/// a workspace has no scope yet.
pub fn browser_scope(
    user_id: impl Into<String>,
    workspace_id: Option<&str>,
    personal_mode: bool,
) -> Option<BrowserScope> {
    let workspace_id = workspace_id.filter(|id| !id.is_empty())?;
    Some(BrowserScope::new(
        user_id,
        Some(workspace_id),
        personal_mode,
    ))
}

/// Reactive scope for the signed-in person, provided by the layout.
#[derive(Clone, Copy)]
pub struct CurrentIdentity(pub Memo<Option<BrowserScope>>);

impl CurrentIdentity {
    pub fn get(&self) -> Option<BrowserScope> {
        self.0.try_get().flatten()
    }

    pub fn get_untracked(&self) -> Option<BrowserScope> {
        self.0.try_get_untracked().flatten()
    }
}

/// A captured fence value. A write is allowed only while the browser's fence
/// value is still the captured one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WriteFence {
    token: String,
}

impl WriteFence {
    /// Whether `current_token` is still the value captured by this fence.
    pub fn matches(&self, current_token: &str) -> bool {
        self.token == current_token
    }

    #[cfg(target_arch = "wasm32")]
    pub fn allows(&self) -> bool {
        if !fence_token_is_writable(&self.token) {
            return false;
        }
        match browser::read_fence_token() {
            Some(current) => self.matches(&current),
            None => false,
        }
    }
}

/// The write fence captured when the authenticated shell mounted.
#[derive(Clone, Copy)]
pub struct CurrentWriteFence(pub RwSignal<WriteFence>);

impl CurrentWriteFence {
    pub fn current(&self) -> WriteFence {
        self.0.get_untracked()
    }
}

/// A fenced key in local storage.
#[derive(Clone)]
pub struct ScopedLocalStorage {
    key: String,
    fence: WriteFence,
}

impl ScopedLocalStorage {
    pub fn new(key: String, fence: WriteFence) -> Self {
        Self { key, fence }
    }

    pub fn fence(&self) -> &WriteFence {
        &self.fence
    }

    pub fn key(&self) -> &str {
        &self.key
    }
}

/// Outcome of a fenced browser-storage write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopedWrite {
    Stored,
    Refused,
}

/// The kind of a fence value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FenceKind {
    SignOutBegin,
    SignOutDone,
    SignOutDoneFailed,
    SignIn,
    Other,
}

pub fn fence_kind(value: &str) -> FenceKind {
    if value.starts_with(FENCE_SIGN_OUT_DONE_FAILED_PREFIX) {
        FenceKind::SignOutDoneFailed
    } else if value.starts_with(FENCE_SIGN_OUT_DONE_PREFIX) {
        FenceKind::SignOutDone
    } else if value.starts_with(FENCE_SIGN_OUT_BEGIN_PREFIX) {
        FenceKind::SignOutBegin
    } else if value.starts_with(FENCE_SIGN_IN_PREFIX) {
        FenceKind::SignIn
    } else {
        FenceKind::Other
    }
}

/// Whether a captured fence value allows writes. Values minted by a sign-out
/// never become writable fences for a newly mounted tab.
pub fn fence_token_is_writable(token: &str) -> bool {
    !matches!(
        fence_kind(token),
        FenceKind::SignOutBegin | FenceKind::SignOutDone | FenceKind::SignOutDoneFailed
    )
}

/// Milliseconds since the Unix epoch encoded in a fence value, if present.
pub fn fence_token_timestamp(token: &str) -> Option<u64> {
    let (_, token) = token.split_once(':')?;
    let (timestamp, _) = token.split_once('-')?;
    timestamp.parse().ok()
}

/// The writable fence value replaced by a sign-out-begin token, if present.
pub fn fence_sign_out_begin_previous(token: &str) -> Option<&str> {
    let rest = token.strip_prefix(FENCE_SIGN_OUT_BEGIN_PREFIX)?;
    rest.split_once('~').map(|(_, previous)| previous)
}

/// Persistent warning banner for browser-data cleanup failures.
#[component]
pub fn BrowserDataWarningBanner(warning: RwSignal<Option<String>>) -> impl IntoView {
    view! {
        <Show when=move || warning.get().is_some()>
            <div class="p-4">
                <Alert variant=AlertVariant::Warning>
                    <AlertTitle>{BROWSER_DATA_WARNING_TITLE}</AlertTitle>
                    <AlertDescription>
                        {move || warning.get().unwrap_or_default()}
                    </AlertDescription>
                </Alert>
            </div>
        </Show>
    }
}

pub fn sql_editor_state_key(identity: &SignedInIdentity, personal_mode: bool) -> String {
    if personal_mode {
        SQL_EDITOR_STORAGE_KEY.to_string()
    } else {
        format!("{PERSONAL_SQL_KEY_PREFIX}state:{}", identity.storage_scope())
    }
}

pub fn sql_editor_datasource_key(identity: &SignedInIdentity, personal_mode: bool) -> String {
    if personal_mode {
        SQL_DATASOURCE_STORAGE_KEY.to_string()
    } else {
        format!("{PERSONAL_SQL_KEY_PREFIX}datasource:{}", identity.storage_scope())
    }
}

/// Whether `key` holds personal browser data (`localStorage`).
pub fn is_personal_local_storage_key(key: &str) -> bool {
    key == SQL_EDITOR_STORAGE_KEY
        || key == SQL_DATASOURCE_STORAGE_KEY
        || key.starts_with(PERSONAL_SQL_KEY_PREFIX)
}

/// The person owning a per-person `localStorage` key, if it is one.
pub fn browser_data_key_user(key: &str) -> Option<&str> {
    key.strip_prefix(PERSONAL_SQL_KEY_PREFIX)
        .and_then(|rest| rest.rsplit_once('|'))
        .map(|(_, user)| user)
}

/// Entity cache key: `"{user}\0{entity_type}\0{workspace}\0{entity_id}"`.
pub fn sync_entity_key(
    identity: &SignedInIdentity,
    entity_type: &str,
    entity_id: &str,
) -> String {
    format!(
        "{}\0{}\0{}\0{}",
        identity.user_id, entity_type, identity.workspace_id, entity_id
    )
}

/// Inclusive lower/upper key bounds covering every entity of one type for one
/// person in one workspace.
pub fn sync_entity_range(identity: &SignedInIdentity, entity_type: &str) -> (String, String) {
    let lower = format!(
        "{}\0{}\0{}\0",
        identity.user_id, entity_type, identity.workspace_id
    );
    let upper = format!(
        "{}\0{}\0{}\x01",
        identity.user_id, entity_type, identity.workspace_id
    );
    (lower, upper)
}

/// Sync cursor key: `"{user}\0{workspace}"`.
pub fn sync_cursor_key(identity: &SignedInIdentity) -> String {
    format!("{}\0{}", identity.user_id, identity.workspace_id)
}

/// Error message joining cleanup failures.
pub fn clear_error_message(errors: &[String]) -> String {
    errors.join("; ")
}

#[cfg(target_arch = "wasm32")]
mod browser {
    use std::cell::{Cell, RefCell};

    use wasm_bindgen::JsCast;

    use super::*;

    thread_local! {
        static STORAGE_LISTENER: RefCell<Option<wasm_bindgen::closure::Closure<dyn Fn()>>> =
            const { RefCell::new(None) };
        static SEEN_FENCE: RefCell<Option<String>> = const { RefCell::new(None) };
        static SIGN_OUT_IN_PROGRESS: Cell<bool> = const { Cell::new(false) };
        static SIGNED_IN_SHELLS: Cell<u32> = const { Cell::new(0) };
        static SETTLING: RefCell<Option<String>> = const { RefCell::new(None) };
    }

    /// How long a sign-out may go without a heartbeat before other tabs treat
    /// the signing-out tab as gone.
    const SIGN_OUT_BEGIN_STALE_MS: u64 = 10_000;
    const SIGN_OUT_HEARTBEAT_MS: u32 = 2_000;
    /// Wait before asking the server again about an abandoned sign-out.
    const SIGN_OUT_RECOVERY_RETRY_MS: u32 = 5_000;

    fn local_storage_checked() -> Result<web_sys::Storage, String> {
        let window = web_sys::window().ok_or_else(|| "window is unavailable".to_string())?;
        match window.local_storage() {
            Ok(Some(storage)) => Ok(storage),
            Ok(None) => Err("browser storage is unavailable".to_string()),
            Err(e) => Err(format!("browser storage is unavailable: {e:?}")),
        }
    }

    pub(super) fn read_fence_token() -> Option<String> {
        let storage = local_storage_checked().ok()?;
        storage
            .get_item(WRITE_FENCE_STORAGE_KEY)
            .ok()
            .map(|value| value.unwrap_or_default())
    }

    impl CurrentWriteFence {
        pub fn refresh(&self) {
            self.0.try_set(current_write_fence());
        }
    }

    impl ScopedLocalStorage {
        #[cfg(target_arch = "wasm32")]
        pub fn read(&self) -> Option<String> {
            local_storage_checked()
                .ok()?
                .get_item(&self.key)
                .ok()
                .flatten()
        }

        #[cfg(target_arch = "wasm32")]
        pub fn write(&self, value: &str) -> Result<ScopedWrite, String> {
            if !self.fence.allows() {
                return Ok(ScopedWrite::Refused);
            }
            local_storage_checked()?
                .set_item(&self.key, value)
                .map_err(|e| format!("could not save {}: {e:?}", self.key))?;
            Ok(ScopedWrite::Stored)
        }

        #[cfg(target_arch = "wasm32")]
        pub fn remove(&self) -> Result<ScopedWrite, String> {
            if !self.fence.allows() {
                return Ok(ScopedWrite::Refused);
            }
            local_storage_checked()?
                .remove_item(&self.key)
                .map_err(|e| format!("could not clear {}: {e:?}", self.key))?;
            Ok(ScopedWrite::Stored)
        }
    }

    /// Capture the current fence value for a write.
    pub fn current_write_fence() -> WriteFence {
        WriteFence {
            token: read_fence_token().unwrap_or_default(),
        }
    }

    fn new_fence_token(kind: &str, previous: Option<&str>) -> String {
        let now = js_sys::Date::now() as u64;
        let random = (js_sys::Math::random() * 1_000_000_000_000.0) as u64;
        let token = format!("{kind}{now}-{random}");
        match previous {
            Some(previous) => format!("{token}~{previous}"),
            None => token,
        }
    }

    fn write_fence_token_exact(token: &str, restored: bool) -> Result<(), String> {
        let storage = local_storage_checked()?;
        if restored {
            storage
                .set_item(FENCE_RESTORE_STORAGE_KEY, token)
                .map_err(|e| format!("could not mark the restored write fence: {e:?}"))?;
        } else {
            let _ = storage.remove_item(FENCE_RESTORE_STORAGE_KEY);
        }
        storage
            .set_item(WRITE_FENCE_STORAGE_KEY, token)
            .map_err(|e| format!("could not update the write fence: {e:?}"))?;
        SEEN_FENCE.with(|seen| *seen.borrow_mut() = Some(token.to_string()));
        Ok(())
    }

    fn read_fence_restore_marker() -> Option<String> {
        local_storage_checked()
            .ok()?
            .get_item(FENCE_RESTORE_STORAGE_KEY)
            .ok()
            .flatten()
    }

    pub(super) fn persist_browser_warning(message: &str) {
        let Some(window) = web_sys::window() else {
            return;
        };
        if let Ok(Some(storage)) = window.session_storage() {
            let _ = storage.set_item(BROWSER_DATA_WARNING_SESSION_KEY, message);
        }
    }

    pub(super) fn clear_persisted_browser_warning() {
        let Some(window) = web_sys::window() else {
            return;
        };
        if let Ok(Some(storage)) = window.session_storage() {
            let _ = storage.remove_item(BROWSER_DATA_WARNING_SESSION_KEY);
        }
    }

    pub(super) fn take_persisted_browser_warning() -> Option<String> {
        let window = web_sys::window()?;
        let storage = window.session_storage().ok().flatten()?;
        let warning = storage
            .get_item(BROWSER_DATA_WARNING_SESSION_KEY)
            .ok()
            .flatten();
        let _ = storage.remove_item(BROWSER_DATA_WARNING_SESSION_KEY);
        warning
    }

    fn bump_fence_token_with_previous(kind: &str, previous: Option<&str>) -> Result<(), String> {
        write_fence_token_exact(&new_fence_token(kind, previous), false)
    }

    fn bump_fence_token(kind: &str) -> Result<(), String> {
        bump_fence_token_with_previous(kind, None)
    }

    pub(super) fn restore_sign_out_begin_fence() -> Result<(), String> {
        let current = read_fence_token()
            .ok_or_else(|| "browser storage is unavailable".to_string())?;
        if fence_kind(&current) != FenceKind::SignOutBegin {
            return ensure_writable_session_fence();
        }
        let previous = fence_sign_out_begin_previous(&current)
            .ok_or_else(|| "sign-out fence is missing its previous value".to_string())?;
        if fence_token_is_writable(previous) {
            write_fence_token_exact(previous, true)?;
        } else {
            ensure_writable_session_fence()?;
        }
        SIGN_OUT_IN_PROGRESS.with(|pending| pending.set(false));
        Ok(())
    }

    fn remove_storage_key(storage: &web_sys::Storage, key: &str) -> Result<(), String> {
        storage
            .remove_item(key)
            .map_err(|e| format!("could not remove {key}: {e:?}"))
    }

    fn clear_personal_local_storage() -> Result<(), String> {
        let storage = local_storage_checked()?;
        let mut errors = Vec::new();
        let len = storage
            .length()
            .map_err(|e| format!("could not read browser storage: {e:?}"))?;
        for index in (0..len).rev() {
            match storage.key(index) {
                Ok(Some(key)) => {
                    if is_personal_local_storage_key(&key)
                        && let Err(e) = remove_storage_key(&storage, &key)
                    {
                        errors.push(e);
                    }
                }
                Ok(None) => {}
                Err(e) => errors.push(format!("could not read storage key {index}: {e:?}")),
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(clear_error_message(&errors))
        }
    }

    fn clear_return_to_session() -> Result<(), String> {
        let window = web_sys::window().ok_or_else(|| "window is unavailable".to_string())?;
        let storage = window
            .session_storage()
            .map_err(|e| format!("could not read session storage: {e:?}"))?;
        let Some(storage) = storage else {
            return Ok(());
        };
        match storage.get_item(RETURN_TO_SESSION_KEY) {
            Ok(Some(_)) => remove_storage_key(&storage, RETURN_TO_SESSION_KEY),
            Ok(None) => Ok(()),
            Err(e) => Err(format!("could not read session storage: {e:?}")),
        }
    }

    /// Clear every person's personal browser data from this browser.
    pub async fn clear_personal_data() -> Result<(), String> {
        let mut errors = Vec::new();
        if let Err(e) = clear_personal_local_storage() {
            errors.push(e);
        }
        if let Err(e) = clear_return_to_session() {
            errors.push(e);
        }
        if let Err(e) = crate::cache::db::clear_all_cached_data().await {
            errors.push(format!("sync cache: {e}"));
        }
        if let Err(e) = crate::chartml_provider::clear_chart_cache().await {
            errors.push(e);
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(clear_error_message(&errors))
        }
    }

    async fn begin_sign_out_cleanup() -> Result<(), String> {
        let mut errors = Vec::new();
        let previous = read_fence_token();
        if let Err(e) = bump_fence_token_with_previous(
            FENCE_SIGN_OUT_BEGIN_PREFIX,
            Some(previous.as_deref().unwrap_or("")),
        ) {
            errors.push(e);
        }
        if let Some(token) = read_fence_token()
            && fence_kind(&token) == FenceKind::SignOutBegin
        {
            keep_sign_out_alive(token);
        }
        if let Err(e) = clear_personal_data().await {
            errors.push(e);
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(clear_error_message(&errors))
        }
    }

    pub(super) async fn sign_out_prelude_impl() -> bool {
        match send_wrapper::SendWrapper::new(begin_sign_out_cleanup()).await {
            Ok(()) => true,
            Err(error) => {
                tracing::error!(%error, "browser data could not be fully cleared at sign-out");
                false
            }
        }
    }

    pub(super) fn mark_sign_out_done(clear_ok: bool) {
        let kind = if clear_ok {
            FENCE_SIGN_OUT_DONE_PREFIX
        } else {
            FENCE_SIGN_OUT_DONE_FAILED_PREFIX
        };
        if let Err(error) = bump_fence_token(kind) {
            tracing::error!(%error, "could not notify other tabs that sign-out finished");
        }
    }

    /// Whether the stored fence currently allows writes.
    pub fn current_write_fence_is_writable() -> bool {
        read_fence_token().is_some_and(|token| fence_token_is_writable(&token))
    }

    /// Record, for as long as this tab lives and `token` is still the fence,
    /// that the sign-out which wrote it is still running.
    fn keep_sign_out_alive(token: String) {
        wasm_bindgen_futures::spawn_local(async move {
            while read_fence_token().as_deref() == Some(token.as_str()) {
                if let Ok(storage) = local_storage_checked() {
                    let now = (js_sys::Date::now() as u64).to_string();
                    if let Err(error) = storage.set_item(SIGN_OUT_HEARTBEAT_STORAGE_KEY, &now) {
                        tracing::warn!(?error, "could not record that sign-out is still running");
                    }
                }
                gloo_timers::future::TimeoutFuture::new(SIGN_OUT_HEARTBEAT_MS).await;
            }
        });
    }

    /// Milliseconds since the sign-out that wrote `token` last showed life.
    fn sign_out_silent_for(token: &str) -> Option<u64> {
        let started = fence_token_timestamp(token)?;
        let heartbeat = local_storage_checked()
            .ok()
            .and_then(|storage| storage.get_item(SIGN_OUT_HEARTBEAT_STORAGE_KEY).ok().flatten())
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(0);
        Some((js_sys::Date::now() as u64).saturating_sub(started.max(heartbeat)))
    }

    fn sign_out_begin_is_stale(token: &str) -> bool {
        sign_out_silent_for(token).is_none_or(|silent| silent >= SIGN_OUT_BEGIN_STALE_MS)
    }

    fn browser_owner_is_other_than(user_id: &str) -> bool {
        local_storage_checked()
            .ok()
            .and_then(|storage| storage.get_item(ACTIVE_USER_STORAGE_KEY).ok().flatten())
            .is_some_and(|owner| !owner.is_empty() && owner != user_id)
    }

    /// Settle a sign-out whose tab stopped part-way. The server says which way
    /// it went: still signed in restores writes, signed out finishes the job.
    /// Writes stay closed until it answers.
    fn schedule_orphan_sign_out_recovery(token: String) {
        // One per sign-out, however many places notice it.
        if SETTLING.with(|settling| settling.replace(Some(token.clone()))).as_ref() == Some(&token) {
            return;
        }
        wasm_bindgen_futures::spawn_local(async move {
            while read_fence_token().as_deref() == Some(token.as_str()) {
                let silent = sign_out_silent_for(&token).unwrap_or(SIGN_OUT_BEGIN_STALE_MS);
                if silent < SIGN_OUT_BEGIN_STALE_MS {
                    let wait = (SIGN_OUT_BEGIN_STALE_MS - silent) as u32 + 50;
                    gloo_timers::future::TimeoutFuture::new(wait).await;
                    continue;
                }
                let answer = crate::server_fns::sidebar::get_sidebar_user().await;
                if read_fence_token().as_deref() != Some(token.as_str()) {
                    return;
                }
                match answer {
                    Ok(user) => {
                        // Someone else signed in since: the old tabs stay closed
                        // and leave, instead of getting their writes back.
                        let recovered = if browser_owner_is_other_than(&user.user_id) {
                            bump_fence_token(FENCE_SIGN_IN_PREFIX)
                        } else {
                            restore_sign_out_begin_fence()
                        };
                        if let Err(error) = recovered {
                            tracing::error!(%error, "could not recover an interrupted sign-out fence");
                        }
                        return;
                    }
                    Err(error)
                        if crate::utils::auth_refresh::is_auth_error(&error.to_string()) =>
                    {
                        if crate::utils::auth_refresh::try_refresh().await {
                            gloo_timers::future::TimeoutFuture::new(SIGN_OUT_RECOVERY_RETRY_MS).await;
                            continue;
                        }
                        let cleared = clear_personal_data().await;
                        if let Err(error) = &cleared {
                            tracing::error!(%error, "could not finish an interrupted sign-out");
                        }
                        mark_sign_out_done(cleared.is_ok());
                        // A public page (a recovery or sign-up link) stays put.
                        if SIGNED_IN_SHELLS.with(Cell::get) > 0 {
                            navigate_to_login(if cleared.is_ok() {
                                "/login"
                            } else {
                                "/login?clear_failed=1"
                            });
                        }
                        return;
                    }
                    Err(error) => {
                        tracing::warn!(%error, "could not check an interrupted sign-out");
                        gloo_timers::future::TimeoutFuture::new(SIGN_OUT_RECOVERY_RETRY_MS).await;
                    }
                }
            }
        });
    }

    async fn ensure_personal_write_fence() -> Result<(), String> {
        loop {
            let token = read_fence_token()
                .ok_or_else(|| "browser storage is unavailable".to_string())?;
            if fence_kind(&token) == FenceKind::SignOutBegin
                && !sign_out_begin_is_stale(&token)
            {
                gloo_timers::future::TimeoutFuture::new(500).await;
                continue;
            }
            return ensure_writable_session_fence();
        }
    }

    /// Ensure the stored fence allows writes for a signed-in session.
    pub fn ensure_writable_session_fence() -> Result<(), String> {
        let token = read_fence_token()
            .ok_or_else(|| "browser storage is unavailable".to_string())?;
        if fence_token_is_writable(&token) {
            Ok(())
        } else {
            bump_fence_token(FENCE_SIGN_IN_PREFIX)
        }
    }

    /// Keep browser entries for the signed-in person and workspace scope.
    /// Entries of the same person in other workspaces are kept. Personal mode
    /// keeps its existing legacy SQL editor keys.
    pub async fn clear_other_people_data(scope: &BrowserScope) -> Result<(), String> {
        let current_fence = read_fence_token();
        // A sign-out that has not settled is left to `schedule_orphan_sign_out_recovery`,
        // which asks the server before anything is written again.
        if let Some(token) = current_fence.as_deref()
            && fence_kind(token) == FenceKind::SignOutBegin
        {
            return Ok(());
        }
        let mut errors = Vec::new();
        let current_user = scope.identity.user_id.as_str();
        match local_storage_checked() {
            Ok(storage) => {
                let owner = match storage.get_item(ACTIVE_USER_STORAGE_KEY) {
                    Ok(owner) => owner,
                    Err(e) => {
                        errors.push(format!("could not read active browser owner: {e:?}"));
                        None
                    }
                };
                let owner_changed = owner
                    .as_deref()
                    .is_some_and(|owner| !owner.is_empty() && owner != current_user);
                let needs_fresh_fence = owner_changed
                    || current_fence
                        .as_deref()
                        .is_some_and(|token| !fence_token_is_writable(token));
                if needs_fresh_fence
                    && let Err(e) = bump_fence_token(FENCE_SIGN_IN_PREFIX)
                {
                    errors.push(e);
                }
                let len = match storage.length() {
                    Ok(len) => len,
                    Err(e) => {
                        errors.push(format!("could not read browser storage: {e:?}"));
                        0
                    }
                };
                for index in (0..len).rev() {
                    match storage.key(index) {
                        Ok(Some(key)) => {
                            let legacy_personal_key = scope.personal_mode
                                && (key == SQL_EDITOR_STORAGE_KEY
                                    || key == SQL_DATASOURCE_STORAGE_KEY);
                            if is_personal_local_storage_key(&key)
                                && !legacy_personal_key
                                && browser_data_key_user(&key) != Some(current_user)
                                && let Err(e) = remove_storage_key(&storage, &key)
                            {
                                errors.push(e);
                            }
                        }
                        Ok(None) => {}
                        Err(e) => {
                            errors.push(format!("could not read storage key {index}: {e:?}"));
                        }
                    }
                }
                if let Err(e) = storage.set_item(ACTIVE_USER_STORAGE_KEY, current_user) {
                    errors.push(format!("could not record active browser owner: {e:?}"));
                }
            }
            Err(e) => errors.push(e),
        }
        let cleanup_fence = current_write_fence();
        if cleanup_fence.allows() {
            if let Err(e) =
                crate::cache::db::delete_other_users_data(current_user, &cleanup_fence).await
            {
                errors.push(format!("sync cache: {e}"));
            }
            if let Err(e) = crate::chartml_provider::clear_chart_cache_for_other_users(
                current_user,
                &cleanup_fence,
            )
            .await
            {
                errors.push(e);
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(clear_error_message(&errors))
        }
    }

    /// Prepare the fence and browser data for a signed-in person. Waits while
    /// another tab is actively signing out, and recovers a stale sign-out
    /// fence left by a closed tab.
    pub async fn prepare_signed_in_browser_session(
        user_id: String,
        workspace_id: Option<String>,
        personal_mode: bool,
    ) -> Result<SignedInSessionPreparation, String> {
        let scope = BrowserScope::new(user_id, workspace_id.as_deref(), personal_mode);
        if personal_mode {
            ensure_personal_write_fence().await?;
        }
        clear_other_people_data(&scope).await?;
        if current_write_fence_is_writable() {
            return Ok(SignedInSessionPreparation::Ready);
        }
        loop {
            gloo_timers::future::TimeoutFuture::new(500).await;
            let Some(token) = read_fence_token() else {
                return Err("browser storage is unavailable".to_string());
            };
            match fence_kind(&token) {
                FenceKind::SignOutDone => {
                    navigate_to_login("/login");
                    return Ok(SignedInSessionPreparation::SignOutCompleted);
                }
                FenceKind::SignOutDoneFailed => {
                    navigate_to_login("/login?clear_failed=1");
                    return Ok(SignedInSessionPreparation::SignOutCompleted);
                }
                FenceKind::SignOutBegin => schedule_orphan_sign_out_recovery(token.clone()),
                FenceKind::SignIn | FenceKind::Other => {
                    if fence_token_is_writable(&token) {
                        clear_other_people_data(&scope).await?;
                        if current_write_fence_is_writable() {
                            return Ok(SignedInSessionPreparation::Ready);
                        }
                    }
                }
            }
        }
    }

    /// Count a signed-in page frame as shown until its owner is disposed.
    /// A count, because the next page's frame can appear before this one goes.
    pub fn track_signed_in_shell() {
        SIGNED_IN_SHELLS.with(|shells| shells.set(shells.get() + 1));
        leptos::prelude::on_cleanup(|| {
            SIGNED_IN_SHELLS.with(|shells| shells.set(shells.get().saturating_sub(1)));
        });
    }

    /// Watch for another tab's fence change and leave the signed-in page.
    pub fn install_storage_sign_out_listener() {
        let Some(window) = web_sys::window() else {
            return;
        };
        let already_installed = STORAGE_LISTENER.with(|slot| slot.borrow().is_some());
        if already_installed {
            return;
        }
        let initial = read_fence_token();
        if let Some(token) = initial.as_deref()
            && fence_kind(token) == FenceKind::SignOutBegin
        {
            SIGN_OUT_IN_PROGRESS.with(|pending| pending.set(true));
            schedule_orphan_sign_out_recovery(token.to_string());
        }
        SEEN_FENCE.with(|seen| *seen.borrow_mut() = initial);
        let callback = wasm_bindgen::closure::Closure::<dyn Fn()>::new(move || {
            let current = match read_fence_token() {
                Some(current) => current,
                None => return,
            };
            let kind = SEEN_FENCE.with(|seen| {
                let mut seen = seen.borrow_mut();
                if seen.as_deref() == Some(current.as_str()) {
                    return None;
                }
                *seen = Some(current.clone());
                Some(fence_kind(&current))
            });
            match kind {
                Some(FenceKind::SignOutBegin) => {
                    SIGN_OUT_IN_PROGRESS.with(|pending| pending.set(true));
                    schedule_orphan_sign_out_recovery(current);
                }
                Some(FenceKind::SignOutDone) => {
                    SIGN_OUT_IN_PROGRESS.with(|pending| pending.set(false));
                    navigate_to_login("/login");
                }
                Some(FenceKind::SignOutDoneFailed) => {
                    SIGN_OUT_IN_PROGRESS.with(|pending| pending.set(false));
                    navigate_to_login("/login?clear_failed=1");
                }
                Some(FenceKind::SignIn) => {
                    let restored = read_fence_restore_marker().as_deref()
                        == Some(current.as_str());
                    SIGN_OUT_IN_PROGRESS.with(|pending| pending.set(false));
                    if !restored {
                        navigate_to_login("/login");
                    }
                }
                Some(FenceKind::Other) => {
                    SIGN_OUT_IN_PROGRESS.with(|pending| pending.set(false));
                }
                None => {}
            }
        });
        let _ =
            window.add_event_listener_with_callback("storage", callback.as_ref().unchecked_ref());
        STORAGE_LISTENER.with(|slot| *slot.borrow_mut() = Some(callback));
    }

    fn navigate_to_login(destination: &str) {
        let Some(window) = web_sys::window() else {
            return;
        };
        let location = window.location();
        let path = location.pathname().unwrap_or_default();
        let search = location.search().unwrap_or_default();
        let already_there = if destination == "/login" {
            path == "/login" && search != "?clear_failed=1"
        } else {
            path == "/login" && search == "?clear_failed=1"
        };
        if !already_there {
            let _ = location.set_href(destination);
        }
    }
}

/// Clear browser data and fence writes before the server session is revoked.
pub async fn sign_out_prelude() -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        browser::sign_out_prelude_impl().await
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        true
    }
}

/// Notify other tabs that sign-out has finished and return the sign-in path.
pub fn sign_out_destination(clear_ok: bool) -> &'static str {
    #[cfg(target_arch = "wasm32")]
    {
        browser::clear_persisted_browser_warning();
        browser::mark_sign_out_done(clear_ok);
    }
    if clear_ok {
        "/login"
    } else {
        "/login?clear_failed=1"
    }
}

/// Clear browser data, revoke the server session, then notify other tabs and
/// return the sign-in path.
pub async fn sign_out_and_revoke<F>(revoke: F) -> &'static str
where
    F: std::future::Future<Output = ()>,
{
    #[cfg(target_arch = "wasm32")]
    let clear_ok =
        send_wrapper::SendWrapper::new(sign_out_prelude()).await;
    #[cfg(not(target_arch = "wasm32"))]
    let clear_ok = true;
    revoke.await;
    #[cfg(target_arch = "wasm32")]
    crate::utils::push::forget_before_sign_out().await;
    sign_out_destination(clear_ok)
}

/// Clear browser data, then revoke a server session that can fail. On failure
/// the fence is made writable again so the still-signed-in page stays usable.
pub async fn sign_out_and_revoke_checked<F, E>(
    revoke: F,
) -> Result<&'static str, (E, bool)>
where
    F: std::future::Future<Output = Result<(), E>>,
{
    #[cfg(target_arch = "wasm32")]
    let clear_ok =
        send_wrapper::SendWrapper::new(sign_out_prelude()).await;
    #[cfg(not(target_arch = "wasm32"))]
    let clear_ok = true;
    match revoke.await {
        Ok(()) => {
            #[cfg(target_arch = "wasm32")]
            crate::utils::push::forget_before_sign_out().await;
            Ok(sign_out_destination(clear_ok))
        }
        Err(error) => {
            #[cfg(target_arch = "wasm32")]
            if let Err(fence_error) = browser::restore_sign_out_begin_fence() {
                tracing::error!(%fence_error, "could not restore the previous browser fence");
            }
            Err((error, clear_ok))
        }
    }
}

#[cfg(target_arch = "wasm32")]
pub use browser::{
    clear_other_people_data, current_write_fence, install_storage_sign_out_listener,
    prepare_signed_in_browser_session,
    track_signed_in_shell,
};

/// Keep browser entries for the signed-in person across signed-in routes.
/// Returns `true` when navigation may proceed, or `false` when a concurrent
/// sign-out completed and the tab is returning to sign-in.
#[cfg(target_arch = "wasm32")]
pub async fn cleanup_browser_data_for_signed_in_user(
    user_id: String,
    workspace_id: Option<String>,
    personal_mode: bool,
    browser_warning: Option<BrowserDataWarning>,
) -> bool {
    match browser::prepare_signed_in_browser_session(user_id, workspace_id, personal_mode).await {
        Ok(SignedInSessionPreparation::Ready) => {
            clear_browser_data_warning(browser_warning);
            true
        }
        Ok(SignedInSessionPreparation::SignOutCompleted) => false,
        Err(error) => {
            tracing::error!(%error, "browser data cleanup after sign-in failed");
            set_browser_data_warning(browser_warning, SIGN_IN_CLEANUP_FAILED_MESSAGE);
            true
        }
    }
}

/// Fetch the signed-in person and keep browser entries for them. A transient
/// identity lookup error is retried, and still failing it reports a warning.
#[cfg(target_arch = "wasm32")]
pub async fn cleanup_browser_data_after_sign_in(browser_warning: Option<BrowserDataWarning>) -> bool {
    let mut last_error = None;
    for attempt in 0..3 {
        match crate::server_fns::sidebar::get_sidebar_user().await {
            Ok(user) => {
                return cleanup_browser_data_for_signed_in_user(
                    user.user_id,
                    user.workspace_id,
                    user.is_personal_mode,
                    browser_warning,
                )
                .await;
            }
            Err(error) => {
                last_error = Some(error);
                if attempt < 2 {
                    gloo_timers::future::TimeoutFuture::new(200).await;
                }
            }
        }
    }
    if let Some(error) = last_error {
        tracing::error!(%error, "could not load the signed-in person for browser data cleanup");
    }
    set_browser_data_warning(
        browser_warning,
        SIGN_IN_CLEANUP_FAILED_MESSAGE,
    );
    true
}

/// Best-effort cleanup on standalone routes that may not be authenticated.
#[cfg(target_arch = "wasm32")]
pub async fn cleanup_browser_data_on_standalone_route(
    browser_warning: Option<BrowserDataWarning>,
) {
    let Ok(user) = crate::server_fns::sidebar::get_sidebar_user().await else {
        return;
    };
    let _ = cleanup_browser_data_for_signed_in_user(
        user.user_id,
        user.workspace_id,
        user.is_personal_mode,
        browser_warning,
    )
    .await;
}

/// Set the browser-data warning and carry it across a hard navigation.
pub fn set_browser_data_warning(
    browser_warning: Option<BrowserDataWarning>,
    message: &str,
) {
    if let Some(warning) = browser_warning {
        warning.0.try_set(Some(message.to_string()));
    }
    #[cfg(target_arch = "wasm32")]
    browser::persist_browser_warning(message);
}

/// Clear the browser-data warning from both the signal and this tab's storage.
pub fn clear_browser_data_warning(browser_warning: Option<BrowserDataWarning>) {
    if let Some(warning) = browser_warning {
        warning.0.try_set(None);
    }
    #[cfg(target_arch = "wasm32")]
    browser::clear_persisted_browser_warning();
}

/// Take a warning persisted before a hard navigation, if any.
#[cfg(target_arch = "wasm32")]
pub fn take_persisted_browser_warning() -> Option<String> {
    browser::take_persisted_browser_warning()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope(personal: bool) -> BrowserScope {
        BrowserScope::new("user-a", Some("ws-1"), personal)
    }

    #[test]
    fn sql_keys_are_per_person_and_workspace() {
        let first = BrowserScope::new("user-a", Some("ws-1"), false);
        let other_person = BrowserScope::new("user-b", Some("ws-1"), false);
        let other_workspace = BrowserScope::new("user-a", Some("ws-2"), false);
        assert_ne!(first.sql_editor_state_key(), other_person.sql_editor_state_key());
        assert_ne!(first.sql_editor_state_key(), other_workspace.sql_editor_state_key());
        assert_ne!(
            first.sql_editor_datasource_key(),
            other_person.sql_editor_datasource_key()
        );
        assert_eq!(
            first.sql_editor_state_key(),
            "kyomi:sql-editor:state:ws-1|user-a"
        );
    }

    #[test]
    fn a_person_without_a_workspace_has_no_browser_scope() {
        assert_eq!(browser_scope("user-a", None, false), None);
        assert_eq!(browser_scope("user-a", Some(""), false), None);
        assert_eq!(
            browser_scope("user-a", Some("ws-1"), false),
            Some(BrowserScope::new("user-a", Some("ws-1"), false))
        );
    }

    #[test]
    fn desktop_uses_the_existing_sql_keys() {
        let desktop = scope(true);
        assert_eq!(desktop.sql_editor_state_key(), SQL_EDITOR_STORAGE_KEY);
        assert_eq!(desktop.sql_editor_datasource_key(), SQL_DATASOURCE_STORAGE_KEY);
    }

    #[test]
    fn personal_storage_keys_are_classified() {
        assert!(is_personal_local_storage_key(SQL_EDITOR_STORAGE_KEY));
        assert!(is_personal_local_storage_key(SQL_DATASOURCE_STORAGE_KEY));
        // Who last signed in is kept, so the next person's sign-in can tell.
        assert!(!is_personal_local_storage_key(ACTIVE_USER_STORAGE_KEY));
        assert!(is_personal_local_storage_key(
            "kyomi:sql-editor:state:ws-1|user-a"
        ));
        assert!(!is_personal_local_storage_key("kyomi-theme"));
        assert!(!is_personal_local_storage_key("sidebar_collapsed"));
        assert!(!is_personal_local_storage_key("kyomi_dashboards_sort"));
        assert!(!is_personal_local_storage_key("kyomi_knowledge_sort"));
        assert!(!is_personal_local_storage_key("kyomi:log_level"));
        assert!(!is_personal_local_storage_key(WRITE_FENCE_STORAGE_KEY));
    }

    #[test]
    fn key_owner_is_the_person_after_the_scope_separator() {
        assert_eq!(
            browser_data_key_user("kyomi:sql-editor:state:ws-1|user-a"),
            Some("user-a")
        );
        assert_eq!(
            browser_data_key_user("kyomi:sql-editor:datasource:ws-2|user-a"),
            Some("user-a")
        );
        assert_eq!(browser_data_key_user(SQL_EDITOR_STORAGE_KEY), None);
        assert_eq!(browser_data_key_user(ACTIVE_USER_STORAGE_KEY), None);
    }

    #[test]
    fn sync_keys_include_person_workspace_and_entity() {
        let identity = SignedInIdentity::new("user-a", Some("ws-1"));
        let key = sync_entity_key(&identity, "chat_session", "ses-1");
        assert_eq!(key, "user-a\0chat_session\0ws-1\0ses-1");
        let (lower, upper) = sync_entity_range(&identity, "chat_session");
        assert!(key >= lower && key < upper);
        let other_user = sync_entity_key(
            &SignedInIdentity::new("user-b", Some("ws-1")),
            "chat_session",
            "ses-1",
        );
        assert!(!(other_user >= lower && other_user < upper));
        let other_workspace = sync_entity_key(
            &SignedInIdentity::new("user-a", Some("ws-10")),
            "chat_session",
            "ses-1",
        );
        assert!(!(other_workspace >= lower && other_workspace < upper));
        assert_eq!(sync_cursor_key(&identity), "user-a\0ws-1");
    }

    #[test]
    fn sign_out_fence_values_are_not_writable() {
        assert!(fence_token_is_writable(""));
        assert!(fence_token_is_writable("other"));
        assert!(fence_token_is_writable("signin:1"));
        assert!(!fence_token_is_writable("signout-begin:1"));
        assert!(!fence_token_is_writable("signout-done:1"));
        assert!(!fence_token_is_writable("signout-done-failed:1"));
    }

    #[test]
    fn fence_token_timestamp_reads_the_minted_time() {
        assert_eq!(fence_token_timestamp("signout-begin:1700000000000-42"), Some(1700000000000));
        assert_eq!(fence_token_timestamp("other"), None);
        assert_eq!(fence_token_timestamp("signin:not-a-time-1"), None);
    }

    #[test]
    fn sign_out_begin_keeps_the_writable_fence_it_replaced() {
        let token = "signout-begin:1700000000000-42~signin:1600000000000-7";
        assert_eq!(
            fence_sign_out_begin_previous(token),
            Some("signin:1600000000000-7")
        );
        assert_eq!(fence_sign_out_begin_previous("signin:1600000000000-7"), None);
        assert_eq!(
            fence_sign_out_begin_previous("signout-begin:1700000000000-42~"),
            Some("")
        );
    }

    #[test]
    fn write_fence_matches_current_token() {
        let fence = WriteFence {
            token: "token-1".to_string(),
        };
        assert!(fence.matches("token-1"));
        assert!(!fence.matches("token-2"));
    }

    #[test]
    fn scoped_storage_keeps_its_key_and_fence() {
        let fence = WriteFence {
            token: "token-1".to_string(),
        };
        let storage = ScopedLocalStorage::new("key".to_string(), fence);
        assert_eq!(storage.key(), "key");
        assert!(storage.fence().matches("token-1"));
    }
}
