// SPDX-License-Identifier: AGPL-3.0-or-later

//! AI settings page — self-hosted AI configuration reference, plus the one
//! in-app control: LLM tuning (reasoning effort and temperature, KYO-972).
//!
//! Self-hosted admins only. AI provider and model configuration on
//! self-hosted deployments is environment-driven (set on the server, not in
//! the app) — this page shows what actually resolved (via
//! `get_resolved_ai_provider`) plus the relevant environment variables and
//! their precedence. Reasoning effort and temperature are the exception:
//! they are tuned per workspace here (`settings.custom_settings`) and
//! override the instance `LLM_*` defaults. In SaaS mode Kyomi manages AI for the
//! workspace and there is no user-facing configuration; navigating here
//! redirects to profile. On self-hosted, only workspace admins/owners
//! (`Permission::ManageAiConfig` — the same permission the workspace AI
//! server functions in `server_fns/ai.rs` require) see the panel; other
//! self-hosted users are redirected to profile too, since the tab is also
//! hidden from them in `SettingsShell::visible_tabs`.

use leptos::prelude::*;
use leptos_router::components::Redirect;

use kyomi_types::Permission;

use crate::components::{
    ActionStatus, Alert, AlertDescription, AlertTitle, AlertVariant, Button, Card, CardContent,
    Label, Skeleton, StatusBadge, StatusBadgeVariant, INPUT_CLASS,
};
use crate::server_fns::ai::{
    get_compaction_settings, get_llm_tuning, get_resolved_ai_provider, get_watch_llm,
    list_openrouter_models, update_compaction_settings, update_llm_tuning, update_watch_llm,
    CompactionSettingsView, CompactionValues, LlmTuningValues, LlmTuningView, ResolvedAiProviderView,
    WatchLlmValues, WatchLlmView,
};
use crate::server_fns::context::UserContext;

use super::local_agents::LocalAgentsCard;

// ─────────────────────────────────────────────────────────────────────────────
// Page entry point
// ─────────────────────────────────────────────────────────────────────────────

/// Which view the Settings → AI page shows for a loaded user context.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AiPageRoute {
    /// SaaS user or self-hosted user without workspace admin permission.
    Profile,
    /// Self-hosted admin view, carrying whether this build has a local-agent
    /// host so the Chat backend card renders only in the desktop app.
    SelfHosted { local_agents_available: bool },
}

fn ai_page_route(ctx_result: &Result<UserContext, ServerFnError>) -> AiPageRoute {
    match ctx_result {
        Ok(ctx) if ctx.is_self_hosted && ctx.can(Permission::ManageAiConfig) => {
            AiPageRoute::SelfHosted {
                local_agents_available: ctx.local_agents_available,
            }
        }
        _ => AiPageRoute::Profile,
    }
}

