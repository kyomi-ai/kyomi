// SPDX-License-Identifier: AGPL-3.0-or-later

//! Starting and stopping one agent process and everything it starts (design §3.4, §4.6).
//!
//! One abstraction on every platform: a std `Command` and a std `Child`.
//!
//! - **All spawns go through one `acp-spawner` thread** that lives as long as the
//!   [`AgentSpawner`]. Linux `PR_SET_PDEATHSIG` fires when the *thread* that forked the
//!   child exits, and tokio's blocking-pool threads exit when idle.
//! - **A per-child waiter thread owns the `Child`.** On Unix it waits with
//!   `waitid(WEXITED | WNOWAIT)` and so leaves the leader an unreaped zombie: its pid,
//!   and therefore its process group id, cannot be reused, so a later `killpg` can only
//!   reach our own group. It reaps only when the controller task tells it to, after the
//!   final group kill. On Windows it uses `Child::wait`.
//! - **Whole-tree ownership.** Unix: the agent leads its own process group
//!   (`process_group(0)`), and on Linux also gets `PDEATHSIG`. Windows: the agent is
//!   assigned to a Job Object with `KILL_ON_JOB_CLOSE` before it runs any code.
//! - The agent gets `env_clear()` and then exactly the base environment, its own
//!   variables and the spawn marker. Nothing is inherited from Kyomi's process.
//! - The agent's environment is never logged, and no type here prints it.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex as StdMutex, mpsc as std_mpsc};
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::sync::{mpsc, oneshot, watch};

use crate::SPAWN_MARKER_VAR;
use crate::env::AgentBaseEnv;

#[cfg(unix)]
mod sys_unix;
#[cfg(windows)]
mod sys_windows;
#[cfg(unix)]
use sys_unix as sys;
#[cfg(windows)]
use sys_windows as sys;

/// Size of the stderr ring buffer: the last bytes the agent wrote to stderr.
pub const STDERR_TAIL_BYTES: usize = 64 * 1024;

/// Directory under the user's cache dir that holds per-chat work directories.
const APP_CACHE_DIR: &str = "ai.kyomi.desktop";

#[derive(Debug, thiserror::Error)]
pub enum ProcessError {
    #[error("the session id {0:?} cannot be used as a directory name")]
    BadSessionId(String),
    #[error("this machine has no cache directory")]
    NoCacheDir,
    #[error("could not create the work directory {}: {source}", path.display())]
    WorkDir {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("could not start {command}: {source}")]
    Spawn {
        command: String,
        source: std::io::Error,
    },
    #[error("the process spawner has stopped")]
    SpawnerGone,
    #[cfg(unix)]
    #[error("could not record the spawn: {0}")]
    Ledger(#[from] crate::reaper::ReaperError),
}

/// How a process ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExitInfo {
    /// The exit code, if it exited normally.
    pub code: Option<i32>,
    /// The signal that ended it (Unix), if it was signalled.
    pub signal: Option<i32>,
}

impl std::fmt::Display for ExitInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (self.code, self.signal) {
            (Some(code), _) => write!(f, "exit code {code}"),
            (None, Some(signal)) => write!(f, "signal {signal}"),
            (None, None) => write!(f, "an unknown status"),
        }
    }
}

/// The directory per-chat work directories live in: `<cache dir>/ai.kyomi.desktop/acp-work`.
///
/// Deliberately not under `DATA_DIR`, which holds the database and the generated
/// secrets: agents treat their working directory as a project root and explore it.
pub fn default_work_root() -> Result<PathBuf, ProcessError> {
    Ok(dirs::cache_dir()
        .ok_or(ProcessError::NoCacheDir)?
        .join(APP_CACHE_DIR)
        .join("acp-work"))
}

