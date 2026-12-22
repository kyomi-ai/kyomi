// SPDX-License-Identifier: AGPL-3.0-or-later

//! The model and effort control of a local-agent chat (KYO-1043, design
//! `ACP_DESKTOP_AGENTS.md` §4.8, §7.1): what the chat page knows about the
//! agent's options, and the control beside the message box.
//!
//! Every name, value and group shown is the agent's; Kyomi keeps no list.

use kyomi_types::local_agent::{
    AgentChoices, AgentChoicesFor, AgentOptionKind, AgentOptionSelect, AgentOptionValue,
    AgentOptionsState, AgentOptionsView, ChatBackend,
};
use kyomi_ui_components::components::{OptionGroup, OptionList};
use leptos::prelude::*;
use phosphor_leptos::Icon;

use crate::components::Spinner;
use crate::components::popover::{Placement, Popover};
use crate::utils::server_fn_error::plain_server_fn_message;

/// The chat the control belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OptionsChat {
    pub session_id: String,
    pub agent_id: String,
    /// It has no row yet: the client holds its values until the first send.
    pub is_new: bool,
}

/// The local agent whose model and effort the control is for: an existing
/// chat's own, or for a new chat the selected backend. `None` for the Kyomi
/// backend and in a build without local agents.
pub fn control_agent(
    local_agents_available: bool,
    is_new_chat: bool,
    chat_backend: Option<String>,
    selected: Option<ChatBackend>,
) -> Option<String> {
    if !local_agents_available {
        return None;
    }
    if !is_new_chat {
        return chat_backend;
    }
    match selected? {
        ChatBackend::LocalAgent(agent_id) => Some(agent_id),
        ChatBackend::Kyomi => None,
    }
}

/// A value the user picked whose set has not answered yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingPick {
    pub kind: AgentOptionKind,
    pub value: AgentOptionValue,
    /// A message was sent while this pick was pending.
    sent: bool,
}

/// What the chat page knows about the current chat's options.
#[derive(Clone, Copy)]
pub struct AgentOptionsStore {
    pub chat: RwSignal<Option<OptionsChat>>,
    pub view: RwSignal<Option<AgentOptionsView>>,
    pub pending: RwSignal<Option<PendingPick>>,
    /// A request that may start the agent is in flight.
    pub loading: RwSignal<bool>,
    /// The agent's error or notice, shown under the control until the next pick
    /// or send.
    pub line: RwSignal<Option<String>>,
    /// The values of a new chat, which has no row to hold them.
    held: RwSignal<AgentChoices>,
    /// A new chat whose first send failed and came back as a draft.
    returned: RwSignal<Option<String>>,
}

impl Default for AgentOptionsStore {
    fn default() -> Self {
        Self::new()
    }
}

impl AgentOptionsStore {
    pub fn new() -> Self {
        Self {
            chat: RwSignal::new(None),
            view: RwSignal::new(None),
            pending: RwSignal::new(None),
            loading: RwSignal::new(false),
            line: RwSignal::new(None),
            held: RwSignal::new(AgentChoices::default()),
            returned: RwSignal::new(None),
        }
    }

    /// Shows the control for `chat`. A new chat that has just been sent keeps
    /// its state: it is the same chat, now with a row. Returns `true` when the
    /// options have to be fetched.
    pub fn select(&self, chat: Option<OptionsChat>) -> bool {
        let current = self.chat.try_get_untracked().flatten();
        if current == chat {
            return false;
        }
        let same_chat = matches!(
            (&current, &chat),
            (Some(old), Some(new))
                if old.session_id == new.session_id && old.agent_id == new.agent_id
        );
        self.chat.try_set(chat.clone());
        if same_chat {
            return false;
        }
        // The draft of a failed first send is the same new chat under another
        // id: it keeps what the user chose.
        let returned = self.returned.try_get_untracked().flatten();
        let keeps_choices = matches!(
            (&current, &chat),
            (Some(old), Some(new))
                if new.is_new && old.agent_id == new.agent_id && Some(&old.session_id) == returned.as_ref()
        );
        self.returned.try_set(None);
        self.view.try_set(None);
        self.pending.try_set(None);
        self.loading.try_set(false);
        self.line.try_set(None);
        if !keeps_choices {
            self.held.try_set(AgentChoices::default());
        }
        chat.is_some()
    }

