// SPDX-License-Identifier: AGPL-3.0-or-later

//! The option list of a dropdown: the search field, the options (optionally
//! under group headings) with the chosen ones ticked, and keyboard movement
//! through search results. [`Select`](super::select::Select) renders it, as do
//! popovers that need a list beside other controls.

use leptos::prelude::*;
use phosphor_leptos::Icon;

const ITEM_CLASS: &str = "relative flex w-full cursor-default select-none items-center rounded-sm py-1.5 pl-2 pr-8 text-sm outline-none transition-colors hover:bg-secondary hover:text-accent-foreground";

const CHECK_CLASS: &str = "absolute right-2 flex h-3.5 w-3.5 items-center justify-center";

const SEARCH_CLASS: &str = "w-full px-3 py-2 text-sm bg-transparent text-foreground placeholder:text-muted-foreground border-b border-border focus:outline-none";

const HEADING_CLASS: &str = "px-2 pt-2 pb-1 text-xs text-muted-foreground";

/// A run of `(value, label)` options, under a heading when it has one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OptionGroup {
    pub heading: Option<String>,
    pub options: Vec<(String, String)>,
}

/// The options whose label contains `query`, ignoring case. Groups left with
/// none are dropped.
pub fn filter_groups(groups: &[OptionGroup], query: &str) -> Vec<OptionGroup> {
    let query = query.to_lowercase();
    groups
        .iter()
        .filter_map(|group| {
            let options: Vec<_> = group
                .options
                .iter()
                .filter(|(_, label)| label.to_lowercase().contains(&query))
                .cloned()
                .collect();
            (!options.is_empty()).then(|| OptionGroup {
                heading: group.heading.clone(),
                options,
            })
        })
        .collect()
}

/// Where the highlight goes from `current` for an arrow key in a list of `len`
/// options; it stops at both ends.
pub fn moved_highlight(current: usize, key: &str, len: usize) -> usize {
    match key {
        "ArrowDown" => (current + 1).min(len.saturating_sub(1)),
        "ArrowUp" => current.saturating_sub(1),
        _ => current,
    }
}

/// Where the highlight starts with nothing typed: on the chosen value, so Enter
/// straight after opening keeps it. A multi-select toggles on Enter and starts at
/// the top.
pub fn initial_highlight(groups: &[OptionGroup], selected: &[String], multi: bool) -> usize {
    if multi {
        return 0;
    }
    groups
        .iter()
        .flat_map(|group| &group.options)
        .position(|(value, _)| selected.contains(value))
        .unwrap_or(0)
}

