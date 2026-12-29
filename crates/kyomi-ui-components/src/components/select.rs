// SPDX-License-Identifier: AGPL-3.0-or-later

//! Unified Select component — single/multi, static/dynamic, searchable.
//!
//! Replaces the previous `StyledSelect`, `DynSelect`, and `MultiSelectDropdown`
//! with one component that covers all use cases via props.

use leptos::prelude::*;
use phosphor_leptos::Icon;

use super::option_list::{OptionGroup, OptionList};

// ---------------------------------------------------------------------------
// CSS class constants — shared shadcn/Radix styling
// ---------------------------------------------------------------------------

const TRIGGER_CLASS: &str = "flex h-9 w-full items-center justify-between whitespace-nowrap rounded-md border border-input bg-transparent px-3 py-2 text-sm text-foreground shadow-sm ring-offset-background focus:outline-none focus:ring-1 focus:ring-ring disabled:cursor-not-allowed disabled:opacity-50 cursor-pointer";

const CONTENT_CLASS: &str = "max-h-[min(40vh,25rem)] min-w-[8rem] overflow-hidden scrollbar-thin rounded-md border border-border bg-popover text-popover-foreground shadow-md animate-slide-fade-in";

const CHEVRON_CLASS: &str = "h-4 w-4 opacity-50";

// ---------------------------------------------------------------------------
// Select — unified component
// ---------------------------------------------------------------------------

