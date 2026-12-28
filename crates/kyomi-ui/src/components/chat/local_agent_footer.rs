// SPDX-License-Identifier: AGPL-3.0-or-later

//! Chat input footer label for a local-agent chat (KYO-1012, design §7, §9.5):
//! "Answering with <agent name>" so a user knows which backend a chat uses
//! after the default changed. Rendered only when the build has a local-agent
//! host (`UserContext.local_agents_available`) and the chat's `chat_backend`
//! is set.

use leptos::prelude::*;
use kyomi_types::local_agent::LocalAgentSettings;

/// The agent's display name from the Settings list, or the stored id when the
/// agent is no longer configured (an existing chat keeps its backend).
pub fn local_agent_display_name(agent_id: &str, settings: &LocalAgentSettings) -> String {
    settings
        .agents
        .iter()
        .find(|agent| agent.id == agent_id)
        .map(|agent| agent.name.clone())
        .unwrap_or_else(|| agent_id.to_string())
}

/// "Answering with <agent name>" in DESIGN.md caption style (`text-xs
/// text-muted-foreground`).
#[component]
pub fn LocalAgentFooterLabel(
    /// Whether this build has a local-agent host (desktop only).
    #[prop(into)]
    local_agents_available: Signal<bool>,
    /// The chat's stored `chat_backend`; `None` for a Kyomi chat.
    chat_backend: Signal<Option<String>>,
    /// The Settings → AI list used to resolve the agent id to its name.
    settings: Signal<Option<LocalAgentSettings>>,
) -> impl IntoView {
    move || {
        if !local_agents_available.get() {
            return ().into_any();
        }
        let Some(agent_id) = chat_backend.get() else {
            return ().into_any();
        };
        // Settings may still be loading, or may have failed to load (for
        // example an unreadable agents.json). The chat still has a backend,
        // so fall back to its stored id rather than hiding the label.
        let name = match settings.get() {
            Some(settings) => local_agent_display_name(&agent_id, &settings),
            None => agent_id,
        };
        view! {
            <div class="mt-2 text-xs text-muted-foreground">
                {format!("Answering with {name}")}
            </div>
        }
        .into_any()
    }
}

#[cfg(all(test, feature = "ssr"))]
mod tests {
    use super::*;
    use kyomi_types::local_agent::{
        ChatBackend, LocalAgentKind, LocalAgentStatus, LocalAgentView,
    };

    fn settings() -> LocalAgentSettings {
        LocalAgentSettings {
            selected: ChatBackend::Kyomi,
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
                        install_command: None,
                    },
                },
            ],
            shell_env_error: None,
            selection_explicit: false,
        }
    }

    fn render(available: bool, backend: Option<&str>) -> String {
        Owner::new().with(|| {
            view! {
                <LocalAgentFooterLabel
                    local_agents_available=Signal::stored(available)
                    chat_backend=Signal::stored(backend.map(str::to_string))
                    settings=Signal::stored(Some(settings()))
                />
            }
            .to_html()
        })
    }

    #[test]
    fn a_local_agent_chat_shows_answering_with_its_agent_name() {
        let html = render(true, Some("opencode"));
        assert!(html.contains("Answering with OpenCode"), "{html}");
        assert!(html.contains("text-xs text-muted-foreground"), "{html}");
        let claude = render(true, Some("claude-code"));
        assert!(claude.contains("Answering with Claude Code"), "{claude}");
    }

    #[test]
    fn a_kyomi_chat_shows_no_label() {
        let html = render(true, None);
        assert!(!html.contains("Answering with"), "{html}");
    }

    #[test]
    fn the_label_is_hidden_without_a_local_agent_host() {
        let html = render(false, Some("opencode"));
        assert!(!html.contains("Answering with"), "{html}");
        assert!(!html.contains("OpenCode"), "{html}");
    }

    #[test]
    fn a_chat_whose_custom_agent_was_deleted_keeps_a_label() {
        let html = render(true, Some("c-gone"));
        assert!(html.contains("Answering with c-gone"), "{html}");
    }

    #[test]
    fn an_unloaded_or_failed_settings_list_falls_back_to_the_stored_agent_id() {
        Owner::new().with(|| {
            let html = view! {
                <LocalAgentFooterLabel
                    local_agents_available=Signal::stored(true)
                    chat_backend=Signal::stored(Some("opencode".to_string()))
                    settings=Signal::stored(None)
                />
            }
            .to_html();
            assert!(html.contains("Answering with opencode"), "{html}");
        });
    }
}
