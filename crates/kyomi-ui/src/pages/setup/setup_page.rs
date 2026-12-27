// SPDX-License-Identifier: AGPL-3.0-or-later

//! Desktop guided setup checklist (KYO-1029).
//!
//! Three live-status items: Chat agent, Data, and Try it. Items can be done in
//! any order and the checklist can be dismissed. Personal mode only for the
//! agent item; hosted/self-hosted builds expose only the MCP instructions.

use leptos::prelude::*;
use leptos_router::hooks::use_navigate;
use leptos_router::NavigateOptions;
use phosphor_leptos::{Icon, IconWeight};

use kyomi_types::local_agent::{
    ChatBackend, LocalAgentCheckResult, LocalAgentSettings, LocalAgentStatus,
};

use crate::components::local_agent_check::LocalAgentCheckPanel;
use crate::components::{
    Alert, AlertDescription, AlertVariant, Button, ButtonSize, ButtonVariant, Card, CardContent,
    CardDescription, CardHeader, CardTitle, Spinner,
};
use crate::pages::settings::connect_deployment::CopyButton;
use crate::query_cache::QueryCache;
use crate::pages::settings::datasources::DatasourceCreateForm;
use crate::server_fns::datasources::{DatasourceResult, list_datasources};
use crate::server_fns::local_agents::{get_local_agent_settings, select_chat_backend};
use crate::server_fns::setup::{dismiss_setup, get_setup_checklist, SetupChecklist};
#[cfg(target_arch = "wasm32")]
use crate::pages::settings::datasources::{
    CATALOG_REFRESH_IDLE_GRACE_POLLS, CATALOG_REFRESH_MAX_POLLS,
    CATALOG_REFRESH_POLL_INTERVAL_MS,
};
#[cfg(target_arch = "wasm32")]
use crate::server_fns::sql_editor::get_catalog_refresh_status;

#[cfg(target_arch = "wasm32")]
const SETUP_INDEXING_POLL_INTERVAL_MS: u32 = 1_000;
#[cfg(target_arch = "wasm32")]
const SETUP_INDEXING_MAX_POLLS: u32 =
    (CATALOG_REFRESH_MAX_POLLS * CATALOG_REFRESH_POLL_INTERVAL_MS) / SETUP_INDEXING_POLL_INTERVAL_MS;
#[cfg(target_arch = "wasm32")]
const SETUP_INDEXING_IDLE_GRACE_POLLS: u32 =
    (CATALOG_REFRESH_IDLE_GRACE_POLLS * CATALOG_REFRESH_POLL_INTERVAL_MS)
        / SETUP_INDEXING_POLL_INTERVAL_MS;

/// Which surface `/setup` shows: the three-item personal checklist, or only
/// the MCP instructions on hosted/self-hosted builds (KYO-1029).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SetupSurface {
    PersonalChecklist,
    McpOnly,
}

fn setup_surface(personal_mode: bool) -> SetupSurface {
    if personal_mode {
        SetupSurface::PersonalChecklist
    } else {
        SetupSurface::McpOnly
    }
}

/// Guided setup checklist page at `/setup`.
///
/// Only the initial load sits in a Suspense boundary; subsequent refreshes
/// update signals in the already-mounted children so an in-progress datasource
/// form or check result is never torn down by a sibling item's update.
#[component]
pub fn SetupPage() -> impl IntoView {
    let initial = Resource::new(|| (), |_| get_setup_checklist());
    view! {
        <Transition fallback=move || view! {
            <div class="flex items-center justify-center min-h-[60vh]">
                <img src="/kyomi_animated_logo.svg" alt="Processing" class="w-12 h-12"/>
            </div>
        }>
            {move || Suspend::new(async move {
                match initial.await {
                    Err(error) => view! {
                        <div class="p-6">
                            <Alert variant=AlertVariant::Error>
                                <AlertDescription>
                                    {format!("Couldn't load setup status: {error}")}
                                </AlertDescription>
                            </Alert>
                        </div>
                    }.into_any(),
                    Ok(state) if setup_surface(state.personal_mode) == SetupSurface::McpOnly => view! {
                        <div class="max-w-3xl mx-auto p-4 md:p-8 space-y-6">
                            <div>
                                <h1 class="text-3xl font-display text-foreground">"Use Kyomi from another tool"</h1>
                                <p class="text-sm text-muted-foreground mt-2">
                                    "Add Kyomi as an MCP server so your AI assistant can query your data."
                                </p>
                            </div>
                            <McpInstructions/>
                        </div>
                    }.into_any(),
                    Ok(state) => view! { <SetupChecklistBody initial=state/> }.into_any(),
                }
            })}
        </Transition>
    }
}

