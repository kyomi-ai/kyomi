// SPDX-License-Identifier: AGPL-3.0-or-later

//! `DATA_DIR/acp/agents.json` (design §3.3): the user's custom agents and their
//! choice of chat backend.
//!
//! Desktop-only state, so it is not in the database. Environment values can hold API
//! keys, so each is stored encrypted with `kyomi_auth::encryption::encrypt` under the
//! app's encryption key. The UI only ever receives names and a "value set" marker
//! ([`CustomAgentView`]); saving an unchanged marker keeps the stored value
//! ([`EnvValueInput::Unchanged`]). A file that does not parse is an error, never
//! replaced.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

pub use kyomi_types::local_agent::{CustomAgentInput, EnvValueInput};

use crate::presets::{KYOMI_BACKEND_ID, preset};

const FILE_VERSION: u32 = 1;
const FILE_NAME: &str = "agents.json";
const LOCK_NAME: &str = "agents.lock";

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("{} could not be read: {source}", path.display())]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{} is not a valid agents file: {reason}", path.display())]
    Invalid { path: PathBuf, reason: String },
    #[error("{} could not be written: {source}", path.display())]
    Write {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{} could not be locked: {source}", path.display())]
    Lock {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{0}")]
    Validation(String),
    #[error("agent {0} does not exist")]
    NoSuchAgent(String),
    #[error("an environment variable's stored value could not be protected or read: {0}")]
    Encryption(String),
}

/// A custom agent as stored. `env` values are ciphertext.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomAgent {
    pub id: String,
    pub name: String,
    /// A bare command name, or an absolute path.
    pub command: String,
    pub args: Vec<String>,
    /// `(name, encrypted value)`.
    pub env: Vec<(String, String)>,
}

// Ciphertext is not a secret, but nothing needs to print it either.
impl std::fmt::Debug for CustomAgent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CustomAgent")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("command", &self.command)
            .field("args", &self.args)
            .field("env_names", &self.env.iter().map(|(n, _)| n).collect::<Vec<_>>())
            .finish()
    }
}

/// The whole file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentsFile {
    pub version: u32,
    /// [`KYOMI_BACKEND_ID`], a preset id or a custom agent id.
    pub selected: String,
    pub custom_agents: Vec<CustomAgent>,
    /// Whether `selected` was explicitly chosen by the user (as opposed to
    /// the file's default Kyomi backend). Old files read as false.
    #[serde(default)]
    pub selection_explicit: bool,
}

impl Default for AgentsFile {
    fn default() -> Self {
        Self {
            version: FILE_VERSION,
            selected: KYOMI_BACKEND_ID.to_string(),
            custom_agents: Vec::new(),
            selection_explicit: false,
        }
    }
}

impl AgentsFile {
    fn validate(&self) -> Result<(), String> {
        if self.version != FILE_VERSION {
            return Err(format!(
                "version {} is not supported (expected {FILE_VERSION})",
                self.version
            ));
        }
        let mut seen = std::collections::HashSet::new();
        for agent in &self.custom_agents {
            validate_agent_fields(&agent.id, &agent.name, &agent.command, &agent.env)?;
            if preset(&agent.id).is_some() || agent.id == KYOMI_BACKEND_ID {
                return Err(format!("custom agent id {} is reserved", agent.id));
            }
            if !seen.insert(agent.id.as_str()) {
                return Err(format!("custom agent id {} appears twice", agent.id));
            }
        }
        if !self.is_known_choice(&self.selected) {
            return Err(format!("selected agent {} does not exist", self.selected));
        }
        Ok(())
    }

    fn is_known_choice(&self, id: &str) -> bool {
        id == KYOMI_BACKEND_ID
            || preset(id).is_some()
            || self.custom_agents.iter().any(|a| a.id == id)
    }
}

fn validate_agent_fields(
    id: &str,
    name: &str,
    command: &str,
    env: &[(String, String)],
) -> Result<(), String> {
    if id.is_empty() {
        return Err("a custom agent has no id".into());
    }
    if name.trim().is_empty() {
        return Err(format!("custom agent {id} has no name"));
    }
    if command.trim().is_empty() {
        return Err(format!("custom agent {id} has no command"));
    }
    let mut names = std::collections::HashSet::new();
    for (var, _) in env {
        if !crate::is_valid_env_name(var) {
            return Err(format!("{var:?} is not a valid environment variable name"));
        }
        if var == crate::SPAWN_MARKER_VAR {
            return Err(format!("{var} is set by Kyomi and cannot be configured"));
        }
        if !names.insert(var.as_str()) {
            return Err(format!("environment variable {var} is set twice"));
        }
    }
    Ok(())
}

