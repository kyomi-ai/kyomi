// SPDX-License-Identifier: AGPL-3.0-or-later

//! The Advanced section of Settings → AI (KYO-1054): four rows, closed when the
//! page opens, each showing its current state while closed. Every row saves only
//! its own settings.

use leptos::prelude::*;
use phosphor_leptos::{Icon, IconData};

use crate::components::{
    ActionStatus, Alert, AlertDescription, AlertTitle, AlertVariant, Button, Skeleton,
    INPUT_CLASS,
};
use crate::server_fns::ai::{
    get_compaction_settings, get_watch_llm, update_compaction_settings,
    update_llm_fine_tuning, update_watch_llm, CompactionSettingsView, CompactionValues,
    LlmFineTuningValues, LlmTuningValues, LlmTuningView, ResolvedAiProviderView,
    WatchLlmEffective, WatchLlmValues, WatchLlmView,
};

use super::ai_models::provider_label;
use super::billing::format_number;
use super::ai::{
    effort_choices, Models, ResolvedProvider, SettingsCard, Tuning,
    CHAT_EFFORT_WARNING_PREFIX,
};

/// What a closed row says about itself.
#[derive(Clone, Debug, PartialEq)]
struct RowSummary {
    text: String,
    /// Some stored values are invalid and ignored.
    warning: bool,
}

impl RowSummary {
    fn new(text: impl Into<String>, warning: bool) -> Self {
        Self {
            text: text.into(),
            warning,
        }
    }
}

/// A closed row whose body is revealed by its summary. `<details>` gives the
/// keyboard and screen reader behaviour natively.
#[component]
fn AdvancedRow(
    icon: IconData,
    title: &'static str,
    summary: RwSignal<Option<RowSummary>>,
    children: Children,
) -> impl IntoView {
    view! {
        <details class="group border-b border-border last:border-b-0">
            <summary class="flex flex-wrap sm:flex-nowrap cursor-pointer list-none items-center gap-3 px-4 py-3.5 hover:bg-muted focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring [&::-webkit-details-marker]:hidden">
                <Icon icon=icon size="16px" />
                <span class="flex-1 text-sm font-semibold text-foreground">{title}</span>
                <span class="order-3 sm:order-none w-full sm:w-auto pl-7 sm:pl-0 sm:text-right text-xs text-muted-foreground">
                    {move || match summary.get() {
                        None => view! { <Skeleton class="inline-block h-3 w-24"/> }.into_any(),
                        Some(RowSummary { text, warning }) => view! {
                            <span class="inline-flex items-center gap-1.5">
                                {warning.then(|| view! {
                                    <span class="inline-flex text-warning-foreground">
                                        <Icon icon=phosphor_leptos::WARNING size="14px" />
                                        <span class="sr-only">"Some saved values are invalid."</span>
                                    </span>
                                })}
                                {text}
                            </span>
                        }.into_any(),
                    }}
                </span>
                <span class="inline-flex transition-transform group-open:rotate-90">
                    <Icon icon=phosphor_leptos::CARET_RIGHT size="14px" />
                </span>
            </summary>
            <div class="px-4 pb-4 pt-1 sm:pl-11">{children()}</div>
        </details>
    }
}

#[component]
pub(super) fn AdvancedCard(
    local_agents_available: bool,
    resolved: ResolvedProvider,
    tuning: Tuning,
    models: Models,
) -> impl IntoView {
    view! {
        <SettingsCard title="Advanced" description="Kyomi works well without changing these.">
            <div class="mt-4 overflow-hidden rounded-lg border border-border">
                <FineTuningRow resolved tuning models/>
                <CompactionRow/>
                <WatchRow/>
                <ProviderRow desktop=local_agents_available resolved/>
            </div>
        </SettingsCard>
    }
}

/// The list of invalid stored values being ignored, as today.
#[component]
pub(super) fn StoredWarnings(
    warnings: RwSignal<Vec<String>>,
    /// What to do about them.
    #[prop(default = "Fix or clear the fields below and save.")]
    hint: &'static str,
) -> impl IntoView {
    view! {
        {move || (!warnings.with(Vec::is_empty)).then(|| view! {
            <div class="my-3">
                <Alert variant=AlertVariant::Warning>
                    <AlertTitle>"Some saved values are invalid and are being ignored"</AlertTitle>
                    <AlertDescription>
                        <ul class="list-disc pl-5">
                            {warnings.get().into_iter().map(|w| view! { <li class="font-mono text-xs">{w}</li> }).collect_view()}
                        </ul>
                        <p class="mt-2">{hint}</p>
                    </AlertDescription>
                </Alert>
            </div>
        })}
    }
}