/// Unified select dropdown with optional search and multi-select support.
///
/// # Single select (default)
/// Renders a dropdown with a list of options. Clicking an option selects it
/// and closes the dropdown. The trigger shows the selected option's label.
///
/// # Searchable
/// When `searchable=true`, a text input appears at the top of the dropdown
/// for client-side filtering. Auto-focuses on open, clears on close.
///
/// # Multi-select
/// When `multi=true`, options have checkboxes and clicking toggles selection
/// without closing the dropdown. The `value` signal holds comma-separated
/// selected values. The trigger shows "{N} selected".
#[component]
pub fn Select(
    /// Current value (reactive). For multi-select, comma-separated.
    value: Signal<String>,
    /// Options list (reactive). Each entry is `(value, label)`.
    options: Signal<Vec<(String, String)>>,
    /// Callback when the user picks an option.
    on_change: impl Fn(String) + 'static + Send + Sync,
    /// Show search input in dropdown for filtering.
    #[prop(default = false)]
    searchable: bool,
    /// Allow multiple selections (comma-separated value).
    #[prop(default = false)]
    multi: bool,
    /// Placeholder shown when value is empty.
    #[prop(optional, into)]
    placeholder: Option<String>,
    /// When true the trigger is disabled and the dropdown will not open.
    #[prop(optional, into)]
    disabled: Option<Signal<bool>>,
) -> impl IntoView {
    let (is_open, set_is_open) = signal(false);
    let trigger_ref = NodeRef::<leptos::html::Div>::new();
    let button_ref = NodeRef::<leptos::html::Button>::new();
    // Closes the list from inside it: the focus goes back to the drop-down.
    let close_to_trigger = move || {
        if let Some(button) = button_ref.get_untracked() {
            let _ = button.focus();
        }
        set_is_open.set(false);
    };
    let placeholder = placeholder.unwrap_or_default();

    let groups = Signal::derive(move || {
        vec![OptionGroup {
            heading: None,
            options: options.get(),
        }]
    });

    // For multi-select: parse comma-separated values into a set
    let selected_set = Memo::new(move |_| {
        let val = value.get();
        if val.is_empty() {
            Vec::<String>::new()
        } else {
            val.split(',').map(|s| s.to_string()).collect::<Vec<_>>()
        }
    });

    // Display label for the trigger button
    let placeholder_for_label = placeholder.clone();
    let display_label = Memo::new(move |_| {
        let val = value.get();
        if val.is_empty() {
            return placeholder_for_label.clone();
        }
        if multi {
            let count = selected_set.get().len();
            if count == 0 {
                placeholder_for_label.clone()
            } else {
                format!("{count} selected")
            }
        } else {
            options
                .get()
                .iter()
                .find(|(v, _)| *v == val)
                .map(|(_, l)| l.clone())
                .unwrap_or_else(|| val.clone())
        }
    });

    let on_trigger_click = move |_| {
        if disabled.map(|d| d.get()).unwrap_or(false) {
            return;
        }
        set_is_open.update(|open| *open = !*open);
    };

    let on_trigger_keydown = move |event: web_sys::KeyboardEvent| match event.key().as_str() {
        "ArrowDown" | "ArrowUp" => {
            event.prevent_default();
            set_is_open.set(true);
        }
        // Closes the list only, not the dialog around the drop-down.
        "Escape" if is_open.get_untracked() => {
            event.stop_propagation();
            set_is_open.set(false);
        }
        _ => {}
    };

    let on_change_stored: StoredValue<std::sync::Arc<dyn Fn(String) + Send + Sync>> =
        StoredValue::new(std::sync::Arc::new(on_change));
    let placeholder_for_class = placeholder.clone();

    view! {
        <div node_ref=trigger_ref class="w-full">
            <button
                node_ref=button_ref
                type="button"
                class=TRIGGER_CLASS
                disabled=move || disabled.map(|d| d.get()).unwrap_or(false)
                on:click=on_trigger_click
                on:keydown=on_trigger_keydown
                aria-expanded=move || is_open.try_get().unwrap_or(false).to_string()
                aria-haspopup="listbox"
            >
                <span class=move || {
                    if value.try_get().unwrap_or_default().is_empty() && !placeholder_for_class.is_empty() {
                        "line-clamp-1 text-muted-foreground"
                    } else {
                        "line-clamp-1"
                    }
                }>{move || display_label.get()}</span>
                <Icon icon=phosphor_leptos::CARET_DOWN attr:class=CHEVRON_CLASS/>
            </button>

            <crate::components::popover::Popover
                trigger_ref=trigger_ref
                open=Signal::derive(move || is_open.get())
                on_close=Callback::new(move |()| set_is_open.set(false))
                placement=crate::components::popover::Placement::BOTTOM_START
                match_width=true
                class=CONTENT_CLASS
            >
                <OptionList
                    groups=groups
                    selected=Signal::derive(move || {
                        if multi {
                            selected_set.try_get().unwrap_or_default()
                        } else {
                            vec![value.try_get().unwrap_or_default()]
                        }
                    })
                    multi=multi
                    searchable=searchable
                    on_pick=Callback::new(move |picked: String| {
                        if multi {
                            let mut values = selected_set.get_untracked();
                            if values.contains(&picked) {
                                values.retain(|v| *v != picked);
                            } else {
                                values.push(picked);
                            }
                            on_change_stored.with_value(|cb| cb(values.join(",")));
                        } else {
                            close_to_trigger();
                            on_change_stored.with_value(|cb| cb(picked));
                        }
                    })
                    on_escape=Callback::new(move |()| close_to_trigger())
                />
            </crate::components::popover::Popover>
        </div>
    }
}

// ---------------------------------------------------------------------------
// StaticSelect — convenience wrapper for static option lists
// ---------------------------------------------------------------------------

/// Convenience wrapper for selects with static, known-at-compile-time options.
///
/// Internally creates signals and delegates to [`Select`]. Use this when your
/// options are fixed (e.g. sort orders, roles, page sizes).
#[component]
pub fn StaticSelect(
    #[prop(into)] value: String,
    options: Vec<(&'static str, &'static str)>,
    on_change: impl Fn(String) + 'static + Send + Sync,
    #[prop(optional, into)] disabled: Option<Signal<bool>>,
) -> impl IntoView {
    let (selected, set_selected) = signal(value);
    let options_vec: Vec<(String, String)> = options
        .iter()
        .map(|(v, l)| (v.to_string(), l.to_string()))
        .collect();
    let options_signal = Signal::derive(move || options_vec.clone());
    let value_signal = Signal::derive(move || selected.get());
    let on_change_fn = move |v: String| {
        set_selected.set(v.clone());
        on_change(v);
    };

    match disabled {
        Some(sig) => view! {
            <Select value=value_signal options=options_signal on_change=on_change_fn disabled=sig />
        }
        .into_any(),
        None => view! {
            <Select value=value_signal options=options_signal on_change=on_change_fn />
        }
        .into_any(),
    }
}
