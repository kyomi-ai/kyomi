// SPDX-License-Identifier: AGPL-3.0-or-later

//! AI settings page (KYO-1054): who answers chats, Kyomi's built-in AI, and a
//! closed Advanced section (in [`super::ai_advanced`]).
//!
//! Self-hosted admins only. AI provider and model configuration on self-hosted
//! deployments is environment-driven (set outside the app), so the page shows
//! what actually resolved (via `get_resolved_ai_provider`) plus the variable
//! names. Reasoning effort, temperature, compaction and the watch LLM are tuned
//! per workspace here and override the instance `LLM_*` defaults. In SaaS mode
//! Kyomi manages AI for the workspace and there is no user-facing
//! configuration; navigating here redirects to profile. On self-hosted, only
//! workspace admins/owners (`Permission::ManageAiConfig` — the same permission
//! the workspace AI server functions in `server_fns/ai.rs` require) see the
//! panel; other self-hosted users are redirected to profile too, since the tab
//! is also hidden from them in `SettingsShell::visible_tabs`.

use leptos::prelude::*;
use leptos_router::components::Redirect;

use kyomi_types::Permission;

use crate::components::{
    Alert, AlertDescription, AlertTitle, AlertVariant, Button, ButtonSize, ButtonVariant, Card,
    Skeleton, INPUT_CLASS,
};
use crate::server_fns::ai::{
    get_llm_tuning, get_resolved_ai_provider, list_openrouter_models,
    update_chat_reasoning_effort, AiModelInfo, LlmTuningView, ResolvedAiProviderView,
};
use crate::server_fns::context::UserContext;

use super::ai_advanced::{LoadError, SaveError, StoredWarnings};
use super::ai_models::provider_label;
use super::ai_advanced::AdvancedCard;
use super::local_agents::LocalAgentsCard;

/// The resolved provider/model, shared by the agent list, the built-in AI card,
/// the thinking-effort choices and the Provider and key row.
pub(super) type ResolvedProvider = Resource<Result<ResolvedAiProviderView, ServerFnError>>;
pub(super) type Tuning = Resource<Result<LlmTuningView, ServerFnError>>;
pub(super) type Models = Resource<Result<Vec<AiModelInfo>, ServerFnError>>;

// ─────────────────────────────────────────────────────────────────────────────
// Page entry point
// ─────────────────────────────────────────────────────────────────────────────

/// Which view the Settings → AI page shows for a loaded user context.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AiPageRoute {
    /// SaaS user or self-hosted user without workspace admin permission.
    Profile,
    /// Self-hosted admin view, carrying whether this build has a local-agent
    /// host: only the desktop app has one.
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
        <div class="p-4 sm:p-6">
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

/// The self-hosted page: the agent choice (desktop only), Kyomi's built-in AI
/// and the Advanced rows.
#[component]
fn SelfHostedView(local_agents_available: bool) -> impl IntoView {
    let resolved: ResolvedProvider = Resource::new(|| (), |_| get_resolved_ai_provider());
    let tuning: Tuning = Resource::new(|| (), |_| get_llm_tuning());
    // Model-specific effort suggestions from OpenRouter, when that is the
    // backend. Errors and empty lists degrade to the static suggestions.
    let models: Models = Resource::new(|| (), |_| list_openrouter_models(false));

    view! {
        <div class="space-y-5">
            <LocalAgentsCard
                local_agents_available=Signal::stored(local_agents_available)
                resolved=resolved
            />
            <BuiltInAiCard local_agents_available resolved tuning models/>
            <AdvancedCard local_agents_available resolved tuning models/>
        </div>
    }
}

/// A settings card: a serif title, a line under it and the body.
#[component]
pub(super) fn SettingsCard(
    title: &'static str,
    description: &'static str,
    children: Children,
) -> impl IntoView {
    view! {
        <Card>
            <div class="p-5">
                <h2 class="text-xl font-display text-foreground">{title}</h2>
                <p class="text-sm text-muted-foreground">{description}</p>
                {children()}
            </div>
        </Card>
    }
}