#[component]
pub(super) fn LoadError(title: &'static str, message: String) -> impl IntoView {
    view! {
        <Alert variant=AlertVariant::Error>
            <AlertTitle>{title}</AlertTitle>
            <AlertDescription>{message}</AlertDescription>
        </Alert>
    }
}

#[component]
pub(super) fn SaveError(#[prop(into)] message: Signal<Option<String>>) -> impl IntoView {
    view! {
        <div aria-live="polite">
            {move || message.get().map(|msg| view! {
                <div class="my-3">
                    <Alert variant=AlertVariant::Error>
                        <AlertTitle>"Not saved"</AlertTitle>
                        <AlertDescription>{msg}</AlertDescription>
                    </Alert>
                </div>
            })}
        </div>
    }
}

/// `{value} (instance)` when the instance sets one, else the fallback.
fn inherit(instance_value: &str, fallback: &str) -> String {
    if instance_value.is_empty() {
        fallback.to_string()
    } else {
        format!("{instance_value} (instance)")
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Fine-tuning
// ─────────────────────────────────────────────────────────────────────────────

const TEMPERATURE_SUGGESTIONS: &[&str] = &["0", "0.1", "0.3", "0.7", "1"];

fn fine_tuning_values(v: &LlmTuningValues) -> [&str; 5] {
    [
        &v.title_reasoning_effort,
        &v.watch_reasoning_effort,
        &v.temperature,
        &v.title_temperature,
        &v.watch_temperature,
    ]
}

/// How many of the five settings are set, by the workspace or by the instance.
fn fine_tuning_summary(workspace: &LlmTuningValues, instance: &LlmTuningValues) -> String {
    let set = fine_tuning_values(workspace)
        .into_iter()
        .zip(fine_tuning_values(instance))
        .filter(|(w, i)| !w.is_empty() || !i.is_empty())
        .count();
    match set {
        0 => "All defaults".to_string(),
        1 => "1 custom value".to_string(),
        n => format!("{n} custom values"),
    }
}

#[component]
fn FineTuningRow(resolved: ResolvedProvider, tuning: Tuning, models: Models) -> impl IntoView {
    let summary = RwSignal::new(None);
    view! {
        <AdvancedRow icon=phosphor_leptos::SLIDERS_HORIZONTAL title="Fine-tuning" summary>
            <Transition fallback=move || view! { <Skeleton class="h-40 w-full"/> }>
                {move || Suspend::new(async move {
                    match tuning.await {
                        Ok(data) => {
                            let model_id = match resolved.await {
                                Ok(ResolvedAiProviderView::Resolved { model, .. }) => model,
                                _ => None,
                            };
                            let efforts = effort_choices(&data.provider, models.await, model_id).efforts;
                            view! { <FineTuningForm data efforts summary/> }.into_any()
                        }
                        Err(e) => {
                            summary.set(Some(RowSummary::new("Couldn't load", false)));
                            view! { <LoadError title="Couldn't load LLM tuning" message=e.to_string()/> }.into_any()
                        }
                    }
                })}
            </Transition>
        </AdvancedRow>
    }
}

#[component]
fn TuningInput(
    label: &'static str,
    column: &'static str,
    value: RwSignal<String>,
    placeholder: String,
    list_id: &'static str,
) -> impl IntoView {
    view! {
        <div>
            // The column headings are hidden on narrow windows.
            <span class="mb-1 block text-xs text-muted-foreground sm:hidden" aria-hidden="true">{column}</span>
            <input
                type="text"
                class=INPUT_CLASS
                aria-label=label
                list=list_id
                placeholder=placeholder
                autocomplete="off"
                prop:value=move || value.get()
                on:input=move |ev| value.set(event_target_value(&ev))
            />
        </div>
    }
}

#[component]
fn FineTuningForm(
    data: LlmTuningView,
    efforts: Vec<String>,
    summary: RwSignal<Option<RowSummary>>,
) -> impl IntoView {
    let LlmTuningView {
        workspace,
        instance,
        warnings,
        ..
    } = data;
    let warnings = RwSignal::new(
        warnings
            .into_iter()
            .filter(|w| !w.starts_with(CHAT_EFFORT_WARNING_PREFIX))
            .collect::<Vec<_>>(),
    );

    let title_reasoning = RwSignal::new(workspace.title_reasoning_effort.clone());
    let watch_reasoning = RwSignal::new(workspace.watch_reasoning_effort.clone());
    let temperature = RwSignal::new(workspace.temperature.clone());
    let title_temperature = RwSignal::new(workspace.title_temperature.clone());
    let watch_temperature = RwSignal::new(workspace.watch_temperature.clone());

    // What is stored, which is what the closed row describes.
    let stored = RwSignal::new(workspace);
    let instance_for_summary = instance.clone();
    Effect::new(move |_| {
        summary.set(Some(RowSummary::new(
            stored.with(|s| fine_tuning_summary(s, &instance_for_summary)),
            !warnings.with(Vec::is_empty),
        )));
    });

    // Only these five are sent: the chat effort stays as stored.
    let save = Action::new(|values: &LlmFineTuningValues| {
        let values = values.clone();
        async move {
            update_llm_fine_tuning(values.clone())
                .await
                .map(|()| values)
        }
    });
    Effect::new(move |_| {
        if let Some(Ok(values)) = save.value().get() {
            warnings.set(Vec::new());
            stored.update(|s| {
                s.title_reasoning_effort = values.title_reasoning_effort.trim().to_string();
                s.watch_reasoning_effort = values.watch_reasoning_effort.trim().to_string();
                s.temperature = values.temperature.trim().to_string();
                s.title_temperature = values.title_temperature.trim().to_string();
                s.watch_temperature = values.watch_temperature.trim().to_string();
            });
        }
    });
    let on_save = move |_| {
        if !save.pending().get_untracked() {
            save.dispatch(LlmFineTuningValues {
                title_reasoning_effort: title_reasoning.get_untracked(),
                watch_reasoning_effort: watch_reasoning.get_untracked(),
                temperature: temperature.get_untracked(),
                title_temperature: title_temperature.get_untracked(),
                watch_temperature: watch_temperature.get_untracked(),
            });
        }
    };
    let save_error = Signal::derive(move || {
        save.value().try_get().flatten().and_then(|r| r.err()).map(|e| e.to_string())
    });

    let ph_temperature = inherit(&instance.temperature, "Provider default");
    let ph_watch_reasoning = inherit(&instance.watch_reasoning_effort, "Same as chat");
    let ph_watch_temperature = inherit(&instance.watch_temperature, "Same as chat");
    let ph_title_reasoning = inherit(&instance.title_reasoning_effort, "Automatic");
    let ph_title_temperature = inherit(&instance.title_temperature, "Provider default");

    let row_label = "text-sm font-medium text-foreground sm:font-normal";

    view! {
        <p class="text-sm text-muted-foreground">"Leave a field empty to use the default."</p>
        <StoredWarnings warnings/>
        <datalist id="llm-effort-suggestions">
            {efforts.into_iter().map(|v| view! { <option value=v></option> }).collect_view()}
        </datalist>
        <datalist id="llm-temperature-suggestions">
            {TEMPERATURE_SUGGESTIONS.iter().map(|v| view! { <option value=*v></option> }).collect_view()}
        </datalist>
        <div class="my-3 grid items-center gap-2.5 sm:grid-cols-[1.1fr_1fr_1fr]">
            <span class="hidden sm:block"></span>
            <span class="hidden text-xs text-muted-foreground sm:block">"Thinking effort"</span>
            <span class="hidden text-xs text-muted-foreground sm:block">"Temperature"</span>

            <span class=row_label>"Chat"</span>
            <span class="text-xs text-muted-foreground">
                <span class="sm:hidden">"Thinking effort: "</span>
                "Set above"
            </span>
            <TuningInput column="Temperature" label="Chat temperature" value=temperature placeholder=ph_temperature list_id="llm-temperature-suggestions"/>

            <span class=row_label>"Watches"</span>
            <TuningInput column="Thinking effort" label="Watch thinking effort" value=watch_reasoning placeholder=ph_watch_reasoning list_id="llm-effort-suggestions"/>
            <TuningInput column="Temperature" label="Watch temperature" value=watch_temperature placeholder=ph_watch_temperature list_id="llm-temperature-suggestions"/>

            <span class=row_label>"Titles and summaries"</span>
            <TuningInput column="Thinking effort" label="Title and summary thinking effort" value=title_reasoning placeholder=ph_title_reasoning list_id="llm-effort-suggestions"/>
            <TuningInput column="Temperature" label="Title and summary temperature" value=title_temperature placeholder=ph_title_temperature list_id="llm-temperature-suggestions"/>
        </div>
        <SaveError message=save_error/>
        <div class="flex items-center gap-3">
            <Button on:click=on_save>"Save"</Button>
            <ActionStatus action=save/>
        </div>
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Long conversations (compaction)
// ─────────────────────────────────────────────────────────────────────────────

const DEFAULT_COMPACTION_FRACTION: &str = "0.75";

/// What is in effect: a token count wins over a fraction at every layer
/// (`llm_compaction::resolve_with_source`).
fn compaction_summary(workspace: &CompactionValues, instance: &CompactionValues) -> String {
    let first = |a: &str, b: &str| [a, b].into_iter().find(|v| !v.is_empty()).map(str::to_string);
    if let Some(tokens) = first(&workspace.threshold, &instance.threshold) {
        return format!("Summarised at {} tokens", tokens.parse().map_or_else(|_| tokens.clone(), format_number));
    }
    let fraction = first(&workspace.fraction, &instance.fraction)
        .unwrap_or_else(|| DEFAULT_COMPACTION_FRACTION.to_string());
    match fraction.parse::<f64>() {
        Ok(f) => format!("Summarised when {}% full", (f * 1000.0).round() / 10.0),
        Err(_) => format!("Summarised at fraction {fraction}"),
    }
}

#[component]
fn CompactionRow() -> impl IntoView {
    let settings = Resource::new(|| (), |_| get_compaction_settings());
    let summary = RwSignal::new(None);
    view! {
        <AdvancedRow icon=phosphor_leptos::CHATS title="Long conversations" summary>
            <Transition fallback=move || view! { <Skeleton class="h-40 w-full"/> }>
                {move || Suspend::new(async move {
                    match settings.await {
                        Ok(data) => view! { <CompactionForm data summary/> }.into_any(),
                        Err(e) => {
                            summary.set(Some(RowSummary::new("Couldn't load", false)));
                            view! { <LoadError title="Couldn't load compaction settings" message=e.to_string()/> }.into_any()
                        }
                    }
                })}
            </Transition>
        </AdvancedRow>
    }
}

#[component]
fn CompactionForm(
    data: CompactionSettingsView,
    summary: RwSignal<Option<RowSummary>>,
) -> impl IntoView {
    let CompactionSettingsView {
        workspace,
        instance,
        warnings,
    } = data;
    let warnings = RwSignal::new(warnings);
    let fraction = RwSignal::new(workspace.fraction.clone());
    let threshold = RwSignal::new(workspace.threshold.clone());
    let stored = RwSignal::new(workspace);

    let ph_fraction = inherit(
        &instance.fraction,
        &format!("{DEFAULT_COMPACTION_FRACTION} (default)"),
    );
    let ph_threshold = inherit(&instance.threshold, "Not set");

    Effect::new(move |_| {
        summary.set(Some(RowSummary::new(
            stored.with(|s| compaction_summary(s, &instance)),
            !warnings.with(Vec::is_empty),
        )));
    });

    let save = Action::new(|values: &CompactionValues| {
        let values = values.clone();
        async move {
            update_compaction_settings(values.clone())
                .await
                .map(|()| values)
        }
    });
    Effect::new(move |_| {
        if let Some(Ok(values)) = save.value().get() {
            warnings.set(Vec::new());
            stored.set(CompactionValues {
                fraction: values.fraction.trim().to_string(),
                threshold: values.threshold.trim().to_string(),
            });
        }
    });
    let on_save = move |_| {
        if !save.pending().get_untracked() {
            save.dispatch(CompactionValues {
                fraction: fraction.get_untracked(),
                threshold: threshold.get_untracked(),
            });
        }
    };
    let save_error = Signal::derive(move || {
        save.value().try_get().flatten().and_then(|r| r.err()).map(|e| e.to_string())
    });

    view! {
        <p class="text-sm text-muted-foreground">
            "Older messages are replaced by a summary, so a long chat can carry on."
        </p>
        <StoredWarnings warnings/>
        <div class="my-3 grid gap-3.5 sm:grid-cols-2">
            <label class="block space-y-1.5">
                <span class="block text-sm font-medium text-foreground">"Summarise when this full"</span>
                <input
                    type="text"
                    class=INPUT_CLASS
                    placeholder=ph_fraction
                    autocomplete="off"
                    prop:value=move || fraction.get()
                    on:input=move |ev| fraction.set(event_target_value(&ev))
                />
            </label>
            <label class="block space-y-1.5">
                <span class="block text-sm font-medium text-foreground">"Or at a fixed number of tokens"</span>
                <input
                    type="text"
                    class=INPUT_CLASS
                    placeholder=ph_threshold
                    autocomplete="off"
                    prop:value=move || threshold.get()
                    on:input=move |ev| threshold.set(event_target_value(&ev))
                />
            </label>
        </div>
        <p class="text-xs text-muted-foreground">"If both are set, the fixed number wins."</p>
        <SaveError message=save_error/>
        <div class="mt-3 flex items-center gap-3">
            <Button on:click=on_save>"Save"</Button>
            <ActionStatus action=save/>
        </div>
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Separate AI for watches
// ─────────────────────────────────────────────────────────────────────────────

/// What watches use, as the server resolves it from both layers.
fn watch_summary(effective: &WatchLlmEffective) -> String {
    let parts: Vec<String> = effective
        .provider
        .iter()
        .map(|p| provider_label(p).to_string())
        .chain(effective.model.iter().cloned())
        .collect();
    match (parts.is_empty(), effective.batch) {
        (true, false) => "Off, uses the model above".to_string(),
        (true, true) => "In batches, uses the model above".to_string(),
        (false, false) => format!("On: {}", parts.join(" \u{b7} ")),
        (false, true) => format!("On: {}, in batches", parts.join(" \u{b7} ")),
    }
}

#[component]
fn WatchRow() -> impl IntoView {
    let watch_llm = Resource::new(|| (), |_| get_watch_llm());
    let summary = RwSignal::new(None);
    view! {
        <AdvancedRow icon=phosphor_leptos::EYE title="Separate AI for watches" summary>
            <Transition fallback=move || view! { <Skeleton class="h-40 w-full"/> }>
                {move || Suspend::new(async move {
                    match watch_llm.await {
                        Ok(data) => view! { <WatchForm data summary/> }.into_any(),
                        Err(e) => {
                            summary.set(Some(RowSummary::new("Couldn't load", false)));
                            view! { <LoadError title="Couldn't load watch LLM settings" message=e.to_string()/> }.into_any()
                        }
                    }
                })}
            </Transition>
        </AdvancedRow>
    }
}

#[component]
fn Field(
    label: &'static str,
    value: RwSignal<String>,
    placeholder: String,
    #[prop(optional)] list_id: &'static str,
) -> impl IntoView {
    view! {
        <label class="block space-y-1.5">
            <span class="block text-sm font-medium text-foreground">{label}</span>
            <input
                type="text"
                class=INPUT_CLASS
                list=list_id
                placeholder=placeholder
                autocomplete="off"
                prop:value=move || value.get()
                on:input=move |ev| value.set(event_target_value(&ev))
            />
        </label>
    }
}

/// Whether a run would be batched with this form selection: the workspace
/// choice if any, else the instance's, else realtime.
fn batch_in_effect(form_mode: &str, instance_mode: &str) -> bool {
    let mode = if form_mode.is_empty() {
        instance_mode
    } else {
        form_mode
    };
    mode == "batch"
}

/// What a successful watch save changes on the form.
#[derive(Clone, Copy)]
struct SavedWatchState {
    has_workspace_key: RwSignal<bool>,
    clear_key: RwSignal<bool>,
    warnings: RwSignal<Vec<String>>,
    effective: RwSignal<WatchLlmEffective>,
    reload_error: RwSignal<Option<String>>,
}

impl SavedWatchState {
    fn apply(self, reloaded: Result<WatchLlmView, ServerFnError>) {
        // The removal is done. Left ticked, it would discard the next key typed.
        self.clear_key.set(false);
        match reloaded {
            Ok(view) => {
                self.has_workspace_key.set(view.has_workspace_api_key);
                self.warnings.set(view.warnings);
                self.effective.set(view.effective);
                self.reload_error.set(None);
            }
            Err(e) => self.reload_error.set(Some(e.to_string())),
        }
    }
}

#[component]
fn WatchForm(data: WatchLlmView, summary: RwSignal<Option<RowSummary>>) -> impl IntoView {
    let WatchLlmView {
        workspace,
        instance,
        has_workspace_api_key,
        has_instance_api_key,
        warnings,
        effective,
    } = data;

    let provider = RwSignal::new(workspace.provider.clone());
    let model = RwSignal::new(workspace.model.clone());
    let base_url = RwSignal::new(workspace.base_url.clone());
    let mode = RwSignal::new(workspace.mode.clone());
    let window = RwSignal::new(workspace.batch_window_minutes.clone());
    let failure = RwSignal::new(workspace.batch_failure.clone());
    let new_key = RwSignal::new(String::new());
    let clear_key = RwSignal::new(false);

    let warnings = RwSignal::new(warnings);
    let effective = RwSignal::new(effective);
    let has_workspace_key = RwSignal::new(has_workspace_api_key);
    let reload_error = RwSignal::new(Option::<String>::None);
    let saved_state = SavedWatchState {
        has_workspace_key,
        clear_key,
        warnings,
        effective,
        reload_error,
    };

    Effect::new(move |_| {
        summary.set(Some(RowSummary::new(
            effective.with(watch_summary),
            !warnings.with(Vec::is_empty),
        )));
    });

    let ph_provider = inherit(&instance.provider, "Same as above");
    let ph_model = inherit(&instance.model, "Same as above");
    let ph_base_url = inherit(&instance.base_url, "Provider default");
    let ph_window = inherit(&instance.batch_window_minutes, "60");
    let ph_key = move || {
        if has_workspace_key.get() {
            "Stored \u{2014} type to replace"
        } else if has_instance_api_key {
            "Instance key in use"
        } else {
            "Not set"
        }
    };
    let instance_mode = instance.mode.clone();
    let default_mode_label = if instance_mode == "batch" {
        "Default (in batches)"
    } else {
        "Default (straight away)"
    };
    let default_failure_label = if instance.batch_failure == "error" {
        "Default (fail the run)"
    } else {
        "Default (retry once straight away)"
    };

    // The save reloads the view so the closed row shows what now resolves.
    let save = Action::new(|values: &WatchLlmValues| {
        let values = values.clone();
        async move {
            update_watch_llm(values).await?;
            Ok::<_, ServerFnError>(get_watch_llm().await)
        }
    });
    Effect::new(move |_| {
        if let Some(Ok(reloaded)) = save.value().get() {
            saved_state.apply(reloaded);
        }
    });
    let on_save = move |_| {
        if save.pending().get_untracked() {
            return;
        }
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
    let save_error = Signal::derive(move || {
        save.value().try_get().flatten().and_then(|r| r.err()).map(|e| e.to_string())
    });
    let batched = Signal::derive(move || {
        batch_in_effect(&mode.try_get().unwrap_or_default(), &instance_mode)
    });

    view! {
        <p class="text-sm text-muted-foreground">
            "Run watches on another provider or model, or in cheaper batches."
        </p>
        <StoredWarnings warnings/>
        {move || reload_error.get().map(|message| view! {
            <div class="my-3">
                <LoadError title="Saved, but couldn't reload" message/>
            </div>
        })}
        <datalist id="watch-llm-providers">
            <option value="anthropic"></option>
            <option value="openai"></option>
            <option value="gemini"></option>
        </datalist>
        <div class="my-3 grid gap-3.5 sm:grid-cols-2">
            <Field label="Provider" value=provider placeholder=ph_provider list_id="watch-llm-providers"/>
            <Field label="Model" value=model placeholder=ph_model/>
            <div class="space-y-1.5">
                <span class="block text-sm font-medium text-foreground">"API key"</span>
                <input
                    type="password"
                    class=INPUT_CLASS
                    aria-label="API key"
                    placeholder=ph_key
                    autocomplete="off"
                    prop:value=move || new_key.get()
                    on:input=move |ev| new_key.set(event_target_value(&ev))
                />
                <Show when=move || has_workspace_key.get()>
                    <label class="flex items-center gap-2 text-xs text-muted-foreground">
                        <input
                            type="checkbox"
                            prop:checked=move || clear_key.get()
                            on:change=move |ev| clear_key.set(event_target_checked(&ev))
                        />
                        "Remove the stored key"
                    </label>
                </Show>
            </div>
            <Field label="Web address (base URL)" value=base_url placeholder=ph_base_url/>
            <label class="block space-y-1.5">
                <span class="block text-sm font-medium text-foreground">"When to run"</span>
                <select
                    class=INPUT_CLASS
                    prop:value=move || mode.get()
                    on:change=move |ev| mode.set(event_target_value(&ev))
                >
                    <option value="" selected=move || mode.get().is_empty()>{default_mode_label}</option>
                    <option value="realtime" selected=move || mode.get() == "realtime">"Straight away"</option>
                    <option value="batch" selected=move || mode.get() == "batch">"In batches: about half price, can take hours"</option>
                </select>
            </label>
        </div>
        <Show when=move || batched.get()>
            <div class="my-3 grid gap-3.5 sm:grid-cols-2">
                <Field label="Expected wait, in minutes" value=window placeholder=ph_window.clone()/>
                <label class="block space-y-1.5">
                    <span class="block text-sm font-medium text-foreground">"If a batch fails"</span>
                    <select
                        class=INPUT_CLASS
                        prop:value=move || failure.get()
                        on:change=move |ev| failure.set(event_target_value(&ev))
                    >
                        <option value="" selected=move || failure.get().is_empty()>{default_failure_label}</option>
                        <option value="realtime_retry" selected=move || failure.get() == "realtime_retry">"Retry once straight away"</option>
                        <option value="error" selected=move || failure.get() == "error">"Fail the run"</option>
                    </select>
                </label>
            </div>
        </Show>
        <SaveError message=save_error/>
        <div class="flex items-center gap-3">
            <Button on:click=on_save>"Save"</Button>
            <ActionStatus action=save/>
        </div>
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Provider and key
// ─────────────────────────────────────────────────────────────────────────────

const PROVIDER_ENV_NAMES: [&str; 5] = [
    "LLM_PROVIDER",
    "LLM_API_KEY",
    "LLM_MODEL",
    "LLM_BASE_URL",
    "LLM_TITLE_MODEL",
];

fn provider_row_text(desktop: bool) -> &'static str {
    if desktop {
        "These come from Kyomi's settings on this computer and can't be changed here yet."
    } else {
        "These come from the server's settings and can't be changed here. Restart the server after changing them."
    }
}

fn provider_summary(
    desktop: bool,
    resolved: &Result<ResolvedAiProviderView, ServerFnError>,
) -> &'static str {
    match resolved {
        Ok(ResolvedAiProviderView::Resolved { .. }) if desktop => "Set outside the app",
        Ok(ResolvedAiProviderView::Resolved { .. }) => "Set on the server",
        Ok(ResolvedAiProviderView::Unconfigured { .. }) => "Not configured",
        Err(_) => "Couldn't read",
    }
}

#[component]
fn ProviderRow(desktop: bool, resolved: ResolvedProvider) -> impl IntoView {
    let summary = RwSignal::new(None);
    view! {
        <AdvancedRow icon=phosphor_leptos::KEY title="Provider and key" summary>
            <Transition fallback=move || view! { <Skeleton class="h-24 w-full"/> }>
                {move || Suspend::new(async move {
                    let resolved = resolved.await;
                    summary.set(Some(RowSummary::new(provider_summary(desktop, &resolved), false)));
                    view! { <ProviderFacts resolved/> }
                })}
            </Transition>
            <p class="mt-3 text-sm text-muted-foreground">
                {provider_row_text(desktop)}
                " The names to set: "
                {PROVIDER_ENV_NAMES.iter().map(|name| view! {
                    <code class="rounded-md bg-muted px-1.5 py-0.5 font-mono text-xs">{*name}</code>
                    " "
                }).collect_view()}
            </p>
            <p class="mt-2 text-sm text-muted-foreground">
                "With no provider set, "
                <code class="rounded-md bg-muted px-1.5 py-0.5 font-mono text-xs">"ANTHROPIC_API_KEY"</code>
                " alone selects Anthropic."
            </p>
        </AdvancedRow>
    }
}

/// The read-only facts of what resolved. Why nothing resolved is shown in the
/// built-in AI card, so this is empty then.
#[component]
fn ProviderFacts(resolved: Result<ResolvedAiProviderView, ServerFnError>) -> impl IntoView {
    let Ok(ResolvedAiProviderView::Resolved {
        provider,
        model,
        base_url,
        has_api_key,
        title_model,
    }) = resolved
    else {
        return ().into_any();
    };
    let code = |value: String| view! {
        <code class="break-all rounded-md bg-muted px-1.5 py-0.5 font-mono text-xs">{value}</code>
    };
    view! {
        <dl class="my-2 grid grid-cols-[110px_1fr] gap-2 text-sm">
            <dt class="text-muted-foreground">"Provider"</dt>
            <dd>{provider_label(&provider).to_string()}</dd>
            <dt class="text-muted-foreground">"Model"</dt>
            <dd>{match model {
                Some(m) => code(m).into_any(),
                None => view! { "Provider default" }.into_any(),
            }}</dd>
            {base_url.map(|url| view! {
                <dt class="text-muted-foreground">"Base URL"</dt>
                <dd>{code(url)}</dd>
            })}
            <dt class="text-muted-foreground">"Titles model"</dt>
            <dd>{match title_model {
                Some(m) => code(m).into_any(),
                None => view! { "Automatic" }.into_any(),
            }}</dd>
            <dt class="text-muted-foreground">"Key"</dt>
            <dd>{if has_api_key { "Set" } else { "Not set" }}</dd>
        </dl>
    }
    .into_any()
}

#[cfg(all(test, feature = "ssr"))]
mod tests {
    use super::*;

    fn tuning(temperature: &str, watch_effort: &str) -> LlmTuningValues {
        LlmTuningValues {
            temperature: temperature.to_string(),
            watch_reasoning_effort: watch_effort.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn fine_tuning_summary_counts_workspace_and_instance_values() {
        let none = LlmTuningValues::default();
        assert_eq!(fine_tuning_summary(&none, &none), "All defaults");
        assert_eq!(fine_tuning_summary(&tuning("0.2", ""), &none), "1 custom value");
        assert_eq!(fine_tuning_summary(&none, &tuning("0.2", "")), "1 custom value");
        assert_eq!(
            fine_tuning_summary(&tuning("0.2", ""), &tuning("0.9", "high")),
            "2 custom values",
            "one setting set by both layers counts once"
        );
        let chat_only = LlmTuningValues {
            reasoning_effort: "high".into(),
            ..Default::default()
        };
        assert_eq!(
            fine_tuning_summary(&chat_only, &none),
            "All defaults",
            "the chat effort is not part of this row"
        );
    }

    fn compaction(fraction: &str, threshold: &str) -> CompactionValues {
        CompactionValues {
            fraction: fraction.to_string(),
            threshold: threshold.to_string(),
        }
    }

    #[test]
    fn compaction_summary_says_what_is_in_effect() {
        let none = compaction("", "");
        assert_eq!(compaction_summary(&none, &none), "Summarised when 75% full");
        assert_eq!(compaction_summary(&none, &compaction("0.5", "")), "Summarised when 50% full");
        assert_eq!(compaction_summary(&compaction("0.6", ""), &compaction("0.5", "")), "Summarised when 60% full");
        assert_eq!(
            compaction_summary(&compaction("0.6", ""), &compaction("", "150000")),
            "Summarised at 150,000 tokens",
            "a token count from any layer beats a fraction"
        );
    }

    fn effective(provider: Option<&str>, model: Option<&str>, batch: bool) -> WatchLlmEffective {
        WatchLlmEffective {
            provider: provider.map(str::to_string),
            model: model.map(str::to_string),
            batch,
        }
    }

    #[test]
    fn watch_summary_says_what_watches_use() {
        assert_eq!(watch_summary(&effective(None, None, false)), "Off, uses the model above");
        assert_eq!(watch_summary(&effective(None, None, true)), "In batches, uses the model above");
        assert_eq!(watch_summary(&effective(None, Some("m-1"), false)), "On: m-1");
        assert_eq!(
            watch_summary(&effective(Some("openai"), Some("gpt-x"), true)),
            "On: OpenAI \u{b7} gpt-x, in batches"
        );
    }

    #[test]
    fn batch_fields_follow_the_mode_in_effect() {
        assert!(batch_in_effect("batch", ""));
        assert!(batch_in_effect("", "batch"), "from the instance default");
        assert!(!batch_in_effect("realtime", "batch"));
        assert!(!batch_in_effect("", ""));
    }

    #[test]
    fn the_provider_text_fits_where_kyomi_runs() {
        assert!(provider_row_text(true).contains("this computer"));
        assert!(provider_row_text(false).contains("server"));
        assert!(!provider_row_text(true).contains("admin"));
        let ok = Ok(ResolvedAiProviderView::Unconfigured { reason: "x".into() });
        assert_eq!(provider_summary(true, &ok), "Not configured");
    }

    #[tokio::test]
    async fn removing_the_watch_key_is_offered_only_when_one_is_stored() {
        let _ = any_spawner::Executor::init_tokio();
        let form = |has_workspace_api_key| {
            Owner::new().with(|| {
                let data = WatchLlmView {
                    has_workspace_api_key,
                    has_instance_api_key: true,
                    ..Default::default()
                };
                view! { <WatchForm data summary=RwSignal::new(None)/> }.to_html()
            })
        };
        tokio::task::LocalSet::new()
            .run_until(async {
                assert!(form(true).contains("Remove the stored key"));
                assert!(!form(false).contains("Remove the stored key"));
            })
            .await;
    }

    #[test]
    fn a_failed_reload_after_a_save_is_not_an_invalid_value() {
        Owner::new().with(|| {
            let state = SavedWatchState {
                has_workspace_key: RwSignal::new(true),
                clear_key: RwSignal::new(true),
                warnings: RwSignal::new(Vec::new()),
                effective: RwSignal::new(WatchLlmEffective::default()),
                reload_error: RwSignal::new(None),
            };
            state.apply(Err(ServerFnError::new("database is busy")));
            assert!(!state.clear_key.get_untracked());
            assert!(state.warnings.get_untracked().is_empty());
            assert!(state.reload_error.get_untracked().is_some());
        });
    }

    #[test]
    fn a_row_with_invalid_values_warns_while_closed() {
        let html = Owner::new().with(|| {
            let summary = RwSignal::new(Some(RowSummary::new("All defaults", true)));
            view! {
                <AdvancedRow icon=phosphor_leptos::EYE title="Row" summary>
                    <p>"body"</p>
                </AdvancedRow>
            }
            .to_html()
        });
        assert!(html.contains("Some saved values are invalid."), "{html}");
        assert!(!html.contains("<details open"), "{html}");
    }
}