/// What to start.
pub struct SpawnRequest<'a> {
    /// The Kyomi chat the process belongs to; names its work directory.
    pub session_id: &'a str,
    /// The resolved absolute command ([`crate::discovery`]).
    pub command: &'a Path,
    pub args: &'a [String],
    pub base_env: &'a AgentBaseEnv,
    /// The agent's own configured variables; they override the base environment.
    pub agent_env: &'a [(String, String)],
}

struct SpawnJob {
    command: Command,
    reply: oneshot::Sender<std::io::Result<sys::Spawned>>,
}

/// Starts agent processes, all from one long-lived thread.
pub struct AgentSpawner {
    jobs: std_mpsc::Sender<SpawnJob>,
    work_root: PathBuf,
    #[cfg(unix)]
    ledger: crate::reaper::RunningRegistry,
}

impl AgentSpawner {
    /// Starts the spawner thread. `work_root` is [`default_work_root`] in the app.
    /// `data_dir` is `DATA_DIR`; on Unix the spawn records live under it.
    pub fn start(work_root: PathBuf, data_dir: &Path) -> Result<Self, ProcessError> {
        let (jobs, rx) = std_mpsc::channel::<SpawnJob>();
        std::thread::Builder::new()
            .name("acp-spawner".into())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    let mut command = job.command;
                    // The receiver is gone only if the caller was cancelled: nobody
                    // can stop this process later, so stop it now.
                    if let Err(Ok(spawned)) = job.reply.send(sys::spawn(&mut command)) {
                        sys::discard(spawned);
                    }
                }
            })
            .map_err(|source| ProcessError::Spawn {
                command: "acp-spawner".into(),
                source,
            })?;
        #[cfg(windows)]
        let _ = data_dir;
        Ok(Self {
            jobs,
            work_root,
            #[cfg(unix)]
            ledger: crate::reaper::RunningRegistry::new(data_dir)?,
        })
    }

    /// Kills what a crashed Kyomi left behind. Run once at host start, before any spawn.
    #[cfg(unix)]
    pub fn reap_orphans(&self) -> Result<crate::reaper::ReapReport, crate::reaper::ReaperError> {
        self.ledger.reap_orphans()
    }

    /// The work directory for a chat.
    pub fn work_dir(&self, session_id: &str) -> Result<PathBuf, ProcessError> {
        let valid = !session_id.is_empty()
            && session_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        if !valid {
            return Err(ProcessError::BadSessionId(session_id.to_string()));
        }
        Ok(self.work_root.join(session_id))
    }

    /// Starts an agent. Must be called inside a tokio runtime.
    pub async fn spawn(&self, request: SpawnRequest<'_>) -> Result<AgentProcess, ProcessError> {
        let work_dir = self.work_dir(request.session_id)?;
        create_work_dir(&work_dir).await?;

        // The record exists, fsynced, before any process it covers.
        let spawn_id = self.begin_spawn().await?;
        let mut command = Command::new(request.command);
        command
            .args(request.args)
            .current_dir(&work_dir)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (name, value) in request.base_env.iter() {
            command.env(name, value);
        }
        for (name, value) in request.agent_env {
            command.env(name, value);
        }
        command.env(SPAWN_MARKER_VAR, &spawn_id);

        match self.spawn_on_thread(command).await {
            Ok(spawned) => Ok(AgentProcess::new(
                spawned,
                spawn_id,
                work_dir,
                self.end_spawn_hook(),
            )),
            Err(error) => {
                self.cancel_spawn(&spawn_id).await;
                Err(match error {
                    SpawnFailure::Gone => ProcessError::SpawnerGone,
                    SpawnFailure::Io(source) => ProcessError::Spawn {
                        command: request.command.display().to_string(),
                        source,
                    },
                })
            }
        }
    }

    async fn spawn_on_thread(&self, command: Command) -> Result<sys::Spawned, SpawnFailure> {
        let (reply, answer) = oneshot::channel();
        self.jobs
            .send(SpawnJob { command, reply })
            .map_err(|_| SpawnFailure::Gone)?;
        answer
            .await
            .map_err(|_| SpawnFailure::Gone)?
            .map_err(SpawnFailure::Io)
    }

    #[cfg(unix)]
    async fn begin_spawn(&self) -> Result<String, ProcessError> {
        let ledger = self.ledger.clone();
        let record = tokio::task::spawn_blocking(move || ledger.record_spawn())
            .await
            .map_err(|_| ProcessError::SpawnerGone)??;
        Ok(record.spawn_id)
    }

    #[cfg(windows)]
    async fn begin_spawn(&self) -> Result<String, ProcessError> {
        Ok(uuid::Uuid::new_v4().to_string())
    }

    #[cfg(unix)]
    async fn cancel_spawn(&self, spawn_id: &str) {
        let (ledger, id) = (self.ledger.clone(), spawn_id.to_string());
        let removed = tokio::task::spawn_blocking(move || ledger.remove(&id)).await;
        if !matches!(removed, Ok(Ok(()))) {
            tracing::warn!("could not remove the record of a spawn that failed");
        }
    }

    #[cfg(windows)]
    async fn cancel_spawn(&self, _spawn_id: &str) {}

    fn end_spawn_hook(&self) -> EndSpawn {
        #[cfg(unix)]
        {
            EndSpawn(Some(self.ledger.clone()))
        }
        #[cfg(windows)]
        {
            EndSpawn(())
        }
    }
}

