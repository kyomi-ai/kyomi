// SPDX-License-Identifier: AGPL-3.0-or-later

//! Real-process tests of `AgentProcess` (unix; the Windows path is the Job Object code,
//! which is compiled for `x86_64-pc-windows-msvc` but cannot run here).
#![cfg(unix)]

mod common;

use std::time::Duration;

use common::{Harness, alive, group_is_empty, read_pid, wait_until};
use kyomi_acp::process::{STDERR_TAIL_BYTES, STOP_GRACE, default_work_root};

const GRACE: Duration = Duration::from_millis(300);

#[tokio::test]
async fn stop_leaves_no_process_of_the_tree() {
    let h = Harness::new();
    let grandchild = h.file("grandchild.pid");
    let agent = h
        .sh(
            "chat-1",
            &format!(
                "sleep 300 & echo $! > {}; sleep 300 & wait",
                grandchild.display()
            ),
            &[],
        )
        .await;
    let leader = agent.pid();
    let grandchild = read_pid(&grandchild).await;
    assert!(alive(leader) && alive(grandchild));

    agent.stop(GRACE).await;

    // The leader is reaped by us, so it is gone at once. Its orphans are reaped by
    // init (launchd, tini, systemd), which takes a moment after they are killed.
    assert!(!alive(leader), "leader still present (zombie?) after stop");
    // Nothing of the process group is left, the watchdog included.
    wait_until("the whole group to be gone", || {
        !alive(grandchild) && group_is_empty(leader)
    })
    .await;
    // Idempotent.
    agent.stop(GRACE).await;
}

#[tokio::test]
async fn a_leader_that_ignores_sigterm_is_killed_after_the_grace_period() {
    let h = Harness::new();
    let grandchild = h.file("gc.pid");
    let agent = h
        .sh(
            "chat-2",
            &format!(
                "trap '' TERM; sleep 300 & echo $! > {}; while true; do sleep 1; done",
                grandchild.display()
            ),
            &[],
        )
        .await;
    let leader = agent.pid();
    let grandchild = read_pid(&grandchild).await;
    // Let the shell install its trap before we signal it.
    tokio::time::sleep(Duration::from_millis(200)).await;

    let started = std::time::Instant::now();
    agent.stop(Duration::from_millis(500)).await;

    assert!(started.elapsed() >= Duration::from_millis(400), "no grace period");
    assert!(!alive(leader));
    wait_until("the grandchild to be gone", || !alive(grandchild)).await;
}

#[tokio::test]
async fn a_leader_that_exits_on_its_own_has_its_grandchild_killed_and_is_reaped() {
    let h = Harness::new();
    let grandchild = h.file("gc.pid");
    let agent = h
        .sh(
            "chat-3",
            &format!("sleep 300 & echo $! > {}; exit 7", grandchild.display()),
            &[],
        )
        .await;
    let leader = agent.pid();
    let grandchild = read_pid(&grandchild).await;

    let exit = agent.exited().await.expect("exit");
    assert_eq!(exit.code, Some(7));
    agent.finished().await;

    assert!(!alive(leader), "leader left as a zombie");
    wait_until("the orphaned grandchild to be gone", || !alive(grandchild)).await;
}

#[tokio::test]
async fn a_signalled_leader_reports_the_signal() {
    let h = Harness::new();
    let agent = h.sh("chat-4", "kill -9 $$", &[]).await;
    let exit = agent.exited().await.expect("exit");
    assert_eq!((exit.code, exit.signal), (None, Some(9)));
    agent.finished().await;
}

#[tokio::test]
async fn stderr_is_captured_and_capped() {
    let h = Harness::new();
    let agent = h
        .sh(
            "chat-5",
            "head -c 200000 /dev/zero | tr '\\000' x >&2; echo last-line >&2",
            &[],
        )
        .await;
    agent.finished().await;
    let tail = agent.stderr_tail();
    assert_eq!(tail.len(), STDERR_TAIL_BYTES);
    assert!(tail.ends_with("last-line\n"), "{:?}", &tail[tail.len() - 20..]);
    assert!(tail.starts_with('x'));
}

