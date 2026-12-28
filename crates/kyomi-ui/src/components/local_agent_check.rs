// SPDX-License-Identifier: AGPL-3.0-or-later

//! Shared "Check" action for a local agent (KYO-1029).
//!
//! Used by both the Setup checklist's Chat agent item and Settings → AI's
//! "Who answers your chats" card. Runs the real path (resolve, spawn, initialize,
//! session/new) with no chat and shows one result per stage plus the
//! failure's install command, stderr tail or sign-in methods.

use leptos::prelude::*;
use kyomi_types::local_agent::{
    AuthMethodKind, AuthMethodView, LocalAgentCheckResult, LocalAgentCheckStage,
    LocalAgentCheckStageResult, LocalAgentCheckStageStatus,
};

use crate::components::{Button, ButtonSize, ButtonVariant};
use crate::pages::settings::connect_deployment::CopyButton;
use crate::server_fns::local_agents::{
    authenticate_local_agent_check, check_local_agent,
};

fn stage_label(stage: LocalAgentCheckStage) -> &'static str {
    match stage {
        LocalAgentCheckStage::Found => "Found",
        LocalAgentCheckStage::Starts => "Starts",
        LocalAgentCheckStage::Protocol => "Protocol",
        LocalAgentCheckStage::SignedIn => "Signed in",
    }
}

fn status_label(status: LocalAgentCheckStageStatus) -> &'static str {
    match status {
        LocalAgentCheckStageStatus::Passed => "Passed",
        LocalAgentCheckStageStatus::Failed => "Failed",
        LocalAgentCheckStageStatus::NotReached => "Not reached",
    }
}

/// Code/command block with a copy button.
#[component]
pub(crate) fn CommandBlock(command: String) -> impl IntoView {
    let text = command.clone();
    view! {
        <div class="relative flex items-start gap-2 rounded-md border border-border bg-muted/40 p-3 pr-10">
            <pre class="text-xs font-mono text-foreground overflow-x-auto whitespace-pre-wrap break-all flex-1">
                {text}
            </pre>
            <div class="absolute top-1.5 right-1.5">
                <CopyButton text=Signal::stored(command)/>
            </div>
        </div>
    }
}

#[component]
fn AuthMethodRow(
    agent_id: String,
    method: AuthMethodView,
    on_authenticated: Callback<()>,
) -> impl IntoView {
    match method.kind {
        AuthMethodKind::Agent => {
            let agent = agent_id;
            let method_id = method.id.clone();
            let auth_action = Action::new(move |_: &()| {
                let agent = agent.clone();
                let method_id = method_id.clone();
                async move {
                    authenticate_local_agent_check(agent, method_id)
                        .await
                        .map_err(|e| e.to_string())
                }
            });
            Effect::new(move |_| {
                if matches!(auth_action.value().try_get().flatten(), Some(Ok(()))) {
                    on_authenticated.run(());
                }
            });
            view! {
                <div class="space-y-1">
                    <Button
                        variant=ButtonVariant::Outline
                        size=ButtonSize::Sm
                        disabled=Signal::derive(move || {
                            auth_action.pending().try_get().unwrap_or(false)
                        })
                        on:click=move |_| {
                            if !auth_action.pending().try_get_untracked().unwrap_or(true) {
                                auth_action.dispatch(());
                            }
                        }
                    >
                        {move || if auth_action.pending().try_get().unwrap_or(false) {
                            "Waiting for sign-in…".to_string()
                        } else {
                            format!("Sign in with {}", method.name)
                        }}
                    </Button>
                    {method.description.map(|d| view! {
                        <p class="text-xs text-muted-foreground">{d}</p>
                    })}
                    {move || match auth_action.value().try_get().flatten() {
                        Some(Err(message)) => Some(view! {
                            <p class="text-xs text-error-foreground">{message}</p>
                        }),
                        _ => None,
                    }}
                </div>
            }.into_any()
        }
        AuthMethodKind::Terminal { command } => view! {
            <div class="space-y-1">
                <div class="text-xs text-muted-foreground">
                    {method.name}
                    {method.description.map(|d| format!(" — {d}"))}
                </div>
                <CommandBlock command=command/>
            </div>
        }.into_any(),
    }
}

