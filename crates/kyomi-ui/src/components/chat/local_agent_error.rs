// SPDX-License-Identifier: AGPL-3.0-or-later

//! Chat error-bubble controls for a local coding agent (KYO-1014, design §4.4,
//! §6.5, §9.4).
//!
//! Shown only on a local-agent chat's failed message (`status == "error"`) in
//! a build with a local-agent host: **Restart agent** for a crash, and one
//! **Sign in** button per agent-type auth method (or the command to run for a
//! terminal-type one) for `auth_required`. Nothing is shown on a cancelled
//! message.

use leptos::prelude::*;
use kyomi_types::local_agent::{AuthMethodKind, LocalAgentErrorKind};

use crate::components::alert::{Alert, AlertDescription, AlertVariant};
use crate::components::button::{Button, ButtonSize, ButtonVariant};
use crate::server_fns::local_agents::{authenticate_local_agent, restart_local_agent};
use crate::utils::server_fn_error::plain_server_fn_message;

#[derive(Clone)]
enum AgentAction {
    Restart { session_id: String },
    Authenticate { session_id: String, method_id: String },
}

/// What a failed agent action (Restart, Sign in, a permission answer) shows.
pub(super) fn action_error_text(result: Option<Result<(), ServerFnError>>) -> Option<String> {
    result
        .and_then(|result| result.err())
        .map(|error| plain_server_fn_message(&error))
}

/// The commands of the agent's terminal sign-in methods, each labelled with the
/// method's name, under what to do with them. `None` when there are none.
fn terminal_sign_in(commands: Vec<(String, String)>) -> Option<impl IntoView> {
    let instruction = match commands.len() {
        0 => return None,
        1 => "Run this command in a terminal, then send your message again.",
        _ => "Run one of these commands in a terminal, then send your message again.",
    };
    let commands = commands
        .into_iter()
        .map(|(name, command)| {
            let label = (!name.trim().is_empty()).then(|| view! {
                <span class="text-xs text-muted-foreground" data-testid="sign-in-method">
                    {name}
                </span>
            });
            view! {
                <div class="flex flex-col items-start gap-0.5" data-testid="sign-in-command">
                    {label}
                    <code class="px-1 py-0.5 bg-muted rounded-md text-xs font-mono break-all select-all">
                        {command}
                    </code>
                </div>
            }
        })
        .collect_view();
    Some(view! {
        <p class="text-sm">{instruction}</p>
        {commands}
    })
}