/// The small state dot beside a status word: filled when the thing is there.
#[component]
pub(super) fn StatusDot(on: bool, text: &'static str) -> impl IntoView {
    let class = if on {
        "h-2 w-2 rounded-full bg-success-foreground"
    } else {
        "h-2 w-2 rounded-full border border-muted-foreground"
    };
    view! {
        <span class="inline-flex items-center gap-1.5 whitespace-nowrap text-xs text-muted-foreground">
            <span class=class aria-hidden="true"></span>
            {text}
        </span>
    }
}

fn built_in_ai_description(local_agents_available: bool) -> &'static str {
    if local_agents_available {
        "Runs your watches, summaries, Dashboard Copilot and Chart Builder, even when another agent answers your chats."
    } else {
        "Answers chats and runs your watches, summaries, Dashboard Copilot and Chart Builder."
    }
}

#[component]
fn BuiltInAiCard(
    local_agents_available: bool,
    resolved: ResolvedProvider,
    tuning: Tuning,
    models: Models,
) -> impl IntoView {
    view! {
        <SettingsCard
            title="Kyomi's built-in AI"
            description=built_in_ai_description(local_agents_available)
        >
            <div class="mt-4 divide-y divide-border overflow-hidden rounded-lg border border-border">
                <Transition fallback=move || view! {
                    <div class="px-4 py-3"><Skeleton class="h-10 w-full"/></div>
                }>
                    {move || Suspend::new(async move {
                        view! { <ModelRow resolved=resolved.await/> }
                    })}
                </Transition>
                <Transition fallback=move || view! {
                    <div class="px-4 py-3"><Skeleton class="h-10 w-full"/></div>
                }>
                    {move || Suspend::new(async move {
                        match tuning.await {
                            Ok(data) => {
                                let model_id = match resolved.await {
                                    Ok(ResolvedAiProviderView::Resolved { model, .. }) => model,
                                    _ => None,
                                };
                                let choices = effort_choices(&data.provider, models.await, model_id);
                                view! { <ThinkingEffort data choices/> }.into_any()
                            }
                            Err(e) => view! {
                                <div class="px-4 py-3">
                                    <LoadError title="Couldn't load LLM tuning" message=e.to_string()/>
                                </div>
                            }.into_any(),
                        }
                    })}
                </Transition>
            </div>
        </SettingsCard>
    }
}

