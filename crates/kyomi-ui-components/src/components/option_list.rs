// SPDX-License-Identifier: AGPL-3.0-or-later

//! The option list of a dropdown: the search field, the options (optionally
//! under group headings) with the chosen ones ticked, and keyboard movement
//! through them. [`Select`](super::select::Select) renders it, as do
//! popovers that need a list beside other controls.

use std::sync::atomic::{AtomicUsize, Ordering};

use leptos::prelude::*;
use phosphor_leptos::Icon;

const ITEM_CLASS: &str = "relative flex w-full cursor-default select-none items-center rounded-sm py-1.5 pl-2 pr-8 text-sm outline-none transition-colors hover:bg-secondary hover:text-accent-foreground";

const CHECK_CLASS: &str = "absolute right-2 flex h-3.5 w-3.5 items-center justify-center";

const SEARCH_CLASS: &str = "w-full px-3 py-2 text-sm bg-transparent text-foreground placeholder:text-muted-foreground border-b border-border focus:outline-none";

const HEADING_CLASS: &str = "px-2 pt-2 pb-1 text-xs text-muted-foreground";

/// Numbers the lists, so that each has its own element ids.
static LISTS: AtomicUsize = AtomicUsize::new(0);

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

/// Where the highlight goes from `current` for an arrow, Home or End key in a
/// list of `len` options; it stops at both ends.
pub fn moved_highlight(current: usize, key: &str, len: usize) -> usize {
    match key {
        "ArrowDown" => (current + 1).min(len.saturating_sub(1)),
        "ArrowUp" => current.saturating_sub(1),
        "Home" => 0,
        "End" => len.saturating_sub(1),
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

/// Search field (when `searchable`) and listbox. The field, or without one the
/// listbox, takes focus when the list is shown: ↑/↓ move a highlight through the
/// options, Enter picks it and Escape or Tab call `on_escape`. Without a search
/// field, Home and End go to the first and last option.
#[component]
pub fn OptionList(
    groups: Signal<Vec<OptionGroup>>,
    /// The chosen values, ticked.
    selected: Signal<Vec<String>>,
    /// Several options may be ticked: the tick sits where a checkbox would.
    #[prop(default = false)]
    multi: bool,
    #[prop(default = false)] searchable: bool,
    #[prop(default = "Search...")] placeholder: &'static str,
    on_pick: Callback<String>,
    on_escape: Callback<()>,
) -> impl IntoView {
    let (query, set_query) = signal(String::new());
    let highlighted = RwSignal::new(0_usize);
    let search_ref = NodeRef::<leptos::html::Input>::new();
    let list_ref = NodeRef::<leptos::html::Div>::new();
    let list_id = format!("kyomi-options-{}", LISTS.fetch_add(1, Ordering::Relaxed));
    let option_id = {
        let list_id = list_id.clone();
        move |index: usize| format!("{list_id}-{index}")
    };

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
            if query.with_untracked(String::is_empty) {
                highlighted.set(start_highlight());
            }
        });

        Effect::new(move |_| {
            let target_ready = if searchable {
                search_ref.get().is_some()
            } else {
                list_ref.get().is_some()
            };
            if !target_ready {
                return;
            }
            let Some(window) = web_sys::window() else {
                return;
            };
            // Next frame: the popover is positioned by then, so focusing does
            // not scroll the page to its off-screen starting place.
            let callback = Closure::once_into_js(move || {
                if searchable {
                    if let Some(input) = search_ref.try_get_untracked().flatten() {
                        let _ = input.focus();
                    }
                } else if let Some(list) = list_ref.try_get_untracked().flatten() {
                    let _ = list.focus();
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
        // In the search field Home and End move the caret.
        key @ ("ArrowDown" | "ArrowUp" | "Home" | "End")
            if !searchable || key.starts_with("Arrow") =>
        {
            event.prevent_default();
            highlighted.update(|current| *current = moved_highlight(*current, key, flat().len()));
        }
        "Enter" => {
            event.prevent_default();
            if let Some(value) = flat().get(highlighted.get_untracked()) {
                on_pick.run(value.clone());
            }
        }
        // Tab is left to move on from wherever `on_escape` puts the focus.
        "Escape" | "Tab" => on_escape.run(()),
        _ => {}
    };

    let active = {
        let option_id = option_id.clone();
        move || {
            let len = filtered.with(|groups| groups.iter().map(|g| g.options.len()).sum());
            let index: usize = highlighted.get();
            (index < len).then(|| option_id(index))
        }
    };
    let input_active = active.clone();
    let input_controls = list_id.clone();

    view! {
        {searchable.then(|| view! {
            <input
                node_ref=search_ref
                type="text"
                class=SEARCH_CLASS
                placeholder=placeholder
                aria-label=placeholder
                role="combobox"
                aria-expanded="true"
                aria-controls=input_controls
                aria-activedescendant=input_active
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
            id=list_id
            role="listbox"
            aria-multiselectable=multi.then_some("true")
            aria-activedescendant=(!searchable).then_some(active)
            tabindex=(!searchable).then_some("-1")
            on:keydown=on_keydown
            class=if searchable {
                "overflow-y-auto overflow-x-hidden max-h-[min(calc(40vh-2.5rem),calc(25rem-2.5rem))]"
            } else {
                "group/options focus:outline-none overflow-y-auto overflow-x-hidden max-h-[min(40vh,25rem)]"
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
                        let is_highlighted = move || highlighted.get() == index;
                        let tick = move || is_selected.get().then(|| view! {
                            <Icon icon=phosphor_leptos::CHECK attr:class="h-4 w-4"/>
                        });
                        let pick = value.clone();
                        view! {
                            <div
                                // Without a search field the highlight shows to
                                // someone using the keyboard, not the mouse.
                                class=move || match (is_highlighted(), searchable) {
                                    (true, true) => format!("{ITEM_CLASS} bg-secondary"),
                                    (true, false) => format!(
                                        "{ITEM_CLASS} group-focus-visible/options:bg-secondary"
                                    ),
                                    (false, _) => ITEM_CLASS.to_string(),
                                }
                                id=option_id(index)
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
        let groups = [
            group(Some("Acme"), &["Big", "Small"]),
            group(None, &["Wide"]),
        ];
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

    #[test]
    fn home_and_end_go_to_the_ends() {
        assert_eq!(moved_highlight(1, "Home", 3), 0);
        assert_eq!(moved_highlight(1, "End", 3), 2);
        assert_eq!(moved_highlight(0, "End", 0), 0);
    }

    /// What a screen reader is told: the list, or the search field, names the
    /// highlighted option, which starts on the chosen one.
    #[cfg(feature = "ssr")]
    #[test]
    fn the_highlighted_option_is_named_to_screen_readers() {
        for searchable in [false, true] {
            let owner = Owner::new();
            owner.set();
            let groups = [group(None, &["Big", "Small"])];
            let html = view! {
                <OptionList
                    groups=Signal::derive(move || groups.to_vec())
                    selected=Signal::derive(|| vec!["small".to_string()])
                    searchable=searchable
                    on_pick=Callback::new(|_| {})
                    on_escape=Callback::new(|()| {})
                />
            }
            .to_html();
            // The highlight is set in the browser; here it is on the first.
            let named = html
                .split("aria-activedescendant=\"")
                .nth(1)
                .and_then(|rest| rest.split('"').next())
                .unwrap_or_else(|| panic!("no option is named: {html}"));
            assert!(html.contains(&format!("id=\"{named}\"")), "{html}");
            assert_eq!(html.matches("aria-activedescendant").count(), 1, "{html}");
            // Only a list without a search field takes the focus itself.
            assert_eq!(html.contains("tabindex=\"-1\""), !searchable, "{html}");
        }
    }
}