/// What the UI receives for a custom agent: no values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomAgentView {
    pub id: String,
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    /// Variable names only; each has a stored value.
    pub env_names: Vec<String>,
}

impl From<&CustomAgent> for CustomAgentView {
    fn from(agent: &CustomAgent) -> Self {
        Self {
            id: agent.id.clone(),
            name: agent.name.clone(),
            command: agent.command.clone(),
            args: agent.args.clone(),
            env_names: agent.env.iter().map(|(n, _)| n.clone()).collect(),
        }
    }
}

/// An agent's launch recipe with its environment decrypted, for spawning.
#[derive(Clone)]
pub struct AgentRecipe {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

impl std::fmt::Debug for AgentRecipe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentRecipe")
            .field("name", &self.name)
            .field("command", &self.command)
            .field("args", &self.args)
            .field("env_names", &self.env.iter().map(|(n, _)| n).collect::<Vec<_>>())
            .finish()
    }
}

/// Load, validate and save `agents.json`. Every change is a read-modify-write under
/// one in-process mutex plus an exclusive lock file shared across Kyomi instances
/// that use the same `DATA_DIR`, and an atomic replace.
pub struct ConfigStore {
    path: PathBuf,
    key: [u8; 32],
    lock: Mutex<()>,
}

/// Holds the cross-process lock file open; dropping it releases the OS lock.
struct FileLock(File);

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

