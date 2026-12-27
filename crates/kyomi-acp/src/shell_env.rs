// SPDX-License-Identifier: AGPL-3.0-or-later

//! Capturing the user's login-shell environment (design §3.2).
//!
//! A macOS app started from Finder gets launchd's minimal `PATH`; Homebrew, npm
//! global and `nvm`/`fnm` node live elsewhere. So, once at host start, run
//! `$SHELL -l -i -c '/usr/bin/env -0'` and read the result.

use std::ffi::OsString;
use std::time::Duration;

#[cfg(unix)]
use std::io::Read;
#[cfg(unix)]
use std::os::unix::ffi::OsStringExt;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
#[cfg(unix)]
use std::process::{Command, Stdio};

#[cfg(unix)]
use crate::env::UserEnv;

/// How long the capture may take.
pub const CAPTURE_TIMEOUT: Duration = Duration::from_secs(10);

/// Why a capture failed. Shown on the Settings card, never hidden.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ShellEnvError {
    #[error("SHELL is not set")]
    NoShell,
    #[error("could not start {shell}: {reason}")]
    Spawn { shell: String, reason: String },
    #[error("{shell} did not finish within {seconds} seconds")]
    Timeout { shell: String, seconds: u64 },
    #[error("{shell} exited with {status}")]
    Failed { shell: String, status: String },
    #[error("the shell printed no environment")]
    Empty,
    #[error("the shell's output is not NUL-separated NAME=value pairs (entry {index})")]
    Unparsable { index: usize },
}

/// Parses `env -0` output: NUL-separated `NAME=value` entries.
///
/// Anything else (an rc file that prints to stdout, for example) is an error, not
/// something to guess around.
pub fn parse_env0(output: &[u8]) -> Result<Vec<(OsString, OsString)>, ShellEnvError> {
    if output.is_empty() {
        return Err(ShellEnvError::Empty);
    }
    let body = output.strip_suffix(&[0]).unwrap_or(output);
    let mut vars = Vec::new();
    for (index, entry) in body.split(|b| *b == 0).enumerate() {
        let eq = entry
            .iter()
            .position(|b| *b == b'=')
            .ok_or(ShellEnvError::Unparsable { index })?;
        let (name, value) = (&entry[..eq], &entry[eq + 1..]);
        let name_ok = std::str::from_utf8(name)
            .map(crate::is_valid_env_name)
            .unwrap_or(false);
        if !name_ok {
            return Err(ShellEnvError::Unparsable { index });
        }
        #[cfg(unix)]
        vars.push((
            OsString::from_vec(name.to_vec()),
            OsString::from_vec(value.to_vec()),
        ));
        #[cfg(not(unix))]
        vars.push((
            OsString::from(String::from_utf8_lossy(name).into_owned()),
            OsString::from(String::from_utf8_lossy(value).into_owned()),
        ));
    }
    Ok(vars)
}

/// Runs the capture with the standard timeout. Blocking.
#[cfg(unix)]
pub fn capture(snapshot: &UserEnv) -> Result<Vec<(OsString, OsString)>, ShellEnvError> {
    capture_with_timeout(snapshot, CAPTURE_TIMEOUT)
}