#[tokio::test]
async fn a_small_stderr_is_kept_whole() {
    let h = Harness::new();
    let agent = h.sh("chat-6", "echo boom >&2; exit 1", &[]).await;
    agent.finished().await;
    assert_eq!(agent.stderr_tail(), "boom\n");
}

#[tokio::test]
async fn the_process_runs_in_its_chat_work_dir() {
    let h = Harness::new();
    let out = h.file("pwd");
    let agent = h.sh("chat-7", &format!("pwd -P > {}", out.display()), &[]).await;
    agent.finished().await;
    let expected = h.spawner.work_dir("chat-7").expect("work dir");
    assert_eq!(agent.work_dir(), expected);
    assert_eq!(
        std::fs::read_to_string(out).expect("pwd").trim(),
        expected.canonicalize().expect("canonical").to_str().expect("utf8")
    );
}

#[test]
fn the_work_root_is_under_the_cache_dir_not_the_data_dir() {
    let root = default_work_root().expect("root");
    assert!(root.starts_with(dirs::cache_dir().expect("cache dir")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_survives_the_thread_that_asked_for_it_exiting() {
    let h = std::sync::Arc::new(Harness::new());
    let handle = tokio::runtime::Handle::current();
    let caller = {
        let h = h.clone();
        // A short-lived thread asks for the spawn and then exits. On Linux the
        // child would die with the thread that forked it; the dedicated spawner
        // thread is what prevents that.
        std::thread::spawn(move || handle.block_on(h.sh("chat-8", "sleep 300", &[])))
    };
    let agent = tokio::task::spawn_blocking(move || caller.join().expect("caller thread"))
        .await
        .expect("join");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(alive(agent.pid()), "child died with the calling thread");
    assert!(agent.exit_info().is_none());
    agent.stop(GRACE).await;
}

#[tokio::test]
async fn the_spawn_record_exists_while_running_and_is_removed_when_reaped() {
    let h = Harness::new();
    let agent = h.sh("chat-9", "sleep 300", &[]).await;
    let running = h.root.join("acp/running.json");
    let text = std::fs::read_to_string(&running).expect("running.json");
    assert!(text.contains(agent.spawn_id()), "{text}");
    agent.stop(GRACE).await;
    wait_until("record removal", || {
        !std::fs::read_to_string(&running).is_ok_and(|t| t.contains(agent.spawn_id()))
    })
    .await;
}

#[tokio::test]
async fn a_failed_spawn_leaves_no_record_and_names_the_command() {
    let h = Harness::new();
    let args: Vec<String> = vec![];
    let err = h
        .spawner
        .spawn(kyomi_acp::process::SpawnRequest {
            session_id: "chat-10",
            command: std::path::Path::new("/nonexistent/agent"),
            args: &args,
            base_env: &h.base_env,
            agent_env: &[],
        })
        .await
        .expect_err("spawn must fail");
    assert!(err.to_string().contains("/nonexistent/agent"), "{err}");
    let running = h.root.join("acp/running.json");
    wait_until("the failed spawn's record to be removed", || {
        std::fs::read_to_string(&running).is_ok_and(|t| !t.contains("spawn_id"))
    })
    .await;
}

#[tokio::test]
async fn stdio_is_handed_over_once_and_carries_the_child_output() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let h = Harness::new();
    let mut agent = h.sh("chat-11", "read line; echo \"got $line\"", &[]).await;
    let (mut stdin, mut stdout) = agent.take_stdio().expect("stdio");
    assert!(agent.take_stdio().is_none());
    stdin.write_all(b"hello\n").await.expect("write");
    let mut out = String::new();
    stdout.read_to_string(&mut out).await.expect("read");
    assert_eq!(out, "got hello\n");
    agent.finished().await;
}

#[tokio::test]
async fn dropping_the_handle_stops_the_tree() {
    let h = Harness::new();
    let gc = h.file("gc.pid");
    let agent = h
        .sh("chat-12", &format!("sleep 300 & echo $! > {}; wait", gc.display()), &[])
        .await;
    let (leader, gc) = (agent.pid(), read_pid(&gc).await);
    drop(agent);
    wait_until("tree to die", || !alive(leader) && !alive(gc)).await;
}

/// Not a test: the body of the agent process the next test starts. It is this test
/// binary rather than `/bin/sleep` because macOS does not show the environment of
/// system (SIP) binaries, so the spawn marker can only be read from other programs.
#[test]
fn agent_helper() {
    if kyomi_core::env_vars::var_os(kyomi_core::env_name!("KYOMI_PROCESS_TEST_AGENT")).is_some() {
        std::thread::sleep(Duration::from_secs(300));
    }
}

#[tokio::test]
async fn an_agent_left_by_a_dead_instance_is_reaped_at_start() {
    let h = Harness::new();
    let exe = std::env::current_exe().expect("test binary");
    let args = vec![
        "--exact".to_string(),
        "agent_helper".to_string(),
        "--nocapture".to_string(),
    ];
    let env = vec![("KYOMI_PROCESS_TEST_AGENT".to_string(), "1".to_string())];
    let agent = h
        .spawner
        .spawn(kyomi_acp::process::SpawnRequest {
            session_id: "chat-13",
            command: &exe,
            args: &args,
            base_env: &h.base_env,
            agent_env: &env,
        })
        .await
        .expect("spawn");
    // Instance one "crashes": its record's owner is no longer a running process.
    let running = h.root.join("acp/running.json");
    let text = std::fs::read_to_string(&running).expect("read");
    let mut json: serde_json::Value = serde_json::from_str(&text).expect("json");
    json["records"][0]["owner_pid"] = serde_json::json!(u32::MAX - 3);
    std::fs::write(&running, serde_json::to_vec(&json).expect("ser")).expect("write");

    // A second instance starts and reaps.
    let report = h.spawner.reap_orphans().expect("reap");
    assert!(report.killed.contains(&agent.pid()), "{report:?}");
    let exit = agent.exited().await.expect("exit");
    assert_eq!(exit.signal, Some(9));
    agent.finished().await;
    assert!(!alive(agent.pid()));
}

/// Not a test: stands in for Kyomi in the next test. Starts an agent whose tree is
/// `/bin/sh` and `sleep` (system binaries, whose environment macOS hides), reports
/// the pids, and then just lives until it is killed.
#[tokio::test]
async fn kyomi_stand_in() {
    let Some(dir) = kyomi_core::env_vars::var_os(kyomi_core::env_name!("KYOMI_STAND_IN_DIR")) else {
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    let h = Harness::in_dir(&dir);
    let leader = dir.join("leader.pid");
    let grandchild = dir.join("grandchild.pid");
    let agent = h
        .sh(
            "chat-stand-in",
            &format!(
                "echo $$ > {}; sleep 1000 & echo $! > {}; wait",
                leader.display(),
                grandchild.display()
            ),
            &[],
        )
        .await;
    let _agent = agent; // alive for the rest of this process's life
    tokio::time::sleep(Duration::from_secs(300)).await;
}

#[tokio::test]
async fn killing_kyomi_itself_kills_every_descendant_of_its_agents() {
    let dir = tempfile::tempdir().expect("dir");
    let mut stand_in = std::process::Command::new(std::env::current_exe().expect("exe"))
        .args(["--exact", "kyomi_stand_in", "--nocapture"])
        .env("KYOMI_STAND_IN_DIR", dir.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("start stand-in");
    let leader = read_pid(&dir.path().join("leader.pid")).await;
    let grandchild = read_pid(&dir.path().join("grandchild.pid")).await;
    assert!(alive(leader) && alive(grandchild));

    // Kyomi crashes: SIGKILL, so nothing of it runs any cleanup.
    stand_in.kill().expect("kill stand-in");
    stand_in.wait().expect("reap stand-in");

    wait_until("the agent tree to die", || {
        !alive(leader) && !alive(grandchild) && group_is_empty(leader)
    })
    .await;
}

#[tokio::test]
async fn stop_does_not_wait_for_a_straggler_that_left_the_group_and_holds_stderr() {
    let h = Harness::new();
    let escapee = h.file("escapee.pid");
    // `set -m` gives the background job its own process group, so the group kill
    // cannot reach it; it keeps the agent's stderr pipe open.
    let agent = h
        .sh(
            "chat-14",
            &format!("set -m; sleep 300 & echo $! > {}; wait", escapee.display()),
            &[],
        )
        .await;
    let escapee = read_pid(&escapee).await;
    let started = std::time::Instant::now();
    agent.stop(GRACE).await;
    assert!(started.elapsed() < Duration::from_secs(5), "stop waited for the straggler");
    assert!(!alive(agent.pid()));
    // The straggler is outside the tree and is not ours to kill; clean it up.
    // SAFETY: test cleanup of a process this test started.
    unsafe { libc::kill(escapee as libc::pid_t, libc::SIGKILL) };
}

#[test]
fn shutting_down_the_runtime_that_owns_an_agent_kills_its_tree() {
    let dir = tempfile::tempdir().expect("dir");
    let gc = dir.path().join("gc.pid");
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    let h = Harness::in_dir(dir.path());
    let agent = runtime.block_on(h.sh(
        "chat-15",
        &format!("sleep 300 & echo $! > {}; wait", gc.display()),
        &[],
    ));
    let leader = agent.pid();
    let gc = runtime.block_on(read_pid(&gc));
    assert!(alive(leader) && alive(gc));

    // The controller task is cancelled with the runtime, while the leader runs.
    drop(runtime);

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while alive(leader) || alive(gc) || !group_is_empty(leader) {
        assert!(std::time::Instant::now() < deadline, "the tree survived the runtime");
        std::thread::sleep(Duration::from_millis(25));
    }
    drop(agent);
}

#[tokio::test]
async fn a_cancelled_spawn_leaves_no_record_and_no_process() {
    let h = Harness::new();
    let pids = h.file("pids");
    let script = format!("echo $$ >> {}; sleep 300", pids.display());
    // Cancel the spawn at many different moments: while the record is written, while
    // the spawner thread starts the process, and after.
    let mut started = Vec::new();
    for micros in (0..40).map(|i| i * 150) {
        let attempt = tokio::time::timeout(
            Duration::from_micros(micros),
            h.try_sh("chat-cancel", &script, &[]),
        )
        .await;
        if let Ok(Ok(agent)) = attempt {
            started.push(agent);
        }
    }
    for agent in &started {
        agent.stop(GRACE).await;
    }
    let running = h.root.join("acp/running.json");
    wait_until("every record to be removed", || {
        std::fs::read_to_string(&running).is_ok_and(|t| !t.contains("spawn_id"))
    })
    .await;
    let recorded = std::fs::read_to_string(&pids).unwrap_or_default();
    for pid in recorded.lines().filter_map(|l| l.trim().parse::<u32>().ok()) {
        wait_until("a cancelled agent to be gone", || !alive(pid)).await;
    }
}

#[tokio::test]
async fn a_spawn_cancelled_while_its_record_is_being_written_leaves_no_record() {
    use std::os::fd::AsRawFd;
    let h = Harness::new();
    // Another Kyomi instance holds the records lock, so `record_spawn` blocks.
    std::fs::create_dir_all(h.root.join("acp")).expect("mkdir");
    let lock = std::fs::File::options()
        .create(true)
        .append(true)
        .open(h.root.join("acp/running.lock"))
        .expect("lock file");
    // SAFETY: the fd is open and owned by `lock`.
    assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }, 0);

    let cancelled = tokio::time::timeout(
        Duration::from_millis(200),
        h.try_sh("chat-cancel-2", "touch started; sleep 300", &[]),
    )
    .await;
    assert!(cancelled.is_err(), "the spawn must still be waiting for the lock");

    // The other instance lets go: the abandoned task writes its record, and the
    // guard it returns, finding nobody to take it, removes it again.
    // SAFETY: the fd is open and owned by `lock`.
    unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_UN) };
    let running = h.root.join("acp/running.json");
    wait_until("the abandoned record to be removed", || {
        std::fs::read_to_string(&running).is_ok_and(|t| !t.contains("spawn_id"))
    })
    .await;
    // And no process was ever started for it.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!h.root.join("work/chat-cancel-2").join("started").exists());
}