impl ConfigStore {
    /// `data_dir` is the desktop's `DATA_DIR`; the file is `<data_dir>/acp/agents.json`.
    pub fn new(data_dir: &Path, encryption_key: [u8; 32]) -> Self {
        Self {
            path: data_dir.join("acp").join(FILE_NAME),
            key: encryption_key,
            lock: Mutex::new(()),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The file's contents; the default (Kyomi's backend selected, no custom agents)
    /// when the file does not exist yet.
    pub fn load(&self) -> Result<AgentsFile, ConfigError> {
        let _guard = self.guard();
        self.load_locked()
    }

    pub fn views(&self) -> Result<Vec<CustomAgentView>, ConfigError> {
        Ok(self.load()?.custom_agents.iter().map(Into::into).collect())
    }

    pub fn selected(&self) -> Result<String, ConfigError> {
        Ok(self.load()?.selected)
    }

    pub fn set_selected(&self, id: &str) -> Result<(), ConfigError> {
        self.mutate(|file| {
            if !file.is_known_choice(id) {
                return Err(ConfigError::NoSuchAgent(id.to_string()));
            }
            file.selected = id.to_string();
            file.selection_explicit = true;
            Ok(())
        })
    }

    /// Adds a custom agent and returns its new id (`c-<uuid>`).
    pub fn add_custom(&self, input: CustomAgentInput) -> Result<String, ConfigError> {
        if let Some(id) = &input.id {
            return Err(ConfigError::Validation(format!(
                "a new custom agent cannot set an id (got {id})"
            )));
        }
        self.mutate(|file| {
            let id = format!("c-{}", uuid::Uuid::new_v4());
            let agent = self.build_agent(id.clone(), input, None)?;
            file.custom_agents.push(agent);
            Ok(id)
        })
    }

    /// Replaces a custom agent. An [`EnvValueInput::Unchanged`] keeps the value stored
    /// under that name.
    pub fn update_custom(&self, id: &str, input: CustomAgentInput) -> Result<(), ConfigError> {
        if let Some(input_id) = &input.id
            && input_id != id
        {
            return Err(ConfigError::Validation(format!(
                "custom agent id {input_id} does not match {id}"
            )));
        }
        self.mutate(|file| {
            let slot = file
                .custom_agents
                .iter()
                .position(|a| a.id == id)
                .ok_or_else(|| ConfigError::NoSuchAgent(id.to_string()))?;
            let agent = self.build_agent(id.to_string(), input, Some(&file.custom_agents[slot]))?;
            file.custom_agents[slot] = agent;
            Ok(())
        })
    }

    /// Removes a custom agent. If it was the selected one, the choice goes back to
    /// Kyomi's own backend.
    pub fn remove_custom(&self, id: &str) -> Result<(), ConfigError> {
        self.mutate(|file| {
            let before = file.custom_agents.len();
            file.custom_agents.retain(|a| a.id != id);
            if file.custom_agents.len() == before {
                return Err(ConfigError::NoSuchAgent(id.to_string()));
            }
            if file.selected == id {
                file.selected = KYOMI_BACKEND_ID.to_string();
                file.selection_explicit = false;
            }
            Ok(())
        })
    }

    /// The launch recipe for a preset or custom agent, environment decrypted.
    pub fn recipe(&self, id: &str) -> Result<AgentRecipe, ConfigError> {
        if let Some(p) = preset(id) {
            return Ok(AgentRecipe {
                name: p.name.to_string(),
                command: p.command.to_string(),
                args: p.args.iter().map(|a| a.to_string()).collect(),
                env: Vec::new(),
            });
        }
        let file = self.load()?;
        let agent = file
            .custom_agents
            .iter()
            .find(|a| a.id == id)
            .ok_or_else(|| ConfigError::NoSuchAgent(id.to_string()))?;
        let env = agent
            .env
            .iter()
            .map(|(name, cipher)| Ok((name.clone(), self.decrypt(cipher)?)))
            .collect::<Result<Vec<_>, ConfigError>>()?;
        Ok(AgentRecipe {
            name: agent.name.clone(),
            command: agent.command.clone(),
            args: agent.args.clone(),
            env,
        })
    }

    fn guard(&self) -> std::sync::MutexGuard<'_, ()> {
        // The guarded data is the file on disk; a panic elsewhere leaves it intact.
        self.lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Runs a read-modify-write with both the in-process mutex and the
    /// cross-process exclusive lock held, then atomically replaces the file.
    fn mutate<T>(
        &self,
        change: impl FnOnce(&mut AgentsFile) -> Result<T, ConfigError>,
    ) -> Result<T, ConfigError> {
        let _guard = self.guard();
        let _file_lock = self.lock_file()?;
        let mut file = self.load_locked()?;
        let result = change(&mut file)?;
        self.save_locked(&file)?;
        Ok(result)
    }

    fn lock_file(&self) -> Result<FileLock, ConfigError> {
        let dir = self.path.parent().ok_or_else(|| ConfigError::Write {
            path: self.path.clone(),
            source: std::io::Error::other("agents path has no parent directory"),
        })?;
        crate::fsutil::create_private_dir(dir).map_err(|source| ConfigError::Lock {
            path: dir.to_path_buf(),
            source,
        })?;
        let path = dir.join(LOCK_NAME);
        let mut options = File::options();
        options.read(true).write(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(&path).map_err(|source| ConfigError::Lock {
            path: path.clone(),
            source,
        })?;
        file.lock().map_err(|source| ConfigError::Lock { path, source })?;
        Ok(FileLock(file))
    }

    fn encrypt(&self, value: &str) -> Result<String, ConfigError> {
        kyomi_auth::encryption::encrypt(value, &self.key)
            .map_err(|e| ConfigError::Encryption(e.to_string()))
    }

    fn decrypt(&self, cipher: &str) -> Result<String, ConfigError> {
        kyomi_auth::encryption::decrypt(cipher, &self.key)
            .map_err(|e| ConfigError::Encryption(e.to_string()))
    }

    fn build_agent(
        &self,
        id: String,
        input: CustomAgentInput,
        existing: Option<&CustomAgent>,
    ) -> Result<CustomAgent, ConfigError> {
        let mut env = Vec::with_capacity(input.env.len());
        for (name, value) in input.env {
            let stored = match value {
                EnvValueInput::Set(plain) => self.encrypt(&plain)?,
                EnvValueInput::Unchanged => existing
                    .and_then(|a| a.env.iter().find(|(n, _)| *n == name))
                    .map(|(_, cipher)| cipher.clone())
                    .ok_or_else(|| {
                        ConfigError::Validation(format!(
                            "environment variable {name} has no stored value to keep"
                        ))
                    })?,
            };
            env.push((name, stored));
        }
        validate_agent_fields(&id, &input.name, &input.command, &env)
            .map_err(ConfigError::Validation)?;
        Ok(CustomAgent {
            id,
            name: input.name,
            command: input.command,
            args: input.args,
            env,
        })
    }

    fn load_locked(&self) -> Result<AgentsFile, ConfigError> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(AgentsFile::default()),
            Err(source) => {
                return Err(ConfigError::Read {
                    path: self.path.clone(),
                    source,
                });
            }
        };
        let file: AgentsFile = serde_json::from_str(&text).map_err(|e| ConfigError::Invalid {
            path: self.path.clone(),
            reason: e.to_string(),
        })?;
        file.validate().map_err(|reason| ConfigError::Invalid {
            path: self.path.clone(),
            reason,
        })?;
        Ok(file)
    }