/// Restart / Sign-in controls rendered below a failed local-agent message.
#[component]
pub fn LocalAgentErrorControls(
    /// The active chat session id. `None` only on a client-only draft.
    session_id: Signal<Option<String>>,
    /// The message's lifecycle status; controls only render for `"error"`.
    status: Signal<String>,
    /// Why the local-agent turn failed.
    local_agent_error: Signal<Option<LocalAgentErrorKind>>,
    /// Whether this build has a local-agent host (desktop only).
    local_agents_available: Signal<bool>,
) -> impl IntoView {
    let local_error = RwSignal::new(None::<String>);
    let control_action: Action<AgentAction, Result<(), ServerFnError>> =
        Action::new(|action: &AgentAction| {
            let action = action.clone();
            async move {
                match action {
                    AgentAction::Restart { session_id } => restart_local_agent(session_id).await,
                    AgentAction::Authenticate {
                        session_id,
                        method_id,
                    } => authenticate_local_agent(session_id, method_id).await,
                }
            }
        });
    let action_error = Signal::derive(move || {
        let local = local_error.try_get().flatten();
        if control_action.pending().try_get().unwrap_or(false) {
            return local;
        }
        local.or_else(|| action_error_text(control_action.value().try_get().flatten()))
    });

    move || {
        if !local_agents_available.get() || status.get() != "error" {
            return ().into_any();
        }
        let Some(control) = local_agent_error.get() else {
            return ().into_any();
        };
        if !matches!(
            control,
            LocalAgentErrorKind::Crashed | LocalAgentErrorKind::AuthRequired { .. }
        ) {
            return ().into_any();
        }
        let (controls, commands) = match control {
            LocalAgentErrorKind::Crashed => {
                let on_restart = move |_: web_sys::MouseEvent| {
                    if control_action.pending().get_untracked() {
                        return;
                    }
                    let Some(session_id) = session_id.get_untracked() else {
                        local_error.set(Some("This chat is not saved yet.".to_string()));
                        return;
                    };
                    local_error.set(None);
                    control_action.dispatch(AgentAction::Restart { session_id });
                };
                let restart = view! {
                    <Button
                        variant=ButtonVariant::Default
                        size=ButtonSize::Sm
                        disabled=Signal::derive(move || {
                            control_action.pending().try_get().unwrap_or(false)
                        })
                        aria_label="Restart agent"
                        on:click=on_restart
                    >
                        "Restart agent"
                    </Button>
                };
                (restart.into_any(), None)
            }
            LocalAgentErrorKind::AuthRequired { methods } => {
                let mut buttons = Vec::new();
                let mut commands = Vec::new();
                for method in methods {
                    match method.kind {
                        AuthMethodKind::Agent => {
                            let label = if method.name.trim().is_empty() {
                                "Sign in".to_string()
                            } else {
                                method.name.clone()
                            };
                            let aria = format!("Sign in with {label}");
                            let method_id = method.id;
                            let on_sign_in = move |_: web_sys::MouseEvent| {
                                if control_action.pending().get_untracked() {
                                    return;
                                }
                                let Some(session_id) = session_id.get_untracked() else {
                                    local_error
                                        .set(Some("This chat is not saved yet.".to_string()));
                                    return;
                                };
                                let method_id = method_id.clone();
                                local_error.set(None);
                                control_action.dispatch(AgentAction::Authenticate {
                                    session_id,
                                    method_id,
                                });
                            };
                            buttons.push(view! {
                                <Button
                                    variant=ButtonVariant::Default
                                    size=ButtonSize::Sm
                                    disabled=Signal::derive(move || {
                                        control_action.pending().try_get().unwrap_or(false)
                                    })
                                    aria_label=aria
                                    on:click=on_sign_in
                                >
                                    {label}
                                </Button>
                            });
                        }
                        AuthMethodKind::Terminal { command } => {
                            commands.push((method.name, command));
                        }
                    }
                }
                (buttons.collect_view().into_any(), terminal_sign_in(commands))
            }
            _ => (().into_any(), None),
        };

        view! {
            <div class="mt-3 flex flex-col gap-2">
                <div class="flex flex-wrap items-center gap-2">
                    {controls}
                </div>
                {commands}
                {move || action_error.try_get().flatten().map(|message| view! {
                    <Alert variant=AlertVariant::Error>
                        <AlertDescription>{message}</AlertDescription>
                    </Alert>
                })}
            </div>
        }
        .into_any()
    }
}

#[cfg(all(test, feature = "ssr"))]
mod tests {
    use super::*;
    use kyomi_types::local_agent::AuthMethodView;

    #[test]
    fn a_failed_action_is_shown_without_the_frameworks_prefix() {
        let failed = Some(Err(ServerFnError::new("The agent is busy")));
        assert_eq!(action_error_text(failed).as_deref(), Some("The agent is busy"));
        assert_eq!(action_error_text(Some(Ok(()))), None);
        assert_eq!(action_error_text(None), None);
    }

    fn render(
        status: &str,
        local_agent_error: Option<LocalAgentErrorKind>,
        available: bool,
    ) -> String {
        Owner::new().with(|| {
            view! {
                <LocalAgentErrorControls
                    session_id=Signal::stored(Some("chat-1".to_string()))
                    status=Signal::stored(status.to_string())
                    local_agent_error=Signal::stored(local_agent_error)
                    local_agents_available=Signal::stored(available)
                />
            }
            .to_html()
        })
    }

    fn agent_method(id: &str, name: &str) -> AuthMethodView {
        AuthMethodView {
            id: id.to_string(),
            name: name.to_string(),
            description: None,
            kind: AuthMethodKind::Agent,
        }
    }

    #[test]
    fn crashed_error_shows_restart_agent_only_when_a_host_is_available() {
        let html = render("error", Some(LocalAgentErrorKind::Crashed), true);
        assert!(html.contains("Restart agent"), "{html}");
        assert!(html.contains("<button"), "{html}");
        assert!(!html.contains("Sign in"), "{html}");

        let hidden = render("error", Some(LocalAgentErrorKind::Crashed), false);
        assert!(!hidden.contains("Restart agent"), "{hidden}");
    }