#[tokio::test]
async fn the_watchdog_is_a_shell_exec_not_a_copy_of_kyomi() {
    let h = Harness::new();
    let agent = h.sh("chat-wd", "sleep 300", &[]).await;
    let leader = agent.pid();
    let me = std::env::current_exe().expect("test binary");
    // Every process of the agent's group, with its command line.
    let listing = || {
        let out = std::process::Command::new("ps")
            .args(["-A", "-o", "pid=,pgid=,command="])
            .output()
            .expect("run ps");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| {
                let mut parts = l.split_whitespace();
                let pid: u32 = parts.next()?.parse().ok()?;
                let pgid: u32 = parts.next()?.parse().ok()?;
                Some((pid, pgid, parts.collect::<Vec<_>>().join(" ")))
            })
            .filter(|(pid, pgid, _)| *pgid == leader && *pid != leader)
            .collect::<Vec<_>>()
    };
    wait_until("the watchdog to have exec'd", || {
        listing().iter().any(|(_, _, cmd)| cmd.contains("kill -s KILL 0"))
    })
    .await;
    let members = listing();
    for (pid, _, command) in &members {
        assert!(
            !command.contains(me.to_str().expect("utf8")),
            "process {pid} in the agent's group is a copy of Kyomi: {command}"
        );
    }
    let watchdog = members
        .iter()
        .find(|(_, _, c)| c.contains("kill -s KILL 0"))
        .expect("watchdog");
    assert!(watchdog.2.starts_with("sh -c") || watchdog.2.contains("/bin/sh"), "{}", watchdog.2);
    // It carries none of Kyomi's memory or descriptors; on Linux, check the latter.
    #[cfg(target_os = "linux")]
    {
        let fds = std::fs::read_dir(format!("/proc/{}/fd", watchdog.0))
            .expect("fd dir")
            .count();
        assert!(fds <= 4, "the watchdog holds {fds} descriptors");
    }
    agent.stop(STOP_GRACE).await;
}

#[tokio::test]
async fn stopping_right_after_spawn_never_leaves_part_of_the_tree_behind() {
    // The watchdog shell forks its pid-polling subshell right after it starts. A
    // group SIGKILL that lands in the middle of that fork must not let the new child
    // escape (on macOS a single signal does not catch a child that is mid-fork).
    let h = Harness::new();
    let mut leaders = Vec::new();
    for i in 0..300u64 {
        let agent = h.sh(&format!("chat-race-{i}"), "sleep 300", &[]).await;
        leaders.push(agent.pid());
        // Stop at slightly different moments after the spawn returned, so some land
        // inside the watchdog's start-up.
        tokio::time::sleep(Duration::from_micros((i % 12) * 250)).await;
        agent.stop(Duration::from_millis(50)).await;
    }
    wait_until("every group to be empty", || {
        leaders.iter().all(|pgid| group_is_empty(*pgid))
    })
    .await;
}
