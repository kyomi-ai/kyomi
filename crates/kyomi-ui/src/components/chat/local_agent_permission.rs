// SPDX-License-Identifier: AGPL-3.0-or-later

//! Inline permission request card for a local coding agent (KYO-1011, design
//! §6.4, §9.3).
//!
//! Shows the tool call the agent is asking about (title, kind, raw input and
//! any text or diff content) and one button per option the agent offered,
//! labelled with the agent's own option name and styled by its ACP kind.
//! Kyomi adds no options, defaults, timeouts or remembered answers; a click
//! calls `answer_local_agent_permission` with the agent's exact option id and
//! the card goes away when the resolved event arrives.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use leptos::prelude::*;
use kyomi_types::local_agent::{
    PermissionContent, PermissionOptionView, PermissionRequestView,
};

use crate::components::alert::{Alert, AlertDescription, AlertVariant};
use crate::components::badge::{Badge, BadgeVariant};
use crate::components::button::{Button, ButtonSize, ButtonVariant};
use crate::components::card::{Card, CardContent, CardHeader, CardTitle};
use crate::components::chat::local_agent_error::action_error_text;
use crate::server_fns::local_agents::answer_local_agent_permission;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PermissionAnswer {
    pub session_id: String,
    pub request_id: String,
    pub option_id: String,
}

pub(crate) type PermissionAnswerFuture =
    Pin<Box<dyn Future<Output = Result<(), ServerFnError>> + Send>>;
pub(crate) type PermissionAnswerer =
    Arc<dyn Fn(PermissionAnswer) -> PermissionAnswerFuture + Send + Sync>;

fn default_permission_answerer() -> PermissionAnswerer {
    Arc::new(|answer| {
        Box::pin(answer_local_agent_permission(
            answer.session_id,
            answer.request_id,
            answer.option_id,
        ))
    })
}

fn make_answer_action(
    answerer: PermissionAnswerer,
) -> Action<PermissionAnswer, Result<(), ServerFnError>> {
    Action::new(move |answer: &PermissionAnswer| {
        let answerer = Arc::clone(&answerer);
        let answer = answer.clone();
        async move { answerer(answer).await }
    })
}

fn dispatch_answer(
    answer_action: &Action<PermissionAnswer, Result<(), ServerFnError>>,
    local_error: RwSignal<Option<String>>,
    session_id: Signal<Option<String>>,
    request_id: &str,
    option_id: String,
) {
    if answer_action.pending().try_get_untracked().unwrap_or(false) {
        return;
    }
    let Some(session_id) = session_id.try_get_untracked().flatten() else {
        local_error.set(Some("This chat is not saved yet.".to_string()));
        return;
    };
    local_error.set(None);
    answer_action.dispatch(PermissionAnswer {
        session_id,
        request_id: request_id.to_string(),
        option_id,
    });
}

fn option_variant(kind: &str) -> ButtonVariant {
    match kind {
        "allow_once" | "allow_always" => ButtonVariant::Default,
        _ => ButtonVariant::Secondary,
    }
}

fn pretty_input(value: &serde_json::Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_default()
}

fn diff_text(old_text: Option<&str>, new_text: &str) -> String {
    let mut lines = Vec::new();
    if let Some(old) = old_text {
        for line in split_diff_lines(old) {
            lines.push(format!("-{line}"));
        }
    }
    for line in split_diff_lines(new_text) {
        lines.push(format!("+{line}"));
    }
    lines.join("\n")
}

fn split_diff_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    text.strip_suffix('\n').unwrap_or(text).split('\n').collect()
}

fn render_content(content: PermissionContent) -> AnyView {
    match content {
        PermissionContent::Text { text } => view! {
            <div class="text-xs text-muted-foreground whitespace-pre-wrap">{text}</div>
        }
        .into_any(),
        PermissionContent::Diff {
            path,
            old_text,
            new_text,
        } => {
            let diff = diff_text(old_text.as_deref(), &new_text);
            view! {
                <div class="space-y-1">
                    <div class="text-xs font-mono text-muted-foreground">{path}</div>
                    <pre class="text-xs font-mono bg-muted rounded-md p-4 overflow-x-auto">{diff}</pre>
                </div>
            }
            .into_any()
        }
    }
}