    /// The first send of a new chat failed: the chat that replaces it keeps the
    /// chosen values.
    pub fn return_draft(&self, session_id: &str) {
        // A pick the failed send carried may not have answered yet.
        if let Some(pick) = self.pending.try_get_untracked().flatten() {
            self.held
                .try_update(|held| held.set(pick.kind, pick.value));
        }
        self.returned.try_set(Some(session_id.to_string()));
    }

    fn is_current(&self, session_id: &str) -> bool {
        self.chat
            .try_get_untracked()
            .flatten()
            .is_some_and(|chat| chat.session_id == session_id)
    }

    /// The values the client holds for the chat, sent with a request about it.
    pub fn held(&self) -> AgentChoices {
        self.held.try_get_untracked().unwrap_or_default()
    }

    /// Takes what the host says about a chat's options; ignored for another chat.
    pub fn apply_view(&self, session_id: &str, view: AgentOptionsView) {
        if !self.is_current(session_id) {
            return;
        }
        match &view {
            AgentOptionsView::Live { options, message } => {
                self.held.try_update(|held| held.merge(&options.choices()));
                if let Some(message) = message {
                    self.line.try_set(Some(message.clone()));
                }
            }
            AgentOptionsView::Stored { .. } => {}
            AgentOptionsView::Failed { .. } => {}
        }
        self.view.try_set(Some(view));
    }

    /// The options could not be asked for.
    pub fn load_failed(&self, session_id: &str, error: &ServerFnError) {
        self.apply_view(
            session_id,
            AgentOptionsView::Failed {
                message: plain_server_fn_message(error),
            },
        );
    }

    /// Records a pick. `None` when the control cannot take one now.
    pub fn begin_pick(&self, kind: AgentOptionKind, value: &str) -> Option<OptionsChat> {
        let chat = self.chat.try_get_untracked().flatten()?;
        if self.pending.try_get_untracked().flatten().is_some() {
            return None;
        }
        let value = self
            .view
            .try_get_untracked()
            .flatten()
            .and_then(|view| match view {
                AgentOptionsView::Live { options, .. } => {
                    options.get(kind).and_then(|select| select.find(value).cloned())
                }
                _ => None,
            })?;
        self.line.try_set(None);
        self.pending.try_set(Some(PendingPick {
            kind,
            value,
            sent: false,
        }));
        Some(chat)
    }

    /// The answer to a pick's set.
    pub fn finish_pick(
        &self,
        session_id: &str,
        result: Result<AgentOptionsView, ServerFnError>,
    ) {
        if !self.is_current(session_id) {
            return;
        }
        let sent = self
            .pending
            .try_get_untracked()
            .flatten()
            .is_some_and(|pick| pick.sent);
        self.pending.try_set(None);
        match result {
            Ok(view) => self.apply_view(session_id, view),
            // Refused only because the message sent meanwhile holds the agent;
            // that turn carries the pick.
            Err(_) if sent => {}
            Err(error) => {
                self.line.try_set(Some(plain_server_fn_message(&error)));
            }
        }
    }

    /// What `send_chat_message` carries: every value of a new chat, with a
    /// pending pick in place; for an existing chat only the pending pick.
    pub fn choices_for_send(&self, session_id: &str) -> Option<AgentChoicesFor> {
        let chat = self.chat.try_get_untracked().flatten()?;
        if chat.session_id != session_id {
            return None;
        }
        self.line.try_set(None);
        let mut choices = if chat.is_new {
            self.held()
        } else {
            AgentChoices::default()
        };
        self.pending.try_update(|pending| {
            if let Some(pick) = pending {
                pick.sent = true;
                choices.set(pick.kind, pick.value.clone());
            }
        });
        let carries_any = choices != AgentChoices::default();
        carries_any.then_some(AgentChoicesFor {
            agent_id: chat.agent_id,
            choices,
        })
    }
}

/// The names the control's label shows: the model's and the effort's, each only
/// when offered. `None` when there is nothing to show a control for.
pub fn control_label(view: &AgentOptionsView) -> Option<(Option<String>, Option<String>)> {
    let choices = match view {
        AgentOptionsView::Live { options, .. } => options.choices(),
        AgentOptionsView::Stored { choices } => choices.clone(),
        AgentOptionsView::Failed { .. } => return None,
    };
    (choices != AgentChoices::default()).then(|| {
        (
            choices.model.map(|model| model.name),
            choices.effort.map(|effort| effort.name),
        )
    })
}

