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
    #[error("could not remove the work directory {}: {source}", path.display())]
    RemoveWorkDir {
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
    #[error("{0}")]
    Wait(String),
    #[error("the thread that waits for the agent ended without reporting")]
    WaiterGone,
    #[error("could not use the agent's standard streams: {0}")]
    Pipes(String),
    #[cfg(unix)]
    #[error("could not record the spawn: {0}")]
    Ledger(#[from] crate::reaper::ReaperError),
}

/// How a process ended, or why that could not be found out.
type ExitReport = Result<ExitInfo, String>;

/// How long [`AgentProcess::stop`] gives a process to end after the graceful signal
/// before killing it (design §4.6). The callers' default.
pub const STOP_GRACE: Duration = Duration::from_secs(2);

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
    spawn_id: String,
    reply: oneshot::Sender<std::io::Result<sys::Spawned>>,
}

/// The record of running spawns (Unix; Windows needs none because the Job Object
/// kills the tree). Written before a spawn, removed when the process is reaped.
#[derive(Clone)]
struct Ledger {
    #[cfg(unix)]
    registry: crate::reaper::RunningRegistry,
}

impl Ledger {
    fn new(data_dir: &Path) -> Result<Self, ProcessError> {
        #[cfg(windows)]
        let _ = data_dir;
        Ok(Self {
            #[cfg(unix)]
            registry: crate::reaper::RunningRegistry::new(data_dir)?,
        })
    }

    /// Records a spawn that is about to happen and returns its id, the value of the
    /// marker variable.
    #[cfg(unix)]
    fn record_spawn(&self) -> Result<String, ProcessError> {
        Ok(self.registry.record_spawn()?.spawn_id)
    }

    #[cfg(windows)]
    fn record_spawn(&self) -> Result<String, ProcessError> {
        Ok(uuid::Uuid::new_v4().to_string())
    }

    fn remove(&self, spawn_id: &str) {
        #[cfg(unix)]
        if self.registry.remove(spawn_id).is_err() {
            tracing::warn!("could not remove an agent's spawn record");
        }
        #[cfg(windows)]
        let _ = spawn_id;
    }
}

/// A recorded spawn that has not yet become a running [`AgentProcess`]. If the spawn
/// fails, or the caller's future is dropped midway, the record is removed.
struct PendingSpawn {
    ledger: Ledger,
    spawn_id: String,
    armed: bool,
}

impl Drop for PendingSpawn {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let (ledger, id) = (self.ledger.clone(), self.spawn_id.clone());
        // Removing a record takes a file lock and an fsync: keep it off the runtime's
        // worker threads when there is a runtime.
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn_blocking(move || ledger.remove(&id));
            }
            Err(_) => ledger.remove(&id),
        }
    }
}

/// Starts agent processes, all from one long-lived thread.
pub struct AgentSpawner {
    jobs: std_mpsc::Sender<SpawnJob>,
    work_root: PathBuf,
    ledger: Ledger,
}

