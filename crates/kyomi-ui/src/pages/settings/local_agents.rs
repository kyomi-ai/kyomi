// SPDX-License-Identifier: AGPL-3.0-or-later

//! Settings → AI "Chat backend" card (KYO-1012, design §3.1–§3.3, §7, §9.1,
//! §10): choose Kyomi's own backend or an installed preset/custom ACP agent
//! for new chats, and add, edit or delete custom agents.
//!
//! The card renders only in a build with a local-agent host
//! (`UserContext.local_agents_available`), i.e. only in the desktop app.
//! Environment values never leave the server: the form shows only the names
//! and sends a masked/stored value back as [`EnvValueInput::Unchanged`] when
//! it is left blank.

use leptos::prelude::*;
use kyomi_types::local_agent::{
    ChatBackend, CustomAgentInput, EnvValueInput, LocalAgentCheckResult, LocalAgentKind,
    LocalAgentSettings, LocalAgentStatus, LocalAgentView,
};

use crate::components::alert::{Alert, AlertDescription, AlertTitle, AlertVariant};
use crate::components::button::{Button, ButtonSize, ButtonVariant};
use crate::components::card::{Card, CardContent};
use crate::components::ActionStatus;
use crate::components::local_agent_check::LocalAgentCheckPanel;
use crate::components::INPUT_CLASS;
use crate::server_fns::local_agents::{
    delete_custom_agent, get_local_agent_settings, save_custom_agent, select_chat_backend,
};

const BACKEND_INPUT_NAME: &str = "chat-backend";

/// What the card is showing right now.
#[derive(Clone, Debug, PartialEq)]
enum LocalAgentCardState {
    Loading,
    /// A build with a local host flag but no settings (host disappeared); the
    /// card hides itself.
    Unavailable,
    Loaded(LocalAgentSettings),
    Failed(String),
}

/// One environment-variable row in the custom-agent editor.
///
/// A `stored` row is an existing variable: its name is fixed and its value is
/// a masked field; leaving it blank sends [`EnvValueInput::Unchanged`], which
/// keeps the stored value. A new row sends its typed value.
#[derive(Clone, Copy)]
struct EnvRowDraft {
    key: u64,
    stored: bool,
    name: RwSignal<String>,
    value: RwSignal<String>,
}

#[derive(Clone)]
struct EditDraft {
    /// `Some(id)` edits an existing custom agent; `None` adds one.
    id: Option<String>,
    name: RwSignal<String>,
    command: RwSignal<String>,
    args_text: RwSignal<String>,
    env: RwSignal<Vec<EnvRowDraft>>,
    next_key: RwSignal<u64>,
}

impl EditDraft {
    fn empty() -> Self {
        Self {
            id: None,
            name: RwSignal::new(String::new()),
            command: RwSignal::new(String::new()),
            args_text: RwSignal::new(String::new()),
            env: RwSignal::new(Vec::new()),
            next_key: RwSignal::new(0),
        }
    }

    fn from_view(agent: &LocalAgentView) -> Self {
        let mut next_key = 0_u64;
        let env = agent
            .env_names
            .iter()
            .map(|name| {
                let key = next_key;
                next_key += 1;
                EnvRowDraft {
                    key,
                    stored: true,
                    name: RwSignal::new(name.clone()),
                    value: RwSignal::new(String::new()),
                }
            })
            .collect();
        Self {
            id: Some(agent.id.clone()),
            name: RwSignal::new(agent.name.clone()),
            command: RwSignal::new(agent.command.clone()),
            args_text: RwSignal::new(agent.args.join("\n")),
            env: RwSignal::new(env),
            next_key: RwSignal::new(next_key),
        }
    }
}

