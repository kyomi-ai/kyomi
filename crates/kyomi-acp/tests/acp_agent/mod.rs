// SPDX-License-Identifier: AGPL-3.0-or-later

//! Starting the real ACP test agent (`tests/bin/acp_test_agent.rs`) for the connection
//! tests, and proving that nothing of it is left. Kept apart from `common`, which the
//! process tests use for other things: each test crate compiles only the helpers it
//! uses, and an unused helper is a warning.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use kyomi_acp::env::{AgentBaseEnv, UserEnv};
use kyomi_acp::process::{AgentProcess, AgentSpawner, SpawnRequest};

/// A throwaway work area and a spawner working in it.
pub struct Harness {
    pub root: PathBuf,
    _temp: tempfile::TempDir,
    spawner: AgentSpawner,
    base_env: AgentBaseEnv,
}

impl Harness {
    pub fn new() -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().to_path_buf();
        Self {
            spawner: AgentSpawner::start(root.join("work"), &root).expect("start spawner"),
            base_env: AgentBaseEnv::from_snapshot(&UserEnv::snapshot()),
            root,
            _temp: temp,
        }
    }

    /// Starts the test agent with `script` as what it does on a prompt, and `extra` as
    /// further environment for it.
    pub async fn test_agent(
        &self,
        session: &str,
        script: &serde_json::Value,
        extra: &[(&str, &str)],
    ) -> AgentProcess {
        let mut env = vec![("ACP_TEST_SCRIPT".to_string(), script.to_string())];
        env.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        self.spawner
            .spawn(SpawnRequest {
                session_id: session,
                command: Path::new(env!("CARGO_BIN_EXE_acp_test_agent")),
                args: &[],
                base_env: &self.base_env,
                agent_env: &env,
            })
            .await
            .expect("spawn the test agent")
    }
}

pub fn alive(pid: u32) -> bool {
    // SAFETY: signal 0 only probes for existence. A zombie still counts as alive,
    // so `false` means the process is gone and reaped.
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

/// `true` when no process (not even a zombie) is left in the process group.
pub fn group_is_empty(pgid: u32) -> bool {
    // SAFETY: signal 0 only probes for existence.
    unsafe { libc::killpg(pgid as libc::pid_t, 0) == -1 }
}

pub async fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Stops the process and proves that no process of its tree is left.
pub async fn stop_and_check(process: AgentProcess) {
    let pid = process.pid();
    process.stop(Duration::from_millis(300)).await;
    assert!(!alive(pid), "the agent is still present after stop");
    wait_until("the agent's process group to be gone", || {
        group_is_empty(pid)
    })
    .await;
}