/// Search field (when `searchable`) and listbox. In the searchable form the
/// field takes focus when the list is shown, ↑/↓ move a highlight through the
/// results, Enter picks it and Escape calls `on_escape`.
#[component]
pub fn OptionList(
    groups: Signal<Vec<OptionGroup>>,
    /// The chosen values, ticked.
    selected: Signal<Vec<String>>,
    /// Several options may be ticked: the tick sits where a checkbox would.
    #[prop(default = false)]
    multi: bool,
    #[prop(default = false)]
    searchable: bool,
    #[prop(default = "Search...")]
    placeholder: &'static str,
    on_pick: Callback<String>,
    on_escape: Callback<()>,
) -> impl IntoView {
    let (query, set_query) = signal(String::new());
    let highlighted = RwSignal::new(0_usize);
    let search_ref = NodeRef::<leptos::html::Input>::new();
    let list_ref = NodeRef::<leptos::html::Div>::new();

    let filtered = Memo::new(move |_| filter_groups(&groups.get(), &query.get()));
    let flat = move || {
        filtered.with_untracked(|groups| {
            groups
                .iter()
                .flat_map(|group| group.options.iter().map(|(value, _)| value.clone()))
                .collect::<Vec<_>>()
        })
    };

    let start_highlight = move || {
        groups.with_untracked(|groups| initial_highlight(groups, &selected.get_untracked(), multi))
    };

    #[cfg(target_arch = "wasm32")]
    {
        use wasm_bindgen::JsCast;
        use wasm_bindgen::prelude::*;

        // The options may arrive, or the chosen one change, while the list is open.
        Effect::new(move |_| {
            groups.track();
            if !multi {
                selected.track();
            }
            if searchable && query.with_untracked(String::is_empty) {
                highlighted.set(start_highlight());
            }
        });

        Effect::new(move |_| {
            if !searchable || search_ref.get().is_none() {
                return;
            }
            let Some(window) = web_sys::window() else {
                return;
            };
            // Next frame: the popover is positioned by then, so focusing does
            // not scroll the page to its off-screen starting place.
            let callback = Closure::once_into_js(move || {
                if let Some(input) = search_ref.try_get_untracked().flatten() {
                    let _ = input.focus();
                }
            });
            let _ = window.request_animation_frame(callback.unchecked_ref());
        });

        Effect::new(move |_| {
            let _ = highlighted.get();
            let Some(window) = web_sys::window() else {
                return;
            };
            // Next frame: the items are rendered and the popover placed by then.
            let callback = Closure::once_into_js(move || {
                let Some(list) = list_ref.try_get_untracked().flatten() else {
                    return;
                };
                if let Ok(Some(item)) = list.query_selector("[data-highlighted=\"true\"]") {
                    let options = web_sys::ScrollIntoViewOptions::new();
                    options.set_block(web_sys::ScrollLogicalPosition::Nearest);
                    item.scroll_into_view_with_scroll_into_view_options(&options);
                }
            });
            let _ = window.request_animation_frame(callback.unchecked_ref());
        });
    }

    let on_keydown = move |event: web_sys::KeyboardEvent| match event.key().as_str() {
        key @ ("ArrowDown" | "ArrowUp") => {
            event.prevent_default();
            highlighted.update(|current| *current = moved_highlight(*current, key, flat().len()));
        }
        "Enter" => {
            event.prevent_default();
            if let Some(value) = flat().get(highlighted.get_untracked()) {
                on_pick.run(value.clone());
            }
        }
        "Escape" => on_escape.run(()),
        _ => {}
    };

    view! {
        {searchable.then(|| view! {
            <input
                node_ref=search_ref
                type="text"
                class=SEARCH_CLASS
                placeholder=placeholder
                aria-label=placeholder
                prop:value=move || query.get()
                on:input=move |event| {
                    let typed = event_target_value(&event);
                    let start = if typed.is_empty() { start_highlight() } else { 0 };
                    set_query.set(typed);
                    highlighted.set(start);
                }
                on:keydown=on_keydown
            />
        })}

        <div
            node_ref=list_ref
            role="listbox"
            class=if searchable {
                "overflow-y-auto overflow-x-hidden max-h-[min(calc(40vh-2.5rem),calc(25rem-2.5rem))]"
            } else {
                "overflow-y-auto overflow-x-hidden max-h-[min(40vh,25rem)]"
            }
        >
            {move || {
                let groups = filtered.get();
                if groups.is_empty() && searchable {
                    return view! {
                        <div class="py-6 text-center text-sm text-muted-foreground">
                            "No results found"
                        </div>
                    }.into_any();
                }
                let mut position = 0_usize;
                groups.into_iter().map(|group| {
                    let items = group.options.into_iter().map(|(value, label)| {
                        let index = position;
                        position += 1;
                        let is_selected = {
                            let value = value.clone();
                            Memo::new(move |_| selected.get().contains(&value))
                        };
                        let is_highlighted = move || searchable && highlighted.get() == index;
                        let tick = move || is_selected.get().then(|| view! {
                            <Icon icon=phosphor_leptos::CHECK attr:class="h-4 w-4"/>
                        });
                        let pick = value.clone();
                        view! {
                            <div
                                class=move || if is_highlighted() {
                                    format!("{ITEM_CLASS} bg-secondary")
                                } else {
                                    ITEM_CLASS.to_string()
                                }
                                role="option"
                                data-value=value
                                data-highlighted=move || is_highlighted().to_string()
                                aria-selected=move || is_selected.get().to_string()
                                on:click=move |_| on_pick.run(pick.clone())
                            >
                                {multi.then(|| view! { <span class=CHECK_CLASS>{tick}</span> })}
                                {label}
                                {(!multi).then(|| view! { <span class=CHECK_CLASS>{tick}</span> })}
                            </div>
                        }
                    }).collect_view();
                    let name = group.heading.clone();
                    view! {
                        <div role="group" aria-label=name>
                            {group.heading.map(|heading| view! {
                                <div class=HEADING_CLASS>{heading}</div>
                            })}
                            {items}
                        </div>
                    }
                }).collect_view().into_any()
            }}
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn group(heading: Option<&str>, labels: &[&str]) -> OptionGroup {
        OptionGroup {
            heading: heading.map(str::to_string),
            options: labels
                .iter()
                .map(|label| (label.to_lowercase(), label.to_string()))
                .collect(),
        }
    }

    #[test]
    fn search_ignores_case_and_drops_emptied_groups() {
        let groups = [
            group(Some("Acme"), &["Big One", "Small"]),
            group(Some("Other"), &["Wide"]),
        ];
        assert_eq!(filter_groups(&groups, ""), groups);
        assert_eq!(
            filter_groups(&groups, "big"),
            [group(Some("Acme"), &["Big One"])]
        );
        assert!(filter_groups(&groups, "nothing").is_empty());
    }

    #[test]
    fn the_highlight_starts_on_the_chosen_value() {
        let groups = [group(Some("Acme"), &["Big", "Small"]), group(None, &["Wide"])];
        assert_eq!(initial_highlight(&groups, &["wide".to_string()], false), 2);
        assert_eq!(initial_highlight(&groups, &["small".to_string()], false), 1);
        assert_eq!(initial_highlight(&groups, &[], false), 0);
        assert_eq!(initial_highlight(&groups, &["wide".to_string()], true), 0);
    }

    #[test]
    fn the_highlight_stops_at_both_ends() {
        assert_eq!(moved_highlight(0, "ArrowDown", 3), 1);
        assert_eq!(moved_highlight(2, "ArrowDown", 3), 2);
        assert_eq!(moved_highlight(0, "ArrowUp", 3), 0);
        assert_eq!(moved_highlight(2, "ArrowUp", 3), 1);
        assert_eq!(moved_highlight(0, "ArrowDown", 0), 0);
    }
}