#[component]
fn SetupChecklistBody(initial: SetupChecklist) -> impl IntoView {
    let personal_mode = initial.personal_mode;
    let chat_agent_done = RwSignal::new(initial.chat_agent_done);
    let data_done = RwSignal::new(initial.data_done);
    let try_it_done = RwSignal::new(initial.try_it_done);
    let completed = RwSignal::new(initial.completed);
    let dismissed = RwSignal::new(initial.dismissed);
    let refresh_generation = RwSignal::new(0_u64);
    let created_datasource = RwSignal::new(Option::<DatasourceResult>::None);

    let reload = Callback::new(move |()| {
        let generation = refresh_generation
            .try_get_untracked()
            .map(|generation| generation.wrapping_add(1))
            .unwrap_or(0);
        if refresh_generation.try_set(generation).is_some() {
            return;
        }
        #[cfg(target_arch = "wasm32")]
        leptos::task::spawn_local(async move {
            let result = get_setup_checklist().await;
            if refresh_generation.try_get_untracked() != Some(generation) {
                return;
            }
            match result {
                Ok(state) => {
                    let _ = chat_agent_done.try_set(state.chat_agent_done);
                    let _ = data_done.try_set(state.data_done);
                    let _ = try_it_done.try_set(state.try_it_done);
                    let _ = completed.try_set(state.completed);
                    let _ = dismissed.try_set(state.dismissed);
                }
                Err(error) => {
                    leptos::logging::warn!("Couldn't refresh setup status: {error}");
                }
            }
        });
        #[cfg(not(target_arch = "wasm32"))]
        let _ = (
            chat_agent_done,
            data_done,
            try_it_done,
            completed,
            dismissed,
        );
    });

    let navigate = use_navigate();
    let dismiss = Action::new(|_: &()| async move { dismiss_setup().await });
    let dismiss_navigate = navigate.clone();
    Effect::new(move |_| {
        if matches!(dismiss.value().try_get().flatten(), Some(Ok(()))) {
            let _ = dismissed.try_set(true);
            #[cfg(target_arch = "wasm32")]
            if let Some(window) = web_sys::window()
                && let Ok(event) = web_sys::Event::new("setup-state-changed")
            {
                let _ = window.dispatch_event(&event);
            }
            dismiss_navigate("/", NavigateOptions { replace: true, ..Default::default() });
        }
    });

    view! {
        <div class="max-w-4xl mx-auto p-4 md:p-8 space-y-6">
            <div class="flex items-start justify-between gap-4">
                <div>
                    <h1 class="text-3xl font-display text-foreground">"Set up Kyomi"</h1>
                    <p class="text-sm text-muted-foreground mt-2">
                        "Three quick steps, in any order. You can leave and come back at any time."
                    </p>
                </div>
                <Show when=move || !completed.get() && !dismissed.get()>
                    <Button
                        variant=ButtonVariant::Outline
                        disabled=Signal::derive(move || dismiss.pending().try_get().unwrap_or(false))
                        on:click=move |_| {
                            if !dismiss.pending().get_untracked() {
                                dismiss.dispatch(());
                            }
                        }
                    >
                        {move || if dismiss.pending().get() { "Skipping..." } else { "Skip for now" }}
                    </Button>
                </Show>
            </div>

            <div id="chat-agent">
            <Card>
                <CardHeader>
                    <div class="flex items-center justify-between">
                        <div class="flex items-center gap-2">
                            <StatusIcon done=Signal::derive(move || chat_agent_done.try_get().unwrap_or(false))/>
                            <CardTitle>"Chat agent"</CardTitle>
                        </div>
                        <span class="text-xs text-muted-foreground">
                            {move || if chat_agent_done.get() { "Done" } else { "Not done" }}
                        </span>
                    </div>
                    <CardDescription>
                        "Choose a local coding agent installed on this Mac, or connect Kyomi from another tool."
                    </CardDescription>
                </CardHeader>
                <CardContent>
                    <ChatAgentItem on_refresh=reload/>
                </CardContent>
            </Card>
            </div>

            <Card>
                <CardHeader>
                    <div class="flex items-center justify-between">
                        <div class="flex items-center gap-2">
                            <StatusIcon done=Signal::derive(move || data_done.try_get().unwrap_or(false))/>
                            <CardTitle>"Data"</CardTitle>
                        </div>
                        <span class="text-xs text-muted-foreground">
                            {move || if data_done.get() { "Done" } else { "Not done" }}
                        </span>
                    </div>
                    <CardDescription>
                        "Connect a datasource. On this Mac, BigQuery uses your gcloud credentials by default."
                    </CardDescription>
                </CardHeader>
                <CardContent>
                    <DataItem
                        done=Signal::derive(move || data_done.try_get().unwrap_or(false))
                        personal_mode=personal_mode
                        on_refresh=reload
                        created=created_datasource
                    />
                </CardContent>
            </Card>

            <Card>
                <CardHeader>
                    <div class="flex items-center justify-between">
                        <div class="flex items-center gap-2">
                            <StatusIcon done=Signal::derive(move || try_it_done.try_get().unwrap_or(false))/>
                            <CardTitle>"Try it"</CardTitle>
                        </div>
                        <span class="text-xs text-muted-foreground">
                            {move || if try_it_done.get() { "Done" } else { "Not done" }}
                        </span>
                    </div>
                    <CardDescription>
                        "Ask a starter question in a new chat. Setup completes when the answer arrives."
                    </CardDescription>
                </CardHeader>
                <CardContent>
                    <TryItItem
                        done=Signal::derive(move || try_it_done.try_get().unwrap_or(false))
                        data_done=Signal::derive(move || data_done.try_get().unwrap_or(false))
                    />
                </CardContent>
            </Card>

            <Show when=move || completed.get()>
                <Alert variant=AlertVariant::Info>
                    <AlertDescription>
                        "Setup is complete. You can revisit this checklist from Settings at any time."
                    </AlertDescription>
                </Alert>
            </Show>
        </div>
    }
}