/// Provider and model in one line with whether a key is set, or why there is
/// none.
#[component]
fn ModelRow(resolved: Result<ResolvedAiProviderView, ServerFnError>) -> impl IntoView {
    match resolved {
        Ok(ResolvedAiProviderView::Resolved {
            provider,
            model,
            has_api_key,
            ..
        }) => {
            let line = format!(
                "{} \u{b7} {}",
                provider_label(&provider),
                model.unwrap_or_else(|| "Provider default".to_string())
            );
            let status = if has_api_key { "Key set" } else { "No key" };
            view! {
                <div class="flex flex-wrap items-center gap-3 px-4 py-3">
                    <div class="min-w-0 flex-1">
                        <div class="text-sm font-semibold text-foreground">"Model"</div>
                        <div class="break-all text-xs text-muted-foreground">{line}</div>
                    </div>
                    <StatusDot on=has_api_key text=status/>
                </div>
            }
            .into_any()
        }
        Ok(ResolvedAiProviderView::Unconfigured { reason }) => view! {
            <div class="px-4 py-3">
                <Alert variant=AlertVariant::Warning>
                    <AlertTitle>"AI is not configured"</AlertTitle>
                    <AlertDescription>{reason}</AlertDescription>
                </Alert>
            </div>
        }
        .into_any(),
        Err(e) => view! {
            <div class="px-4 py-3">
                <Alert variant=AlertVariant::Error>
                    <AlertTitle>"Couldn't determine what's configured"</AlertTitle>
                    <AlertDescription>{e.to_string()}</AlertDescription>
                </Alert>
            </div>
        }
        .into_any(),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Thinking effort in chat
// ─────────────────────────────────────────────────────────────────────────────

/// Reasoning-effort suggestions for a provider. Suggestions only: any value can
/// be entered and is passed to the provider unchanged, because the vocabulary
/// differs per provider and model and keeps changing.
fn provider_effort_suggestions(provider: &str) -> Vec<String> {
    let list: &[&str] = match provider {
        "anthropic" => &["low", "medium", "high", "xhigh", "max"],
        "gemini" => &["minimal", "low", "medium", "high", "1024"],
        _ => &["none", "minimal", "low", "medium", "high", "xhigh", "max"],
    };
    list.iter().map(|s| (*s).to_string()).collect()
}

/// The effort values to offer for the model in use, and that model's own
/// default when it reports one.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct EffortChoices {
    pub efforts: Vec<String>,
    pub model_default: Option<String>,
}

pub(super) fn effort_choices(
    provider: &str,
    models: Result<Vec<AiModelInfo>, ServerFnError>,
    model_id: Option<String>,
) -> EffortChoices {
    let model = models
        .ok()
        .and_then(|list| list.into_iter().find(|m| Some(&m.id) == model_id.as_ref()));
    match model {
        Some(m) if !m.supported_efforts.is_empty() => EffortChoices {
            efforts: m.supported_efforts,
            model_default: m.default_effort,
        },
        _ => EffortChoices {
            efforts: provider_effort_suggestions(provider),
            model_default: None,
        },
    }
}

fn effort_label(value: &str) -> String {
    match value {
        "none" => "None".to_string(),
        "minimal" => "Minimal".to_string(),
        "low" => "Low".to_string(),
        "medium" => "Medium".to_string(),
        "high" => "High".to_string(),
        "xhigh" => "Extra high".to_string(),
        "max" => "Max".to_string(),
        other => other.to_string(),
    }
}

/// What "nothing set here" means: the instance value if there is one, else the
/// model's own default.
fn default_effort_label(instance: &str, model_default: Option<&str>) -> String {
    if !instance.is_empty() {
        format!("Instance default ({})", effort_label(instance))
    } else if let Some(default) = model_default {
        format!("Model's default ({})", effort_label(default))
    } else {
        "Model's default".to_string()
    }
}

const DEFAULT_CHOICE: &str = "";
/// The list entry that opens the free-text field.
const OTHER_CHOICE: &str = "__other__";
/// The list entry for a stored value the server ignores because it is invalid.
const INVALID_CHOICE: &str = "__invalid__";

/// The warning key of the chat effort; the other tuning keys belong to the
/// Fine-tuning row.
pub(super) const CHAT_EFFORT_WARNING_PREFIX: &str = "reasoning_effort:";

/// Which list entry stands for what is stored.
fn choice_for(stored: &str, invalid: bool) -> String {
    if stored.is_empty() && invalid {
        INVALID_CHOICE.to_string()
    } else {
        stored.to_string()
    }
}

/// The list entries as `(value, label)`. A stored value that is not suggested
/// is listed as it is.
fn effort_options(
    choices: &EffortChoices,
    instance: &str,
    stored: &str,
    invalid: bool,
) -> Vec<(String, String)> {
    let mut options = vec![(
        DEFAULT_CHOICE.to_string(),
        default_effort_label(instance, choices.model_default.as_deref()),
    )];
    options.extend(
        choices
            .efforts
            .iter()
            .map(|v| (v.clone(), effort_label(v))),
    );
    if !stored.is_empty() && !choices.efforts.iter().any(|v| v == stored) {
        options.push((stored.to_string(), stored.to_string()));
    }
    if stored.is_empty() && invalid {
        options.push((INVALID_CHOICE.to_string(), "Saved value is invalid".to_string()));
    }
    options.push((OTHER_CHOICE.to_string(), "Other value\u{2026}".to_string()));
    options
}

/// Whether a list entry is a value to store, and not one that only describes
/// what is stored or opens the free-text field.
fn is_effort_value(choice: &str) -> bool {
    choice != OTHER_CHOICE && choice != INVALID_CHOICE
}

/// What the thinking effort control holds across saves.
#[derive(Clone, Copy)]
struct EffortState {
    /// The value the server holds.
    stored: RwSignal<String>,
    /// Warnings about the stored value.
    warnings: RwSignal<Vec<String>>,
    /// The list entry shown.
    choice: RwSignal<String>,
    /// A choice made while another was being saved.
    queued: StoredValue<Option<String>>,
    /// The "Other value…" field is open and not submitted.
    field_awaits_input: StoredValue<bool>,
}

impl EffortState {
    /// Apply a finished save (`None` if it failed) and return the choice to
    /// save next.
    fn settle(self, saved: Option<String>) -> Option<String> {
        if let Some(value) = saved {
            self.warnings.set(Vec::new());
            self.stored.set(value);
        }
        let next = self.queued.try_update_value(Option::take).flatten();
        // A later choice, or a field being typed in, stays as the person left it.
        if next.is_none() && !self.field_awaits_input.get_value() {
            self.choice.set(choice_for(
                &self.stored.get_untracked(),
                !self.warnings.with_untracked(Vec::is_empty),
            ));
        }
        next
    }
}

#[component]
fn ThinkingEffort(data: LlmTuningView, choices: EffortChoices) -> impl IntoView {
    let LlmTuningView {
        workspace,
        instance,
        warnings,
        ..
    } = data;
    let instance_effort = instance.reasoning_effort;
    let chat_warnings: Vec<String> = warnings
        .into_iter()
        .filter(|w| w.starts_with(CHAT_EFFORT_WARNING_PREFIX))
        .collect();

    let stored = RwSignal::new(workspace.reasoning_effort.clone());
    let warnings = RwSignal::new(chat_warnings);
    let invalid = Signal::derive(move || !warnings.with(Vec::is_empty));
    let choice = RwSignal::new(choice_for(
        &workspace.reasoning_effort,
        !warnings.with_untracked(Vec::is_empty),
    ));
    let other_text = RwSignal::new(String::new());

    // Only the chat effort is sent: the other tuning values stay as stored.
    let save = Action::new(|value: &String| {
        let value = value.trim().to_string();
        async move {
            update_chat_reasoning_effort(value.clone())
                .await
                .map(|()| value)
        }
    });
    let pending = save.pending();
    let save_error = Signal::derive(move || {
        save.value().try_get().flatten().and_then(|r| r.err()).map(|e| e.to_string())
    });
    let select_ref = NodeRef::<leptos::html::Select>::new();
    let state = EffortState {
        stored,
        warnings,
        choice,
        queued: StoredValue::new(None),
        field_awaits_input: StoredValue::new(false),
    };
    Effect::new(move |_| {
        let Some(result) = save.value().get() else {
            return;
        };
        // The result closes the "Other value…" field, which may hold focus.
        let other_was_open = choice.get_untracked() == OTHER_CHOICE;
        match state.settle(result.ok()) {
            Some(next) => {
                save.dispatch(next);
            }
            None => {
                if other_was_open
                    && choice.get_untracked() != OTHER_CHOICE
                    && let Some(select) = select_ref.get_untracked()
                    && let Err(e) = select.focus()
                {
                    leptos::logging::warn!("could not focus the thinking effort control: {e:?}");
                }
            }
        }
    });

    // The control is not disabled while saving, which would lose keyboard
    // focus. A choice made then is saved when the current save finishes.
    let save_latest = move |value: String| {
        if pending.get_untracked() {
            state.queued.set_value(Some(value));
        } else {
            save.dispatch(value);
        }
    };
    let on_change = move |ev: web_sys::Event| {
        let value = event_target_value(&ev);
        choice.set(value.clone());
        state.field_awaits_input.set_value(value == OTHER_CHOICE);
        if value == OTHER_CHOICE {
            other_text.set(stored.get_untracked());
        } else if is_effort_value(&value) {
            save_latest(value);
        }
    };
    let save_other = move || {
        state.field_awaits_input.set_value(false);
        save_latest(other_text.get_untracked());
    };
    let options = move || {
        effort_options(&choices, &instance_effort, &stored.get(), invalid.get())
    };

    view! {
        <div class="px-4 py-3">
            <div class="grid items-center gap-3 sm:grid-cols-[1fr_220px]">
                <div>
                    <label class="block text-sm font-semibold text-foreground" for="chat-thinking-effort">
                        "Thinking effort in chat"
                    </label>
                    <span class="text-xs text-muted-foreground">
                        "Higher is more careful, but slower and costs more"
                    </span>
                </div>
                <select
                    id="chat-thinking-effort"
                    node_ref=select_ref
                    class=INPUT_CLASS
                    on:change=on_change
                >
                    {move || options().into_iter().map(|(value, label)| {
                        let selected_value = value.clone();
                        view! {
                            <option
                                value=value
                                prop:selected=move || choice.get() == selected_value
                            >
                                {label}
                            </option>
                        }
                    }).collect_view()}
                </select>
            </div>
            <Show when=move || choice.get() == OTHER_CHOICE>
                <form
                    class="mt-3 flex items-center gap-2"
                    on:submit=move |ev| {
                        ev.prevent_default();
                        save_other();
                    }
                >
                    <input
                        type="text"
                        class=INPUT_CLASS
                        aria-label="Other thinking effort value"
                        placeholder="Type an effort value"
                        autocomplete="off"
                        prop:value=move || other_text.get()
                        on:input=move |ev| other_text.set(event_target_value(&ev))
                    />
                    // Not disabled while saving, like the select: a disabled
                    // submit button also blocks Enter, and the value is queued.
                    <Button
                        variant=ButtonVariant::Secondary
                        size=ButtonSize::Sm
                        button_type="submit"
                    >
                        "Save"
                    </Button>
                </form>
            </Show>
            <StoredWarnings warnings hint="Choose a value to replace it."/>
            <SaveError message=save_error/>
            // A failure shows once, in the alert above.
            <div class="mt-1 text-right" aria-live="polite">
                <Show when=move || pending.try_get().unwrap_or(false) || save_error.get().is_none()>
                    <crate::components::ActionStatus action=save/>
                </Show>
            </div>
        </div>
    }
}

#[cfg(all(test, feature = "ssr"))]
mod tests {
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

    fn effort_state(stored: &str, choice: &str) -> EffortState {
        EffortState {
            stored: RwSignal::new(stored.into()),
            warnings: RwSignal::new(Vec::new()),
            choice: RwSignal::new(choice.into()),
            queued: StoredValue::new(None),
            field_awaits_input: StoredValue::new(false),
        }
    }

    #[test]
    fn a_failed_later_save_leaves_the_control_on_what_the_earlier_one_stored() {
        Owner::new().with(|| {
            let state = effort_state("low", "max");
            state.queued.set_value(Some("max".into()));
            assert_eq!(state.settle(Some("high".into())).as_deref(), Some("max"));
            assert_eq!(state.choice.get_untracked(), "max", "the later choice stays shown");
            assert_eq!(state.settle(None), None);
            assert_eq!(state.stored.get_untracked(), "high");
            assert_eq!(state.choice.get_untracked(), "high");
        });
    }

    #[test]
    fn a_finishing_save_does_not_close_a_field_being_typed_in() {
        Owner::new().with(|| {
            let state = effort_state("low", OTHER_CHOICE);
            state.field_awaits_input.set_value(true);
            assert_eq!(state.settle(Some("high".into())), None);
            assert_eq!(state.stored.get_untracked(), "high");
            assert_eq!(state.choice.get_untracked(), OTHER_CHOICE);
        });
    }

    #[test]
    fn entries_that_are_not_effort_values_are_never_saved() {
        assert!(!is_effort_value(INVALID_CHOICE));
        assert!(!is_effort_value(OTHER_CHOICE));
        assert!(is_effort_value("high"));
        assert!(is_effort_value(""), "the model's default");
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

    /// Renders the self-hosted view without a server, so every resource is still
    /// loading: what shows is the page's own chrome.
    async fn render_view(local_agents_available: bool) -> String {
        let _ = any_spawner::Executor::init_tokio();
        tokio::task::LocalSet::new()
            .run_until(async move {
                let html = Owner::new().with(|| {
                    view! { <SelfHostedView local_agents_available/> }.to_html()
                });
                // Let the detached settings loads (which fail without a server
                // context in this unit test) settle without affecting the view.
                tokio::task::yield_now().await;
                html
            })
            .await
    }

    #[tokio::test]
    async fn the_choice_of_agent_comes_first_only_where_local_agents_exist() {
        let without = render_view(false).await;
        assert!(!without.contains("Who answers your chats"), "{without}");

        let with = render_view(true).await;
        let choice = with.find("Who answers your chats").expect("the agent choice");
        let built_in = with.find("built-in AI").expect("the built-in AI card");
        assert!(choice < built_in, "{with}");
    }

    #[tokio::test]
    async fn the_expert_settings_are_four_closed_rows() {
        for local_agents_available in [false, true] {
            let html = render_view(local_agents_available).await;
            assert_eq!(html.matches("<details").count(), 4, "{html}");
            assert_eq!(html.matches("<summary").count(), 4, "{html}");
            assert!(!html.contains("<details open"), "rows start closed: {html}");
            for row in ["Fine-tuning", "Long conversations", "Separate AI for watches", "Provider and key"] {
                assert!(html.contains(row), "missing row {row}: {html}");
            }
            assert!(!html.contains("Ask your Kyomi admin"), "{html}");
        }
    }

    fn choices(efforts: &[&str], model_default: Option<&str>) -> EffortChoices {
        EffortChoices {
            efforts: efforts.iter().map(|s| (*s).to_string()).collect(),
            model_default: model_default.map(str::to_string),
        }
    }

    #[test]
    fn thinking_effort_offers_the_default_the_suggestions_and_other() {
        let options = effort_options(&choices(&["low", "xhigh"], None), "", "", false);
        assert_eq!(
            options,
            vec![
                (String::new(), "Model's default".to_string()),
                ("low".to_string(), "Low".to_string()),
                ("xhigh".to_string(), "Extra high".to_string()),
                (OTHER_CHOICE.to_string(), "Other value\u{2026}".to_string()),
            ]
        );
        assert_eq!(default_effort_label("high", Some("medium")), "Instance default (High)");
        assert_eq!(default_effort_label("", Some("medium")), "Model's default (Medium)");
    }

    #[test]
    fn a_stored_effort_outside_the_list_is_shown_as_it_is() {
        let options = effort_options(&choices(&["low"], None), "", "2048", false);
        assert!(options.contains(&("2048".to_string(), "2048".to_string())), "{options:?}");
        assert_eq!(choice_for("2048", false), "2048");
    }

    #[test]
    fn an_invalid_stored_effort_is_listed_so_picking_the_default_replaces_it() {
        let options = effort_options(&choices(&["low"], None), "", "", true);
        assert!(
            options.contains(&(INVALID_CHOICE.to_string(), "Saved value is invalid".to_string())),
            "{options:?}"
        );
        assert_eq!(choice_for("", true), INVALID_CHOICE);
    }

    #[test]
    fn the_built_in_ai_text_names_what_it_answers_in_each_build() {
        assert!(built_in_ai_description(true).contains("even when another agent"));
        assert!(!built_in_ai_description(false).contains("another agent"));
        for text in [built_in_ai_description(true), built_in_ai_description(false)] {
            assert!(text.contains("Dashboard Copilot and Chart Builder"), "{text}");
        }
    }
}