/// An open popover can always be closed; it is only opened while the control can
/// take a pick.
fn may_toggle(opening: bool, disabled: bool, loading: bool, pending: bool) -> bool {
    !opening || !(disabled || loading || pending)
}

fn model_groups(select: &AgentOptionSelect) -> Vec<OptionGroup> {
    select
        .groups
        .iter()
        .map(|group| OptionGroup {
            heading: group.name.clone(),
            options: group
                .values
                .iter()
                .map(|value| (value.value.clone(), value.name.clone()))
                .collect(),
        })
        .collect()
}

/// The level an arrow key on the effort row moves to.
fn neighbouring_level(select: &AgentOptionSelect, key: &str) -> Option<String> {
    let levels: Vec<&AgentOptionValue> = select.groups.iter().flat_map(|g| &g.values).collect();
    let current = levels
        .iter()
        .position(|level| level.value == select.current.value)?;
    let next = match key {
        "ArrowLeft" => current.checked_sub(1)?,
        "ArrowRight" => current + 1,
        _ => return None,
    };
    levels.get(next).map(|level| level.value.clone())
}

const TRIGGER_CLASS: &str = "flex min-w-0 items-center gap-1 rounded-md px-2 py-1 text-xs text-foreground transition-colors hover:bg-secondary focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:cursor-not-allowed disabled:opacity-50 disabled:pointer-events-none aria-disabled:opacity-50 cursor-pointer";

const CONTENT_CLASS: &str = "flex w-72 flex-col overflow-hidden rounded-md border border-border bg-popover text-popover-foreground shadow-md scrollbar-thin animate-slide-fade-in";

const LEVEL_CLASS: &str = "rounded-sm px-2 py-1 text-xs transition-colors group-aria-disabled:opacity-50 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring cursor-pointer";