/// Runs the capture with `env_clear()` plus the launch snapshot, stdin null.
#[cfg(unix)]
pub(crate) fn capture_with_timeout(
    snapshot: &UserEnv,
    timeout: Duration,
) -> Result<Vec<(OsString, OsString)>, ShellEnvError> {
    let shell = snapshot.get("SHELL").ok_or(ShellEnvError::NoShell)?;
    let shell_name = shell.to_string_lossy().into_owned();
    let spawn_error = |e: std::io::Error| ShellEnvError::Spawn {
        shell: shell_name.clone(),
        reason: e.to_string(),
    };

    let mut command = Command::new(shell);
    command
        .args(["-l", "-i", "-c", "/usr/bin/env -0"])
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // Its own session (and so its own process group): a timeout can stop the shell and
    // anything it started, and an interactive shell cannot stop on SIGTTIN/SIGTTOU
    // for lack of the terminal when Kyomi was started from one.
    // SAFETY: `setsid` is async-signal-safe and the closure does nothing else.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    for (name, value) in snapshot.iter() {
        command.env(name, value);
    }
    let started = std::time::Instant::now();
    let mut child = command.spawn().map_err(spawn_error)?;
    let pgid = child.id() as libc::pid_t;

    // From here on, every way out stops the shell and whatever it started while the
    // shell is still unreaped (so its group id cannot have been reused), then reaps it.
    let stop = |child: &mut std::process::Child| {
        kill_group(pgid);
        let _ = child.wait();
    };

    let Some(mut stdout) = child.stdout.take() else {
        stop(&mut child);
        return Err(spawn_error(std::io::Error::other("stdout was not captured")));
    };
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    // The reader is never joined after a failure: a background job that left the
    // group (a daemon that calls `setsid`, for one) can hold the pipe open, and
    // waiting for it would defeat the timeout. It ends when the pipe closes.
    let reader = std::thread::Builder::new()
        .name("acp-shell-env".into())
        .spawn(move || {
            let mut out = Vec::new();
            let result = stdout.read_to_end(&mut out).map(|_| out);
            // The receiver is gone only after a failure, when nothing needs this.
            let _ = done_tx.send(result);
        });
    if let Err(error) = reader {
        stop(&mut child);
        return Err(spawn_error(error));
    }

    let timed_out = || ShellEnvError::Timeout {
        shell: shell_name.clone(),
        seconds: timeout.as_secs(),
    };
    let output = match done_rx.recv_timeout(timeout) {
        Ok(Ok(output)) => output,
        Ok(Err(read_error)) => {
            stop(&mut child);
            return Err(spawn_error(read_error));
        }
        Err(_) => {
            stop(&mut child);
            return Err(timed_out());
        }
    };
    // The shell closed its output; it must also exit, within the same overall time.
    // Wait for that without reaping it, so that its group id stays ours while the
    // rest of its group (an rc file's background jobs) is killed, and reap it after.
    while !exited_unreaped(child.id()) {
        if started.elapsed() >= timeout {
            stop(&mut child);
            return Err(timed_out());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    kill_group(pgid);
    let status = match child.wait() {
        Ok(status) => status,
        Err(error) => return Err(spawn_error(error)),
    };
    if !status.success() {
        return Err(ShellEnvError::Failed {
            shell: shell_name,
            status: status.to_string(),
        });
    }
    parse_env0(&output)
}

/// `true` once the child has exited and is still waiting to be reaped.
#[cfg(unix)]
fn exited_unreaped(pid: u32) -> bool {
    // SAFETY: siginfo_t is plain data; all-zero is a valid value.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: `info` is a valid out-pointer. WNOHANG|WNOWAIT only observes the child.
    let rc = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    // 0 with no pid filled in means "nothing has exited yet". An error (the child is
    // gone) is reported as exited so the caller's `wait` returns the real outcome.
    // SAFETY: `si_pid` is set by a successful waitid.
    #[cfg(target_os = "linux")]
    let reported = unsafe { info.si_pid() };
    #[cfg(target_os = "macos")]
    let reported = info.si_pid;
    rc != 0 || reported != 0
}

/// SIGKILLs a process group that this module started and has not yet reaped.
#[cfg(unix)]
fn kill_group(pgid: libc::pid_t) {
    // SAFETY: plain syscall. Callers reap the leader only after this returns, so the
    // group id cannot have been recycled.
    unsafe {
        libc::killpg(pgid, libc::SIGKILL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nul_separated_pairs() {
        let vars = parse_env0(b"A=1\0B=two words\0EMPTY=\0C=x=y\0").expect("parse");
        let vars: Vec<_> = vars
            .into_iter()
            .map(|(k, v)| (k.into_string().expect("k"), v.into_string().expect("v")))
            .collect();
        assert_eq!(
            vars,
            vec![
                ("A".to_string(), "1".to_string()),
                ("B".to_string(), "two words".to_string()),
                ("EMPTY".to_string(), String::new()),
                ("C".to_string(), "x=y".to_string()),
            ]
        );
    }

    #[test]
    fn values_may_contain_newlines() {
        let vars = parse_env0(b"A=line1\nline2\0B=2\0").expect("parse");
        assert_eq!(vars[0].1, OsString::from("line1\nline2"));
    }

    #[test]
    fn empty_output_is_an_error() {
        assert_eq!(parse_env0(b""), Err(ShellEnvError::Empty));
    }

    #[test]
    fn output_that_is_not_env_is_an_error() {
        // An rc file printing a banner glues it to the first entry.
        assert_eq!(
            parse_env0(b"Welcome back\nA=1\0B=2\0"),
            Err(ShellEnvError::Unparsable { index: 0 })
        );
        assert_eq!(
            parse_env0(b"A=1\0no equals sign\0"),
            Err(ShellEnvError::Unparsable { index: 1 })
        );
        assert_eq!(
            parse_env0(b"=novalue\0"),
            Err(ShellEnvError::Unparsable { index: 0 })
        );
    }

    #[cfg(unix)]
    mod capture {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        fn fake_shell(dir: &std::path::Path, body: &str) -> std::path::PathBuf {
            let path = dir.join("fake-shell");
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write script");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("chmod");
            path
        }

        fn snapshot_with_shell(shell: &std::path::Path) -> UserEnv {
            UserEnv::from_pairs([
                ("SHELL", shell.as_os_str()),
                ("HOME", std::ffi::OsStr::new("/home/snap")),
            ])
        }

        #[test]
        fn the_shell_runs_as_the_leader_of_its_own_session() {
            let dir = tempfile::tempdir().expect("tempdir");
            let pid_file = dir.path().join("shell.pid");
            let shell = fake_shell(
                dir.path(),
                &format!("echo $$ > {}; sleep 1; printf 'A=1\\0'", pid_file.display()),
            );
            let snapshot = snapshot_with_shell(&shell);
            let capture =
                std::thread::spawn(move || capture_with_timeout(&snapshot, Duration::from_secs(8)));
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            let pid: libc::pid_t = loop {
                if let Some(pid) = std::fs::read_to_string(&pid_file)
                    .ok()
                    .and_then(|t| t.trim().parse().ok())
                {
                    break pid;
                }
                assert!(std::time::Instant::now() < deadline, "the shell never started");
                std::thread::sleep(Duration::from_millis(10));
            };
            // While it runs: it leads a session of its own, so it has no controlling
            // terminal to be stopped over.
            // SAFETY: getsid has no preconditions.
            let (theirs, ours) = unsafe { (libc::getsid(pid), libc::getsid(0)) };
            assert_eq!(theirs, pid, "the shell must be a session leader");
            assert_ne!(theirs, ours);
            capture.join().expect("thread").expect("capture");
        }

        #[test]
        fn captures_the_shell_output() {
            let dir = tempfile::tempdir().expect("tempdir");
            let shell = fake_shell(
                dir.path(),
                r#"printf 'PATH=/opt/x/bin\0HOME=%s\0' "$HOME""#,
            );
            let vars = capture_with_timeout(&snapshot_with_shell(&shell), Duration::from_secs(5))
                .expect("capture");
            assert!(vars.contains(&(OsString::from("PATH"), OsString::from("/opt/x/bin"))));
            // The shell ran with the snapshot, so it had HOME.
            assert!(vars.contains(&(OsString::from("HOME"), OsString::from("/home/snap"))));
        }

        #[test]
        fn a_real_login_shell_runs_with_the_snapshot_only() {
            // Uses /bin/sh as the login shell: `-l -i -c` is accepted by it.
            let snapshot = UserEnv::from_pairs([
                ("SHELL", "/bin/sh"),
                ("HOME", "/tmp"),
                ("SNAPSHOT_ONLY", "yes"),
                ("PATH", "/usr/bin:/bin"),
            ]);
            // Present in this process but not in the snapshot: must not reach the shell.
            assert!(kyomi_core::env_vars::var_os(kyomi_core::env_name!("CARGO_MANIFEST_DIR")).is_some());
            let vars =
                capture_with_timeout(&snapshot, Duration::from_secs(8)).expect("capture");
            let get = |n: &str| {
                vars.iter()
                    .find(|(k, _)| k == n)
                    .map(|(_, v)| v.to_string_lossy().into_owned())
            };
            assert_eq!(get("SNAPSHOT_ONLY").as_deref(), Some("yes"));
            assert_eq!(get("HOME").as_deref(), Some("/tmp"));
            assert_eq!(get("CARGO_MANIFEST_DIR"), None);
        }

        #[test]
        fn no_shell_is_an_error() {
            let err = capture_with_timeout(&UserEnv::from_pairs([("HOME", "/")]), CAPTURE_TIMEOUT)
                .expect_err("no shell");
            assert_eq!(err, ShellEnvError::NoShell);
        }

        #[test]
        fn missing_shell_binary_is_a_spawn_error() {
            let snapshot = UserEnv::from_pairs([("SHELL", "/nonexistent/shell")]);
            let err = capture_with_timeout(&snapshot, CAPTURE_TIMEOUT).expect_err("spawn");
            assert!(matches!(err, ShellEnvError::Spawn { .. }), "{err:?}");
        }

        #[test]
        fn non_zero_exit_is_an_error() {
            let dir = tempfile::tempdir().expect("tempdir");
            let shell = fake_shell(dir.path(), "echo 'A=1' ; exit 3");
            let err = capture_with_timeout(&snapshot_with_shell(&shell), Duration::from_secs(5))
                .expect_err("failure");
            assert!(matches!(err, ShellEnvError::Failed { .. }), "{err:?}");
        }

        #[test]
        fn garbage_output_is_an_error() {
            let dir = tempfile::tempdir().expect("tempdir");
            let shell = fake_shell(dir.path(), "echo hello");
            let err = capture_with_timeout(&snapshot_with_shell(&shell), Duration::from_secs(5))
                .expect_err("garbage");
            assert!(matches!(err, ShellEnvError::Unparsable { .. }), "{err:?}");
        }

        /// Times out a shell that hangs after publishing process ids in `pid_file`,
        /// and returns them. A loaded machine may not get the shell that far
        /// within a short timeout, and it is then killed before publishing; the
        /// next attempt allows twice as long. Every attempt must time out, and
        /// promptly. The shell must publish with a rename, so a partly written
        /// file is never read, and its jobs must outlive the longest attempt.
        fn time_out_a_started_shell(
            shell: &std::path::Path,
            pid_file: &std::path::Path,
        ) -> Vec<libc::pid_t> {
            let snapshot = snapshot_with_shell(shell);
            let mut timeout = Duration::from_millis(500);
            while timeout <= Duration::from_secs(16) {
                let started = std::time::Instant::now();
                let err = capture_with_timeout(&snapshot, timeout).expect_err("timeout");
                assert!(matches!(err, ShellEnvError::Timeout { .. }), "{err:?}");
                let elapsed = started.elapsed();
                assert!(elapsed < timeout + Duration::from_secs(20), "{elapsed:?}");
                if let Ok(pids) = std::fs::read_to_string(pid_file) {
                    return pids
                        .lines()
                        .map(|pid| pid.trim().parse().expect("pid"))
                        .collect();
                }
                timeout *= 2;
            }
            panic!("the shell never got as far as publishing its pids");
        }

        #[test]
        fn a_background_job_holding_the_pipe_does_not_defeat_the_timeout() {
            // `set -m` gives the background job its own process group, as an
            // interactive shell does; the group kill cannot reach it and it keeps
            // the shell's stdout open for longer than any attempt may take.
            let dir = tempfile::tempdir().expect("tempdir");
            let pid_file = dir.path().join("bg.pid");
            let shell = fake_shell(
                dir.path(),
                &format!(
                    "set -m; sleep 60 & a=$!; sleep 60 & b=$!; \
                     printf '%s\\n%s\\n' $a $b > {0}.new; mv {0}.new {0}; wait",
                    pid_file.display()
                ),
            );
            let pids = time_out_a_started_shell(&shell, &pid_file);
            assert_eq!(pids.len(), 2);
            // Not ours to kill (they left the group); clean up after the test.
            for pid in pids {
                // SAFETY: test cleanup of a process this test started.
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        }

        #[test]
        fn background_jobs_of_a_shell_that_finished_are_killed() {
            let dir = tempfile::tempdir().expect("tempdir");
            let pid_file = dir.path().join("bg.pid");
            // The job's stdout is redirected, so the shell's output ends normally.
            let shell = fake_shell(
                dir.path(),
                &format!(
                    "sleep 60 >/dev/null 2>&1 & echo $! > {}; printf 'A=1\\0'",
                    pid_file.display()
                ),
            );
            let vars = capture_with_timeout(&snapshot_with_shell(&shell), Duration::from_secs(5))
                .expect("capture");
            assert_eq!(vars, vec![(OsString::from("A"), OsString::from("1"))]);
            let pid: libc::pid_t = std::fs::read_to_string(&pid_file)
                .expect("pid file")
                .trim()
                .parse()
                .expect("pid");
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            // SAFETY: signal 0 only probes for existence.
            while unsafe { libc::kill(pid, 0) } == 0 {
                assert!(std::time::Instant::now() < deadline, "the background job survived");
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        #[test]
        fn a_shell_that_closes_stdout_but_does_not_exit_times_out() {
            let dir = tempfile::tempdir().expect("tempdir");
            let shell = fake_shell(dir.path(), r"printf 'A=1\0'; exec 1>&-; sleep 60");
            let started = std::time::Instant::now();
            let err = capture_with_timeout(&snapshot_with_shell(&shell), Duration::from_millis(500))
                .expect_err("timeout");
            assert!(matches!(err, ShellEnvError::Timeout { .. }), "{err:?}");
            assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
        }

        #[test]
        fn a_hung_shell_times_out_and_is_killed() {
            let dir = tempfile::tempdir().expect("tempdir");
            let pid_file = dir.path().join("pid");
            let shell = fake_shell(
                dir.path(),
                &format!(
                    "echo $$ > {0}.new; mv {0}.new {0}; sleep 60",
                    pid_file.display()
                ),
            );
            let pids = time_out_a_started_shell(&shell, &pid_file);
            assert_eq!(pids.len(), 1);
            // SAFETY: signal 0 only probes for existence.
            let alive = unsafe { libc::kill(pids[0], 0) } == 0;
            assert!(!alive, "the hung shell must be killed");
        }
    }
}
