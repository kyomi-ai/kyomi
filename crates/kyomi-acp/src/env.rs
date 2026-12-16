// SPDX-License-Identifier: AGPL-3.0-or-later

//! The user's environment and the base environment agents start with (design §3.2).
//!
//! Agents never inherit Kyomi's own process environment. Two things keep Kyomi's
//! values out of it:
//!
//! 1. [`UserEnv::snapshot`] is taken as the first statement of `main()`, before any
//!    `set_var`, so it is what the user launched Kyomi with.
//! 2. The login-shell capture ([`crate::shell_env`]) runs with `env_clear()` plus that
//!    snapshot, so the shell sees nothing Kyomi added afterwards.
//!
//! [`AgentBaseEnv::from_vars`] is the single place the base environment is built. Its
//! last step removes every name in `kyomi_core::env_vars::SECRET`: if Kyomi was started
//! from a shell that exports its own secrets (`DATABASE_URL`, `JWT_SECRET_KEY`, ...),
//! `Config::from_env` reads them from there, so they are in the launch snapshot and in
//! a login-shell capture, and no agent may inherit them. The list is kept complete by
//! the scan test in `kyomi-core`.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};

use crate::shell_env::ShellEnvError;

/// The environment the user launched Kyomi with.
#[derive(Clone, PartialEq, Eq)]
pub struct UserEnv {
    vars: BTreeMap<OsString, OsString>,
}

impl UserEnv {
    /// Captures this process's environment now. Call it as the first statement of
    /// `main()`, before anything calls `set_var`.
    pub fn snapshot() -> Self {
        Self::from_pairs(kyomi_core::env_vars::vars_os())
    }

    pub fn from_pairs<I, K, V>(pairs: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<OsString>,
        V: Into<OsString>,
    {
        Self {
            vars: pairs
                .into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .collect(),
        }
    }

    pub fn get(&self, name: &str) -> Option<&OsStr> {
        self.vars.get(OsStr::new(name)).map(OsString::as_os_str)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&OsStr, &OsStr)> {
        self.vars.iter().map(|(k, v)| (k.as_os_str(), v.as_os_str()))
    }
}

// Values can be secrets (API keys): never print them.
impl std::fmt::Debug for UserEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "UserEnv({} variables)", self.vars.len())
    }
}

/// `true` when `name` is one of Kyomi's own secrets (`kyomi_core::env_vars::SECRET`).
/// Names are case-sensitive on Unix and case-insensitive on Windows.
fn is_secret_name(name: &OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    kyomi_core::env_vars::SECRET.iter().any(|secret| {
        #[cfg(unix)]
        {
            *secret == name
        }
        #[cfg(windows)]
        {
            secret.eq_ignore_ascii_case(name)
        }
    })
}

/// Where the base environment came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BaseEnvSource {
    /// The user's login shell (macOS, Linux).
    LoginShell,
    /// The launch snapshot (Windows, or a failed shell capture).
    Snapshot,
}

/// The environment every agent process starts with, before the agent's own
/// variables and the spawn marker are added.
#[derive(Clone)]
pub struct AgentBaseEnv {
    vars: BTreeMap<OsString, OsString>,
    source: BaseEnvSource,
    capture_error: Option<ShellEnvError>,
}

impl AgentBaseEnv {
    /// Builds the base environment: the login-shell capture on macOS and Linux, the
    /// snapshot on Windows. A failed capture is not hidden: the snapshot is used and
    /// [`capture_error`](Self::capture_error) says why, for the Settings card.
    ///
    /// Blocks for up to the capture timeout (10 s); call it from a blocking context.
    pub fn resolve(snapshot: &UserEnv) -> Self {
        #[cfg(unix)]
        {
            Self::from_capture(snapshot, crate::shell_env::capture(snapshot))
        }
        #[cfg(not(unix))]
        {
            Self::from_snapshot(snapshot)
        }
    }

    /// Uses a login-shell capture result: its variables, or the snapshot plus the error.
    #[cfg(unix)]
    pub(crate) fn from_capture(
        snapshot: &UserEnv,
        captured: Result<Vec<(OsString, OsString)>, ShellEnvError>,
    ) -> Self {
        match captured {
            Ok(vars) => Self::from_vars(vars, BaseEnvSource::LoginShell, None),
            Err(error) => Self::from_vars(
                snapshot.vars.clone(),
                BaseEnvSource::Snapshot,
                Some(error),
            ),
        }
    }

    /// The snapshot as the base environment, with no capture attempted.
    pub fn from_snapshot(snapshot: &UserEnv) -> Self {
        Self::from_vars(snapshot.vars.clone(), BaseEnvSource::Snapshot, None)
    }

    fn from_vars<I, K, V>(
        vars: I,
        source: BaseEnvSource,
        capture_error: Option<ShellEnvError>,
    ) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<OsString>,
        V: Into<OsString>,
    {
        let mut vars: BTreeMap<OsString, OsString> =
            vars.into_iter().map(|(k, v)| (k.into(), v.into())).collect();
        // Last step: Kyomi's own secrets never reach an agent.
        vars.retain(|name, _| !is_secret_name(name));
        Self {
            vars,
            source,
            capture_error,
        }
    }

    pub fn source(&self) -> BaseEnvSource {
        self.source
    }