fn rendered_options(
    options: &[PermissionOptionView],
    on_answer: impl Fn(String) + Clone + 'static,
    disabled: Signal<bool>,
) -> AnyView {
    options
        .iter()
        .map(|option| {
            let option_id = option.option_id.clone();
            let on_click = on_answer.clone();
            let variant = option_variant(&option.kind);
            let label = option.name.clone();
            let aria_label = option.name.clone();
            view! {
                <Button
                    variant=variant
                    size=ButtonSize::Sm
                    disabled=disabled
                    aria_label=aria_label
                    on:click=move |_: web_sys::MouseEvent| on_click(option_id.clone())
                >
                    {label}
                </Button>
            }
        })
        .collect_view()
        .into_any()
}

/// One pending permission request shown under the running assistant message.
#[component]
pub(crate) fn LocalAgentPermissionCard(
    /// The active chat session id. `None` only on a client-only draft.
    session_id: Signal<Option<String>>,
    /// The agent's pending request, including its own options.
    request: PermissionRequestView,
    /// The server answer call; tests substitute a recording call.
    #[prop(default = default_permission_answerer())]
    answerer: PermissionAnswerer,
) -> impl IntoView {
    let local_error = RwSignal::new(None::<String>);
    let answer_action = make_answer_action(answerer);
    let answer_disabled = Signal::derive(move || {
        answer_action.pending().try_get().unwrap_or(false)
    });
    let action_error = Signal::derive(move || {
        local_error.try_get().flatten().or_else(|| {
            if answer_disabled.try_get().unwrap_or(false) {
                return None;
            }
            answer_action
                .value()
                .try_get()
                .flatten()
                .and_then(|result| action_error_text(Some(result)))
        })
    });

    let request_id = request.request_id.clone();
    let title = request
        .tool_call
        .title
        .clone()
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| "Tool call".to_string());
    let kind = request.tool_call.kind.clone();
    let raw_input = request
        .tool_call
        .raw_input
        .clone()
        .filter(|value| !value.is_null());
    let content = request.tool_call.content.clone();
    let options = request.options.clone();

    let on_answer = {
        let request_id = request_id.clone();
        move |option_id: String| {
            dispatch_answer(
                &answer_action,
                local_error,
                session_id,
                &request_id,
                option_id,
            );
        }
    };

    view! {
        <Card class="mt-3">
            <CardHeader>
                <div class="flex flex-wrap items-center gap-2">
                    <CardTitle>{title}</CardTitle>
                    {kind.map(|kind| view! {
                        <Badge variant=BadgeVariant::Outline>{kind}</Badge>
                    })}
                </div>
            </CardHeader>
            <CardContent class="space-y-3">
                {raw_input.map(|input| view! {
                    <pre class="text-xs font-mono bg-muted rounded-md p-4 overflow-x-auto whitespace-pre-wrap">
                        {pretty_input(&input)}
                    </pre>
                })}
                {content.into_iter().map(render_content).collect_view()}
                <div class="flex flex-wrap items-center gap-2">
                    {rendered_options(&options, on_answer, answer_disabled)}
                </div>
                {move || action_error.try_get().flatten().map(|message| view! {
                    <Alert variant=AlertVariant::Error>
                        <AlertDescription>{message}</AlertDescription>
                    </Alert>
                })}
            </CardContent>
        </Card>
    }
}

