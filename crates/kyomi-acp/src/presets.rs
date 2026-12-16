// SPDX-License-Identifier: AGPL-3.0-or-later

//! The known agents (design §3.1). A preset is a pre-filled launch recipe; to change
//! its arguments or environment the user adds a custom agent.

/// One preset agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Preset {
    pub id: &'static str,
    pub name: &'static str,
    pub command: &'static str,
    pub args: &'static [&'static str],
    /// Text shown when the command is not found. Kyomi never installs anything.
    pub install_hint: &'static str,
}

/// The id of Kyomi's own backend, which is the default choice in `agents.json`.
pub const KYOMI_BACKEND_ID: &str = "kyomi";

pub const PRESETS: [Preset; 4] = [
    Preset {
        id: "opencode",
        name: "OpenCode",
        command: "opencode",
        args: &["acp"],
        install_hint: "Install OpenCode from https://opencode.ai",
    },
    Preset {
        id: "claude-code",
        name: "Claude Code",
        command: "claude-agent-acp",
        args: &[],
        install_hint: "Run: npm i -g @agentclientprotocol/claude-agent-acp (Claude Code must be signed in)",
    },
    Preset {
        id: "codex",
        name: "Codex",
        command: "codex-acp",
        args: &[],
        install_hint: "Run: npm i -g @agentclientprotocol/codex-acp",
    },
    Preset {
        id: "gemini",
        name: "Gemini CLI",
        command: "gemini",
        args: &["--acp"],
        install_hint: "Install Gemini CLI from https://github.com/google-gemini/gemini-cli",
    },
];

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
    fn ids_are_unique_and_never_the_kyomi_backend() {
        let mut ids: Vec<_> = PRESETS.iter().map(|p| p.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), PRESETS.len());
        assert!(preset(KYOMI_BACKEND_ID).is_none());
    }
}