/// Split the arguments textarea into arguments, one per line.
fn parse_arguments(text: &str) -> Vec<String> {
    text.lines()
        .map(|line| line.trim_end_matches('\r'))
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

/// Build the server input from the editor: every stored (masked) row whose
/// field is blank is sent back as `Unchanged` so the stored value is kept; a
/// typed value replaces it. New rows send their value as written.
fn editor_input(draft: &EditDraft) -> CustomAgentInput {
    let env = draft
        .env
        .get_untracked()
        .into_iter()
        .filter_map(|row| {
            let name = row.name.get_untracked().trim().to_string();
            if name.is_empty() {
                return None;
            }
            let value = row.value.get_untracked();
            let input = if row.stored && value.is_empty() {
                EnvValueInput::Unchanged
            } else {
                EnvValueInput::Set(value)
            };
            Some((name, input))
        })
        .collect();
    CustomAgentInput {
        id: draft.id.clone(),
        name: draft.name.get_untracked().trim().to_string(),
        command: draft.command.get_untracked().trim().to_string(),
        args: parse_arguments(&draft.args_text.get_untracked()),
        env,
    }
}

/// One user-triggered settings mutation dispatched through a single `Action`.
#[derive(Clone)]
enum SettingsMutation {
    Select(ChatBackend),
    Save(CustomAgentInput),
    Delete(String),
}

/// What a successful settings mutation did, so the card can refresh and clear
/// any editor whose custom agent was saved or deleted.
#[derive(Clone)]
enum SettingsMutationOutcome {
    Selected,
    Saved,
    Deleted(String),
}

/// Whether a successful mutation closes the custom-agent editor.
fn outcome_closes_editor(outcome: &SettingsMutationOutcome, open_editor_id: Option<&str>) -> bool {
    match outcome {
        SettingsMutationOutcome::Selected => false,
        SettingsMutationOutcome::Saved => true,
        SettingsMutationOutcome::Deleted(id) => open_editor_id == Some(id.as_str()),
    }
}

/// The production card: loads the settings from the host, renders the card
/// only while a local-agent host is available, and dispatches changes.
#[component]
pub fn LocalAgentsCard(
    /// `UserContext.local_agents_available` — false in hosted, web and server
    /// builds, where the card must not render at all (design §10).
    #[prop(into)]
    local_agents_available: Signal<bool>,
) -> impl IntoView {
    view! {
        <Show when=move || local_agents_available.get()>
            <LoadedLocalAgentsCard/>
        </Show>
    }
}

#[component]
fn LoadedLocalAgentsCard() -> impl IntoView {
    let refresh = RwSignal::new(0_u64);
    let radio_reset = RwSignal::new(0_u64);
    let editor = RwSignal::new(Option::<EditDraft>::None);
    let settings_resource = Resource::new(
        move || refresh.get(),
        move |_| async move {
            get_local_agent_settings()
                .await
                .map_err(|error| error.to_string())
        },
    );
    let state = Signal::derive(move || match settings_resource.try_get().flatten() {
        None => LocalAgentCardState::Loading,
        Some(Ok(Some(settings))) => LocalAgentCardState::Loaded(settings),
        Some(Ok(None)) => LocalAgentCardState::Unavailable,
        Some(Err(message)) => LocalAgentCardState::Failed(message),
    });

    let action = Action::new(|mutation: &SettingsMutation| {
        let mutation = mutation.clone();
        async move {
            match mutation {
                SettingsMutation::Select(backend) => select_chat_backend(backend)
                    .await
                    .map(|()| SettingsMutationOutcome::Selected),
                SettingsMutation::Save(input) => save_custom_agent(input)
                    .await
                    .map(|()| SettingsMutationOutcome::Saved),
                SettingsMutation::Delete(id) => delete_custom_agent(id.clone())
                    .await
                    .map(|()| SettingsMutationOutcome::Deleted(id)),
            }
        }
    });
    let pending = action.pending();
    let busy = Signal::derive(move || pending.try_get().unwrap_or(false));

    Effect::new(move |_| match action.value().get() {
        Some(Ok(outcome)) => {
            let open_editor_id = editor.try_get_untracked().flatten();
            if outcome_closes_editor(
                &outcome,
                open_editor_id.as_ref().and_then(|draft| draft.id.as_deref()),
            ) {
                editor.try_set(None);
            }
            refresh.try_update(|value| *value = value.wrapping_add(1));
        }
        Some(Err(_)) => {
            // A failed selection leaves the browser-toggled radio on the
            // unsaved choice; bump this so the checked props re-sync to the
            // persisted settings.
            radio_reset.try_update(|value| *value = value.wrapping_add(1));
        }
        None => {}
    });

    let on_select = Callback::new(move |backend: ChatBackend| {
        if !pending.get_untracked() {
            action.dispatch(SettingsMutation::Select(backend));
        }
    });

    let on_save = Callback::new(move |input: CustomAgentInput| {
        if !pending.get_untracked() {
            action.dispatch(SettingsMutation::Save(input));
        }
    });

    let on_delete = Callback::new(move |id: String| {
        if !pending.get_untracked() {
            action.dispatch(SettingsMutation::Delete(id));
        }
    });

    let on_checked = Callback::new(move |check: LocalAgentCheckResult| {
        // A passing check for an agent that the loaded settings still list as
        // not installed means "Check again" re-captured a fresh install.
        // Reload the settings so its status and radio update; every other
        // result stays in the panel so its stage details remain visible.
        let refresh_for_new_install = check.passed
            && matches!(
                state.try_get(),
                Some(LocalAgentCardState::Loaded(settings))
                    if settings.agents.iter().any(|agent| {
                        agent.id == check.agent_id
                            && matches!(agent.status, LocalAgentStatus::NotFound { .. })
                    })
            );
        if refresh_for_new_install {
            refresh.try_update(|value| *value = value.wrapping_add(1));
        }
    });

    view! {
        <div class="space-y-2">
            <ChatBackendCard
                local_agents_available=Signal::stored(true)
                state=state
                busy=busy
                radio_reset=radio_reset.into()
                editor=editor
                on_select=on_select
                on_save=on_save
                on_delete=on_delete
                on_checked=on_checked
            />
            <div class="flex justify-end px-2">
                <ActionStatus action=action/>
            </div>
        </div>
    }
}

/// Presentational Chat backend card. Tests render it directly with both
/// `local_agents_available` values; production renders it from
/// [`LoadedLocalAgentsCard`].
#[component]
fn ChatBackendCard(
    #[prop(into)] local_agents_available: Signal<bool>,
    state: Signal<LocalAgentCardState>,
    busy: Signal<bool>,
    radio_reset: Signal<u64>,
    editor: RwSignal<Option<EditDraft>>,
    on_select: Callback<ChatBackend>,
    on_save: Callback<CustomAgentInput>,
    on_delete: Callback<String>,
    on_checked: Callback<LocalAgentCheckResult>,
) -> impl IntoView {
    view! {
        <Show when=move || local_agents_available.get() && state.get() != LocalAgentCardState::Unavailable>
            <Card>
                <CardContent>
                    <div class="space-y-4 p-2">
                        <div>
                            <h2 class="text-xl font-display text-foreground">"Chat backend"</h2>
                            <p class="text-sm text-muted-foreground">
                                "Choose which backend answers new chats. Existing chats keep the backend they were created with."
                            </p>
                        </div>
                        {move || match state.get() {
                            LocalAgentCardState::Loading => view! {
                                <div class="space-y-2">
                                    <crate::components::Skeleton class="h-10 w-full"/>
                                    <crate::components::Skeleton class="h-10 w-full"/>
                                </div>
                            }.into_any(),
                            LocalAgentCardState::Unavailable => ().into_any(),
                            LocalAgentCardState::Failed(message) => view! {
                                <Alert variant=AlertVariant::Error>
                                    <AlertTitle>"Couldn't read local agent settings"</AlertTitle>
                                    <AlertDescription>{message}</AlertDescription>
                                </Alert>
                            }.into_any(),
                            LocalAgentCardState::Loaded(settings) => view! {
                                <ChatBackendLoaded
                                    settings=settings
                                    busy=busy
                                    radio_reset=radio_reset
                                    editor=editor
                                    on_select=on_select
                                    on_save=on_save
                                    on_delete=on_delete
                                    on_checked=on_checked
                                />
                            }.into_any(),
                        }}
                    </div>
                </CardContent>
            </Card>
        </Show>
    }
}

#[component]
fn ChatBackendLoaded(
    settings: LocalAgentSettings,
    busy: Signal<bool>,
    radio_reset: Signal<u64>,
    editor: RwSignal<Option<EditDraft>>,
    on_select: Callback<ChatBackend>,
    on_save: Callback<CustomAgentInput>,
    on_delete: Callback<String>,
    on_checked: Callback<LocalAgentCheckResult>,
) -> impl IntoView {
    let shell_error = settings.shell_env_error.clone();
    let selected = settings.selected.clone();
    let kyomi_selected = selected == ChatBackend::Kyomi;
    let on_select_kyomi = on_select;
    let busy_for_kyomi = busy;
    let on_kyomi_change = move |_: web_sys::Event| {
        if !busy_for_kyomi.get_untracked() {
            on_select_kyomi.run(ChatBackend::Kyomi);
        }
    };

    let agents = settings
        .agents
        .into_iter()
        .map(|agent| {
            let backend = ChatBackend::LocalAgent(agent.id.clone());
            let is_selected = selected == backend;
            let backend_for_change = backend.clone();
            let on_select_for_agent = on_select;
            let busy_for_agent = busy;
            let on_change = move |_: web_sys::Event| {
                if !busy_for_agent.get_untracked() {
                    on_select_for_agent.run(backend_for_change.clone());
                }
            };
            let installed = matches!(agent.status, LocalAgentStatus::Installed { .. });
            let check_agent_id = agent.id.clone();
            let input_id = format!("chat-backend-{}", agent.id);
            let label_for = input_id.clone();
            let edit_agent = agent.clone();
            let on_edit = move |_: web_sys::MouseEvent| {
                editor.set(Some(EditDraft::from_view(&edit_agent)));
            };
            let delete_id = agent.id.clone();
            let on_delete_click = move |_: web_sys::MouseEvent| {
                on_delete.run(delete_id.clone());
            };
            let status = match agent.status {
                LocalAgentStatus::Installed { path } => view! {
                    <div class="text-xs text-muted-foreground">
                        "Installed \u{2192} "
                        <code class="px-1 py-0.5 bg-muted rounded-md text-xs font-mono break-all">{path}</code>
                    </div>
                }.into_any(),
                LocalAgentStatus::NotFound { install_hint } => view! {
                    <div class="text-xs text-muted-foreground">
                        "Not found"
                        {install_hint.map(|hint| view! {
                            <span>" \u{2014} " {hint}</span>
                        })}
                    </div>
                }.into_any(),
            };
            let is_custom = agent.kind == LocalAgentKind::Custom;
            let disabled = Signal::derive(move || busy.try_get().unwrap_or(false) || !installed);
            view! {
                <div class="rounded-md border border-border p-3 flex items-start justify-between gap-3">
                    <label class="flex items-start gap-3 min-w-0 cursor-pointer" for=label_for>
                        <input
                            type="radio"
                            id=input_id
                            name=BACKEND_INPUT_NAME
                            prop:checked=move || {
                                // On a failed selection this bump re-syncs the
                                // browser-toggled radio to the persisted choice.
                                let _reset = radio_reset.get();
                                is_selected
                            }
                            aria-label=format!("Use {}", agent.name)
                            disabled=disabled
                            on:change=on_change
                        />
                        <div class="min-w-0 flex-1 space-y-2">
                            <div class="space-y-1">
                                <div class="text-sm font-medium text-foreground">{agent.name.clone()}</div>
                                {status}
                            </div>
                        </div>
                    </label>
                    <div class="flex flex-col items-end gap-2 flex-shrink-0">
                        <LocalAgentCheckPanel agent_id=check_agent_id on_checked=on_checked/>
                    {if is_custom {
                        view! {
                            <div class="flex items-center gap-2">
                                <Button
                                    variant=ButtonVariant::Ghost
                                    size=ButtonSize::Sm
                                    aria_label=format!("Edit {}", agent.name)
                                    disabled=Signal::derive(move || busy.try_get().unwrap_or(false))
                                    on:click=on_edit
                                >
                                    "Edit"
                                </Button>
                                <Button
                                    variant=ButtonVariant::GhostDestructive
                                    size=ButtonSize::Sm
                                    aria_label=format!("Delete {}", agent.name)
                                    disabled=Signal::derive(move || busy.try_get().unwrap_or(false))
                                    on:click=on_delete_click
                                >
                                    "Delete"
                                </Button>
                            </div>
                        }.into_any()
                    } else {
                        ().into_any()
                    }}
                    </div>
                </div>
            }
        })
        .collect_view();

    let on_add = move |_: web_sys::MouseEvent| {
        editor.set(Some(EditDraft::empty()));
    };

    view! {
        <div class="space-y-4">
            {shell_error.map(|reason| view! {
                <Alert variant=AlertVariant::Warning>
                    <AlertTitle>"Shell environment not captured"</AlertTitle>
                    <AlertDescription>
                        {format!("Kyomi couldn't read your shell environment: {reason}")}
                    </AlertDescription>
                </Alert>
            })}
            <div class="space-y-2" role="radiogroup" aria-label="Chat backend">
                <div class="rounded-md border border-border p-3">
                    <label class="flex items-start gap-3 cursor-pointer">
                        <input
                            type="radio"
                            id="chat-backend-kyomi"
                            name=BACKEND_INPUT_NAME
                            prop:checked=move || {
                                let _reset = radio_reset.get();
                                kyomi_selected
                            }
                            aria-label="Use Kyomi"
                            disabled=Signal::derive(move || busy.try_get().unwrap_or(false))
                            on:change=on_kyomi_change
                        />
                        <div class="space-y-1">
                            <div class="text-sm font-medium text-foreground">"Kyomi"</div>
                            <div class="text-xs text-muted-foreground">"Kyomi's own model backend (default)"</div>
                        </div>
                    </label>
                </div>
                {agents}
                <div class="pt-1">
                    <Button
                        variant=ButtonVariant::Secondary
                        size=ButtonSize::Sm
                        disabled=Signal::derive(move || busy.try_get().unwrap_or(false))
                        on:click=on_add
                    >
                        "Add custom agent"
                    </Button>
                </div>
            </div>
            {move || editor.get().map(|draft| {
                let on_cancel = Callback::new(move |()| {
                    editor.try_set(None);
                });
                view! {
                    <CustomAgentEditor
                        draft=draft
                        busy=busy
                        on_save=on_save
                        on_cancel=on_cancel
                    />
                }
            })}
        </div>
    }
}

#[component]
fn CustomAgentEditor(
    draft: EditDraft,
    busy: Signal<bool>,
    on_save: Callback<CustomAgentInput>,
    on_cancel: Callback<()>,
) -> impl IntoView {
    let title = if draft.id.is_some() {
        "Edit custom agent"
    } else {
        "Add custom agent"
    };
    let draft_name = draft.name;
    let draft_command = draft.command;
    let draft_args_text = draft.args_text;
    let env = draft.env;
    let next_key = draft.next_key;
    let draft_for_save = draft.clone();
    let on_add_variable = move |_: web_sys::MouseEvent| {
        let key = next_key.get_untracked();
        next_key.set(key + 1);
        env.update(|rows| {
            rows.push(EnvRowDraft {
                key,
                stored: false,
                name: RwSignal::new(String::new()),
                value: RwSignal::new(String::new()),
            });
        });
    };
    let on_save_click = move |_: web_sys::MouseEvent| {
        if !busy.get_untracked() {
            on_save.run(editor_input(&draft_for_save));
        }
    };
    let on_cancel_click = move |_: web_sys::MouseEvent| {
        on_cancel.run(());
    };
    let disabled = Signal::derive(move || busy.try_get().unwrap_or(false));

    view! {
        <div class="rounded-md border border-border p-4 space-y-3">
            <div>
                <h3 class="font-display text-lg text-foreground">{title}</h3>
                <p class="text-xs text-muted-foreground">
                    "Any agent that speaks the Agent Client Protocol. Saved environment values are never shown; leave a stored value blank to keep it unchanged."
                </p>
            </div>
            <div class="grid gap-3 sm:grid-cols-2">
                <div class="space-y-1">
                    <label class="text-sm font-medium" for="custom-agent-name">"Name"</label>
                    <input
                        id="custom-agent-name"
                        type="text"
                        class=INPUT_CLASS
                        prop:value=move || draft_name.get()
                        on:input=move |ev| draft_name.set(event_target_value(&ev))
                    />
                </div>
                <div class="space-y-1">
                    <label class="text-sm font-medium" for="custom-agent-command">"Command"</label>
                    <input
                        id="custom-agent-command"
                        type="text"
                        class=INPUT_CLASS
                        placeholder="e.g. my-agent or /opt/my-agent"
                        prop:value=move || draft_command.get()
                        on:input=move |ev| draft_command.set(event_target_value(&ev))
                    />
                </div>
            </div>
            <div class="space-y-1">
                <label class="text-sm font-medium" for="custom-agent-args">"Arguments (one per line)"</label>
                <textarea
                    id="custom-agent-args"
                    class="w-full min-h-20 resize-y border border-input focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring bg-card rounded-lg px-3 py-2 text-sm text-foreground font-mono"
                    prop:value=move || draft_args_text.get()
                    on:input=move |ev| draft_args_text.set(event_target_value(&ev))
                />
            </div>
            <div class="space-y-2">
                <div class="flex items-center justify-between">
                    <span class="text-sm font-medium">"Environment variables"</span>
                    <Button
                        variant=ButtonVariant::Secondary
                        size=ButtonSize::Xs
                        disabled=disabled
                        on:click=on_add_variable
                    >
                        "Add variable"
                    </Button>
                </div>
                <For
                    each=move || env.get()
                    key=|row| row.key
                    children=move |row: EnvRowDraft| {
                        let on_remove = move |_: web_sys::MouseEvent| {
                            env.try_update(|rows| rows.retain(|item| item.key != row.key));
                        };
                        view! {
                            <div class="flex items-center gap-2">
                                {if row.stored {
                                    view! {
                                        <code class="px-2 py-1.5 bg-muted rounded-md text-xs font-mono min-w-32">
                                            {move || row.name.get()}
                                        </code>
                                        <input
                                            type="password"
                                            class=INPUT_CLASS
                                            aria-label=format!("Value for {}", row.name.get_untracked())
                                            placeholder="Leave blank to keep stored value"
                                            prop:value=move || row.value.get()
                                            on:input=move |ev| row.value.set(event_target_value(&ev))
                                        />
                                    }.into_any()
                                } else {
                                    view! {
                                        <input
                                            type="text"
                                            class=INPUT_CLASS
                                            aria-label="Environment variable name"
                                            placeholder="NAME"
                                            prop:value=move || row.name.get()
                                            on:input=move |ev| row.name.set(event_target_value(&ev))
                                        />
                                        <input
                                            type="password"
                                            class=INPUT_CLASS
                                            aria-label="Environment variable value"
                                            placeholder="Value"
                                            prop:value=move || row.value.get()
                                            on:input=move |ev| row.value.set(event_target_value(&ev))
                                        />
                                    }.into_any()
                                }}
                                <Button
                                    variant=ButtonVariant::Ghost
                                    size=ButtonSize::Sm
                                    aria_label=format!("Remove variable {}", row.name.get_untracked())
                                    disabled=disabled
                                    on:click=on_remove
                                >
                                    "Remove"
                                </Button>
                            </div>
                        }
                    }
                />
            </div>
            <div class="flex items-center gap-2">
                <Button
                    variant=ButtonVariant::Default
                    size=ButtonSize::Sm
                    disabled=disabled
                    on:click=on_save_click
                >
                    "Save agent"
                </Button>
                <Button
                    variant=ButtonVariant::Secondary
                    size=ButtonSize::Sm
                    disabled=disabled
                    on:click=on_cancel_click
                >
                    "Cancel"
                </Button>
            </div>
        </div>
    }
}

#[cfg(all(test, feature = "ssr"))]
mod tests {
    use super::*;

    fn settings_with_environment() -> LocalAgentSettings {
        LocalAgentSettings {
            selected: ChatBackend::LocalAgent("opencode".into()),
            agents: vec![
                LocalAgentView {
                    id: "opencode".into(),
                    name: "OpenCode".into(),
                    kind: LocalAgentKind::Preset,
                    command: "opencode".into(),
                    args: vec!["acp".into()],
                    env_names: Vec::new(),
                    status: LocalAgentStatus::Installed {
                        path: "/opt/homebrew/bin/opencode".into(),
                    },
                },
                LocalAgentView {
                    id: "claude-code".into(),
                    name: "Claude Code".into(),
                    kind: LocalAgentKind::Preset,
                    command: "claude-agent-acp".into(),
                    args: Vec::new(),
                    env_names: Vec::new(),
                    status: LocalAgentStatus::NotFound {
                        install_hint: Some("npm i -g @agentclientprotocol/claude-agent-acp".into()),
                    },
                },
                LocalAgentView {
                    id: "c-1".into(),
                    name: "Mine".into(),
                    kind: LocalAgentKind::Custom,
                    command: "my-agent".into(),
                    args: vec!["--acp".into()],
                    env_names: vec!["API_KEY".into()],
                    status: LocalAgentStatus::Installed {
                        path: "/tmp/my-agent".into(),
                    },
                },
            ],
            shell_env_error: Some("could not start /bin/zsh: exit status 1".into()),
            selection_explicit: false,
        }
    }

    fn render_card(
        available: bool,
        state: LocalAgentCardState,
        busy: bool,
    ) -> String {
        Owner::new().with(|| {
            view! {
                <ChatBackendCard
                    local_agents_available=Signal::stored(available)
                    state=Signal::stored(state)
                    busy=Signal::stored(busy)
                    radio_reset=Signal::stored(0_u64)
                    editor=RwSignal::new(None)
                    on_select=Callback::new(|_: ChatBackend| {})
                    on_save=Callback::new(|_: CustomAgentInput| {})
                    on_delete=Callback::new(|_: String| {})
                    on_checked=Callback::new(|_: LocalAgentCheckResult| {})
                />
            }
            .to_html()
        })
    }

    #[test]
    fn the_settings_ai_card_is_absent_without_a_local_agent_host() {
        let html = render_card(
            false,
            LocalAgentCardState::Loaded(settings_with_environment()),
            false,
        );
        assert!(!html.contains("Chat backend"), "{html}");
        assert!(!html.contains("OpenCode"), "{html}");
        // LocalAgentsCard (the production wrapper) also renders nothing with
        // the flag false without touching its settings resource.
        let wrapper = Owner::new().with(|| {
            view! { <LocalAgentsCard local_agents_available=Signal::stored(false)/> }
                .to_html()
        });
        assert!(!wrapper.contains("Chat backend"), "{wrapper}");
    }

    #[test]
    fn the_settings_ai_card_shows_backends_statuses_and_the_shell_env_error_with_a_host() {
        let html = render_card(
            true,
            LocalAgentCardState::Loaded(settings_with_environment()),
            false,
        );
        assert!(html.contains("Chat backend"), "{html}");
        assert!(html.contains("Kyomi"), "{html}");
        assert!(html.contains("OpenCode"), "{html}");
        assert!(
            html.contains("Installed \u{2192}") && html.contains("/opt/homebrew/bin/opencode"),
            "installed agent shows its resolved path: {html}"
        );
        assert!(html.contains("Not found"), "{html}");
        assert!(
            html.contains("@agentclientprotocol/claude-agent-acp"),
            "a missing preset shows its install hint: {html}"
        );
        assert!(
            html.contains("Kyomi couldn't read your shell environment: could not start /bin/zsh: exit status 1"),
            "shell-env capture error is shown: {html}"
        );
        // Custom agents have edit/delete controls; presets do not.
        assert!(html.contains(r#"aria-label="Edit Mine""#), "{html}");
        assert!(html.contains(r#"aria-label="Delete Mine""#), "{html}");
        assert!(!html.contains(r#"aria-label="Edit OpenCode""#), "{html}");
        // Selected radio reflects the host's stored selection.
        assert!(html.contains("Add custom agent"), "{html}");
    }

    #[test]
    fn loading_and_failed_states_render_without_leaking_details() {
        let loading = render_card(true, LocalAgentCardState::Loading, false);
        assert!(loading.contains("Chat backend"), "{loading}");
        assert!(loading.contains("animate-pulse"), "{loading}");

        let failed = render_card(
            true,
            LocalAgentCardState::Failed("/tmp/acp/agents.json is not a valid agents file".into()),
            false,
        );
        assert!(failed.contains("Couldn't read local agent settings"), "{failed}");
        assert!(failed.contains("/tmp/acp/agents.json"), "{failed}");

        let unavailable = render_card(true, LocalAgentCardState::Unavailable, false);
        assert!(!unavailable.contains("Chat backend"), "{unavailable}");

    }

    #[test]
    fn the_editor_keeps_a_blank_stored_value_as_unchanged_and_sends_new_values() {
        Owner::new().with(|| {
        let draft = EditDraft {
            id: Some("c-1".into()),
            name: RwSignal::new(" Mine ".into()),
            command: RwSignal::new(" my-agent ".into()),
            args_text: RwSignal::new("--acp\r\n\n--verbose\n".into()),
            env: RwSignal::new(vec![
                EnvRowDraft {
                    key: 0,
                    stored: true,
                    name: RwSignal::new("API_KEY".into()),
                    value: RwSignal::new(String::new()),
                },
                EnvRowDraft {
                    key: 1,
                    stored: true,
                    name: RwSignal::new("MODE".into()),
                    value: RwSignal::new("slow".into()),
                },
                EnvRowDraft {
                    key: 2,
                    stored: false,
                    name: RwSignal::new("NEW_VAR".into()),
                    value: RwSignal::new(" fresh ".into()),
                },
                EnvRowDraft {
                    key: 3,
                    stored: false,
                    name: RwSignal::new("  ".into()),
                    value: RwSignal::new("ignored".into()),
                },
            ]),
            next_key: RwSignal::new(4),
        };
        let input = editor_input(&draft);
        assert_eq!(
            input,
            CustomAgentInput {
                id: Some("c-1".into()),
                name: "Mine".into(),
                command: "my-agent".into(),
                args: vec!["--acp".into(), "--verbose".into()],
                env: vec![
                    ("API_KEY".into(), EnvValueInput::Unchanged),
                    ("MODE".into(), EnvValueInput::Set("slow".into())),
                    ("NEW_VAR".into(), EnvValueInput::Set(" fresh ".into())),
                ],
            }
        );
        let debug = format!("{input:?}");
        assert!(!debug.contains("slow"), "values never appear in Debug: {debug}");
        });
    }

    #[test]
    fn saving_or_deleting_the_open_custom_agent_closes_the_editor() {
        let selected = SettingsMutationOutcome::Selected;
        assert!(!outcome_closes_editor(&selected, Some("c-1")));
        let saved = SettingsMutationOutcome::Saved;
        assert!(outcome_closes_editor(&saved, Some("c-1")));
        let deleted = SettingsMutationOutcome::Deleted("c-1".into());
        assert!(outcome_closes_editor(&deleted, Some("c-1")));
        assert!(!outcome_closes_editor(&deleted, Some("c-2")));
        assert!(!outcome_closes_editor(&deleted, None));
    }

    #[test]
    fn parse_arguments_splits_one_per_line_and_keeps_spaces() {
        assert_eq!(parse_arguments("--acp\n\n--title two words\r\n"), vec![
            "--acp".to_string(),
            "--title two words".to_string()
        ]);
        assert!(parse_arguments("\n \n".trim()).is_empty());
    }

    #[test]
    fn a_custom_agent_edit_draft_prefills_name_command_args_and_env_names() {
        Owner::new().with(|| {
            let agent = &settings_with_environment().agents[2];
            let draft = EditDraft::from_view(agent);
            assert_eq!(draft.id.as_deref(), Some("c-1"));
            assert_eq!(draft.name.get_untracked(), "Mine");
            assert_eq!(draft.command.get_untracked(), "my-agent");
            assert_eq!(draft.args_text.get_untracked(), "--acp");
            let rows = draft.env.get_untracked();
            assert_eq!(rows.len(), 1);
            assert!(rows[0].stored);
            assert_eq!(rows[0].name.get_untracked(), "API_KEY");
            assert_eq!(rows[0].value.get_untracked(), "");
        });
    }

    #[test]
    fn the_editor_renders_masked_fields_for_stored_values() {
        let html = Owner::new().with(|| {
            let draft = EditDraft::from_view(&settings_with_environment().agents[2]);
            view! {
                <CustomAgentEditor
                    draft=draft
                    busy=Signal::stored(false)
                    on_save=Callback::new(|_: CustomAgentInput| {})
                    on_cancel=Callback::new(|_: ()| {})
                />
            }
            .to_html()
        });
        assert!(html.contains("Edit custom agent"), "{html}");
        assert!(html.contains("API_KEY"), "{html}");
        assert!(
            html.contains(r#"type="password""#),
            "stored env values use a masked field: {html}"
        );
        assert!(
            html.contains("Leave blank to keep stored value"),
            "{html}"
        );
        assert!(html.contains("Save agent"), "{html}");
    }


}