/// The model and effort control beside the message box, and the agent's error or
/// notice under it. Renders nothing for an agent that offers neither.
#[component]
pub fn LocalAgentOptionsControl(
    store: AgentOptionsStore,
    /// A turn is running.
    #[prop(into)]
    disabled: Signal<bool>,
    /// The user opened the control of a chat with no live agent: start it.
    on_start: Callback<()>,
    on_pick: Callback<(AgentOptionKind, String)>,
) -> impl IntoView {
    let open = RwSignal::new(false);
    let trigger_ref = NodeRef::<leptos::html::Div>::new();
    let button_ref = NodeRef::<leptos::html::Button>::new();

    let close_and_refocus = Callback::new(move |()| {
        open.set(false);
        if let Some(button) = button_ref.get_untracked() {
            let _ = button.focus();
        }
    });
    let busy = move || store.loading.get() || store.pending.get().is_some();
    let live = Memo::new(move |_| match store.view.try_get().flatten() {
        Some(AgentOptionsView::Live { options, .. }) => Some(options),
        _ => None,
    });
    let label = Memo::new(move |_| store.view.try_get().flatten().as_ref().and_then(control_label));
    let failure = Memo::new(move |_| match store.view.try_get().flatten() {
        Some(AgentOptionsView::Failed { message }) => Some(message),
        _ => None,
    });

    let toggle = move |_| {
        let opening = !open.get_untracked();
        if !may_toggle(opening, disabled.get_untracked(), store.loading.get_untracked(), {
            store.pending.get_untracked().is_some()
        }) {
            return;
        }
        open.set(opening);
        if opening && live.get_untracked().is_none() {
            on_start.run(());
        }
    };

    view! {
        <div class="flex min-w-0 flex-col items-end gap-1" data-testid="agent-options">
            <div node_ref=trigger_ref class="flex min-w-0 items-center justify-end">
                {move || {
                    if label.get().is_some() {
                        return view! {
                            <button
                                node_ref=button_ref
                                type="button"
                                class=TRIGGER_CLASS
                                data-testid="agent-options-trigger"
                                aria-haspopup="dialog"
                                aria-expanded=move || open.get().to_string()
                                aria-busy=move || busy().to_string()
                                aria-disabled=move || busy().to_string()
                                disabled=move || disabled.get()
                                on:click=toggle
                            >
                                {move || label.get().map(|(model, effort)| {
                                    let has_model = model.is_some();
                                    view! {
                                        {model.map(|name| view! { <span class="truncate">{name}</span> })}
                                        {effort.map(|name| view! {
                                            <span class=if has_model {
                                                "text-muted-foreground"
                                            } else {
                                                ""
                                            }>{name}</span>
                                        })}
                                    }
                                })}
                                {move || if busy() {
                                    view! { <Spinner size="h-3 w-3" /> }.into_any()
                                } else {
                                    view! {
                                        <Icon icon=phosphor_leptos::CARET_DOWN attr:class="h-3 w-3 opacity-50"/>
                                    }.into_any()
                                }}
                            </button>
                        }.into_any();
                    }
                    if let Some(message) = failure.get() {
                        return view! {
                            <button
                                node_ref=button_ref
                                type="button"
                                class="text-xs text-muted-foreground transition-colors hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring cursor-pointer"
                                data-testid="agent-options-failed"
                                disabled=move || disabled.get() || store.loading.get()
                                on:click=move |_| on_start.run(())
                            >
                                {message}
                            </button>
                        }.into_any();
                    }
                    if store.loading.get() && store.view.get().is_none() {
                        return view! {
                            <span class="flex items-center px-2 py-1" data-testid="agent-options-loading">
                                <Spinner size="h-3 w-3" />
                            </span>
                        }.into_any();
                    }
                    ().into_any()
                }}
            </div>
            {move || store.line.get().map(|line| view! {
                <div class="text-xs text-muted-foreground" role="status" data-testid="agent-options-line">
                    {line}
                </div>
            })}
            <Popover
                trigger_ref=trigger_ref
                open=Signal::derive(move || open.try_get().unwrap_or_default())
                on_close=Callback::new(move |()| open.set(false))
                placement=Placement::TOP_END
                class=CONTENT_CLASS
            >
                <div class="flex min-h-0 flex-col" on:keydown=move |event: web_sys::KeyboardEvent| {
                    if event.key() == "Escape" {
                        close_and_refocus.run(());
                    }
                }>
                    <PopoverBody
                        store=store
                        live=live
                        on_pick=on_pick
                        on_close=close_and_refocus
                    />
                </div>
            </Popover>
        </div>
    }
}

#[component]
fn PopoverBody(
    store: AgentOptionsStore,
    live: Memo<Option<AgentOptionsState>>,
    on_pick: Callback<(AgentOptionKind, String)>,
    on_close: Callback<()>,
) -> impl IntoView {
    let has_model = Memo::new(move |_| live.try_get().flatten().is_some_and(|o| o.model.is_some()));
    let groups = Signal::derive(move || {
        live.try_get().flatten()
            .and_then(|options| options.model)
            .map(|model| model_groups(&model))
            .unwrap_or_default()
    });
    let selected = Signal::derive(move || {
        live.try_get().flatten()
            .and_then(|options| options.model)
            .map(|model| vec![model.current.value])
            .unwrap_or_default()
    });

    view! {
        {move || live.get().is_none().then(|| view! {
            <div class="flex items-center justify-center gap-2 py-4 text-sm text-muted-foreground">
                {move || if store.loading.get() {
                    view! { <Spinner size="h-3 w-3" /> "Loading models…" }.into_any()
                } else {
                    view! { "No models to show" }.into_any()
                }}
            </div>
        })}
        <Show when=move || has_model.get()>
            <OptionList
                groups=groups
                selected=selected
                searchable=true
                placeholder="Search models…"
                on_pick=Callback::new(move |value: String| {
                    on_pick.run((AgentOptionKind::Model, value));
                    on_close.run(());
                })
                // The control's own keydown handler closes on Escape.
                on_escape=Callback::new(|()| {})
            />
        </Show>
        <EffortRow
            live=live
            pending=Signal::derive(move || store.pending.try_get().flatten().is_some())
            on_pick=on_pick
            focus_on_open=!has_model.get_untracked()
        />
    }
}