#[component]
pub fn AiPage() -> impl IntoView {
    let user_ctx = expect_context::<LocalResource<Result<UserContext, ServerFnError>>>();

    view! {
        <div class="p-4 sm:p-6 space-y-6">
            // Page header — Instrument Serif, matches DESIGN.md typography.
            // h2 (not h1) because SettingsShell already emits the landmark h1.
            <header class="space-y-1">
                <h2 class="text-3xl font-display text-foreground">"AI"</h2>
            </header>

            <Transition fallback=move || view! {
                <div class="space-y-4">
                    <Skeleton class="h-16 w-full"/>
                    <Skeleton class="h-40 w-full"/>
                </div>
            }>
                {move || Suspend::new(async move {
                    let ctx_result = user_ctx.await;
                    match ai_page_route(&ctx_result) {
                        // SaaS: Kyomi manages AI for the workspace, no user-facing config.
                        // Self-hosted without a workspace admin/owner: the tab is already
                        // hidden in `visible_tabs`; this is the direct-URL guard.
                        AiPageRoute::Profile => {
                            view! { <Redirect path="/settings/profile"/> }.into_any()
                        }
                        AiPageRoute::SelfHosted { local_agents_available } => {
                            view! { <SelfHostedView local_agents_available/> }.into_any()
                        }
                    }
                })}
            </Transition>
        </div>
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Self-hosted admin view — Chat backend (desktop only), resolved provider,
// LLM tuning and the remaining configuration cards.
// ─────────────────────────────────────────────────────────────────────────────

#[component]
fn SelfHostedView(local_agents_available: bool) -> impl IntoView {
    view! {
        <div class="space-y-6">
            <LocalAgentsCard local_agents_available=Signal::stored(local_agents_available)/>
            <ResolvedProviderPanel/>
            <LlmTuningCard/>
            <CompactionCard/>
            <WatchLlmCard/>
            <Card>
                <CardContent>
                    <div class="space-y-4 p-2">
                        <div>
                            <h2 class="text-xl font-display text-foreground">"Configuration"</h2>
                            <p class="text-sm text-muted-foreground">
                                "AI provider and model are set on the server via environment variables \u{2014} there is no in-app control to change them. Reasoning effort and temperature can be tuned above."
                            </p>
                        </div>
                        <Alert variant=AlertVariant::Info>
                            <AlertTitle>"Environment variables"</AlertTitle>
                            <AlertDescription>
                                <p>
                                    "Set "
                                    <code class="px-1 py-0.5 bg-muted rounded-md text-xs font-mono">"LLM_PROVIDER"</code>
                                    " and "
                                    <code class="px-1 py-0.5 bg-muted rounded-md text-xs font-mono">"LLM_API_KEY"</code>
                                    " together to choose a provider explicitly. Without them, "
                                    <code class="px-1 py-0.5 bg-muted rounded-md text-xs font-mono">"ANTHROPIC_API_KEY"</code>
                                    " alone defaults the provider to Anthropic."
                                </p>
                                <p class="mt-2">
                                    <code class="px-1 py-0.5 bg-muted rounded-md text-xs font-mono">"LLM_MODEL"</code>
                                    " and "
                                    <code class="px-1 py-0.5 bg-muted rounded-md text-xs font-mono">"LLM_BASE_URL"</code>
                                    " override the provider's default model and API base URL when set. "
                                    <code class="px-1 py-0.5 bg-muted rounded-md text-xs font-mono">"LLM_TITLE_MODEL"</code>
                                    " optionally selects a separate, typically cheaper, model for lightweight background tasks \u{2014} chat session titles and dashboard/knowledge summaries."
                                </p>
                                <p class="mt-2">
                                    "Ask your Kyomi admin to change these on the server and restart it \u{2014} this page cannot modify them."
                                </p>
                            </AlertDescription>
                        </Alert>
                        <p class="text-xs text-muted-foreground pt-2">
                            "Powers: Chat · Watch · Dashboard Copilot · Chart Builder"
                        </p>
                    </div>
                </CardContent>
            </Card>
        </div>
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Resolved provider panel — what is actually in effect, not just var names.
// ─────────────────────────────────────────────────────────────────────────────

#[component]
fn ResolvedProviderPanel() -> impl IntoView {
    let resolved = Resource::new(|| (), |_| get_resolved_ai_provider());

    view! {
        <Card>
            <CardContent>
                <div class="space-y-4 p-2">
                    <div>
                        <h2 class="text-xl font-display text-foreground">"Resolved Provider"</h2>
                        <p class="text-sm text-muted-foreground">
                            "What Kyomi is actually using for this workspace right now \u{2014} not just where it would look."
                        </p>
                    </div>
                    <Transition fallback=move || view! {
                        <div class="rounded-md border border-border divide-y divide-border">
                            <div class="flex items-center justify-between px-4 py-3">
                                <Skeleton class="h-4 w-20"/>
                                <Skeleton class="h-4 w-28"/>
                            </div>
                            <div class="flex items-center justify-between px-4 py-3">
                                <Skeleton class="h-4 w-16"/>
                                <Skeleton class="h-4 w-40"/>
                            </div>
                            <div class="flex items-center justify-between px-4 py-3">
                                <Skeleton class="h-4 w-16"/>
                                <Skeleton class="h-5 w-24"/>
                            </div>
                        </div>
                    }>
                        {move || Suspend::new(async move {
                            match resolved.await {
                                Ok(ResolvedAiProviderView::Resolved {
                                    provider,
                                    model,
                                    base_url,
                                    has_api_key,
                                    title_model,
                                }) => {
                                    view! {
                                        <div class="rounded-md border border-border divide-y divide-border">
                                            <div class="flex items-center justify-between px-4 py-3 gap-4">
                                                <span class="text-sm text-muted-foreground">"Provider"</span>
                                                <code class="px-1 py-0.5 bg-muted rounded-md text-xs font-mono">
                                                    {provider}
                                                </code>
                                            </div>
                                            <div class="flex items-center justify-between px-4 py-3 gap-4">
                                                <span class="text-sm text-muted-foreground flex-shrink-0">"Model"</span>
                                                {match model {
                                                    Some(m) => view! {
                                                        <code class="px-1 py-0.5 bg-muted rounded-md text-xs font-mono truncate min-w-0">
                                                            {m}
                                                        </code>
                                                    }.into_any(),
                                                    None => view! {
                                                        <span class="text-sm text-muted-foreground italic">
                                                            "Provider default"
                                                        </span>
                                                    }.into_any(),
                                                }}
                                            </div>
                                            <div class="flex items-center justify-between px-4 py-3 gap-4">
                                                <span class="text-sm text-muted-foreground">"API Key"</span>
                                                {if has_api_key {
                                                    view! {
                                                        <StatusBadge variant=StatusBadgeVariant::Success>
                                                            "Configured"
                                                        </StatusBadge>
                                                    }.into_any()
                                                } else {
                                                    view! {
                                                        <StatusBadge variant=StatusBadgeVariant::Warning>
                                                            "Not set"
                                                        </StatusBadge>
                                                    }.into_any()
                                                }}
                                            </div>
                                            {base_url.map(|url| view! {
                                                <div class="flex items-center justify-between px-4 py-3 gap-4">
                                                    <span class="text-sm text-muted-foreground flex-shrink-0">"Base URL"</span>
                                                    <code class="px-1 py-0.5 bg-muted rounded-md text-xs font-mono truncate min-w-0">
                                                        {url}
                                                    </code>
                                                </div>
                                            })}
                                            {title_model.map(|tm| view! {
                                                <div class="flex items-center justify-between px-4 py-3 gap-4">
                                                    <span class="text-sm text-muted-foreground flex-shrink-0">"Title Model"</span>
                                                    <code class="px-1 py-0.5 bg-muted rounded-md text-xs font-mono truncate min-w-0">
                                                        {tm}
                                                    </code>
                                                </div>
                                            })}
                                        </div>
                                    }.into_any()
                                },
                                Ok(ResolvedAiProviderView::Unconfigured { reason }) => {
                                    view! {
                                        <Alert variant=AlertVariant::Warning>
                                            <AlertTitle>"AI is not configured"</AlertTitle>
                                            <AlertDescription>{reason}</AlertDescription>
                                        </Alert>
                                    }.into_any()
                                },
                                Err(e) => {
                                    view! {
                                        <Alert variant=AlertVariant::Error>
                                            <AlertTitle>"Couldn't determine what's configured"</AlertTitle>
                                            <AlertDescription>{e.to_string()}</AlertDescription>
                                        </Alert>
                                    }.into_any()
                                },
                            }
                        })}
                    </Transition>
                </div>
            </CardContent>
        </Card>
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// LLM tuning — reasoning effort and temperature (KYO-972)
// ─────────────────────────────────────────────────────────────────────────────

/// Reasoning-effort suggestions for a provider. Suggestions only: the field is
/// free text and the value is passed to the provider unchanged, because the
/// vocabulary differs per provider and model and keeps changing.
fn provider_effort_suggestions(provider: &str) -> Vec<String> {
    let list: &[&str] = match provider {
        "anthropic" => &["low", "medium", "high", "xhigh", "max"],
        "gemini" => &["minimal", "low", "medium", "high", "1024"],
        _ => &["none", "minimal", "low", "medium", "high", "xhigh", "max"],
    };
    list.iter().map(|s| (*s).to_string()).collect()
}

const TEMPERATURE_SUGGESTIONS: &[&str] = &["0", "0.1", "0.3", "0.7", "1"];

#[component]
fn TuningField(
    label: &'static str,
    hint: &'static str,
    value: RwSignal<String>,
    placeholder: String,
    list_id: &'static str,
) -> impl IntoView {
    view! {
        <div class="space-y-2">
            <Label>{label}</Label>
            <input
                type="text"
                class=INPUT_CLASS
                list=list_id
                placeholder=placeholder
                autocomplete="off"
                prop:value=move || value.get()
                on:input=move |ev| value.set(event_target_value(&ev))
            />
            <p class="text-xs text-muted-foreground">{hint}</p>
        </div>
    }
}

/// The card chrome shared by the tuning-style settings cards: a title, a
/// description and the body (a form behind a loading skeleton).
#[component]
fn SettingsCard(title: &'static str, description: &'static str, children: Children) -> impl IntoView {
    view! {
        <Card>
            <CardContent>
                <div class="space-y-4 p-2">
                    <div>
                        <h2 class="text-xl font-display text-foreground">{title}</h2>
                        <p class="text-sm text-muted-foreground">{description}</p>
                    </div>
                    {children()}
                </div>
            </CardContent>
        </Card>
    }
}

#[component]
fn LlmTuningCard() -> impl IntoView {
    let tuning = Resource::new(|| (), |_| get_llm_tuning());
    // Model-specific effort suggestions from OpenRouter, when that is the
    // backend. Errors and empty lists degrade to the static suggestions.
    let models = Resource::new(|| (), |_| list_openrouter_models(false));
    let resolved = Resource::new(|| (), |_| get_resolved_ai_provider());

    view! {
        <SettingsCard title="LLM Tuning" description="Reasoning effort and temperature for this workspace. Leave a field empty to use the instance value (shown as the placeholder); if neither is set, nothing is sent and the provider's own default applies. A value you enter is sent exactly as written.">
            <Transition fallback=move || view! { <Skeleton class="h-40 w-full"/> }>
                {move || Suspend::new(async move {
                    match tuning.await {
                        Ok(view_data) => {
                            let model_id = match resolved.await {
                                Ok(ResolvedAiProviderView::Resolved { model, .. }) => model,
                                _ => None,
                            };
                            let model_efforts = models
                                .await
                                .ok()
                                .and_then(|list| {
                                    list.into_iter().find(|m| Some(&m.id) == model_id.as_ref())
                                })
                                .map(|m| (m.supported_efforts, m.default_effort));
                            view! { <LlmTuningForm data=view_data model_efforts/> }.into_any()
                        }
                        Err(e) => view! {
                            <Alert variant=AlertVariant::Error>
                                <AlertTitle>"Couldn't load LLM tuning"</AlertTitle>
                                <AlertDescription>{e.to_string()}</AlertDescription>
                            </Alert>
                        }.into_any(),
                    }
                })}
            </Transition>
        </SettingsCard>
    }
}

#[component]
fn CompactionCard() -> impl IntoView {
    let settings = Resource::new(|| (), |_| get_compaction_settings());
    view! {
        <SettingsCard title="Conversation Compaction" description="When a conversation reaches this share of the model's context window, older turns are replaced by a summary so the chat can continue without hitting the model's limit. The threshold follows the model's window (1M on Claude 5.x, 200K on older models); leave a field empty to use the instance value or the default.">
            <Transition fallback=move || view! { <Skeleton class="h-40 w-full"/> }>
                {move || Suspend::new(async move {
                    match settings.await {
                        Ok(data) => view! { <CompactionForm data/> }.into_any(),
                        Err(e) => view! {
                            <Alert variant=AlertVariant::Error>
                                <AlertTitle>"Couldn't load compaction settings"</AlertTitle>
                                <AlertDescription>{e.to_string()}</AlertDescription>
                            </Alert>
                        }.into_any(),
                    }
                })}
            </Transition>
        </SettingsCard>
    }
}

#[component]
fn CompactionForm(data: CompactionSettingsView) -> impl IntoView {
    let CompactionSettingsView { workspace, instance, warnings } = data;

    let fraction = RwSignal::new(workspace.fraction.clone());
    let threshold = RwSignal::new(workspace.threshold.clone());

    let inherit = |instance_value: &str, fallback: &str| {
        if instance_value.is_empty() {
            fallback.to_string()
        } else {
            format!("{instance_value} (instance)")
        }
    };
    let ph_fraction = inherit(&instance.fraction, "0.75 (default)");
    let ph_threshold = inherit(&instance.threshold, "derived from the window");

    let save = Action::new(|values: &CompactionValues| {
        let values = values.clone();
        async move { update_compaction_settings(values).await }
    });
    let on_save = move |_| {
        save.dispatch(CompactionValues {
            fraction: fraction.get_untracked(),
            threshold: threshold.get_untracked(),
        });
    };
    let save_error = move || save.value().get().and_then(|r| r.err()).map(|e| e.to_string());

    view! {
        {(!warnings.is_empty()).then(|| view! {
            <Alert variant=AlertVariant::Warning>
                <AlertTitle>"Some saved values are invalid and are being ignored"</AlertTitle>
                <AlertDescription>
                    <ul class="list-disc pl-5">
                        {warnings.iter().map(|w| view! { <li class="font-mono text-xs">{w.clone()}</li> }).collect_view()}
                    </ul>
                    <p class="mt-2">"Fix or clear the fields below and save."</p>
                </AlertDescription>
            </Alert>
        })}
        <div class="grid gap-4 sm:grid-cols-2">
            <TuningField label="Fraction of the context window"
                hint="A number greater than 0 and at most 1. 0.75 compacts at 750,000 tokens on a 1M model and 150,000 on a 200K model."
                value=fraction placeholder=ph_fraction list_id=""/>
            <TuningField label="Absolute token threshold"
                hint="A positive token count. When set, it wins over the fraction at every layer."
                value=threshold placeholder=ph_threshold list_id=""/>
        </div>
        {move || save_error().map(|msg| view! {
            <Alert variant=AlertVariant::Error>
                <AlertTitle>"Not saved"</AlertTitle>
                <AlertDescription>{msg}</AlertDescription>
            </Alert>
        })}
        <div class="flex items-center gap-3">
            <Button on:click=on_save>"Save"</Button>
            <ActionStatus action=save/>
        </div>
    }
}

#[component]
fn WatchLlmCard() -> impl IntoView {
    let watch_llm = Resource::new(|| (), |_| get_watch_llm());
    view! {
        <SettingsCard title="Watch LLM" description="Run watches on their own provider, model or key, and optionally on the provider's batch API. Leave a field empty to use the instance default (shown as the placeholder) or the main LLM. Reasoning effort and temperature for watches are set in LLM Tuning above.">
            <Transition fallback=move || view! { <Skeleton class="h-40 w-full"/> }>
                {move || Suspend::new(async move {
                    match watch_llm.await {
                        Ok(data) => view! { <WatchLlmForm data/> }.into_any(),
                        Err(e) => view! {
                            <Alert variant=AlertVariant::Error>
                                <AlertTitle>"Couldn't load watch LLM settings"</AlertTitle>
                                <AlertDescription>{e.to_string()}</AlertDescription>
                            </Alert>
                        }.into_any(),
                    }
                })}
            </Transition>
        </SettingsCard>
    }
}

#[component]
fn WatchLlmForm(data: WatchLlmView) -> impl IntoView {
    let WatchLlmView { workspace, instance, has_workspace_api_key, has_instance_api_key, warnings } = data;

    let provider = RwSignal::new(workspace.provider.clone());
    let model = RwSignal::new(workspace.model.clone());
    let base_url = RwSignal::new(workspace.base_url.clone());
    let mode = RwSignal::new(workspace.mode.clone());
    let window = RwSignal::new(workspace.batch_window_minutes.clone());
    let failure = RwSignal::new(workspace.batch_failure.clone());
    let new_key = RwSignal::new(String::new());
    let clear_key = RwSignal::new(false);

    let inherit = |instance_value: &str, fallback: &str| {
        if instance_value.is_empty() {
            fallback.to_string()
        } else {
            format!("{instance_value} (instance)")
        }
    };
    let ph_provider = inherit(&instance.provider, "same as the main LLM");
    let ph_model = inherit(&instance.model, "same as the main LLM");
    let ph_base_url = inherit(&instance.base_url, "provider default");
    let ph_window = inherit(&instance.batch_window_minutes, "60");
    let ph_key = if has_workspace_api_key {
        "stored \u{2014} type to replace".to_string()
    } else if has_instance_api_key {
        "instance key in use".to_string()
    } else {
        "API key for the watch provider".to_string()
    };
    let instance_mode = if instance.mode.is_empty() { "realtime".to_string() } else { instance.mode.clone() };
    let instance_failure = if instance.batch_failure.is_empty() { "realtime_retry".to_string() } else { instance.batch_failure.clone() };

    let save = Action::new(|values: &WatchLlmValues| {
        let values = values.clone();
        async move { update_watch_llm(values).await }
    });
    let on_save = move |_| {
        save.dispatch(WatchLlmValues {
            provider: provider.get_untracked(),
            model: model.get_untracked(),
            base_url: base_url.get_untracked(),
            mode: mode.get_untracked(),
            batch_window_minutes: window.get_untracked(),
            batch_failure: failure.get_untracked(),
            new_api_key: new_key.get_untracked(),
            clear_api_key: clear_key.get_untracked(),
        });
        new_key.set(String::new());
    };
    let save_error = move || save.value().get().and_then(|r| r.err()).map(|e| e.to_string());

    view! {
        {(!warnings.is_empty()).then(|| view! {
            <Alert variant=AlertVariant::Warning>
                <AlertTitle>"Some saved values are invalid and are being ignored"</AlertTitle>
                <AlertDescription>
                    <ul class="list-disc pl-5">
                        {warnings.iter().map(|w| view! { <li class="font-mono text-xs">{w.clone()}</li> }).collect_view()}
                    </ul>
                    <p class="mt-2">"Fix or clear the fields below and save."</p>
                </AlertDescription>
            </Alert>
        })}
        <datalist id="watch-llm-providers">
            <option value="anthropic"></option>
            <option value="openai"></option>
            <option value="gemini"></option>
        </datalist>
        <div class="grid gap-4 sm:grid-cols-2">
            <TuningField label="Provider"
                hint="anthropic, openai or gemini. Requires an API key below."
                value=provider placeholder=ph_provider list_id="watch-llm-providers"/>
            <TuningField label="Model"
                hint="Model for watch runs."
                value=model placeholder=ph_model list_id=""/>
            <TuningField label="Base URL"
                hint="Proxy or compatible endpoint. Use an openrouter.ai URL for batch on OpenRouter."
                value=base_url placeholder=ph_base_url list_id=""/>
            <div class="space-y-2">
                <Label>"API key"</Label>
                <input
                    type="password"
                    class=INPUT_CLASS
                    placeholder=ph_key
                    autocomplete="off"
                    prop:value=move || new_key.get()
                    on:input=move |ev| new_key.set(event_target_value(&ev))
                />
                <label class="flex items-center gap-2 text-xs text-muted-foreground">
                    <input
                        type="checkbox"
                        prop:checked=move || clear_key.get()
                        on:change=move |ev| clear_key.set(event_target_checked(&ev))
                    />
                    "Remove the stored key"
                </label>
            </div>
            <div class="space-y-2">
                <Label>"Mode"</Label>
                <select
                    class=INPUT_CLASS
                    prop:value=move || mode.get()
                    on:change=move |ev| mode.set(event_target_value(&ev))
                >
                    <option value="">{format!("Instance default ({instance_mode})")}</option>
                    <option value="realtime">"Realtime"</option>
                    <option value="batch">"Batch (about half price, minutes to hours)"</option>
                </select>
                <p class="text-xs text-muted-foreground">
                    "Batch works with Anthropic and OpenRouter. \"Run now\" always runs realtime."
                </p>
            </div>
            <TuningField label="Expected batch window (minutes)"
                hint="A watch whose next run is sooner than this runs that occurrence realtime, and a batch not finished before the next run is cancelled and re-run realtime."
                value=window placeholder=ph_window list_id=""/>
            <div class="space-y-2">
                <Label>"If a batch fails or expires"</Label>
                <select
                    class=INPUT_CLASS
                    prop:value=move || failure.get()
                    on:change=move |ev| failure.set(event_target_value(&ev))
                >
                    <option value="">{format!("Instance default ({instance_failure})")}</option>
                    <option value="realtime_retry">"Retry once in realtime, then fail"</option>
                    <option value="error">"Fail the run"</option>
                </select>
            </div>
        </div>
        {move || save_error().map(|msg| view! {
            <Alert variant=AlertVariant::Error>
                <AlertTitle>"Not saved"</AlertTitle>
                <AlertDescription>{msg}</AlertDescription>
            </Alert>
        })}
        <div class="flex items-center gap-3">
            <Button on:click=on_save>"Save"</Button>
            <ActionStatus action=save/>
        </div>
    }
}

#[component]
fn LlmTuningForm(
    data: LlmTuningView,
    model_efforts: Option<(Vec<String>, Option<String>)>,
) -> impl IntoView {
    let LlmTuningView { provider, workspace, instance, warnings } = data;

    let (efforts, default_effort) = match model_efforts {
        Some((supported, default)) if !supported.is_empty() => (supported, default),
        _ => (provider_effort_suggestions(&provider), None),
    };

    let reasoning = RwSignal::new(workspace.reasoning_effort.clone());
    let title_reasoning = RwSignal::new(workspace.title_reasoning_effort.clone());
    let watch_reasoning = RwSignal::new(workspace.watch_reasoning_effort.clone());
    let temperature = RwSignal::new(workspace.temperature.clone());
    let title_temperature = RwSignal::new(workspace.title_temperature.clone());
    let watch_temperature = RwSignal::new(workspace.watch_temperature.clone());

    let placeholder = |instance_value: &str, fallback: &str| {
        if instance_value.is_empty() {
            fallback.to_string()
        } else {
            format!("{instance_value} (instance)")
        }
    };
    let effort_default = match &default_effort {
        Some(d) => format!("model default: {d}"),
        None => "provider default".to_string(),
    };
    let ph_reasoning = placeholder(&instance.reasoning_effort, &effort_default);
    let ph_title_reasoning = placeholder(&instance.title_reasoning_effort, "low if a title model and chat effort are set, else none");
    let ph_watch_reasoning = placeholder(&instance.watch_reasoning_effort, "same as chat");
    let ph_temperature = placeholder(&instance.temperature, "none (provider default)");
    let ph_title_temperature = placeholder(&instance.title_temperature, "none (provider default)");
    let ph_watch_temperature = placeholder(&instance.watch_temperature, "same as chat");

    let save = Action::new(|values: &LlmTuningValues| {
        let values = values.clone();
        async move { update_llm_tuning(values).await }
    });
    let on_save = move |_| {
        save.dispatch(LlmTuningValues {
            reasoning_effort: reasoning.get_untracked(),
            title_reasoning_effort: title_reasoning.get_untracked(),
            watch_reasoning_effort: watch_reasoning.get_untracked(),
            temperature: temperature.get_untracked(),
            title_temperature: title_temperature.get_untracked(),
            watch_temperature: watch_temperature.get_untracked(),
        });
    };

    let save_error = move || {
        save.value().get().and_then(|r| r.err()).map(|e| e.to_string())
    };

    view! {
        {(!warnings.is_empty()).then(|| view! {
            <Alert variant=AlertVariant::Warning>
                <AlertTitle>"Some saved values are invalid and are being ignored"</AlertTitle>
                <AlertDescription>
                    <ul class="list-disc pl-5">
                        {warnings.iter().map(|w| view! { <li class="font-mono text-xs">{w.clone()}</li> }).collect_view()}
                    </ul>
                    <p class="mt-2">"Fix or clear the fields below and save."</p>
                </AlertDescription>
            </Alert>
        })}
        <datalist id="llm-effort-suggestions">
            {efforts.into_iter().map(|v| view! { <option value=v></option> }).collect_view()}
        </datalist>
        <datalist id="llm-temperature-suggestions">
            {TEMPERATURE_SUGGESTIONS.iter().map(|v| view! { <option value=*v></option> }).collect_view()}
        </datalist>
        <div class="grid gap-4 sm:grid-cols-2">
            <TuningField label="Reasoning effort \u{2014} chat"
                hint="Passed to the provider unchanged."
                value=reasoning placeholder=ph_reasoning list_id="llm-effort-suggestions"/>
            <TuningField label="Temperature \u{2014} chat"
                hint="Sent as written; leave empty to send none."
                value=temperature placeholder=ph_temperature list_id="llm-temperature-suggestions"/>
            <TuningField label="Reasoning effort \u{2014} watches"
                hint="Scheduled watch runs."
                value=watch_reasoning placeholder=ph_watch_reasoning list_id="llm-effort-suggestions"/>
            <TuningField label="Temperature \u{2014} watches"
                hint="Scheduled watch runs."
                value=watch_temperature placeholder=ph_watch_temperature list_id="llm-temperature-suggestions"/>
            <TuningField label="Reasoning effort \u{2014} titles and summaries"
                hint="Cheap background calls."
                value=title_reasoning placeholder=ph_title_reasoning list_id="llm-effort-suggestions"/>
            <TuningField label="Temperature \u{2014} titles and summaries"
                hint="Cheap background calls."
                value=title_temperature placeholder=ph_title_temperature list_id="llm-temperature-suggestions"/>
        </div>
        {move || save_error().map(|msg| view! {
            <Alert variant=AlertVariant::Error>
                <AlertTitle>"Not saved"</AlertTitle>
                <AlertDescription>{msg}</AlertDescription>
            </Alert>
        })}
        <div class="flex items-center gap-3">
            <Button on:click=on_save>"Save"</Button>
            <ActionStatus action=save/>
        </div>
    }
}


#[cfg(all(test, feature = "ssr"))]
mod local_agent_card_tests {
    use super::*;
    use std::collections::HashMap;

    fn ctx(is_self_hosted: bool, permissions: Vec<Permission>, local_agents_available: bool) -> UserContext {
        UserContext {
            user_id: "user-1".to_string(),
            email: "user@example.com".to_string(),
            name: None,
            workspace_id: Some("ws-1".to_string()),
            workspace_name: Some("Test Workspace".to_string()),
            is_owner: false,
            subscription_tier: "team".to_string(),
            subscription_status: "active".to_string(),
            is_personal_mode: false,
            is_self_hosted,
            billing_enabled: false,
            billing_lapsed: false,
            local_agents_available,
            capabilities: HashMap::new(),
            chart_palette: "balanced".to_string(),
            permissions,
        }
    }

    #[test]
    fn the_ai_page_route_passes_the_local_agent_flag_only_for_a_self_hosted_admin() {
        let admin = [Permission::ManageAiConfig];
        assert_eq!(
            ai_page_route(&Ok(ctx(true, admin.to_vec(), false))),
            AiPageRoute::SelfHosted { local_agents_available: false }
        );
        assert_eq!(
            ai_page_route(&Ok(ctx(true, admin.to_vec(), true))),
            AiPageRoute::SelfHosted { local_agents_available: true }
        );
        assert_eq!(
            ai_page_route(&Ok(ctx(true, Vec::new(), true))),
            AiPageRoute::Profile,
            "a self-hosted user without ManageAiConfig is redirected"
        );
        assert_eq!(
            ai_page_route(&Ok(ctx(false, admin.to_vec(), true))),
            AiPageRoute::Profile,
            "a SaaS user is redirected"
        );
        assert_eq!(ai_page_route(&Err(ServerFnError::new("failed"))), AiPageRoute::Profile);
    }

    #[tokio::test]
    async fn the_ai_page_shows_the_chat_backend_card_first_only_with_a_local_agent_host() {
        let _ = any_spawner::Executor::init_tokio();
        tokio::task::LocalSet::new()
            .run_until(async {
                let without = Owner::new().with(|| {
                    view! { <SelfHostedView local_agents_available=false/> }.to_html()
                });
                assert!(!without.contains("Chat backend"), "card must be absent: {without}");
                assert!(
                    without.contains("Resolved Provider"),
                    "other Settings -> AI cards still render"
                );

                let with = Owner::new().with(|| {
                    view! { <SelfHostedView local_agents_available=true/> }.to_html()
                });
                let card = with
                    .find("Chat backend")
                    .expect("Chat backend card is rendered with a local-agent host");
                let provider = with
                    .find("Resolved Provider")
                    .expect("the resolved provider panel follows the card");
                assert!(
                    card < provider,
                    "the Chat backend card must be at the top of Settings -> AI, before the other cards"
                );
                // Let the detached settings load (which fails without a server
                // context in this unit test) settle without affecting the view.
                tokio::task::yield_now().await;
            })
            .await;
    }
}