#[component]
fn StageRow(agent_id: String, stage: LocalAgentCheckStageResult, on_authenticated: Callback<()>) -> impl IntoView {
    let failed = stage.status == LocalAgentCheckStageStatus::Failed;
    let dot_class = match stage.status {
        LocalAgentCheckStageStatus::Passed => "bg-success-foreground",
        LocalAgentCheckStageStatus::Failed => "bg-error-foreground",
        LocalAgentCheckStageStatus::NotReached => "bg-muted-foreground/40",
    };
    let label = stage_label(stage.stage);
    let status = status_label(stage.status);
    let message = stage.message.clone();
    let install_hint = stage.install_hint.clone();
    let install_command = stage.install_command.clone();
    let stderr_tail = stage.stderr_tail.clone();
    let auth_methods = stage.auth_methods.clone();
    let network_unreachable = stage.network_unreachable;
    view! {
        <div class="flex items-start gap-2 text-xs">
            <span class=format!("mt-1 h-2 w-2 rounded-full flex-shrink-0 {dot_class}")></span>
            <div class="min-w-0 flex-1 space-y-1.5">
                <div>
                    <span class="font-medium text-foreground">{label}</span>
                    <span class="text-muted-foreground">" — " {status}</span>
                </div>
                {failed.then(|| view! {
                    <div class="space-y-1.5 text-muted-foreground">
                        {message.map(|m| view! { <p class="text-foreground">{m}</p> })}
                        {network_unreachable.then(|| view! {
                            <p class="text-warning-foreground">"The network can't be reached."</p>
                        })}
                        {install_hint.map(|hint| view! {
                            <p class="text-muted-foreground">{hint}</p>
                        })}
                        {install_command.map(|cmd| view! { <CommandBlock command=cmd/> })}
                        {stderr_tail.filter(|t| !t.trim().is_empty()).map(|tail| view! {
                            <pre class="max-h-32 overflow-auto rounded-md bg-muted p-2 text-[11px] font-mono whitespace-pre-wrap break-all">
                                {tail}
                            </pre>
                        })}
                        {auth_methods.into_iter().map(|method| view! {
                            <AuthMethodRow
                                agent_id=agent_id.clone()
                                method=method
                                on_authenticated=on_authenticated
                            />
                        }).collect_view()}
                    </div>
                })}
            </div>
        </div>
    }
}

/// "Check"/"Check again" button and its per-stage result for one agent.
#[component]
pub fn LocalAgentCheckPanel(
    agent_id: String,
    /// Called with every completed Check result, so the parent can refresh
    /// displayed statuses or enable selection in `/setup`.
    #[prop(optional)]
    on_checked: Option<Callback<LocalAgentCheckResult>>,
    /// Lay the button and the result out as items of the parent's wrapping
    /// flex row (the result on its own full-width line) instead of a column.
    #[prop(optional)]
    inline: bool,
    /// The resolved path of the installed agent, shown with the result.
    #[prop(optional, into)]
    path: String,
    /// Label the button "Check again" before the first result.
    #[prop(optional)]
    recheck: bool,
) -> impl IntoView {
    let (result, set_result) = signal(Option::<Result<LocalAgentCheckResult, String>>::None);
    let check_action = Action::new(move |id: &String| {
        let id = id.clone();
        async move { check_local_agent(id).await.map_err(|e| e.to_string()) }
    });
    let agent_for_action = agent_id.clone();
    #[cfg(target_arch = "wasm32")]
    Effect::new(move |_| {
        let Some(result) = check_action.value().try_get().flatten() else {
            return;
        };
        let check = result.as_ref().ok().cloned();
        // `try_set` returns `Some(value)` when the signal is already disposed.
        if set_result.try_set(Some(result)).is_some() {
            return;
        }
        if let Some(check) = check
            && let Some(cb) = on_checked
        {
            cb.run(check);
        }
    });
    // Results are only observed from the browser action; consume the setters on
    // host-target SSR builds so they do not warn.
    #[cfg(not(target_arch = "wasm32"))]
    let _ = (set_result, on_checked);
    let checked = Signal::derive(move || result.try_get().flatten().is_some());
    let pending = Signal::derive(move || check_action.pending().try_get().unwrap_or(false));
    let rerun = {
        let agent_for_action = agent_for_action.clone();
        Callback::new(move |()| {
            if !check_action.pending().try_get_untracked().unwrap_or(true) {
                check_action.dispatch(agent_for_action.clone());
            }
        })
    };
    let root_class = if inline { "contents" } else { "space-y-2" };
    let result_class = if inline { "order-last basis-full space-y-2 pl-7" } else { "space-y-2" };
    view! {
        <div class=root_class>
            <div class="flex items-center gap-2">
                <Button
                    variant=ButtonVariant::Outline
                    size=ButtonSize::Sm
                    disabled=pending
                    on:click=move |_| rerun.run(())
                >
                    {move || if pending.try_get().unwrap_or(false) {
                        "Checking…".to_string()
                    } else if recheck || checked.try_get().unwrap_or(false) {
                        "Check again".to_string()
                    } else {
                        "Check".to_string()
                    }}
                </Button>
            </div>
            {move || {
                match result.try_get().flatten() {
                    None => ().into_any(),
                    Some(Err(message)) => view! {
                        <p class=format!("{result_class} text-xs text-error-foreground")>{message}</p>
                    }.into_any(),
                    Some(Ok(check)) => view! {
                        <div class=result_class>
                            {(!path.is_empty()).then(|| path.clone()).map(|path| view! {
                                <div class="text-xs text-muted-foreground">
                                    "Installed \u{2192} "
                                    <code class="px-1 py-0.5 bg-muted rounded-md text-xs font-mono break-all">{path}</code>
                                </div>
                            })}
                            {check.stages.into_iter().map(|stage| view! {
                                <StageRow
                                    agent_id=agent_id.clone()
                                    stage=stage
                                    on_authenticated=rerun
                                />
                            }).collect_view()}
                        </div>
                    }.into_any(),
                }
            }}
        </div>
    }
}
