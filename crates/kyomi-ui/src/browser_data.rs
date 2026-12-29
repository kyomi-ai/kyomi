// SPDX-License-Identifier: AGPL-3.0-or-later

//! Browser data kept per person and workspace.
//!
//! Personal browser data is keyed by the signed-in person and workspace, and
//! cleared from the browser at sign-out.

use leptos::prelude::*;

/// Storage key used by the desktop (personal-mode) SQL editor.
pub const SQL_EDITOR_STORAGE_KEY: &str = "sql-editor-storage";

/// Storage key used by the desktop (personal-mode) last selected datasource.
pub const SQL_DATASOURCE_STORAGE_KEY: &str = "kyomi:sqlEditor:lastDatasourceSlug";

/// Prefix for the per-person SQL editor storage keys.
pub const PERSONAL_SQL_KEY_PREFIX: &str = "kyomi:sql-editor:";

/// Local-storage key holding the opaque value that fences writes after
/// sign-out. It holds no personal data.
pub const WRITE_FENCE_STORAGE_KEY: &str = "kyomi:data:fence";

/// Session-storage key remembering the page to return to after an external
/// sign-in.
pub const RETURN_TO_SESSION_KEY: &str = "kyomi.return_to";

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
    pub fn new(
        user_id: impl Into<String>,
        workspace_id: Option<&str>,
        personal_mode: bool,
    ) -> Self {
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

/// The write fence captured when the authenticated shell mounted.
#[derive(Clone)]
pub struct CurrentWriteFence(pub WriteFence);

pub fn sql_editor_state_key(identity: &SignedInIdentity, personal_mode: bool) -> String {
    if personal_mode {
        SQL_EDITOR_STORAGE_KEY.to_string()
    } else {
        format!(
            "{PERSONAL_SQL_KEY_PREFIX}state:{}",
            identity.storage_scope()
        )
    }
}

pub fn sql_editor_datasource_key(identity: &SignedInIdentity, personal_mode: bool) -> String {
    if personal_mode {
        SQL_DATASOURCE_STORAGE_KEY.to_string()
    } else {
        format!(
            "{PERSONAL_SQL_KEY_PREFIX}datasource:{}",
            identity.storage_scope()
        )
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
pub fn sync_entity_key(identity: &SignedInIdentity, entity_type: &str, entity_id: &str) -> String {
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

/// Whether a write captured with `captured_fence` is still allowed.
pub fn fence_allows(captured_fence: &str, current_fence: &str) -> bool {
    captured_fence == current_fence
}

/// Error returned by the sign-out cleanup when part of the browser data could
/// not be removed.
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
        static CLEANUP_STARTED: Cell<bool> = const { Cell::new(false) };
    }

    fn local_storage() -> Option<web_sys::Storage> {
        web_sys::window()?.local_storage().ok().flatten()
    }

    fn session_storage() -> Option<web_sys::Storage> {
        web_sys::window()?.session_storage().ok().flatten()
    }

    fn read_fence_token() -> String {
        local_storage()
            .and_then(|storage| storage.get_item(WRITE_FENCE_STORAGE_KEY).ok().flatten())
            .unwrap_or_default()
    }

    impl WriteFence {
        /// Whether the browser's fence value is still the captured one.
        pub fn allows(&self) -> bool {
            fence_allows(&self.token, &read_fence_token())
        }
    }

    /// Capture the current fence value for a write.
    pub fn current_write_fence() -> WriteFence {
        WriteFence {
            token: read_fence_token(),
        }
    }

    fn new_fence_token() -> String {
        let now = js_sys::Date::now() as u64;
        let random = (js_sys::Math::random() * 1_000_000_000_000.0) as u64;
        format!("{now}-{random}")
    }

    fn bump_fence_token() -> Result<(), String> {
        let storage =
            local_storage().ok_or_else(|| "browser storage is unavailable".to_string())?;
        storage
            .set_item(WRITE_FENCE_STORAGE_KEY, &new_fence_token())
            .map_err(|e| format!("could not update the write fence: {e:?}"))
    }

    fn remove_local_storage_key(storage: &web_sys::Storage, key: &str) -> Result<(), String> {
        storage
            .remove_item(key)
            .map_err(|e| format!("could not remove {key}: {e:?}"))
    }

    fn clear_personal_local_storage() -> Result<(), String> {
        let Some(storage) = local_storage() else {
            return Ok(());
        };
        let mut errors = Vec::new();
        let len = match storage.length() {
            Ok(len) => len,
            Err(e) => return Err(format!("could not read browser storage: {e:?}")),
        };
        for index in (0..len).rev() {
            match storage.key(index) {
                Ok(Some(key)) => {
                    if is_personal_local_storage_key(&key)
                        && let Err(e) = remove_local_storage_key(&storage, &key)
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
        let Some(storage) = session_storage() else {
            return Ok(());
        };
        match storage.get_item(RETURN_TO_SESSION_KEY) {
            Ok(Some(_)) => remove_local_storage_key(&storage, RETURN_TO_SESSION_KEY),
            Ok(None) => Ok(()),
            Err(e) => Err(format!("could not read session storage: {e:?}")),
        }
    }

    async fn clear_chartml_cache() -> Result<(), String> {
        use indexed_db_futures::{Build, database::Database, transaction::TransactionMode};

        let db = Database::open(crate::chartml_provider::KYOMI_CHARTML_CACHE_DB)
            .await
            .map_err(|e| format!("could not open chart cache: {e}"))?;
        let has_entries = db
            .object_store_names()
            .any(|name| name.as_str() == "entries");
        if !has_entries {
            let name = db.name();
            db.close();
            Database::delete_by_name(&name)
                .map_err(|e| format!("could not remove empty chart cache: {e}"))?
                .await
                .map_err(|e| format!("could not remove empty chart cache: {e}"))?;
            return Ok(());
        }
        let tx = db
            .transaction("entries")
            .with_mode(TransactionMode::Readwrite)
            .build()
            .map_err(|e| format!("could not open chart cache transaction: {e}"))?;
        let store = tx
            .object_store("entries")
            .map_err(|e| format!("could not open chart cache store: {e}"))?;
        store
            .clear()
            .map_err(|e| format!("could not clear chart cache: {e:?}"))?;
        tx.commit()
            .await
            .map_err(|e| format!("could not commit chart cache clear: {e}"))?;
        db.close();
        Ok(())
    }

    async fn clear_other_users_chartml_cache(current_user: &str) -> Result<(), String> {
        use indexed_db_futures::{
            Build, BuildPrimitive, KeyRange, database::Database, prelude::QuerySource,
            transaction::TransactionMode,
        };

        let db = Database::open(crate::chartml_provider::KYOMI_CHARTML_CACHE_DB)
            .await
            .map_err(|e| format!("could not open chart cache: {e}"))?;
        let has_entries = db
            .object_store_names()
            .any(|name| name.as_str() == "entries");
        if !has_entries {
            let name = db.name();
            db.close();
            Database::delete_by_name(&name)
                .map_err(|e| format!("could not remove empty chart cache: {e}"))?
                .await
                .map_err(|e| format!("could not remove empty chart cache: {e}"))?;
            return Ok(());
        }

        let keys: Vec<String> = {
            let tx = db
                .transaction("entries")
                .with_mode(TransactionMode::Readonly)
                .build()
                .map_err(|e| format!("could not open chart cache transaction: {e}"))?;
            let store = tx
                .object_store("entries")
                .map_err(|e| format!("could not open chart cache store: {e}"))?;
            let iter = store
                .get_all_keys::<String>()
                .primitive()
                .map_err(|e| format!("could not read chart cache keys: {e}"))?
                .await
                .map_err(|e| format!("could not read chart cache keys: {e}"))?;
            iter.filter_map(|key| key.ok())
                .filter(|key| chart_key_owner_user(key) != Some(current_user))
                .collect()
        };
        if keys.is_empty() {
            db.close();
            return Ok(());
        }
        let tx = db
            .transaction("entries")
            .with_mode(TransactionMode::Readwrite)
            .build()
            .map_err(|e| format!("could not open chart cache transaction: {e}"))?;
        let store = tx
            .object_store("entries")
            .map_err(|e| format!("could not open chart cache store: {e}"))?;
        let mut requests = Vec::with_capacity(keys.len());
        for key in keys {
            requests.push(
                store
                    .delete::<String, KeyRange<String>>(KeyRange::Only(key))
                    .primitive()
                    .map_err(|e| format!("could not remove chart cache entry: {e}"))?,
            );
        }
        for request in requests {
            request
                .await
                .map_err(|e| format!("could not remove chart cache entry: {e}"))?;
        }
        tx.commit()
            .await
            .map_err(|e| format!("could not commit chart cache cleanup: {e}"))?;
        db.close();
        Ok(())
    }

    fn chart_key_owner_user(key: &str) -> Option<&str> {
        let (namespace, _) = key.split_once(':')?;
        let (_workspace, user) = namespace.rsplit_once('|')?;
        Some(user)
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
        if let Err(e) = clear_chartml_cache().await {
            errors.push(e);
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(clear_error_message(&errors))
        }
    }

    /// Update the fence and clear personal browser data before sign-out.
    pub async fn prepare_sign_out() -> Result<(), String> {
        let mut errors = Vec::new();
        if let Err(e) = bump_fence_token() {
            errors.push(e);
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

    /// Keep browser entries for the signed-in person and workspace scope.
    /// Entries of the same person in other workspaces are kept.
    pub async fn clear_other_people_data(scope: &BrowserScope) -> Result<(), String> {
        if scope.personal_mode {
            return Ok(());
        }
        let mut errors = Vec::new();
        if let Some(storage) = local_storage() {
            let len = match storage.length() {
                Ok(len) => len,
                Err(e) => {
                    return Err(format!("could not read browser storage: {e:?}"));
                }
            };
            for index in (0..len).rev() {
                match storage.key(index) {
                    Ok(Some(key)) => {
                        if is_personal_local_storage_key(&key)
                            && browser_data_key_user(&key) != Some(scope.identity.user_id.as_str())
                            && let Err(e) = remove_local_storage_key(&storage, &key)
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
        }
        if let Err(e) = crate::cache::db::delete_other_users_data(&scope.identity.user_id).await {
            errors.push(format!("sync cache: {e}"));
        }
        if let Err(e) = clear_other_users_chartml_cache(&scope.identity.user_id).await {
            errors.push(e);
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(clear_error_message(&errors))
        }
    }

    fn remove_legacy_sql_keys() -> Result<(), String> {
        let Some(storage) = local_storage() else {
            return Ok(());
        };
        let mut errors = Vec::new();
        for key in [SQL_EDITOR_STORAGE_KEY, SQL_DATASOURCE_STORAGE_KEY] {
            match storage.get_item(key) {
                Ok(Some(_)) => {
                    if let Err(e) = remove_local_storage_key(&storage, key) {
                        errors.push(e);
                    }
                }
                Ok(None) => {}
                Err(e) => errors.push(format!("could not read {key}: {e:?}")),
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(clear_error_message(&errors))
        }
    }

    async fn fetch_system_mode() -> Option<String> {
        use wasm_bindgen_futures::JsFuture;

        let window = web_sys::window()?;
        let response = JsFuture::from(window.fetch_with_str("/api/v1/system/config"))
            .await
            .ok()?;
        let response: web_sys::Response = response.dyn_into().ok()?;
        if !response.ok() {
            return None;
        }
        let text_promise = response.text().ok()?;
        let text = JsFuture::from(text_promise).await.ok()?;
        let text = text.as_string()?;
        let json: serde_json::Value = serde_json::from_str(&text).ok()?;
        json.get("mode")?.as_str().map(str::to_string)
    }

    /// Remove legacy shared stores on non-personal deployments and bring the
    /// sync database to its current format.
    pub fn spawn_legacy_store_cleanup() {
        let already_started = CLEANUP_STARTED.with(|started| started.replace(true));
        if already_started {
            return;
        }
        wasm_bindgen_futures::spawn_local(async {
            match fetch_system_mode().await {
                Some(mode) if mode != "personal" => {
                    if let Err(error) = remove_legacy_sql_keys() {
                        tracing::warn!(%error, "could not remove legacy SQL editor storage");
                    }
                }
                Some(_) => {}
                None => {
                    tracing::warn!(
                        "could not determine deployment mode for legacy storage cleanup"
                    );
                }
            }
            if let Err(error) = crate::cache::db::purge_legacy_cache().await {
                tracing::warn!(%error, "could not purge legacy sync cache");
            }
        });
    }

    /// Watch for another tab's sign-out and clear this tab's browser data.
    pub fn install_storage_sign_out_listener() {
        let Some(window) = web_sys::window() else {
            return;
        };
        let already_installed = STORAGE_LISTENER.with(|slot| slot.borrow().is_some());
        if already_installed {
            return;
        }
        SEEN_FENCE.with(|seen| *seen.borrow_mut() = Some(read_fence_token()));
        let callback = wasm_bindgen::closure::Closure::<dyn Fn()>::new(move || {
            let current = read_fence_token();
            let changed = SEEN_FENCE.with(|seen| {
                let mut seen = seen.borrow_mut();
                let changed = seen.as_deref() != Some(current.as_str());
                *seen = Some(current);
                changed
            });
            if !changed {
                return;
            }
            wasm_bindgen_futures::spawn_local(async move {
                let result = clear_personal_data().await;
                if let Err(error) = &result {
                    tracing::error!(%error, "browser data cleanup after sign-out failed");
                }
                if let Some(window) = web_sys::window() {
                    let path = window.location().pathname().unwrap_or_default();
                    let search = window.location().search().unwrap_or_default();
                    let destination = if result.is_ok() {
                        (path != "/login").then_some("/login")
                    } else {
                        (!search.contains("clear_failed=1")).then_some("/login?clear_failed=1")
                    };
                    if let Some(destination) = destination {
                        let _ = window.location().set_href(destination);
                    }
                }
            });
        });
        let _ =
            window.add_event_listener_with_callback("storage", callback.as_ref().unchecked_ref());
        STORAGE_LISTENER.with(|slot| *slot.borrow_mut() = Some(callback));
    }
}

#[cfg(target_arch = "wasm32")]
pub use browser::{
    clear_other_people_data, clear_personal_data, current_write_fence,
    install_storage_sign_out_listener, prepare_sign_out, spawn_legacy_store_cleanup,
};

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
        assert_ne!(
            first.sql_editor_state_key(),
            other_person.sql_editor_state_key()
        );
        assert_ne!(
            first.sql_editor_state_key(),
            other_workspace.sql_editor_state_key()
        );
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
    fn desktop_uses_the_existing_sql_keys() {
        let desktop = scope(true);
        assert_eq!(desktop.sql_editor_state_key(), SQL_EDITOR_STORAGE_KEY);
        assert_eq!(
            desktop.sql_editor_datasource_key(),
            SQL_DATASOURCE_STORAGE_KEY
        );
    }

    #[test]
    fn personal_storage_keys_are_classified() {
        assert!(is_personal_local_storage_key(SQL_EDITOR_STORAGE_KEY));
        assert!(is_personal_local_storage_key(SQL_DATASOURCE_STORAGE_KEY));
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
        assert_eq!(
            browser_data_key_user(&format!("{WRITE_FENCE_STORAGE_KEY}")),
            None
        );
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
    fn fence_allows_only_the_same_value() {
        assert!(fence_allows("token-1", "token-1"));
        assert!(!fence_allows("token-1", "token-2"));
    }
}
