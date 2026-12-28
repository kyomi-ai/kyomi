// SPDX-License-Identifier: AGPL-3.0-or-later

//! Resolving an agent's command (design §3.1, §3.2): a bare name is searched for on
//! the base environment's `PATH`; an absolute path is checked as it is.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::env::AgentBaseEnv;

/// Why a command could not be resolved.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DiscoveryError {
    #[error("the command is empty")]
    Empty,
    #[error("{0} is not found on PATH")]
    NotOnPath(String),
    #[error("{0} does not exist")]
    NoSuchFile(String),
    #[error("{0} is not an executable file")]
    NotExecutable(String),
    #[error("{0} is a relative path; use a bare command name or an absolute path")]
    RelativePath(String),
}

/// Resolves `command` over `path_var` (a `PATH`-style list). On Windows
/// `pathext` (a `PATHEXT`-style list) supplies the extensions to try.
pub fn resolve_command(
    command: &str,
    path_var: Option<&OsStr>,
    pathext: Option<&OsStr>,
) -> Result<PathBuf, DiscoveryError> {
    if command.is_empty() {
        return Err(DiscoveryError::Empty);
    }
    let as_path = Path::new(command);
    if as_path.is_absolute() {
        return check_file(as_path, command);
    }
    if command.contains('/') || command.contains(std::path::MAIN_SEPARATOR) {
        return Err(DiscoveryError::RelativePath(command.to_string()));
    }
    let path_var = path_var.ok_or_else(|| DiscoveryError::NotOnPath(command.to_string()))?;
    for dir in std::env::split_paths(path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        for candidate in candidates(&dir, command, pathext) {
            if is_executable_file(&candidate) {
                return Ok(candidate);
            }
        }
    }
    Err(DiscoveryError::NotOnPath(command.to_string()))
}

/// Resolves `command` over a base environment.
pub fn resolve_in(env: &AgentBaseEnv, command: &str) -> Result<PathBuf, DiscoveryError> {
    resolve_command(command, env.path(), env.get("PATHEXT"))
}

fn check_file(path: &Path, shown: &str) -> Result<PathBuf, DiscoveryError> {
    match path.metadata() {
        Err(_) => Err(DiscoveryError::NoSuchFile(shown.to_string())),
        Ok(_) if is_executable_file(path) => Ok(path.to_path_buf()),
        Ok(_) => Err(DiscoveryError::NotExecutable(shown.to_string())),
    }
}

#[cfg(unix)]
fn candidates(dir: &Path, command: &str, _pathext: Option<&OsStr>) -> Vec<PathBuf> {
    vec![dir.join(command)]
}

/// On Windows only a file with an executable extension can be started: npm writes an
/// extensionless shell shim next to its `.cmd`, which `CreateProcess` cannot run. So
/// the `PATHEXT` extensions are tried, and the bare name only if it already ends in one.
#[cfg(windows)]
fn candidates(dir: &Path, command: &str, pathext: Option<&OsStr>) -> Vec<PathBuf> {
    let extensions: Vec<String> = pathext
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
        .split(';')
        .filter(|e| !e.is_empty())
        .map(str::to_string)
        .collect();
    let mut found = Vec::new();
    let lower = command.to_ascii_lowercase();
    if extensions.iter().any(|e| lower.ends_with(&e.to_ascii_lowercase())) {
        found.push(dir.join(command));
    }
    for ext in &extensions {
        found.push(dir.join(format!("{command}{ext}")));
    }
    found
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(windows)]
fn is_executable_file(path: &Path) -> bool {
    path.metadata().map(|m| m.is_file()).unwrap_or(false)
}

/// Where an agent in the Settings list came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentKind {
    Preset,
    Custom,
}

/// One agent's discovery result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredAgent {
    pub id: String,
    pub name: String,
    pub kind: AgentKind,
    /// The resolved absolute command, or why it was not found.
    pub command: Result<PathBuf, DiscoveryError>,
    /// For a missing preset: what to install. `None` for custom agents.
    pub install_hint: Option<&'static str>,
    /// For a preset: the copyable install command. `None` for custom agents.
    pub install_command: Option<&'static str>,
}

