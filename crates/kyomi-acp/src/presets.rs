// SPDX-License-Identifier: AGPL-3.0-or-later

//! The known agents (design §3.1). A preset is a pre-filled launch recipe; to change
//! its arguments or environment the user adds a custom agent.

use crate::connection::schema::Meta;
use crate::env::AgentBaseEnv;

/// One preset agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Preset {
    pub id: &'static str,
    pub name: &'static str,
    pub command: &'static str,
    pub args: &'static [&'static str],
    /// Text shown when the command is not found. Kyomi never installs anything.
    pub install_hint: &'static str,
    /// The copyable install/update command shown when the Check action fails
    /// on Unix.
    pub install_command: &'static str,
    /// The copyable install/update command shown on Windows.
    pub install_command_windows: &'static str,
    /// Host used by the Check action's offline probe (TCP 443) unless the
    /// agent's base-URL override names another endpoint.
    pub probe_host: &'static str,
    /// Environment variables that override the agent's API endpoint.
    pub base_url_envs: &'static [&'static str],
}

impl Preset {
    /// The install/update command for the current platform.
    pub fn install_command(&self) -> &'static str {
        #[cfg(windows)]
        {
            self.install_command_windows
        }
        #[cfg(not(windows))]
        {
            self.install_command
        }
    }
}

/// The id of Kyomi's own backend, which is the default choice in `agents.json`.
pub const KYOMI_BACKEND_ID: &str = "kyomi";

const CLAUDE_CODE_ID: &str = "claude-code";

// The commands an install hint names, so the hint and the copyable command are
// the same text.
macro_rules! claude_code_install {
    () => {
        "npm i -g @agentclientprotocol/claude-agent-acp"
    };
}
macro_rules! codex_install {
    () => {
        "npm i -g @agentclientprotocol/codex-acp"
    };
}

pub const PRESETS: [Preset; 4] = [
    Preset {
        id: "opencode",
        name: "OpenCode",
        command: "opencode",
        args: &["acp"],
        install_hint: "Install OpenCode from https://opencode.ai",
        install_command: "curl -fsSL https://opencode.ai/install | bash",
        install_command_windows: "irm https://opencode.ai/install.ps1 | iex",
        probe_host: "opencode.ai",
        base_url_envs: &[],
    },
    Preset {
        id: CLAUDE_CODE_ID,
        name: "Claude Code",
        command: "claude-agent-acp",
        args: &[],
        install_hint: concat!("Run: ", claude_code_install!(), " (Claude Code must be signed in)"),
        install_command: claude_code_install!(),
        install_command_windows: claude_code_install!(),
        probe_host: "api.anthropic.com",
        base_url_envs: &["ANTHROPIC_BASE_URL"],
    },
    Preset {
        id: "codex",
        name: "Codex",
        command: "codex-acp",
        args: &[],
        install_hint: concat!("Run: ", codex_install!()),
        install_command: codex_install!(),
        install_command_windows: codex_install!(),
        probe_host: "api.openai.com",
        base_url_envs: &["OPENAI_BASE_URL"],
    },
    Preset {
        id: "gemini",
        name: "Gemini CLI",
        command: "gemini",
        args: &["--acp"],
        install_hint: "Install Gemini CLI from https://github.com/google-gemini/gemini-cli",
        install_command: "npm install -g @google/gemini-cli",
        install_command_windows: "npm install -g @google/gemini-cli",
        probe_host: "generativelanguage.googleapis.com",
        base_url_envs: &[],
    },
];

/// The `_meta` of this agent's `session/new`, for a user with `env`.
///
/// Recent Claude models leave the text of their thinking out unless a summary is
/// asked for, and `claude-agent-acp` then sends no thought chunks. Only the display
/// is asked for: the adapter's `CLAUDE_CODE_THINKING_DISPLAY` would also force
/// adaptive thinking on every model, and `MAX_THINKING_TOKENS` stays the user's.
/// A user who set the display themselves is left to the adapter.
pub(crate) fn session_meta(agent_id: &str, env: &AgentBaseEnv) -> Option<Meta> {
    if agent_id != CLAUDE_CODE_ID || env.get("CLAUDE_CODE_THINKING_DISPLAY").is_some() {
        return None;
    }
    let options = serde_json::json!({"extraArgs": {"thinking-display": "summarized"}});
    Some(Meta::from_iter([(
        "claudeCode".to_string(),
        serde_json::json!({ "options": options }),
    )]))
}

/// Looks a preset up by id.
pub fn preset(id: &str) -> Option<&'static Preset> {
    PRESETS.iter().find(|p| p.id == id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_matches_the_design() {
        let table: Vec<_> = PRESETS
            .iter()
            .map(|p| (p.id, p.name, p.command, p.args.to_vec()))
            .collect();
        assert_eq!(
            table,
            vec![
                ("opencode", "OpenCode", "opencode", vec!["acp"]),
                ("claude-code", "Claude Code", "claude-agent-acp", vec![]),
                ("codex", "Codex", "codex-acp", vec![]),
                ("gemini", "Gemini CLI", "gemini", vec!["--acp"]),
            ]
        );
    }

    #[test]
    fn npm_presets_name_the_current_packages() {
        assert!(
            preset("claude-code")
                .expect("claude-code preset")
                .install_hint
                .contains("@agentclientprotocol/claude-agent-acp")
        );
        assert!(
            preset("codex")
                .expect("codex preset")
                .install_hint
                .contains("@agentclientprotocol/codex-acp")
        );
    }

    #[test]
    fn every_preset_has_an_install_command_and_probe_host() {
        for preset in PRESETS {
            assert!(!preset.install_command().trim().is_empty(), "{}", preset.id);
            assert!(!preset.install_command_windows.trim().is_empty(), "{}", preset.id);
            assert!(!preset.probe_host.trim().is_empty(), "{}", preset.id);
        }
    }

    #[test]
    fn opencode_uses_a_powershell_install_command_on_windows() {
        let opencode = preset("opencode").expect("opencode preset");
        assert!(
            opencode.install_command_windows.starts_with("irm "),
            "{}",
            opencode.install_command_windows
        );
        assert!(!opencode.install_command_windows.contains("curl"));
    }

    #[test]
    fn ids_are_unique_and_never_the_kyomi_backend() {
        let mut ids: Vec<_> = PRESETS.iter().map(|p| p.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), PRESETS.len());
        assert!(preset(KYOMI_BACKEND_ID).is_none());
    }
}
