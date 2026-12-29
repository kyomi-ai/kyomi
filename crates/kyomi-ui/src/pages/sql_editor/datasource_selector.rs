// SPDX-License-Identifier: AGPL-3.0-or-later

//! Datasource selector dropdown for the SQL Editor header.
//!
//! Mirrors `apps/frontend/src/components/DatasourceSelector.jsx`.
//!
//! - Lists all active, accessible datasources from `list_datasources()`
//! - Shows datasource name + type
//! - Persists selected datasource slug to localStorage
//! - Empty state is handled at the page level (`mod.rs` banner); this
//!   component simply renders nothing when no datasources are accessible.

use leptos::prelude::*;
#[cfg(target_arch = "wasm32")]
use crate::browser_data::{
    CurrentIdentity, CurrentWriteFence, ScopedLocalStorage, ScopedWrite,
};
use crate::components::{Select, Spinner};
use crate::query_cache::use_query;
use crate::server_fns::datasources::{list_datasources, DatasourceInfo};

/// Reactive state for the currently selected datasource.
///
/// Provided as a Leptos context at the SQL Editor page level so that
/// the execution handler, sidebar, and other components can all read
/// the current datasource without prop-drilling.
#[derive(Clone, Copy)]
pub struct DatasourceSelection {
    /// The slug of the currently selected datasource, or `None`.
    pub slug: RwSignal<Option<String>>,
    /// The type of the currently selected datasource (e.g. "bigquery").
    pub datasource_type: RwSignal<Option<String>>,
    #[cfg(target_arch = "wasm32")]
    persistence: StoredValue<Option<ScopedLocalStorage>>,
}

impl DatasourceSelection {
    /// Create a new `DatasourceSelection`, restoring from localStorage if available.
    pub fn provide() -> Self {
        #[cfg(target_arch = "wasm32")]
        let selection = {
            let (initial_slug, persistence) = match (
                use_context::<CurrentIdentity>()
                    .and_then(|ctx| ctx.get())
                    .map(|scope| scope.sql_editor_datasource_key()),
                use_context::<CurrentWriteFence>().map(|fence| fence.current()),
            ) {
                (Some(storage_key), Some(fence)) => {
                    let persistence = ScopedLocalStorage::new(storage_key, fence);
                    (persistence.read(), Some(persistence))
                }
                _ => (None, None),
            };
            Self {
                slug: RwSignal::new(initial_slug),
                datasource_type: RwSignal::new(None),
                persistence: StoredValue::new(persistence),
            }
        };
        #[cfg(not(target_arch = "wasm32"))]
        let selection = Self {
            slug: RwSignal::new(None),
            datasource_type: RwSignal::new(None),
        };
        provide_context(selection);
        selection
    }

    /// Retrieve from Leptos context.
    pub fn use_selection() -> Self {
        use_context::<Self>()
            .expect("DatasourceSelection not provided — call DatasourceSelection::provide() first")
    }

    /// Update the selection and persist to localStorage.
    pub fn select(&self, slug: Option<String>, ds_type: Option<String>) {
        #[cfg(target_arch = "wasm32")]
        {
            let mut refused = false;
            self.persistence.with_value(|persistence| {
                let Some(persistence) = persistence else {
                    return;
                };
                let result = match slug.as_deref() {
                    Some(value) => persistence.write(value),
                    None => persistence.remove(),
                };
                match result {
                    Ok(ScopedWrite::Stored) => {}
                    Ok(ScopedWrite::Refused) => refused = true,
                    Err(error) => {
                        tracing::warn!(%error, "datasource selection could not be saved");
                    }
                }
            });
            if refused {
                return;
            }
        }
        self.slug.set(slug);
        self.datasource_type.set(ds_type);
    }
}

/// Datasource selector dropdown component.
///
/// Fetches datasources on mount, auto-selects the persisted slug (or first
/// available), and calls back on change.
#[component]
pub fn DatasourceSelector() -> impl IntoView {
    let selection = DatasourceSelection::use_selection();

    // Fetch datasources via the shared QueryCache so that `datasource_update`
    // WS events refresh this dropdown too (see layout.rs QueryCacheWsBridge).
    let datasources_signal = use_query("datasources", || (), |_: ()| list_datasources());

    // Once datasources load, filter to accessible ones and auto-select.
    let accessible_datasources: Memo<Vec<DatasourceInfo>> = Memo::new(move |_| {
        let ds_list = match datasources_signal.get() {
            Some(Ok(list)) => list,
            _ => return Vec::new(),
        };

        // Filter: can_enable AND user_enabled (matches React logic).
        ds_list
            .into_iter()
            .filter(|ds| ds.can_enable && ds.user_enabled)
            .collect()
    });

    // Auto-select on first load.
    Effect::new(move |_| {
        let ds = accessible_datasources.get();
        if ds.is_empty() {
            return;
        }

        let current_slug = selection.slug.get_untracked();

        // Check if the current slug is still valid.
        if let Some(ref slug) = current_slug
            && let Some(found) = ds.iter().find(|d| &d.slug == slug)
        {
            // Current selection is valid — just ensure type is set.
            selection
                .datasource_type
                .set(Some(found.datasource_type.clone()));
            return;
        }

        // No valid selection — auto-select first.
        let first = &ds[0];
        selection.select(Some(first.slug.clone()), Some(first.datasource_type.clone()));
    });

    // Loading state.
    let is_loading = Memo::new(move |_| datasources_signal.get().is_none());

    // Error state.
    let has_error = Memo::new(move |_| {
        matches!(datasources_signal.get(), Some(Err(_)))
    });

    view! {
        <Show when=move || is_loading.get()>
            <div class="flex items-center gap-2 px-3 py-2 text-sm text-muted-foreground">
                <Spinner class="text-muted-foreground" />
                <span>"Loading datasources..."</span>
            </div>
        </Show>

        <Show when=move || has_error.get()>
            <div class="px-3 py-2 text-sm text-error-foreground">
                "Error loading datasources"
            </div>
        </Show>

        // Empty-state helper removed — the SQL Editor page-level banner
        // ("No datasource selected. Connect a datasource in Settings...") is
        // the single source of truth for the empty state (see `mod.rs`).

        <Show when=move || !is_loading.get() && !has_error.get() && !accessible_datasources.get().is_empty()>
            <div class="w-[140px] sm:w-[240px]">
                <Select
                    value=Signal::derive(move || selection.slug.get().unwrap_or_default())
                    options=Signal::derive(move || {
                        accessible_datasources
                            .get()
                            .iter()
                            .map(|ds| {
                                (
                                    ds.slug.clone(),
                                    format!("{} ({})", ds.name, ds.type_display_name),
                                )
                            })
                            .collect::<Vec<(String, String)>>()
                    })
                    on_change=move |new_slug: String| {
                        if new_slug.is_empty() {
                            selection.select(None, None);
                        } else {
                            let ds_type = accessible_datasources
                                .get_untracked()
                                .iter()
                                .find(|d| d.slug == new_slug)
                                .map(|d| d.datasource_type.clone());
                            selection.select(Some(new_slug), ds_type);
                        }
                    }
                />
            </div>
        </Show>
    }
}