    /// Why the shell capture failed, if it did.
    pub fn capture_error(&self) -> Option<&ShellEnvError> {
        self.capture_error.as_ref()
    }

    /// The `PATH` agents are found and run with.
    pub fn path(&self) -> Option<&OsStr> {
        self.get("PATH")
    }

    /// A variable's value. Names are case-sensitive on Unix and case-insensitive on
    /// Windows, where the environment holds `Path`, not `PATH`.
    pub fn get(&self, name: &str) -> Option<&OsStr> {
        #[cfg(unix)]
        {
            self.vars.get(OsStr::new(name)).map(OsString::as_os_str)
        }
        #[cfg(windows)]
        {
            self.vars
                .iter()
                .find(|(k, _)| k.to_string_lossy().eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_os_str())
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = (&OsStr, &OsStr)> {
        self.vars.iter().map(|(k, v)| (k.as_os_str(), v.as_os_str()))
    }
}

impl std::fmt::Debug for AgentBaseEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentBaseEnv")
            .field("variables", &self.vars.len())
            .field("source", &self.source)
            .field("capture_error", &self.capture_error)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn snapshot() -> UserEnv {
        UserEnv::from_pairs([("HOME", "/home/u"), ("PATH", "/usr/bin"), ("K", "v")])
    }

    #[test]
    fn snapshot_reads_the_process_environment() {
        let snap = UserEnv::snapshot();
        assert_eq!(
            snap.get("PATH").map(OsStr::to_os_string),
            kyomi_core::env_vars::var_os(kyomi_core::env_name!("PATH"))
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_names_are_case_insensitive() {
        let env = AgentBaseEnv::from_snapshot(&UserEnv::from_pairs([
            ("Path", "C:\\bin"),
            ("PathExt", ".EXE;.CMD"),
        ]));
        assert_eq!(env.path(), Some(OsStr::new("C:\\bin")));
        assert_eq!(env.get("PATHEXT"), Some(OsStr::new(".EXE;.CMD")));
    }

    #[cfg(unix)]
    #[test]
    fn capture_success_replaces_the_snapshot() {
        let env = AgentBaseEnv::from_capture(
            &snapshot(),
            Ok(vec![(OsString::from("PATH"), OsString::from("/opt/bin"))]),
        );
        assert_eq!(env.source(), BaseEnvSource::LoginShell);
        assert_eq!(env.path(), Some(OsStr::new("/opt/bin")));
        assert_eq!(env.get("HOME"), None);
        assert!(env.capture_error().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn capture_failure_uses_the_snapshot_and_keeps_the_error() {
        let env = AgentBaseEnv::from_capture(&snapshot(), Err(ShellEnvError::NoShell));
        assert_eq!(env.source(), BaseEnvSource::Snapshot);
        assert_eq!(env.get("HOME"), Some(OsStr::new("/home/u")));
        assert!(matches!(env.capture_error(), Some(ShellEnvError::NoShell)));
    }

    #[test]
    fn kyomis_secrets_are_removed_from_the_snapshot_and_from_a_capture() {
        let mut pairs: Vec<(String, String)> = kyomi_core::env_vars::SECRET
            .iter()
            .map(|name| (name.to_string(), "kyomi-secret-value".to_string()))
            .collect();
        pairs.extend([
            ("ANTHROPIC_API_KEY".to_string(), "user-key".to_string()),
            ("HOME".to_string(), "/home/u".to_string()),
            ("PATH".to_string(), "/usr/bin".to_string()),
        ]);
        let snapshot = UserEnv::from_pairs(pairs.clone());
        let from_snapshot = AgentBaseEnv::from_snapshot(&snapshot);
        #[cfg(unix)]
        let from_capture = AgentBaseEnv::from_capture(
            &snapshot,
            Ok(pairs.into_iter().map(|(k, v)| (k.into(), v.into())).collect()),
        );
        for env in [&from_snapshot] {
            for name in kyomi_core::env_vars::SECRET {
                assert_eq!(env.get(name), None, "{name} must be removed");
            }
            assert_eq!(env.get("ANTHROPIC_API_KEY"), Some(OsStr::new("user-key")));
            assert_eq!(env.get("HOME"), Some(OsStr::new("/home/u")));
            assert_eq!(env.get("PATH"), Some(OsStr::new("/usr/bin")));
        }
        #[cfg(unix)]
        for name in kyomi_core::env_vars::SECRET {
            assert_eq!(from_capture.get(name), None, "{name} must be removed from a capture");
        }
    }

    #[test]
    fn every_name_in_the_secret_list_is_stripped_and_nothing_else_is() {
        let snapshot = UserEnv::from_pairs([("DATABASE_URL_X", "1"), ("NOT_A_KYOMI_SECRET", "2")]);
        let env = AgentBaseEnv::from_snapshot(&snapshot);
        assert_eq!(env.iter().count(), 2, "names that merely resemble secrets are kept");
    }

    #[test]
    fn debug_never_prints_values() {
        let env = AgentBaseEnv::from_snapshot(&UserEnv::from_pairs([("API_KEY", "sekret")]));
        assert!(!format!("{env:?}").contains("sekret"));
        assert!(!format!("{:?}", UserEnv::from_pairs([("API_KEY", "sekret")])).contains("sekret"));
    }
}