enum SpawnFailure {
    Gone,
    Io(std::io::Error),
}

/// Removes a process's spawn record once it is reaped (Unix).
struct EndSpawn(#[cfg(unix)] Option<crate::reaper::RunningRegistry>, #[cfg(windows)] ());

impl EndSpawn {
    async fn run(self, spawn_id: &str) {
        #[cfg(unix)]
        if let Some(ledger) = self.0 {
            let id = spawn_id.to_string();
            let removed = tokio::task::spawn_blocking(move || ledger.remove(&id)).await;
            if !matches!(removed, Ok(Ok(()))) {
                tracing::warn!("could not remove an agent's spawn record");
            }
        }
        #[cfg(windows)]
        let _ = (self, spawn_id);
    }
}

async fn create_work_dir(path: &Path) -> Result<(), ProcessError> {
    let owned = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&owned)
    })
    .await
    .map_err(|e| ProcessError::WorkDir {
        path: path.to_path_buf(),
        source: std::io::Error::other(e),
    })?
    .map_err(|source| ProcessError::WorkDir {
        path: path.to_path_buf(),
        source,
    })
}

/// The last [`STDERR_TAIL_BYTES`] bytes of an agent's stderr.
#[derive(Debug, Default)]
struct StderrRing {
    bytes: VecDeque<u8>,
}

impl StderrRing {
    fn push(&mut self, chunk: &[u8]) {
        self.bytes.extend(chunk.iter().copied());
        let excess = self.bytes.len().saturating_sub(STDERR_TAIL_BYTES);
        self.bytes.drain(..excess);
    }

    fn contents(&self) -> Vec<u8> {
        self.bytes.iter().copied().collect()
    }
}

enum Control {
    Stop { grace: Duration },
}

/// One running agent process and its tree.
pub struct AgentProcess {
    pid: u32,
    spawn_id: String,
    work_dir: PathBuf,
    stdin: Option<tokio::process::ChildStdin>,
    stdout: Option<tokio::process::ChildStdout>,
    stderr_tail: Arc<StdMutex<StderrRing>>,
    exit: watch::Receiver<Option<ExitInfo>>,
    finished: watch::Receiver<bool>,
    control: mpsc::UnboundedSender<Control>,
}

impl std::fmt::Debug for AgentProcess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentProcess")
            .field("pid", &self.pid)
            .field("work_dir", &self.work_dir)
            .finish_non_exhaustive()
    }
}