    fn save_locked(&self, file: &AgentsFile) -> Result<(), ConfigError> {
        file.validate().map_err(ConfigError::Validation)?;
        let bytes = serde_json::to_vec_pretty(file).map_err(|e| ConfigError::Write {
            path: self.path.clone(),
            source: std::io::Error::other(e),
        })?;
        crate::fsutil::write_atomic(&self.path, &bytes).map_err(|source| ConfigError::Write {
            path: self.path.clone(),
            source,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; 32] = [7u8; 32];

    fn store(dir: &Path) -> ConfigStore {
        ConfigStore::new(dir, KEY)
    }

    fn input(name: &str) -> CustomAgentInput {
        CustomAgentInput {
            id: None,
            name: name.into(),
            command: "my-agent".into(),
            args: vec!["--acp".into()],
            env: vec![
                ("API_KEY".into(), EnvValueInput::Set("sk-secret-123".into())),
                ("MODE".into(), EnvValueInput::Set("fast".into())),
            ],
        }
    }

    #[test]
    fn a_missing_file_is_the_default() {
        let dir = tempfile::tempdir().expect("dir");
        let file = store(dir.path()).load().expect("load");
        assert_eq!(file, AgentsFile::default());
        assert_eq!(file.selected, "kyomi");
        assert!(!store(dir.path()).path().exists(), "load must not create the file");
    }

    #[test]
    fn round_trip_keeps_agents_and_selection() {
        let dir = tempfile::tempdir().expect("dir");
        let s = store(dir.path());
        let id = s.add_custom(input("Mine")).expect("add");
        assert!(id.starts_with("c-"));
        s.set_selected(&id).expect("select");
        let reloaded = store(dir.path()).load().expect("reload");
        assert_eq!(reloaded.selected, id);
        assert_eq!(reloaded.custom_agents.len(), 1);
        let agent = &reloaded.custom_agents[0];
        assert_eq!(agent.name, "Mine");
        assert_eq!(agent.args, vec!["--acp".to_string()]);
        s.set_selected("opencode").expect("select preset");
        s.set_selected("kyomi").expect("select kyomi");
        assert_eq!(s.selected().expect("selected"), "kyomi");
    }

    #[test]
    fn env_values_are_encrypted_on_disk_and_decrypt_for_spawning() {
        let dir = tempfile::tempdir().expect("dir");
        let s = store(dir.path());
        let id = s.add_custom(input("Mine")).expect("add");
        let raw = std::fs::read_to_string(s.path()).expect("read file");
        assert!(!raw.contains("sk-secret-123"), "plaintext on disk: {raw}");
        assert!(!raw.contains("fast"), "plaintext on disk: {raw}");
        assert!(raw.contains("API_KEY"));
        let recipe = s.recipe(&id).expect("recipe");
        assert_eq!(
            recipe.env,
            vec![
                ("API_KEY".to_string(), "sk-secret-123".to_string()),
                ("MODE".to_string(), "fast".to_string()),
            ]
        );
        // A different key cannot read it.
        let other = ConfigStore::new(dir.path(), [9u8; 32]);
        assert!(matches!(other.recipe(&id), Err(ConfigError::Encryption(_))));
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_mode_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("dir");
        let s = store(dir.path());
        s.add_custom(input("Mine")).expect("add");
        let mode = std::fs::metadata(s.path()).expect("meta").permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        // The `acp/` directory is private to the user as well.
        let dir_mode = std::fs::metadata(s.path().parent().expect("parent"))
            .expect("dir meta")
            .permissions()
            .mode();
        assert_eq!(dir_mode & 0o777, 0o700);
        // Still 0600 after a second write replaces it.
        s.set_selected("opencode").expect("select");
        let mode = std::fs::metadata(s.path()).expect("meta").permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn the_view_has_names_but_no_values() {
        let dir = tempfile::tempdir().expect("dir");
        let s = store(dir.path());
        s.add_custom(input("Mine")).expect("add");
        let views = s.views().expect("views");
        assert_eq!(views[0].env_names, vec!["API_KEY".to_string(), "MODE".to_string()]);
        assert!(!format!("{views:?}").contains("sk-secret-123"));
    }

    #[test]
    fn saving_an_unchanged_masked_value_keeps_the_stored_one() {
        let dir = tempfile::tempdir().expect("dir");
        let s = store(dir.path());
        let id = s.add_custom(input("Mine")).expect("add");
        let before = s.load().expect("load").custom_agents[0].env.clone();
        s.update_custom(
            &id,
            CustomAgentInput {
                id: None,
                name: "Renamed".into(),
                command: "my-agent".into(),
                args: vec![],
                env: vec![
                    ("API_KEY".into(), EnvValueInput::Unchanged),
                    ("MODE".into(), EnvValueInput::Set("slow".into())),
                ],
            },
        )
        .expect("update");
        let after = s.load().expect("load").custom_agents[0].clone();
        assert_eq!(after.name, "Renamed");
        assert_eq!(after.env[0], before[0], "unchanged value kept as stored");
        assert_ne!(after.env[1], before[1]);
        let recipe = s.recipe(&id).expect("recipe");
        assert_eq!(recipe.env[0].1, "sk-secret-123");
        assert_eq!(recipe.env[1].1, "slow");
    }

    #[test]
    fn unchanged_with_nothing_stored_is_rejected() {
        let dir = tempfile::tempdir().expect("dir");
        let s = store(dir.path());
        let id = s.add_custom(input("Mine")).expect("add");
        let err = s
            .update_custom(
                &id,
                CustomAgentInput {
                    id: None,
                    env: vec![("OTHER".into(), EnvValueInput::Unchanged)],
                    ..input("Mine")
                },
            )
            .expect_err("nothing to keep");
        assert!(matches!(err, ConfigError::Validation(_)));
        let err = s
            .add_custom(CustomAgentInput {
                id: None,
                env: vec![("X".into(), EnvValueInput::Unchanged)],
                ..input("New")
            })
            .expect_err("new agent has nothing stored");
        assert!(matches!(err, ConfigError::Validation(_)));
    }

    #[test]
    fn removing_the_selected_agent_selects_kyomi_again() {
        let dir = tempfile::tempdir().expect("dir");
        let s = store(dir.path());
        let id = s.add_custom(input("Mine")).expect("add");
        s.set_selected(&id).expect("select");
        s.remove_custom(&id).expect("remove");
        let file = s.load().expect("load");
        assert_eq!(file.selected, "kyomi");
        assert!(file.custom_agents.is_empty());
        assert!(matches!(s.remove_custom(&id), Err(ConfigError::NoSuchAgent(_))));
    }

    #[test]
    fn invalid_input_is_rejected_and_nothing_is_written() {
        let dir = tempfile::tempdir().expect("dir");
        let s = store(dir.path());
        for bad in [
            CustomAgentInput { name: " ".into(), ..input("x") },
            CustomAgentInput { command: "".into(), ..input("x") },
            CustomAgentInput {
                id: None,
                env: vec![("BAD NAME".into(), EnvValueInput::Set("v".into()))],
                ..input("x")
            },
            CustomAgentInput {
                id: None,
                env: vec![("KYOMI_ACP_SPAWN".into(), EnvValueInput::Set("v".into()))],
                ..input("x")
            },
            CustomAgentInput {
                id: None,
                env: vec![
                    ("A".into(), EnvValueInput::Set("1".into())),
                    ("A".into(), EnvValueInput::Set("2".into())),
                ],
                ..input("x")
            },
        ] {
            assert!(matches!(s.add_custom(bad), Err(ConfigError::Validation(_))));
        }
        assert!(!s.path().exists());
        assert!(matches!(s.set_selected("nope"), Err(ConfigError::NoSuchAgent(_))));
    }

    #[test]
    fn a_file_that_does_not_parse_is_an_error_and_is_left_alone() {
        let dir = tempfile::tempdir().expect("dir");
        let s = store(dir.path());
        std::fs::create_dir_all(s.path().parent().expect("parent")).expect("mkdir");
        std::fs::write(s.path(), "{ this is not json").expect("write");
        let err = s.load().expect_err("invalid");
        assert!(
            matches!(&err, ConfigError::Invalid { path, .. } if path == s.path()),
            "{err:?}"
        );
        // Changing anything fails the same way and never overwrites the file.
        assert!(s.add_custom(input("Mine")).is_err());
        assert!(s.set_selected("opencode").is_err());
        assert_eq!(
            std::fs::read_to_string(s.path()).expect("read"),
            "{ this is not json"
        );
    }

    #[test]
    fn a_well_formed_file_with_bad_content_is_an_error() {
        let dir = tempfile::tempdir().expect("dir");
        let s = store(dir.path());
        std::fs::create_dir_all(s.path().parent().expect("parent")).expect("mkdir");
        for body in [
            r#"{"version":2,"selected":"kyomi","custom_agents":[]}"#,
            r#"{"version":1,"selected":"ghost","custom_agents":[]}"#,
            r#"{"version":1,"selected":"kyomi","custom_agents":[{"id":"opencode","name":"n","command":"c","args":[],"env":[]}]}"#,
        ] {
            std::fs::write(s.path(), body).expect("write");
            assert!(
                matches!(s.load(), Err(ConfigError::Invalid { .. })),
                "{body}"
            );
        }
    }

    #[test]
    fn presets_have_recipes_without_env() {
        let dir = tempfile::tempdir().expect("dir");
        let recipe = store(dir.path()).recipe("opencode").expect("recipe");
        assert_eq!(recipe.command, "opencode");
        assert_eq!(recipe.args, vec!["acp".to_string()]);
        assert!(recipe.env.is_empty());
        assert!(matches!(
            store(dir.path()).recipe("ghost"),
            Err(ConfigError::NoSuchAgent(_))
        ));
    }

    #[test]
    fn an_explicit_id_is_only_accepted_when_it_names_the_agent_being_edited() {
        let dir = tempfile::tempdir().expect("dir");
        let s = store(dir.path());
        let err = s
            .add_custom(CustomAgentInput {
                id: Some("c-given".into()),
                ..input("Mine")
            })
            .expect_err("adding cannot pick an id");
        assert!(matches!(err, ConfigError::Validation(_)));
        let id = s.add_custom(input("Mine")).expect("add");
        let err = s
            .update_custom(
                &id,
                CustomAgentInput {
                    id: Some("c-other".into()),
                    ..input("Mine")
                },
            )
            .expect_err("mismatched id is refused");
        assert!(matches!(err, ConfigError::Validation(_)));
        s.update_custom(
            &id,
            CustomAgentInput {
                id: Some(id.clone()),
                ..input("Renamed")
            },
        )
        .expect("matching id updates");
        assert_eq!(s.load().expect("load").custom_agents[0].name, "Renamed");
    }

    #[test]
    fn concurrent_changes_through_one_store_all_land() {
        let dir = tempfile::tempdir().expect("dir");
        let s = std::sync::Arc::new(store(dir.path()));
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let s = s.clone();
                std::thread::spawn(move || s.add_custom(input(&format!("A{i}"))).expect("add"))
            })
            .collect();
        for h in handles {
            h.join().expect("join");
        }
        assert_eq!(s.load().expect("load").custom_agents.len(), 8);
    }

    #[test]
    fn the_file_lock_serializes_changes_across_two_stores_sharing_data_dir() {
        use std::sync::mpsc;
        use std::time::Duration;

        let dir = tempfile::tempdir().expect("dir");
        let s1 = store(dir.path());
        let held = s1.lock_file().expect("hold the cross-process lock");
        let (tx, rx) = mpsc::channel();
        let data_dir = dir.path().to_path_buf();
        let writer = std::thread::spawn(move || {
            let result = store(&data_dir).set_selected("opencode");
            tx.send(result).expect("send result");
        });
        assert!(
            matches!(rx.recv_timeout(Duration::from_millis(200)), Err(mpsc::RecvTimeoutError::Timeout)),
            "a second store must wait for the exclusive lock"
        );
        drop(held);
        rx.recv_timeout(Duration::from_secs(5))
            .expect("the waiting writer completes once the lock is released")
            .expect("set selected");
        writer.join().expect("join");
        assert_eq!(s1.selected().expect("selected"), "opencode");
    }

    #[test]
    fn separate_stores_adding_agents_concurrently_keep_every_agent() {
        use std::sync::Barrier;

        let dir = tempfile::tempdir().expect("dir");
        let barrier = std::sync::Arc::new(Barrier::new(6));
        let handles: Vec<_> = (0..6)
            .map(|i| {
                let barrier = barrier.clone();
                let data_dir = dir.path().to_path_buf();
                std::thread::spawn(move || {
                    barrier.wait();
                    store(&data_dir).add_custom(input(&format!("B{i}"))).expect("add")
                })
            })
            .collect();
        for h in handles {
            h.join().expect("join");
        }
        assert_eq!(store(dir.path()).load().expect("load").custom_agents.len(), 6);
    }
}
