// SPDX-License-Identifier: AGPL-3.0-or-later

//! Helpers shared by the process tests. Each test file uses a different subset.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use kyomi_acp::env::{AgentBaseEnv, UserEnv};
use kyomi_acp::process::{AgentProcess, AgentSpawner, SpawnRequest};

pub struct Harness {
    pub root: PathBuf,
    _temp: Option<tempfile::TempDir>,
    pub spawner: AgentSpawner,
    pub base_env: AgentBaseEnv,
}

impl Harness {
    pub fn new() -> Self {
        Self::with_snapshot(&UserEnv::snapshot())
    }

    pub fn with_snapshot(snapshot: &UserEnv) -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut harness = Self::build(temp.path(), snapshot);
        harness._temp = Some(temp);
        harness
    }

    /// A harness working in a directory somebody else owns.
    pub fn in_dir(root: &Path) -> Self {
        Self::build(root, &UserEnv::snapshot())
    }

    fn build(root: &Path, snapshot: &UserEnv) -> Self {
        let spawner = AgentSpawner::start(root.join("work"), root).expect("start spawner");
        Self {
            root: root.to_path_buf(),
            _temp: None,
            spawner,
            base_env: AgentBaseEnv::from_snapshot(snapshot),
        }
    }

    /// Runs `sh -c <script>` as an agent.
    pub async fn sh(&self, session: &str, script: &str, env: &[(String, String)]) -> AgentProcess {
        self.try_sh(session, script, env).await.expect("spawn")
    }

    pub async fn try_sh(
        &self,
        session: &str,
        script: &str,
        env: &[(String, String)],
    ) -> Result<AgentProcess, kyomi_acp::process::ProcessError> {
        let args = vec!["-c".to_string(), script.to_string()];
        self.spawner
            .spawn(SpawnRequest {
                session_id: session,
                command: Path::new("/bin/sh"),
                args: &args,
                base_env: &self.base_env,
                agent_env: env,
            })
            .await
    }

    pub fn file(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }
}

pub fn alive(pid: u32) -> bool {
    // SAFETY: signal 0 only probes for existence. A zombie still counts as alive,
    // so `false` means the process is gone and reaped.
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

pub async fn read_pid(file: &Path) -> u32 {
    wait_until("pid file", || {
        std::fs::read_to_string(file).is_ok_and(|s| s.trim().parse::<u32>().is_ok())
    })
    .await;
    std::fs::read_to_string(file)
        .expect("pid file")
        .trim()
        .parse()
        .expect("pid")
}

pub async fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// `true` when no process (not even a zombie) is left in the process group.
pub fn group_is_empty(pgid: u32) -> bool {
    // SAFETY: signal 0 only probes for existence.
    unsafe { libc::killpg(pgid as libc::pid_t, 0) == -1 }
}