impl AgentProcess {
    fn new(mut spawned: sys::Spawned, spawn_id: String, work_dir: PathBuf, end: EndSpawn) -> Self {
        let pid = spawned.child.id();
        let stdin = spawned.child.stdin.take().and_then(|s| {
            tokio::process::ChildStdin::from_std(s).ok()
        });
        let stdout = spawned.child.stdout.take().and_then(|s| {
            tokio::process::ChildStdout::from_std(s).ok()
        });
        let stderr = spawned.child.stderr.take().and_then(|s| {
            tokio::process::ChildStderr::from_std(s).ok()
        });

        let stderr_tail = Arc::new(StdMutex::new(StderrRing::default()));
        let stderr_task = stderr.map(|mut stderr| {
            let ring = stderr_tail.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 8192];
                loop {
                    match stderr.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let mut ring = ring.lock().unwrap_or_else(|p| p.into_inner());
                            ring.push(&buf[..n]);
                        }
                    }
                }
            })
        });

        let (exit_tx, exit) = watch::channel(None);
        let (reap_tx, reap_rx) = std_mpsc::channel::<()>();
        let (reaped_tx, reaped_rx) = oneshot::channel::<()>();
        let tree = Arc::new(spawned.tree);
        let waiter_tree = tree.clone();
        let child = spawned.child;
        std::thread::Builder::new()
            .name(format!("acp-waiter-{pid}"))
            .spawn(move || sys::wait_and_reap(child, &waiter_tree, exit_tx, reap_rx, reaped_tx))
            .map_err(|e| tracing::error!("could not start the waiter thread: {e}"))
            .ok();

        let (control, control_rx) = mpsc::unbounded_channel();
        let (finished_tx, finished) = watch::channel(false);
        let controller = Controller {
            tree,
            exit: exit.clone(),
            control_rx,
            reap_tx,
            reaped_rx,
            stderr_task,
            finished_tx,
        };
        let id = spawn_id.clone();
        tokio::spawn(async move {
            controller.run().await;
            end.run(&id).await;
        });

        Self {
            pid,
            spawn_id,
            work_dir,
            stdin,
            stdout,
            stderr_tail,
            exit,
            finished,
            control,
        }
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// The id carried in the process's `KYOMI_ACP_SPAWN` variable.
    pub fn spawn_id(&self) -> &str {
        &self.spawn_id
    }

    pub fn work_dir(&self) -> &Path {
        &self.work_dir
    }

    /// Hands over the pipes the ACP transport runs on. Returns `None` after the first
    /// call. The caller must drop them before or when it calls [`stop`](Self::stop):
    /// closing stdin is the first step of stopping an agent.
    pub fn take_stdio(
        &mut self,
    ) -> Option<(tokio::process::ChildStdin, tokio::process::ChildStdout)> {
        Some((self.stdin.take()?, self.stdout.take()?))
    }

    /// The last [`STDERR_TAIL_BYTES`] bytes of stderr, for crash messages.
    pub fn stderr_tail(&self) -> String {
        let bytes = self
            .stderr_tail
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contents();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// How the process ended, once it has.
    pub fn exit_info(&self) -> Option<ExitInfo> {
        *self.exit.borrow()
    }

    /// Resolves when the process (the group leader) has exited.
    pub async fn exited(&self) -> ExitInfo {
        let mut exit = self.exit.clone();
        loop {
            if let Some(info) = *exit.borrow_and_update() {
                return info;
            }
            if exit.changed().await.is_err() {
                // The waiter ended without reporting; nothing more will come.
                return ExitInfo {
                    code: None,
                    signal: None,
                };
            }
        }
    }

    /// Resolves when the whole tree is gone and the leader is reaped.
    pub async fn finished(&self) {
        let mut finished = self.finished.clone();
        while !*finished.borrow_and_update() {
            if finished.changed().await.is_err() {
                return;
            }
        }
    }

    /// Stops the agent and everything it started: closes the stdin it still holds,
    /// asks the tree to terminate (Unix: SIGTERM to the group), waits up to `grace`,
    /// then kills it, reaps it and removes its spawn record. Idempotent.
    pub async fn stop(&mut self, grace: Duration) {
        self.stdin = None;
        let _ = self.control.send(Control::Stop { grace });
        self.finished().await;
    }
}