#[component]
fn StatusIcon(done: Signal<bool>) -> impl IntoView {
    view! {
        {move || if done.get() {
            view! {
                <span class="text-success-foreground">
                    <Icon icon=phosphor_leptos::CHECK_CIRCLE weight=IconWeight::Fill size="20px"/>
                </span>
            }.into_any()
        } else {
            view! {
                <span class="text-muted-foreground">
                    <Icon icon=phosphor_leptos::CIRCLE size="20px"/>
                </span>
            }.into_any()
        }}
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChatChoices {
    LocalAgent,
    BuiltIn,
    Mcp,
}

#[component]
fn ChatAgentItem(on_refresh: Callback<()>) -> impl IntoView {
    let refresh = RwSignal::new(0_u64);
    let settings = Resource::new(
        move || refresh.get(),
        move |_| get_local_agent_settings(),
    );
    let choice = RwSignal::new(ChatChoices::LocalAgent);
    let passed_agents = RwSignal::new(std::collections::HashSet::<String>::new());
    let select_action = Action::new(|backend: &ChatBackend| {
        let backend = backend.clone();
        async move { select_chat_backend(backend).await }
    });
    let select_pending = select_action.pending();
    Effect::new(move |_| {
        if matches!(select_action.value().try_get().flatten(), Some(Ok(()))) {
            refresh.try_update(|v| *v += 1);
            on_refresh.run(());
        }
    });
    let select_action_for_check = select_action;
    let on_checked = Callback::new(move |check: LocalAgentCheckResult| {
        // Only a passing check changes real state. A failed check must leave
        // the panel mounted so its per-stage failure and sign-in methods stay
        // visible; reloading the checklist here would recreate this subtree.
        if check.passed {
            passed_agents.try_update(|set| {
                set.insert(check.agent_id.clone());
            });
            select_action_for_check.dispatch(ChatBackend::LocalAgent(check.agent_id.clone()));
        }
    });

    view! {
        <div class="space-y-4">
            <div class="flex flex-wrap gap-2">
                <ChoiceTab label="Local agent" active=Signal::derive(move || choice.try_get() == Some(ChatChoices::LocalAgent)) on_click=Callback::new(move |()| choice.set(ChatChoices::LocalAgent))/>
                <ChoiceTab label="Kyomi's built-in AI" active=Signal::derive(move || choice.try_get() == Some(ChatChoices::BuiltIn)) on_click=Callback::new(move |()| choice.set(ChatChoices::BuiltIn))/>
                <ChoiceTab label="Use Kyomi from another tool (MCP)" active=Signal::derive(move || choice.try_get() == Some(ChatChoices::Mcp)) on_click=Callback::new(move |()| choice.set(ChatChoices::Mcp))/>
            </div>
            <Show when=move || choice.get() == ChatChoices::LocalAgent>
                <Transition fallback=move || view! { <p class="text-sm text-muted-foreground">"Loading agents..."</p> }>
                    {move || Suspend::new(async move {
                        match settings.await {
                            Err(error) => view! {
                                <Alert variant=AlertVariant::Error>
                                    <AlertDescription>{format!("Couldn't read chat agents: {error}")}</AlertDescription>
                                </Alert>
                            }.into_any(),
                            Ok(None) => view! {
                                <p class="text-sm text-muted-foreground">"Local agents are unavailable in this build."</p>
                            }.into_any(),
                            Ok(Some(settings)) => {
                                render_agent_list(
                                    settings,
                                    passed_agents,
                                    select_action,
                                    on_checked,
                                )
                            }
                        }
                    })}
                </Transition>
            </Show>
            <Show when=move || choice.get() == ChatChoices::BuiltIn>
                <div class="space-y-3">
                    <p class="text-sm text-muted-foreground">
                        "Kyomi's built-in AI uses your configured Kyomi model backend. No API key entry is available in this setup; a local agent is the recommended path."
                    </p>
                    <Button
                        variant=ButtonVariant::Secondary
                        disabled=Signal::derive(move || select_pending.try_get().unwrap_or(false))
                        on:click=move |_| {
                            if !select_pending.get_untracked() {
                                select_action.dispatch(ChatBackend::Kyomi);
                            }
                        }
                    >
                        "Use Kyomi's built-in AI"
                    </Button>
                </div>
            </Show>
            <Show when=move || choice.get() == ChatChoices::Mcp>
                <McpInstructions/>
            </Show>
        </div>
    }
}

fn render_agent_list(
    settings: LocalAgentSettings,
    passed_agents: RwSignal<std::collections::HashSet<String>>,
    select_action: Action<ChatBackend, Result<(), ServerFnError>>,
    on_checked: Callback<LocalAgentCheckResult>,
) -> AnyView {
    let selected = settings.selected.clone();
    let selection_explicit = settings.selection_explicit;
    let install_count = settings
        .agents
        .iter()
        .filter(|a| matches!(a.status, LocalAgentStatus::Installed { .. }))
        .count();
    if settings.agents.is_empty() {
        return view! {
            <p class="text-sm text-muted-foreground">"No agents are configured."</p>
        }.into_any();
    }
    view! {
        <div class="space-y-2">
            {settings.shell_env_error.filter(|e| !e.trim().is_empty()).map(|reason| view! {
                <Alert variant=AlertVariant::Warning>
                    <AlertDescription>
                        {format!("Kyomi couldn't read your shell environment: {reason}")}
                    </AlertDescription>
                </Alert>
            })}
            {settings.agents.into_iter().map(|agent| {
                let installed = matches!(agent.status, LocalAgentStatus::Installed { .. });
                let is_selected = selected == ChatBackend::LocalAgent(agent.id.clone());
                // Visual preselect only: a single installed agent is shown
                // pre-checked when the user has not explicitly chosen a
                // backend, but selection is persisted only after Check passes.
                let preselect = !selection_explicit
                    && matches!(selected, ChatBackend::Kyomi)
                    && install_count == 1
                    && installed;
                let checked = is_selected || preselect;
                let backend_sel = ChatBackend::LocalAgent(agent.id.clone());
                let agent_id_for_passed = agent.id.clone();
                let disabled = Signal::derive(move || {
                    !installed
                        || !(is_selected
                            || passed_agents.try_get().unwrap_or_default().contains(&agent_id_for_passed))
                });
                let status = match agent.status {
                    LocalAgentStatus::Installed { path } => view! {
                        <span class="text-xs text-muted-foreground">
                            "Installed \u{2192} "
                            <code class="px-1 py-0.5 bg-muted rounded-md font-mono break-all">{path}</code>
                        </span>
                    }.into_any(),
                    LocalAgentStatus::NotFound { install_hint, .. } => view! {
                        <span class="text-xs text-muted-foreground">
                            "Not found"
                            {install_hint.map(|hint| view! { <span>" \u{2014} " {hint}</span> })}
                        </span>
                    }.into_any(),
                };
                view! {
                    <div class="rounded-md border border-border p-3 space-y-2">
                        <div class="flex items-start justify-between gap-3">
                            <label class="flex items-start gap-3 min-w-0 cursor-pointer">
                                <input
                                    type="radio"
                                    name="setup-agent"
                                    prop:checked=move || checked
                                    aria-label=format!("Use {}", agent.name)
                                    disabled=disabled
                                    on:change=move |_| {
                                        select_action.dispatch(backend_sel.clone());
                                    }
                                />
                                <div class="min-w-0 space-y-1">
                                    <div class="text-sm font-medium text-foreground">{agent.name.clone()}</div>
                                    {status}
                                </div>
                            </label>
                        </div>
                        <LocalAgentCheckPanel
                            agent_id=agent.id.clone()
                            on_checked=on_checked
                        />
                    </div>
                }
            }).collect_view()}
        </div>
    }.into_any()
}

#[component]
fn ChoiceTab(
    label: &'static str,
    active: Signal<bool>,
    on_click: Callback<()>,
) -> impl IntoView {
    view! {
        <button
            type="button"
            class=move || if active.get() {
                "px-3 py-1.5 rounded-full text-sm font-medium border border-primary/30 bg-primary/10 text-primary"
            } else {
                "px-3 py-1.5 rounded-full text-sm font-medium border border-border text-muted-foreground hover:text-foreground"
            }
            on:click=move |_| on_click.run(())
        >
            {label}
        </button>
    }
}

#[component]
fn DataItem(
    done: Signal<bool>,
    personal_mode: bool,
    on_refresh: Callback<()>,
    created: RwSignal<Option<DatasourceResult>>,
) -> impl IntoView {
    let datasources = Resource::new(
        move || done.get(),
        move |_| list_datasources(),
    );
    let show_form = RwSignal::new(!done.get_untracked());
    let query_cache = expect_context::<QueryCache>();
    let on_saved = Callback::new(move |result: DatasourceResult| {
        created.try_set(Some(result));
        show_form.try_set(false);
        query_cache.try_invalidate("datasources");
        on_refresh.run(());
    });
    let on_close = Callback::new(move |()| {
        show_form.try_set(false);
    });

    view! {
        <div class="space-y-4">
            <Transition fallback=move || view! { <span class="text-sm text-muted-foreground">"Checking datasources..."</span> }>
                {move || Suspend::new(async move {
                    match datasources.await {
                        Ok(list) if !list.is_empty() => {
                            let names: Vec<String> = list.into_iter().map(|d| d.name).collect();
                            view! {
                                <div class="text-sm text-foreground">
                                    {format!("Connected: {}", names.join(", "))}
                                </div>
                            }.into_any()
                        }
                        Ok(_) => ().into_any(),
                        Err(error) => view! {
                            <p class="text-sm text-error-foreground">
                                {format!("Couldn't load datasources: {error}")}
                            </p>
                        }.into_any(),
                    }
                })}
            </Transition>
            {move || created.get().map(|result| view! {
                <IndexingProgress slug=result.slug.clone()/>
            })}
            <Show when=move || !show_form.get() && created.get().is_none()>
                <Button
                    variant=ButtonVariant::Secondary
                    size=ButtonSize::Sm
                    on:click=move |_| show_form.set(true)
                >
                    "Add a datasource"
                </Button>
            </Show>
            <Show when=move || show_form.get()>
                <DatasourceCreateForm personal_mode=personal_mode on_close=on_close on_saved=on_saved/>
            </Show>
        </div>
    }
}

#[component]
fn IndexingProgress(slug: String) -> impl IntoView {
    let status = RwSignal::new("starting".to_string());
    let progress = RwSignal::new(Option::<serde_json::Value>::None);
    let _ = &slug;
    #[cfg(target_arch = "wasm32")]
    Effect::new(move |_| {
        let slug = slug.clone();
        leptos::task::spawn_local(async move {
            // The background indexing task is spawned when the datasource is
            // created, so the column can still read "idle" for a few seconds
            // before it flips to "running". Use the same race guard/budget as
            // the Settings catalog poller (KYO-1029).
            let mut seen_running = false;
            let mut last_error = false;
            for attempt in 0..SETUP_INDEXING_MAX_POLLS {
                if status.try_get().is_none() {
                    return;
                }
                match get_catalog_refresh_status(slug.clone()).await {
                    Ok(response) => match response.status.as_str() {
                        "running" => {
                            seen_running = true;
                            last_error = false;
                            status.try_set("running".to_string());
                            progress.try_set(response.progress);
                        }
                        "failed" => {
                            status.try_set("failed".to_string());
                            progress.try_set(response.progress);
                            return;
                        }
                        _ => {
                            if seen_running || attempt >= SETUP_INDEXING_IDLE_GRACE_POLLS {
                                status.try_set("ready".to_string());
                                progress.try_set(response.progress);
                                return;
                            }
                        }
                    },
                    Err(_) => {
                        last_error = true;
                    }
                }
                gloo_timers::future::TimeoutFuture::new(SETUP_INDEXING_POLL_INTERVAL_MS).await;
            }
            if status.try_get().is_some() {
                status.try_set(if last_error { "error" } else { "timeout" }.to_string());
            }
        });
    });
    view! {
        <div class="rounded-md border border-border p-3 space-y-2">
            <div class="flex items-center gap-2 text-sm">
                {move || match status.try_get().unwrap_or_default().as_str() {
                    "starting" => view! {
                        <span class="flex items-center gap-2 text-muted-foreground">
                            <Spinner size="h-3 w-3"/>
                            "Starting indexing..."
                        </span>
                    }.into_any(),
                    "running" => view! {
                        <span class="flex items-center gap-2 text-muted-foreground">
                            <Spinner size="h-3 w-3"/>
                            "Indexing tables..."
                        </span>
                    }.into_any(),
                    "failed" => view! {
                        <span class="text-error-foreground">
                            "Indexing failed"
                            {move || progress.try_get().flatten().and_then(|p| p.get("error").and_then(|e| e.as_str().map(str::to_string))).map(|error| view! {
                                <span>" — " {error}</span>
                            })}
                        </span>
                    }.into_any(),
                    "error" => view! {
                        <span class="text-warning-foreground">"Couldn't read indexing status"</span>
                    }.into_any(),
                    "timeout" => view! {
                        <span class="text-warning-foreground">"Indexing is taking longer than expected. Check Settings for the latest status."</span>
                    }.into_any(),
                    _ => view! {
                        <span class="text-success-foreground">"Indexing ready"</span>
                    }.into_any(),
                }}
            </div>
            <p class="text-xs text-muted-foreground">
                "You can continue with the other setup steps while indexing runs."
            </p>
            {move || {
                let value = progress.try_get().flatten();
                let tables = value
                    .as_ref()
                    .and_then(|p| p.get("progress"))
                    .and_then(|inner| inner.get("tables_indexed"))
                    .and_then(|v| v.as_i64());
                tables.map(|n| view! {
                    <p class="text-xs text-muted-foreground">{format!("{n} tables indexed so far")}</p>
                })
            }}
        </div>
    }
}

#[component]
fn TryItItem(done: Signal<bool>, data_done: Signal<bool>) -> impl IntoView {
    let navigate = use_navigate();
    let go = move |_| navigate("/chat?setup=try", Default::default());
    view! {
        <div class="space-y-3">
            {move || {
                if done.get() {
                    view! {
                        <p class="text-sm text-success-foreground">
                            "You've asked a question and received a real answer."
                        </p>
                    }.into_any()
                } else if !data_done.get() {
                    view! {
                        <p class="text-sm text-muted-foreground">
                            "Connect a datasource first, then ask a starter question in a new chat."
                        </p>
                    }.into_any()
                } else {
                    view! {
                        <p class="text-sm text-muted-foreground">
                            "Ask a starter question in a new chat against your connected datasource."
                        </p>
                    }.into_any()
                }
            }}
            <Button disabled=Signal::derive(move || !data_done.try_get().unwrap_or(false)) on:click=go>
                "Open a new chat"
            </Button>
        </div>
    }
}

// ── MCP instructions (kept from the old personal setup page) ──────────────

#[derive(Clone, Copy, PartialEq)]
enum McpTab {
    ClaudeCode,
    ClaudeDesktop,
    Cursor,
}

impl McpTab {
    fn label(self) -> &'static str {
        match self {
            Self::ClaudeCode => "Claude Code",
            Self::ClaudeDesktop => "Claude Desktop",
            Self::Cursor => "Cursor",
        }
    }
}

#[component]
fn McpInstructions() -> impl IntoView {
    let (tab, set_tab) = signal(McpTab::ClaudeCode);
    let mcp_url = compute_mcp_url();
    view! {
        <div class="space-y-4">
            <div class="flex border-b border-border">
                {[McpTab::ClaudeCode, McpTab::ClaudeDesktop, McpTab::Cursor].into_iter().map(|t| {
                    let is_active = move || tab.get() == t;
                    view! {
                        <button
                            type="button"
                            class=move || {
                                let base = "px-4 py-2 text-sm font-medium transition-colors -mb-px";
                                if is_active() {
                                    format!("{base} border-b-2 border-primary text-foreground")
                                } else {
                                    format!("{base} text-muted-foreground hover:text-foreground")
                                }
                            }
                            on:click=move |_| set_tab.set(t)
                        >
                            {t.label()}
                        </button>
                    }
                }).collect_view()}
            </div>
            <div>
                {
                    let mcp_url = mcp_url.clone();
                    move || match tab.get() {
                        McpTab::ClaudeCode => {
                            let cli = format!("claude mcp add --transport http kyomi {mcp_url}");
                            let json = format!(
                                "{{\n  \"mcpServers\": {{\n    \"kyomi\": {{\n      \"type\": \"http\",\n      \"url\": \"{mcp_url}\"\n    }}\n  }}\n}}"
                            );
                            view! {
                                <div class="space-y-4">
                                    <div class="space-y-2">
                                        <h4 class="font-medium text-foreground text-sm">"Run this command:"</h4>
                                        <McpCodeBlock text=cli/>
                                    </div>
                                    <div class="space-y-2">
                                        <h4 class="font-medium text-foreground text-sm">"Or add to your config:"</h4>
                                        <McpCodeBlock text=json/>
                                    </div>
                                </div>
                            }.into_any()
                        }
                        McpTab::ClaudeDesktop => {
                            let json = format!(
                                "{{\n  \"mcpServers\": {{\n    \"kyomi\": {{\n      \"url\": \"{mcp_url}\"\n    }}\n  }}\n}}"
                            );
                            view! {
                                <div class="space-y-2">
                                    <h4 class="font-medium text-foreground text-sm">"Add to claude_desktop_config.json:"</h4>
                                    <McpCodeBlock text=json/>
                                </div>
                            }.into_any()
                        }
                        McpTab::Cursor => {
                            let deep_link = build_cursor_deep_link(&mcp_url);
                            let manual = format!(
                                "{{\n  \"kyomi\": {{\n    \"type\": \"http\",\n    \"url\": \"{mcp_url}\"\n  }}\n}}"
                            );
                            view! {
                                <div class="space-y-4">
                                    <div class="space-y-2">
                                        <h4 class="font-medium text-foreground text-sm">"One-click install:"</h4>
                                        <a
                                            href=deep_link
                                            target="_blank"
                                            rel="noopener noreferrer"
                                            class="inline-flex items-center justify-center gap-2 whitespace-nowrap rounded-md text-sm font-medium transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring border border-input bg-background text-foreground shadow-sm hover:bg-secondary hover:text-accent-foreground h-9 px-4 py-2"
                                        >
                                            <Icon icon=phosphor_leptos::ARROW_SQUARE_OUT/>
                                            "Connect with Cursor"
                                        </a>
                                    </div>
                                    <div class="space-y-2">
                                        <h4 class="font-medium text-foreground text-sm">"Or add manually to .cursor/mcp.json:"</h4>
                                        <McpCodeBlock text=manual/>
                                    </div>
                                </div>
                            }.into_any()
                        }
                    }
                }
            </div>
        </div>
    }
}

#[component]
fn McpCodeBlock(text: String) -> impl IntoView {
    let text_for_copy = text.clone();
    view! {
        <div class="relative">
            <pre class="p-4 bg-muted rounded-md text-sm overflow-x-auto pr-12">{text}</pre>
            <div class="absolute top-2 right-2">
                <CopyButton text=Signal::stored(text_for_copy)/>
            </div>
        </div>
    }
}

fn compute_mcp_url() -> String {
    #[cfg(target_arch = "wasm32")]
    {
        let port = web_sys::window()
            .and_then(|w| w.location().port().ok())
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| "3000".to_string());
        format!("http://localhost:{port}/mcp")
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        "http://localhost:3000/mcp".to_string()
    }
}

fn build_cursor_deep_link(mcp_url: &str) -> String {
    use base64::Engine;
    let config_json = format!(r#"{{"type":"http","url":"{mcp_url}"}}"#);
    let encoded = base64::engine::general_purpose::STANDARD.encode(config_json.as_bytes());
    format!("cursor://anysphere.cursor-deeplink/mcp/install?name=kyomi&config={encoded}")
}


#[cfg(test)]
mod tests {
    use super::{SetupSurface, setup_surface};

    #[test]
    fn hosted_and_self_hosted_show_no_checklist_agent_item() {
        assert_eq!(setup_surface(false), SetupSurface::McpOnly);
        assert_eq!(setup_surface(true), SetupSurface::PersonalChecklist);
    }
}