    #[test]
    fn auth_required_renders_a_button_per_agent_method_and_the_command_for_terminal() {
        let html = render(
            "error",
            Some(LocalAgentErrorKind::AuthRequired {
                methods: vec![
                    agent_method("login-a", "Test login"),
                    AuthMethodView {
                        id: "login-terminal".into(),
                        name: "Sign in with the CLI".into(),
                        description: Some("Run this command".into()),
                        kind: AuthMethodKind::Terminal {
                            command: "claude /login".into(),
                        },
                    },
                    agent_method("login-b", "Other login"),
                ],
            }),
            true,
        );
        assert_eq!(
            html.matches(r#"aria-label="Sign in with "#).count(),
            2,
            "{html}"
        );
        assert!(html.contains("Test login"), "{html}");
        assert!(html.contains("Other login"), "{html}");
        assert!(html.contains("claude /login"), "{html}");
        assert!(html.contains("Sign in with the CLI"), "the command's label: {html}");

        let hidden = render(
            "error",
            Some(LocalAgentErrorKind::AuthRequired {
                methods: vec![agent_method("login-a", "Test login")],
            }),
            false,
        );
        assert!(!hidden.contains("Test login"), "{hidden}");
        assert!(!hidden.contains("<button"), "{hidden}");
    }

    fn terminal_method(name: &str, command: &str) -> AuthMethodView {
        AuthMethodView {
            id: command.to_string(),
            name: name.to_string(),
            description: None,
            kind: AuthMethodKind::Terminal {
                command: command.to_string(),
            },
        }
    }

    fn sign_in(methods: Vec<AuthMethodView>) -> String {
        render("error", Some(LocalAgentErrorKind::AuthRequired { methods }), true)
    }

    const ONE_COMMAND: &str = "Run this command in a terminal, then send your message again.";
    const SEVERAL_COMMANDS: &str =
        "Run one of these commands in a terminal, then send your message again.";

    #[test]
    fn one_terminal_method_says_to_run_its_command() {
        let html = sign_in(vec![terminal_method("Claude Subscription", "agent login")]);
        let line = html.find(ONE_COMMAND).expect("the line");
        let label = html.find("Claude Subscription").expect("the label");
        let command = html.find("agent login").expect("the command");
        assert!(line < label && label < command, "{html}");
        assert!(!html.contains(SEVERAL_COMMANDS), "{html}");
    }

    #[test]
    fn several_terminal_methods_say_to_run_one_of_them_each_on_its_own_line() {
        let html = sign_in(vec![
            terminal_method("Claude Subscription", "agent login --claudeai"),
            terminal_method("", "agent login --console"),
        ]);
        assert!(html.contains(SEVERAL_COMMANDS), "{html}");
        assert!(!html.contains(ONE_COMMAND), "{html}");
        assert_eq!(html.matches(r#"data-testid="sign-in-command""#).count(), 2, "{html}");
        assert_eq!(html.matches(r#"data-testid="sign-in-method""#).count(), 1, "{html}");
    }

    #[test]
    fn agent_methods_alone_have_no_terminal_line() {
        let html = sign_in(vec![agent_method("login-a", "Test login")]);
        assert!(!html.contains("in a terminal"), "{html}");
        assert!(!html.contains("sign-in-command"), "{html}");
    }

    #[test]
    fn controls_never_render_on_cancelled_or_non_error_messages() {
        for status in ["cancelled", "complete", "in_progress", "interrupted"] {
            for error in [
                LocalAgentErrorKind::Crashed,
                LocalAgentErrorKind::AuthRequired {
                    methods: vec![agent_method("login-a", "Test login")],
                },
            ] {
                let html = render(status, Some(error), true);
                assert!(!html.contains("<button"), "{status}: {html}");
                assert!(!html.contains("Restart agent"), "{status}: {html}");
                assert!(!html.contains("Test login"), "{status}: {html}");
                assert!(!html.contains("claude /login"), "{status}: {html}");
            }
        }
    }

    #[test]
    fn non_control_local_agent_errors_render_nothing() {
        for error in [
            LocalAgentErrorKind::NotFound,
            LocalAgentErrorKind::SpawnFailed,
            LocalAgentErrorKind::ProtocolMismatch,
            LocalAgentErrorKind::AgentError,
            LocalAgentErrorKind::NotConfigured,
            LocalAgentErrorKind::DesktopOnly,
            LocalAgentErrorKind::StoppedByKyomi,
        ] {
            let html = render("error", Some(error), true);
            assert!(!html.contains("<button"), "{html}");
            assert!(!html.contains("Restart agent"), "{html}");
        }
        let html = render("error", None, true);
        assert!(!html.contains("<button"), "{html}");
        assert!(!html.contains("Restart agent"), "{html}");
    }

    #[test]
    fn controls_dispatch_through_action_not_raw_spawn_local() {
        let source = include_str!("local_agent_error.rs");
        let production = &source[..source.find("mod tests {").expect("test boundary")];
        assert!(production.contains("Action::new"));
        assert!(!production.contains("spawn_local"));
    }
}