impl Drop for AgentProcess {
    fn drop(&mut self) {
        // A dropped handle must not leave a tree behind.
        let _ = self.control.send(Control::Stop {
            grace: Duration::ZERO,
        });
    }
}

struct Controller {
    tree: Arc<sys::Tree>,
    exit: watch::Receiver<Option<ExitInfo>>,
    control_rx: mpsc::UnboundedReceiver<Control>,
    reap_tx: std_mpsc::Sender<()>,
    reaped_rx: oneshot::Receiver<()>,
    stderr_task: Option<tokio::task::JoinHandle<()>>,
    finished_tx: watch::Sender<bool>,
}

impl Controller {
    async fn run(mut self) {
        let mut exit = self.exit.clone();
        tokio::select! {
            _ = wait_for_exit(&mut exit) => {}
            Some(Control::Stop { grace }) = self.control_rx.recv() => {
                if sys::GRACEFUL && !grace.is_zero() {
                    self.tree.terminate();
                    let _ = tokio::time::timeout(grace, wait_for_exit(&mut exit)).await;
                }
                if !exit_seen(&exit) {
                    self.tree.kill();
                    wait_for_exit(&mut exit).await;
                }
            }
        }
        // The leader is gone, but is not yet reaped (Unix), so its group id is still
        // ours: kill whatever it left running, then let the waiter reap it.
        self.tree.kill();
        let _ = self.reap_tx.send(());
        let _ = self.reaped_rx.await;
        if let Some(task) = self.stderr_task.take() {
            let _ = task.await;
        }
        self.finished_tx.send_replace(true);
    }
}

fn exit_seen(exit: &watch::Receiver<Option<ExitInfo>>) -> bool {
    exit.borrow().is_some()
}

async fn wait_for_exit(exit: &mut watch::Receiver<Option<ExitInfo>>) {
    loop {
        if exit.borrow_and_update().is_some() {
            return;
        }
        if exit.changed().await.is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stderr_ring_keeps_only_the_last_bytes() {
        let mut ring = StderrRing::default();
        ring.push(&vec![b'a'; STDERR_TAIL_BYTES]);
        ring.push(b"tail");
        let contents = ring.contents();
        assert_eq!(contents.len(), STDERR_TAIL_BYTES);
        assert!(contents.ends_with(b"tail"));
        assert_eq!(contents[0], b'a');
    }

    #[test]
    fn work_dir_names_must_be_plain() {
        let dir = tempfile::tempdir().expect("dir");
        let spawner = AgentSpawner::start(dir.path().join("work"), dir.path()).expect("start");
        assert_eq!(
            spawner.work_dir("0b9f-AB_1").expect("ok"),
            dir.path().join("work").join("0b9f-AB_1")
        );
        for bad in ["", "..", "a/b", "a\\b", "x y", "é"] {
            assert!(
                matches!(spawner.work_dir(bad), Err(ProcessError::BadSessionId(_))),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn exit_info_displays_the_cause() {
        let code = ExitInfo { code: Some(3), signal: None };
        let signal = ExitInfo { code: None, signal: Some(9) };
        assert_eq!(code.to_string(), "exit code 3");
        assert_eq!(signal.to_string(), "signal 9");
    }

    #[test]
    fn the_default_work_root_is_under_the_cache_dir() {
        let root = default_work_root().expect("work root");
        let cache = dirs::cache_dir().expect("cache dir");
        assert!(root.starts_with(&cache), "{root:?} not under {cache:?}");
        assert!(root.ends_with("ai.kyomi.desktop/acp-work"));
    }
}