impl AgentSpawner {
    /// Starts the spawner thread. `work_root` is [`default_work_root`] in the app.
    /// `data_dir` is `DATA_DIR`; on Unix the spawn records live under it.
    pub fn start(work_root: PathBuf, data_dir: &Path) -> Result<Self, ProcessError> {
        let ledger = Ledger::new(data_dir)?;
        let (jobs, rx) = std_mpsc::channel::<SpawnJob>();
        std::thread::Builder::new()
            .name("acp-spawner".into())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    let mut command = job.command;
                    // The receiver is gone only if the caller was cancelled: nobody
                    // can stop this process later, so stop it now.
                    if let Err(Ok(spawned)) = job.reply.send(sys::spawn(&mut command, &job.spawn_id)) {
                        sys::discard(spawned);
                    }
                }
            })
            .map_err(|source| ProcessError::Spawn {
                command: "acp-spawner".into(),
                source,
            })?;
        Ok(Self {
            jobs,
            work_root,
            ledger,
        })
    }

    /// Kills what a crashed Kyomi left behind. Run once at host start, before any spawn.
    #[cfg(unix)]
    pub fn reap_orphans(&self) -> Result<crate::reaper::ReapReport, crate::reaper::ReaperError> {
        self.ledger.registry.reap_orphans()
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

    /// Remove a chat's work directory once its process has stopped and the chat
    /// has been deleted (design §3.4, §4.7). A directory that is already gone is
    /// not an error.
    pub async fn remove_work_dir(&self, session_id: &str) -> Result<(), ProcessError> {
        let path = self.work_dir(session_id)?;
        let target = path.clone();
        let error_path = path.clone();
        tokio::task::spawn_blocking(move || match std::fs::remove_dir_all(&target) {
            Ok(()) => Ok(()),
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(source) => Err(ProcessError::RemoveWorkDir { path, source }),
        })
        .await
        .map_err(move |error| ProcessError::RemoveWorkDir {
            path: error_path,
            source: std::io::Error::other(error),
        })?
    }

    /// Starts an agent. Must be called inside a tokio runtime.
    pub async fn spawn(&self, request: SpawnRequest<'_>) -> Result<AgentProcess, ProcessError> {
        let work_dir = self.work_dir(request.session_id)?;
        create_work_dir(&work_dir).await?;

        // The record exists, fsynced, before any process it covers.
        // The guard is made on the blocking thread, so a caller that is cancelled
        // while the record is being written still has it removed: the finished task's
        // result, guard included, is dropped with the abandoned join handle.
        let ledger = self.ledger.clone();
        let mut pending = tokio::task::spawn_blocking(move || {
            let spawn_id = ledger.record_spawn()?;
            Ok::<_, ProcessError>(PendingSpawn {
                ledger,
                spawn_id,
                armed: true,
            })
        })
        .await
        .map_err(|_| ProcessError::SpawnerGone)??;
        let spawn_id = pending.spawn_id.clone();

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

        let spawned = self
            .spawn_on_thread(command, spawn_id.clone())
            .await
            .map_err(|failure| match failure {
                SpawnFailure::Gone => ProcessError::SpawnerGone,
                SpawnFailure::Io(source) => ProcessError::Spawn {
                    command: request.command.display().to_string(),
                    source,
                },
            })?;
        let process = AgentProcess::new(spawned, spawn_id, work_dir, self.ledger.clone())?;
        // From here the process's own controller removes the record.
        pending.armed = false;
        Ok(process)
    }

    async fn spawn_on_thread(
        &self,
        command: Command,
        spawn_id: String,
    ) -> Result<sys::Spawned, SpawnFailure> {
        let (reply, answer) = oneshot::channel();
        self.jobs
            .send(SpawnJob {
                command,
                spawn_id,
                reply,
            })
            .map_err(|_| SpawnFailure::Gone)?;
        answer
            .await
            .map_err(|_| SpawnFailure::Gone)?
            .map_err(SpawnFailure::Io)
    }
}

enum SpawnFailure {
    Gone,
    Io(std::io::Error),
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
    stdin: StdMutex<Option<tokio::process::ChildStdin>>,
    stdout: Option<tokio::process::ChildStdout>,
    watch: ProcessWatch,
    control: mpsc::UnboundedSender<Control>,
}

/// A cloneable, read-only view of a running process: how and when it ended and what it
/// wrote to stderr. The ACP connection holds one so that it can report a crash with the
/// agent's last words after the owner's [`AgentProcess`] has moved on.
#[derive(Clone)]
pub struct ProcessWatch {
    stderr_tail: Arc<StdMutex<StderrRing>>,
    exit: watch::Receiver<Option<ExitReport>>,
    finished: watch::Receiver<bool>,
}