#[cfg(all(test, feature = "ssr"))]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use kyomi_types::local_agent::PermissionToolCallView;

    fn request() -> PermissionRequestView {
        PermissionRequestView {
            request_id: "7".into(),
            tool_call: PermissionToolCallView {
                title: Some("Write notes".into()),
                kind: Some("edit".into()),
                raw_input: Some(serde_json::json!({"path": "/tmp/notes.md"})),
                content: vec![
                    PermissionContent::Text {
                        text: "Replaces the file".into(),
                    },
                    PermissionContent::Diff {
                        path: "/tmp/notes.md".into(),
                        old_text: Some("old line\n".into()),
                        new_text: "new line\n".into(),
                    },
                ],
            },
            options: vec![
                PermissionOptionView {
                    option_id: "allow-once".into(),
                    name: "Allow once".into(),
                    kind: "allow_once".into(),
                },
                PermissionOptionView {
                    option_id: "reject-always".into(),
                    name: "Never allow".into(),
                    kind: "reject_always".into(),
                },
            ],
        }
    }

    fn render_request(request: PermissionRequestView) -> String {
        Owner::new().with(|| {
            view! {
                <LocalAgentPermissionCard
                    session_id=Signal::stored(Some("chat-1".to_string()))
                    request=request
                />
            }
            .to_html()
        })
    }

    #[test]
    fn options_render_from_the_request_with_kind_styling() {
        let html = render_request(request());
        assert!(html.contains("Write notes"), "{html}");
        assert!(html.contains("edit"), "{html}");
        assert!(html.contains("/tmp/notes.md"), "{html}");
        assert!(html.contains("Replaces the file"), "{html}");
        assert!(html.contains("-old line"), "{html}");
        assert!(html.contains("+new line"), "{html}");
        // One button per ACP option, labelled with the agent's own names.
        assert_eq!(html.matches("<button").count(), 2, "{html}");
        assert!(html.contains(r#"aria-label="Allow once""#), "{html}");
        assert!(html.contains(r#"aria-label="Never allow""#), "{html}");
        assert!(html.contains(">Allow once</button>"), "{html}");
        assert!(html.contains(">Never allow</button>"), "{html}");
        // Allow is primary, reject is secondary.
        let button_tag = |label: &str| {
            let at = html.find(label).expect("option label");
            let start = html[..at].rfind("<button").expect("button open tag");
            let end = html[start..].find('>').expect("button close bracket") + start;
            &html[start..end]
        };
        assert!(button_tag("Allow once").contains("bg-primary"), "{html}");
        assert!(button_tag("Never allow").contains("bg-secondary"), "{html}");
    }

    #[test]
    fn a_request_with_no_options_adds_no_buttons_or_defaults() {
        let mut request = request();
        request.options.clear();
        let html = render_request(request);
        assert!(!html.contains("<button"), "{html}");
        assert!(html.contains("Write notes"), "{html}");
    }

    #[tokio::test]
    async fn clicking_an_option_dispatches_the_exact_ids_to_the_answer_call() {
        let _ = any_spawner::Executor::init_tokio();
        let seen: Arc<Mutex<Vec<PermissionAnswer>>> = Arc::new(Mutex::new(Vec::new()));
        let answerer: PermissionAnswerer = {
            let seen = Arc::clone(&seen);
            Arc::new(move |answer| {
                seen.lock().expect("answers lock").push(answer);
                Box::pin(async { Ok(()) })
            })
        };
        let owner = Owner::new();
        owner.with(|| {
            let action = make_answer_action(answerer);
            let local_error = RwSignal::new(None);
            dispatch_answer(
                &action,
                local_error,
                Signal::stored(Some("chat-1".to_string())),
                "req-7",
                "allow-once".to_string(),
            );
        });
        for _ in 0..100 {
            if !seen.lock().expect("answers lock").is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(
            seen.lock().expect("answers lock").as_slice(),
            &[PermissionAnswer {
                session_id: "chat-1".into(),
                request_id: "req-7".into(),
                option_id: "allow-once".into(),
            }]
        );
    }

    #[test]
    fn a_missing_session_reports_an_error_without_answering() {
        let seen: Arc<Mutex<Vec<PermissionAnswer>>> = Arc::new(Mutex::new(Vec::new()));
        let answerer: PermissionAnswerer = {
            let seen = Arc::clone(&seen);
            Arc::new(move |answer| {
                seen.lock().expect("answers lock").push(answer);
                Box::pin(async { Ok(()) })
            })
        };
        Owner::new().with(|| {
            let action = make_answer_action(answerer);
            let local_error = RwSignal::new(None);
            dispatch_answer(
                &action,
                local_error,
                Signal::stored(None),
                "req-7",
                "allow-once".to_string(),
            );
            assert_eq!(
                local_error.get_untracked().as_deref(),
                Some("This chat is not saved yet.")
            );
        });
        assert!(seen.lock().expect("answers lock").is_empty());
    }

    #[test]
    fn production_wiring_uses_the_server_function_and_click_dispatch() {
        let source = include_str!("local_agent_permission.rs");
        let production = &source[..source.find("mod tests {").expect("test boundary")];
        assert!(production.contains("Action::new"));
        assert!(production.contains("answer_local_agent_permission("));
        assert!(production.contains("on:click="));
        assert!(production.contains("dispatch_answer("));
        assert!(!production.contains("spawn_local"));
    }
}