/// One button per level the agent offers for the model in use. ←/→ move along it.
#[component]
fn EffortRow(
    live: Memo<Option<AgentOptionsState>>,
    /// A pick has not answered yet: the levels take no other.
    pending: Signal<bool>,
    on_pick: Callback<(AgentOptionKind, String)>,
    /// With no model list there is no search field to take focus.
    focus_on_open: bool,
) -> impl IntoView {
    let row_ref = NodeRef::<leptos::html::Div>::new();
    let effort = Memo::new(move |_| live.try_get().flatten().and_then(|options| options.effort));

    let on_keydown = move |event: web_sys::KeyboardEvent| {
        let Some(select) = effort.get_untracked() else {
            return;
        };
        if let Some(value) = neighbouring_level(&select, &event.key()) {
            event.prevent_default();
            on_pick.run((AgentOptionKind::Effort, value));
        }
    };
    // Focus stays on the level in use as the agent's answers arrive.
    #[cfg(not(target_arch = "wasm32"))]
    let _ = focus_on_open;
    #[cfg(target_arch = "wasm32")]
    Effect::new(move |previous: Option<()>| {
        use wasm_bindgen::JsCast;

        let _ = effort.get();
        let Some(row) = row_ref.get_untracked() else {
            return;
        };
        let focused_here = web_sys::window()
            .and_then(|window| window.document())
            .and_then(|document| document.active_element())
            .is_some_and(|element| row.contains(Some(&element)));
        if (focused_here || (focus_on_open && previous.is_none()))
            && let Ok(Some(level)) = row.query_selector("[aria-checked=\"true\"]")
            && let Ok(level) = level.dyn_into::<web_sys::HtmlElement>()
        {
            let _ = level.focus();
        }
    });

    move || {
        effort.get().map(|select| {
            let current = select.current.value.clone();
            view! {
                <div class="shrink-0 border-t border-border px-3 py-2">
                    <div class="pb-1 text-xs text-muted-foreground">"Effort"</div>
                    <div
                        node_ref=row_ref
                        class="group flex flex-wrap gap-1"
                        role="radiogroup"
                        aria-label="Effort"
                        aria-disabled=move || pending.try_get().unwrap_or_default().to_string()
                        on:keydown=on_keydown
                    >
                        {select.groups.iter().flat_map(|group| group.values.clone()).map(|level| {
                            let checked = level.value == current;
                            let value = level.value.clone();
                            view! {
                                <button
                                    type="button"
                                    role="radio"
                                    class=format!(
                                        "{LEVEL_CLASS} {}",
                                        if checked { "bg-secondary text-foreground" } else { "text-muted-foreground hover:bg-secondary" }
                                    )
                                    aria-checked=checked.to_string()
                                    tabindex=if checked { "0" } else { "-1" }
                                    data-value=level.value.clone()
                                    on:click=move |_| on_pick.run((AgentOptionKind::Effort, value.clone()))
                                >
                                    {level.name.clone()}
                                </button>
                            }
                        }).collect_view()}
                    </div>
                </div>
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kyomi_types::local_agent::AgentOptionGroup;

    fn value(id: &str) -> AgentOptionValue {
        AgentOptionValue {
            value: id.into(),
            name: id.to_uppercase(),
        }
    }

    fn select(current: &str, values: &[&str]) -> AgentOptionSelect {
        AgentOptionSelect {
            current: value(current),
            groups: vec![AgentOptionGroup {
                name: None,
                values: values.iter().map(|v| value(v)).collect(),
            }],
        }
    }

    fn live(model: &str, effort: &str) -> AgentOptionsView {
        AgentOptionsView::Live {
            options: AgentOptionsState {
                model: Some(select(model, &["a", "b"])),
                effort: Some(select(effort, &["low", "high"])),
            },
            message: None,
        }
    }

    fn chat(id: &str, is_new: bool) -> OptionsChat {
        OptionsChat {
            session_id: id.into(),
            agent_id: "agent".into(),
            is_new,
        }
    }

    fn sent(model: Option<&str>, effort: Option<&str>) -> Option<AgentChoicesFor> {
        Some(AgentChoicesFor {
            agent_id: "agent".into(),
            choices: AgentChoices {
                model: model.map(value),
                effort: effort.map(value),
            },
        })
    }

    #[test]
    fn a_new_chat_sends_everything_it_holds_with_the_pending_pick_in_place() {
        Owner::new().with(|| {
            let store = AgentOptionsStore::new();
            assert!(store.select(Some(chat("s", true))));
            assert_eq!(store.choices_for_send("s"), None);
            store.apply_view("s", live("a", "low"));
            assert_eq!(store.choices_for_send("s"), sent(Some("a"), Some("low")));
            assert!(store.begin_pick(AgentOptionKind::Model, "b").is_some());
            assert_eq!(store.choices_for_send("s"), sent(Some("b"), Some("low")));
        });
    }

    #[test]
    fn an_existing_chat_sends_only_an_unanswered_pick() {
        Owner::new().with(|| {
            let store = AgentOptionsStore::new();
            store.select(Some(chat("s", false)));
            store.apply_view("s", live("a", "low"));
            assert_eq!(store.choices_for_send("s"), None);
            store.begin_pick(AgentOptionKind::Effort, "high");
            assert_eq!(store.choices_for_send("s"), sent(None, Some("high")));
            store.finish_pick("s", Ok(live("a", "high")));
            assert_eq!(store.choices_for_send("s"), None);
        });
    }

    #[test]
    fn a_refusal_shows_its_message_unless_a_send_took_the_agent() {
        Owner::new().with(|| {
            let store = AgentOptionsStore::new();
            store.select(Some(chat("s", false)));
            store.apply_view("s", live("a", "low"));
            store.begin_pick(AgentOptionKind::Model, "b");
            store.finish_pick("s", Err(ServerFnError::new("busy")));
            assert_eq!(store.line.get_untracked().as_deref(), Some("busy"));

            store.begin_pick(AgentOptionKind::Model, "b");
            assert_eq!(store.line.get_untracked(), None);
            store.choices_for_send("s");
            store.finish_pick("s", Err(ServerFnError::new("busy")));
            assert_eq!(store.line.get_untracked(), None);
        });
    }

    #[test]
    fn sending_the_new_chat_keeps_its_state_and_another_chat_resets_it() {
        Owner::new().with(|| {
            let store = AgentOptionsStore::new();
            store.select(Some(chat("s", true)));
            store.apply_view("s", live("a", "low"));
            assert!(!store.select(Some(chat("s", false))));
            assert!(store.view.get_untracked().is_some());
            assert!(store.select(Some(chat("t", false))));
            assert!(store.view.get_untracked().is_none());
            store.apply_view("s", live("a", "low"));
            assert!(store.view.get_untracked().is_none());
        });
    }

    #[test]
    fn only_a_local_agent_chat_of_a_build_with_local_agents_has_a_control() {
        let local = || Some(ChatBackend::LocalAgent("agent".into()));
        let id = || Some("agent".to_string());
        assert_eq!(control_agent(true, true, None, local()), id());
        assert_eq!(control_agent(true, false, id(), None), id());
        // The Kyomi backend: an existing chat stores none, a new one has it selected.
        assert_eq!(control_agent(true, false, None, local()), None);
        assert_eq!(control_agent(true, true, None, Some(ChatBackend::Kyomi)), None);
        assert_eq!(control_agent(true, true, None, None), None);
        // A build without local agents.
        assert_eq!(control_agent(false, false, id(), local()), None);
        assert_eq!(control_agent(false, true, None, local()), None);
    }

    #[test]
    fn a_returned_draft_keeps_its_choices_and_another_new_chat_does_not() {
        Owner::new().with(|| {
            let store = AgentOptionsStore::new();
            store.select(Some(chat("s", true)));
            store.apply_view("s", live("b", "high"));
            store.select(Some(chat("s", false)));
            store.return_draft("s");
            assert!(store.select(Some(chat("t", true))));
            assert_eq!(store.choices_for_send("t"), sent(Some("b"), Some("high")));
            assert!(store.select(Some(chat("u", true))));
            assert_eq!(store.choices_for_send("u"), None);
        });
    }

    #[test]
    fn a_returned_draft_keeps_a_pick_that_had_not_answered() {
        Owner::new().with(|| {
            let store = AgentOptionsStore::new();
            store.select(Some(chat("s", true)));
            store.apply_view("s", live("a", "low"));
            store.begin_pick(AgentOptionKind::Model, "b");
            store.choices_for_send("s");
            store.select(Some(chat("s", false)));
            store.return_draft("s");
            assert!(store.select(Some(chat("t", true))));
            assert_eq!(store.choices_for_send("t"), sent(Some("b"), Some("low")));
        });
    }

    #[test]
    fn a_pending_pick_stops_the_popover_opening_but_not_closing() {
        assert!(may_toggle(true, false, false, false));
        assert!(!may_toggle(true, false, false, true));
        assert!(!may_toggle(true, false, true, false));
        assert!(may_toggle(false, false, false, true));
        assert!(may_toggle(false, false, true, false));
    }

    #[test]
    fn a_server_error_is_shown_without_the_frameworks_prefix() {
        Owner::new().with(|| {
            let store = AgentOptionsStore::new();
            store.select(Some(chat("s", false)));
            store.load_failed("s", &ServerFnError::new("The agent is busy"));
            assert_eq!(
                store.view.get_untracked(),
                Some(AgentOptionsView::Failed {
                    message: "The agent is busy".into()
                })
            );
            store.apply_view("s", live("a", "low"));
            store.begin_pick(AgentOptionKind::Model, "b");
            store.finish_pick("s", Err(ServerFnError::new("The agent is busy")));
            assert_eq!(store.line.get_untracked().as_deref(), Some("The agent is busy"));
        });
    }

    #[test]
    fn the_label_names_only_what_is_offered() {
        assert_eq!(
            control_label(&live("a", "low")),
            Some((Some("A".into()), Some("LOW".into())))
        );
        let only_effort = AgentOptionsView::Live {
            options: AgentOptionsState {
                model: None,
                effort: Some(select("low", &["low"])),
            },
            message: None,
        };
        assert_eq!(control_label(&only_effort), Some((None, Some("LOW".into()))));
        let neither = AgentOptionsView::Stored {
            choices: AgentChoices::default(),
        };
        assert_eq!(control_label(&neither), None);
        let failed = AgentOptionsView::Failed {
            message: "x".into(),
        };
        assert_eq!(control_label(&failed), None);
    }

    #[test]
    fn arrows_move_along_the_effort_levels() {
        let effort = select("low", &["low", "high"]);
        assert_eq!(neighbouring_level(&effort, "ArrowRight").as_deref(), Some("high"));
        assert_eq!(neighbouring_level(&effort, "ArrowLeft"), None);
        assert_eq!(neighbouring_level(&effort, "Tab"), None);
    }
}

#[cfg(all(test, feature = "ssr"))]
mod render_tests {
    use super::*;

    fn render(view: Option<AgentOptionsView>) -> String {
        Owner::new().with(|| {
            let store = AgentOptionsStore::new();
            store.select(Some(OptionsChat {
                session_id: "s".into(),
                agent_id: "agent".into(),
                is_new: false,
            }));
            if let Some(view) = view {
                store.apply_view("s", view);
            }
            view! {
                <LocalAgentOptionsControl
                    store=store
                    disabled=Signal::stored(false)
                    on_start=Callback::new(|()| {})
                    on_pick=Callback::new(|_| {})
                />
            }
            .to_html()
        })
    }

    fn stored(model: Option<&str>, effort: Option<&str>) -> AgentOptionsView {
        let value = |name: &str| AgentOptionValue {
            value: name.to_lowercase(),
            name: name.to_string(),
        };
        AgentOptionsView::Stored {
            choices: AgentChoices {
                model: model.map(value),
                effort: effort.map(value),
            },
        }
    }

    #[test]
    fn the_control_shows_the_model_and_effort_by_the_agents_names() {
        let html = render(Some(stored(Some("Opus"), Some("Medium"))));
        assert!(html.contains("agent-options-trigger"), "{html}");
        assert!(html.contains("Opus"), "{html}");
        assert!(html.contains("Medium"), "{html}");
    }

    #[test]
    fn an_agent_without_the_options_shows_no_control() {
        let html = render(Some(stored(None, None)));
        assert!(!html.contains("agent-options-trigger"), "{html}");
        assert!(!html.contains("<button"), "{html}");
    }

    #[test]
    fn a_failure_to_start_shows_its_message_in_the_controls_place() {
        let html = render(Some(AgentOptionsView::Failed {
            message: "Sign in to Test Agent".into(),
        }));
        assert!(html.contains("Sign in to Test Agent"), "{html}");
        assert!(!html.contains("agent-options-trigger"), "{html}");
    }
}