/// Lists the presets and the given custom agents, each resolved over `env`.
pub fn discover(env: &AgentBaseEnv, custom: &[crate::config::CustomAgent]) -> Vec<DiscoveredAgent> {
    let presets = crate::presets::PRESETS.iter().map(|p| DiscoveredAgent {
        id: p.id.to_string(),
        name: p.name.to_string(),
        kind: AgentKind::Preset,
        command: resolve_in(env, p.command),
        install_hint: Some(p.install_hint),
        install_command: Some(p.install_command()),
    });
    let customs = custom.iter().map(|c| DiscoveredAgent {
        id: c.id.clone(),
        name: c.name.clone(),
        kind: AgentKind::Custom,
        command: resolve_in(env, &c.command),
        install_hint: None,
        install_command: None,
    });
    presets.chain(customs).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::env::UserEnv;
    use std::ffi::OsString;

    #[cfg(unix)]
    fn make_exec(dir: &Path, name: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, "#!/bin/sh\n").expect("write");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        path
    }

    #[cfg(windows)]
    fn make_exec(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(format!("{name}.exe"));
        std::fs::write(&path, "x").expect("write");
        path
    }

    fn path_of(dirs: &[&Path]) -> OsString {
        std::env::join_paths(dirs).expect("join")
    }

    #[test]
    fn finds_a_command_in_the_first_matching_dir() {
        let a = tempfile::tempdir().expect("a");
        let b = tempfile::tempdir().expect("b");
        let in_b = make_exec(b.path(), "fake-agent");
        let found = resolve_command(
            "fake-agent",
            Some(&path_of(&[a.path(), b.path()])),
            Some(OsStr::new(".EXE")),
        )
        .expect("found");
        assert_eq!(found, in_b);
        let in_a = make_exec(a.path(), "fake-agent");
        let found = resolve_command(
            "fake-agent",
            Some(&path_of(&[a.path(), b.path()])),
            Some(OsStr::new(".EXE")),
        )
        .expect("found");
        assert_eq!(found, in_a);
    }

    #[test]
    fn a_command_not_on_path_is_not_found() {
        let a = tempfile::tempdir().expect("a");
        let err = resolve_command("nope-agent", Some(&path_of(&[a.path()])), None)
            .expect_err("missing");
        assert_eq!(err, DiscoveryError::NotOnPath("nope-agent".into()));
        let err = resolve_command("nope-agent", None, None).expect_err("no PATH");
        assert_eq!(err, DiscoveryError::NotOnPath("nope-agent".into()));
    }

    #[cfg(windows)]
    #[test]
    fn windows_prefers_the_cmd_over_npms_extensionless_shim() {
        let dir = tempfile::tempdir().expect("dir");
        std::fs::write(dir.path().join("codex-acp"), "#!/bin/sh").expect("shim");
        let cmd = dir.path().join("codex-acp.cmd");
        std::fs::write(&cmd, "@echo off").expect("cmd");
        let found = resolve_command(
            "codex-acp",
            Some(&path_of(&[dir.path()])),
            Some(OsStr::new(".COM;.EXE;.CMD")),
        )
        .expect("found");
        assert_eq!(found, cmd);
        // A bare name with no PATHEXT match is not startable.
        std::fs::remove_file(&cmd).expect("rm");
        assert!(resolve_command("codex-acp", Some(&path_of(&[dir.path()])), None).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_file_without_the_execute_bit_is_skipped() {
        let a = tempfile::tempdir().expect("a");
        std::fs::write(a.path().join("plain"), "x").expect("write");
        let err = resolve_command("plain", Some(&path_of(&[a.path()])), None).expect_err("skip");
        assert_eq!(err, DiscoveryError::NotOnPath("plain".into()));
    }

    #[test]
    fn an_absolute_path_is_checked_as_it_is() {
        let a = tempfile::tempdir().expect("a");
        let exe = make_exec(a.path(), "abs-agent");
        let command = exe.to_string_lossy().into_owned();
        // PATH is irrelevant for an absolute command.
        assert_eq!(resolve_command(&command, None, None).expect("abs"), exe);
        let gone = a.path().join("gone");
        let err = resolve_command(&gone.to_string_lossy(), None, None).expect_err("gone");
        assert!(matches!(err, DiscoveryError::NoSuchFile(_)));
    }

    #[cfg(unix)]
    #[test]
    fn an_absolute_non_executable_is_rejected() {
        let a = tempfile::tempdir().expect("a");
        let plain = a.path().join("plain");
        std::fs::write(&plain, "x").expect("write");
        let err = resolve_command(&plain.to_string_lossy(), None, None).expect_err("not exec");
        assert!(matches!(err, DiscoveryError::NotExecutable(_)));
    }

    #[test]
    fn relative_paths_and_empty_commands_are_rejected() {
        assert!(matches!(
            resolve_command("bin/agent", Some(OsStr::new("/usr/bin")), None),
            Err(DiscoveryError::RelativePath(_))
        ));
        assert_eq!(resolve_command("", None, None), Err(DiscoveryError::Empty));
    }

    #[cfg(unix)]
    #[test]
    fn discover_lists_presets_then_custom_agents_over_the_fake_path() {
        let dir = tempfile::tempdir().expect("dir");
        make_exec(dir.path(), "opencode");
        make_exec(dir.path(), "my-agent");
        let path = path_of(&[dir.path()]);
        let env = AgentBaseEnv::from_snapshot(&UserEnv::from_pairs([("PATH", path)]));
        let custom = vec![crate::config::CustomAgent {
            id: "c-1".into(),
            name: "Mine".into(),
            command: "my-agent".into(),
            args: vec![],
            env: vec![],
        }];
        let agents = discover(&env, &custom);
        let by_id = |id: &str| agents.iter().find(|a| a.id == id).expect("agent");
        assert_eq!(agents.len(), 5);
        assert_eq!(by_id("opencode").command, Ok(dir.path().join("opencode")));
        assert_eq!(
            by_id("claude-code").command,
            Err(DiscoveryError::NotOnPath("claude-agent-acp".into()))
        );
        assert!(by_id("claude-code").install_hint.is_some());
        assert_eq!(by_id("c-1").command, Ok(dir.path().join("my-agent")));
        assert_eq!(by_id("c-1").kind, AgentKind::Custom);
        assert!(by_id("c-1").install_hint.is_none());
    }
}