impl ProcessWatch {
    /// The last [`STDERR_TAIL_BYTES`] bytes of stderr, for crash messages.
    pub fn stderr_tail(&self) -> String {
        let bytes = self
            .stderr_tail
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contents();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// How the process ended, once it has. An error if waiting for it failed.
    pub fn exit_info(&self) -> Option<Result<ExitInfo, ProcessError>> {
        self.exit.borrow().clone().map(|r| r.map_err(ProcessError::Wait))
    }

    /// Resolves when the process (the group leader) has exited.
    pub async fn exited(&self) -> Result<ExitInfo, ProcessError> {
        let mut exit = self.exit.clone();
        loop {
            if let Some(report) = exit.borrow_and_update().clone() {
                return report.map_err(ProcessError::Wait);
            }
            if exit.changed().await.is_err() {
                return Err(ProcessError::WaiterGone);
            }
        }
    }

    /// Resolves when the whole tree is gone, the leader is reaped and the last stderr
    /// output is collected.
    pub async fn finished(&self) {
        let mut finished = self.finished.clone();
        while !*finished.borrow_and_update() {
            if finished.changed().await.is_err() {
                return;
            }
        }
    }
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
    /// Takes over a freshly spawned process. On failure the process is stopped.
    fn new(
        mut spawned: sys::Spawned,
        spawn_id: String,
        work_dir: PathBuf,
        ledger: Ledger,
    ) -> Result<Self, ProcessError> {
        let pid = spawned.child.id();
        let pipes = (
            spawned.child.stdin.take(),
            spawned.child.stdout.take(),
            spawned.child.stderr.take(),
        );
        let (Some(stdin), Some(stdout), Some(stderr)) = pipes else {
            sys::discard(spawned);
            return Err(ProcessError::Pipes("a standard stream was not piped".into()));
        };
        let converted = tokio::process::ChildStdin::from_std(stdin).and_then(|stdin| {
            Ok((
                stdin,
                tokio::process::ChildStdout::from_std(stdout)?,
                tokio::process::ChildStderr::from_std(stderr)?,
            ))
        });
        let (stdin, stdout, mut stderr) = match converted {
            Ok(streams) => streams,
            Err(source) => {
                sys::discard(spawned);
                return Err(ProcessError::Pipes(source.to_string()));
            }
        };

        // The waiter thread starts first and receives the child afterwards, so that
        // a failure to start it leaves the child in our hands to be stopped.
        let (exit_tx, exit) = watch::channel(None);
        let (reap_tx, reap_rx) = std_mpsc::channel::<()>();
        let (reaped_tx, reaped_rx) = oneshot::channel::<()>();
        let (child_tx, child_rx) = std_mpsc::channel::<std::process::Child>();
        let waiter_tree = spawned.tree.clone();
        let waiter = std::thread::Builder::new()
            .name(format!("acp-waiter-{pid}"))
            .spawn(move || {
                if let Ok(child) = child_rx.recv() {
                    sys::wait_and_reap(child, &waiter_tree, exit_tx, reap_rx, reaped_tx);
                }
            });
        if let Err(source) = waiter {
            sys::discard(spawned);
            return Err(ProcessError::Spawn {
                command: "acp-waiter".into(),
                source,
            });
        }
        let tree = spawned.tree.clone();
        // The waiter is waiting for exactly this; it cannot have gone.
        if let Err(mut unsent) = child_tx.send(spawned.child) {
            tree.kill();
            let _ = unsent.0.wait();
            return Err(ProcessError::SpawnerGone);
        }

        let stderr_tail = Arc::new(StdMutex::new(StderrRing::default()));
        let stderr_task = {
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
        };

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
            final_kill_done: false,
            ledger,
            spawn_id: spawn_id.clone(),
            record_removed: false,
        };
        tokio::spawn(controller.run());

        Ok(Self {
            pid,
            spawn_id,
            work_dir,
            stdin: StdMutex::new(Some(stdin)),
            stdout: Some(stdout),
            watch: ProcessWatch {
                stderr_tail,
                exit,
                finished,
            },
            control,
        })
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
    /// call. The caller drops them when it is done; [`stop`](Self::stop) closes stdin
    /// itself if it was never taken.
    pub fn take_stdio(
        &mut self,
    ) -> Option<(tokio::process::ChildStdin, tokio::process::ChildStdout)> {
        let stdin = self.stdin.get_mut().unwrap_or_else(|p| p.into_inner());
        Some((stdin.take()?, self.stdout.take()?))
    }

    /// A cloneable view of this process that outlives the borrow of `self`.
    pub fn watch(&self) -> ProcessWatch {
        self.watch.clone()
    }

    /// The last [`STDERR_TAIL_BYTES`] bytes of stderr, for crash messages.
    pub fn stderr_tail(&self) -> String {
        self.watch.stderr_tail()
    }

    /// How the process ended, once it has. An error if waiting for it failed.
    pub fn exit_info(&self) -> Option<Result<ExitInfo, ProcessError>> {
        self.watch.exit_info()
    }

    /// Resolves when the process (the group leader) has exited.
    pub async fn exited(&self) -> Result<ExitInfo, ProcessError> {
        self.watch.exited().await
    }

    /// Resolves when the whole tree is gone and the leader is reaped.
    pub async fn finished(&self) {
        self.watch.finished().await;
    }

    /// Stops the agent and everything it started: closes the stdin it still holds,
    /// asks the tree to terminate (Unix: SIGTERM to the group), waits up to `grace`,
    /// then kills it, reaps it and removes its spawn record. Idempotent. Callers
    /// without a reason to differ pass [`STOP_GRACE`].
    pub async fn stop(&self, grace: Duration) {
        self.stdin.lock().unwrap_or_else(|p| p.into_inner()).take();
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

/// How long, after the leader is reaped, the stderr reader may keep draining. A
/// descendant that left the process group can hold stderr open forever; stopping must
/// not wait for it.
const STDERR_DRAIN: Duration = Duration::from_millis(500);

struct Controller {
    tree: Arc<sys::Tree>,
    exit: watch::Receiver<Option<ExitReport>>,
    control_rx: mpsc::UnboundedReceiver<Control>,
    reap_tx: std_mpsc::Sender<()>,
    reaped_rx: oneshot::Receiver<()>,
    stderr_task: tokio::task::JoinHandle<()>,
    finished_tx: watch::Sender<bool>,
    /// Set once the final group kill is done and the waiter may reap.
    final_kill_done: bool,
    ledger: Ledger,
    spawn_id: String,
    record_removed: bool,
}

impl Drop for Controller {
    fn drop(&mut self) {
        // The task was cancelled (runtime shutdown) before the final kill: the leader
        // is not reaped yet, so the group is still ours. Killing it also lets the
        // waiter thread finish; with this sender dropped it kills and reaps by itself.
        if !self.final_kill_done {
            self.tree.kill_until_clear();
        }
        self.stderr_task.abort();
        if !self.record_removed {
            // Cancelled before the normal removal; the process is being killed.
            self.ledger.remove(&self.spawn_id);
        }
    }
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
        // ours: kill whatever it left running, then let the waiter reap it. A process
        // caught in the middle of a fork can survive one kill, so repeat until nothing
        // but the leader is left.
        for _ in 0..sys::KILL_ATTEMPTS {
            self.tree.kill();
            if self.tree.only_leader_left() {
                // The scan is a snapshot: one last kill covers a child created just
                // after it.
                self.tree.kill();
                break;
            }
            tokio::time::sleep(sys::KILL_SETTLE).await;
        }
        self.final_kill_done = true;
        let _ = self.reap_tx.send(());
        let _ = (&mut self.reaped_rx).await;
        // Let the reader collect the last output, but never wait on a straggler.
        if tokio::time::timeout(STDERR_DRAIN, &mut self.stderr_task).await.is_err() {
            self.stderr_task.abort();
        }
        self.finished_tx.send_replace(true);
        // The leader is reaped and the group is dead: the record has done its job. If
        // this task is cancelled before the removal ran, `Drop` removes it.
        let (ledger, id) = (self.ledger.clone(), self.spawn_id.clone());
        let _ = tokio::task::spawn_blocking(move || ledger.remove(&id)).await;
        self.record_removed = true;
    }
}

fn exit_seen(exit: &watch::Receiver<Option<ExitReport>>) -> bool {
    exit.borrow().is_some()
}

async fn wait_for_exit(exit: &mut watch::Receiver<Option<ExitReport>>) {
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

    #[cfg(unix)]
    #[test]
    fn a_pending_spawn_that_is_dropped_removes_its_record() {
        let dir = tempfile::tempdir().expect("dir");
        let ledger = Ledger::new(dir.path()).expect("ledger");
        let id = ledger.record_spawn().expect("record");
        let running = dir.path().join("acp/running.json");
        assert!(std::fs::read_to_string(&running).expect("file").contains(&id));
        drop(PendingSpawn {
            ledger: ledger.clone(),
            spawn_id: id.clone(),
            armed: true,
        });
        assert!(!std::fs::read_to_string(&running).expect("file").contains(&id));
        // A disarmed one leaves it to the process's own controller.
        let id = ledger.record_spawn().expect("record");
        drop(PendingSpawn {
            ledger,
            spawn_id: id.clone(),
            armed: false,
        });
        assert!(std::fs::read_to_string(&running).expect("file").contains(&id));
    }

    #[tokio::test]
    async fn removing_a_work_dir_deletes_it_and_ignores_a_missing_one() {
        let dir = tempfile::tempdir().expect("dir");
        let root = dir.path().join("work");
        let spawner = AgentSpawner::start(root.clone(), dir.path()).expect("start");
        let chat = root.join("chat-1");
        std::fs::create_dir_all(chat.join("nested")).expect("work dir");
        std::fs::write(chat.join("nested/file.txt"), "agent output").expect("file");
        spawner.remove_work_dir("chat-1").await.expect("remove");
        assert!(!chat.exists());
        spawner.remove_work_dir("chat-1").await.expect("already gone");
        assert!(matches!(
            spawner.remove_work_dir("../escape").await,
            Err(ProcessError::BadSessionId(_))
        ));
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

