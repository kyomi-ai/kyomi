// SPDX-License-Identifier: AGPL-3.0-or-later

//! kyomi-acp: find, configure and supervise local coding-agent processes.
//!
//! This crate holds everything needed to run a local agent (Claude Code, Codex,
//! OpenCode, Gemini CLI or any custom ACP agent) as a child process of the Kyomi
//! desktop app, and nothing of the protocol itself:
//!
//! - [`presets`]: the fixed table of known agents.
//! - [`env`] and [`shell_env`]: the user's environment, and the base environment
//!   every agent is started with.
//! - [`discovery`]: resolving an agent's command over that environment's `PATH`.
//! - [`config`]: `DATA_DIR/acp/agents.json`, the user's custom agents and choice.
//! - [`process`]: starting an agent so that its whole process tree can be stopped.
//! - the reaper (Unix): killing a tree left behind by a crashed Kyomi.
//!
//! Only `apps/desktop` depends on this crate. Design:
//! `kyomi-private/docs/architecture/ACP_DESKTOP_AGENTS.md`.

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
compile_error!("kyomi-acp supports Linux, macOS and Windows only");

pub mod config;
pub mod connection;
pub mod discovery;
pub mod env;
mod fsutil;
pub mod presets;
pub mod process;
#[cfg(unix)]
mod procinfo;
#[cfg(unix)]
mod reaper;
#[cfg(unix)]
pub use reaper::{ReapReport, ReaperError};
pub mod shell_env;

/// Name of the environment variable that marks an agent process and every
/// descendant of it (design §3.4). Its value is the spawn id recorded for the reaper.
pub const SPAWN_MARKER_VAR: &str = "KYOMI_ACP_SPAWN";

/// `true` when `name` is a valid environment variable name: `[A-Za-z_][A-Za-z0-9_]*`.
pub(crate) fn is_valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}
