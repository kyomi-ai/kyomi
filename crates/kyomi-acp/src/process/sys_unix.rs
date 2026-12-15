// SPDX-License-Identifier: AGPL-3.0-or-later

//! Unix process-tree ownership: a process group, observed with `waitid(WNOWAIT)`,
//! and a watchdog that kills the group if Kyomi dies.
//!
//! # The watchdog
//!
//! Nothing kills an agent's descendants when Kyomi crashes or is SIGKILLed: Linux
//! `PDEATHSIG` reaches only the direct child and macOS has no equivalent. And the
//! spawn-marker reaper cannot see processes whose environment macOS hides (system
//! binaries such as `/bin/sh`). So every agent gets a watchdog: a small shell
//! started inside the agent's own pre-exec step. It stays in the agent's process
//! group and ends it, with SIGKILL to the group, as soon as either
//!
//! - the pipe it reads from reaches EOF: its write end is held only by Kyomi (the
//!   [`Tree`]), so this is Kyomi's death, however it dies; or
//! - Kyomi's own pid no longer exists. This covers the case in which the write end
//!   leaked into another child of Kyomi that outlives it.
//!
//! The watchdog is the result of a `fork` followed at once by `execve` of `/bin/sh`.
//! Nothing of Kyomi's memory or descriptors survives the `exec` (everything Rust
//! opens is close-on-exec, and the rest is closed first), which matters: a forked
//! copy of Kyomi would carry Kyomi's secrets in memory, as a child of the agent, and
//! would grow with every agent. It ignores SIGTERM and SIGHUP before the `exec`
//! (ignored signals stay ignored), so the graceful phase of a stop cannot take it
//! away; only the group SIGKILL does, and that is also how it ends in every normal
//! stop. Between `fork` and `execve` only async-signal-safe functions are called,
//! and everything they need is built before the fork.

use std::ffi::CString;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command};
use std::sync::mpsc as std_mpsc;

use tokio::sync::{oneshot, watch};

use super::{ExitInfo, ExitReport};

/// Unix has a graceful phase: SIGTERM to the group, then SIGKILL.
pub const GRACEFUL: bool = true;

/// The agent's process group. The agent leads it (`process_group(0)`), so the group
/// id is the leader's pid.
pub struct Tree {
    pgid: libc::pid_t,
    /// The write end of the watchdog's pipe: the only one there is. Closed when the
    /// tree is dropped, which happens only after the leader is reaped and the group is
    /// dead.
    _watchdog_pipe: OwnedFd,
}

pub struct Spawned {
    pub child: Child,
    pub tree: std::sync::Arc<Tree>,
}

impl Tree {
    /// SIGTERM to every process of the group.
    pub fn terminate(&self) {
        self.signal(libc::SIGTERM);
    }

    /// SIGKILL to every process of the group.
    ///
    /// Only called while the leader is alive or an unreaped zombie, which keeps the
    /// group id from being reused: the waiter reaps only after the controller's last
    /// kill.
    pub fn kill(&self) {
        self.signal(libc::SIGKILL);
    }

    fn signal(&self, signal: libc::c_int) {
        // SAFETY: plain syscall. The group is ours (see `kill`); ESRCH, when it is
        // already empty, is the expected outcome and not an error.
        unsafe {
            libc::killpg(self.pgid, signal);
        }
    }
}

/// A pipe with both ends close-on-exec: `(read end, write end)`.
fn cloexec_pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as libc::c_int; 2];
    #[cfg(target_os = "linux")]
    // SAFETY: `fds` has room for two descriptors.
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
    #[cfg(target_os = "macos")]
    let rc = {
        // SAFETY: `fds` has room for two descriptors.
        let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
        if rc == 0 {
            // macOS has no `pipe2`, so there is a moment in which the descriptors are
            // not yet close-on-exec, and a child started by another thread of Kyomi
            // in that moment inherits the write end. The watchdog's second exit, on
            // Kyomi's pid, is what makes such a leak harmless.
            for fd in fds {
                // SAFETY: `fd` was just created by `pipe`.
                if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
                    let error = std::io::Error::last_os_error();
                    // SAFETY: both descriptors are ours and still open.
                    unsafe {
                        libc::close(fds[0]);
                        libc::close(fds[1]);
                    }
                    return Err(error);
                }
            }
        }
        rc
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: both descriptors are new, open and owned by nothing else.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

/// The shell script of the watchdog. `$1` is Kyomi's pid. Either way out ends in
/// `kill -s KILL 0`: SIGKILL to the watchdog's own process group, which is the agent's.
const WATCHDOG_SCRIPT: &str = "( while kill -0 \"$1\" 2>/dev/null; do sleep 1; done; kill -s KILL 0 ) & \
     while read -r _; do :; done; kill -s KILL 0";

/// Everything the forked watchdog needs, built before the fork so the child allocates
/// nothing. The pointers point into `_strings`, which lives as long as this value.
struct WatchdogExec {
    _strings: Vec<CString>,
    path: *const libc::c_char,
    argv: Vec<*const libc::c_char>,
    envp: Vec<*const libc::c_char>,
    read_fd: libc::c_int,
    devnull_fd: libc::c_int,
    /// Highest descriptor number to close when the system has no `close_range`.
    max_fd: libc::c_int,
}

// SAFETY: the pointers refer to heap data owned by `_strings`, which is never mutated
// after construction, so sharing or moving the value between threads is sound.
unsafe impl Send for WatchdogExec {}
// SAFETY: as above; the value is read-only.
unsafe impl Sync for WatchdogExec {}

impl WatchdogExec {
    fn new(
        spawn_id: &str,
        read_fd: libc::c_int,
        devnull_fd: libc::c_int,
    ) -> std::io::Result<Self> {
        let cstring = |s: &str| {
            CString::new(s).map_err(|_| std::io::Error::other("a watchdog argument contains NUL"))
        };
        let kyomi_pid = std::process::id().to_string();
        let strings = vec![
            cstring("/bin/sh")?,
            cstring("sh")?,
            cstring("-c")?,
            cstring(WATCHDOG_SCRIPT)?,
            cstring("kyomi-acp-watchdog")?,
            cstring(&kyomi_pid)?,
            // `sleep` is not a shell builtin; the marker lets the reaper find it.
            cstring("PATH=/usr/bin:/bin")?,
            cstring(&format!("{}={spawn_id}", crate::SPAWN_MARKER_VAR))?,
        ];
        let ptr = |i: usize| strings[i].as_ptr();
        let argv = vec![ptr(1), ptr(2), ptr(3), ptr(4), ptr(5), std::ptr::null()];
        let envp = vec![ptr(6), ptr(7), std::ptr::null()];
        let path = ptr(0);
        // SAFETY: getdtablesize has no preconditions.
        let max_fd = unsafe { libc::getdtablesize() }.clamp(256, 1 << 20);
        Ok(Self {
            path,
            argv,
            envp,
            _strings: strings,
            read_fd,
            devnull_fd,
            max_fd,
        })
    }

    /// Runs in the forked child; never returns. Async-signal-safe calls only.
    ///
    /// # Safety
    /// Must be called only in a freshly forked child.
    unsafe fn run_in_child(&self) -> ! {
        // SAFETY (whole body): each call is async-signal-safe and takes plain
        // integers or pointers that `new` built and that stay valid.
        unsafe {
            libc::signal(libc::SIGTERM, libc::SIG_IGN);
            libc::signal(libc::SIGHUP, libc::SIG_IGN);
            // The watchdog's stdin is the pipe; its output goes nowhere.
            libc::dup2(self.read_fd, 0);
            libc::dup2(self.devnull_fd, 1);
            libc::dup2(self.devnull_fd, 2);
            // Hold nothing else of Kyomi's: not its sockets, files or locks, and not
            // the write end of our own pipe, which would keep it from reaching EOF.
            self.close_from_three();
            libc::execve(self.path, self.argv.as_ptr(), self.envp.as_ptr());
            libc::_exit(127)
        }
    }

    #[cfg(target_os = "linux")]
    unsafe fn close_from_three(&self) {
        // SAFETY: plain syscall.
        let rc = unsafe { libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, 0u32) };
        if rc != 0 {
            // SAFETY: closing arbitrary descriptor numbers is harmless.
            unsafe { self.close_loop() };
        }
    }

    #[cfg(target_os = "macos")]
    unsafe fn close_from_three(&self) {
        // SAFETY: closing arbitrary descriptor numbers is harmless.
        unsafe { self.close_loop() };
    }

    unsafe fn close_loop(&self) {
        let mut fd = 3;
        while fd < self.max_fd {
            // SAFETY: closing arbitrary descriptor numbers is harmless.
            unsafe { libc::close(fd) };
            fd += 1;
        }
    }
}

/// Runs on the `acp-spawner` thread. `spawn_id` is the value of the spawn marker.
pub fn spawn(command: &mut Command, spawn_id: &str) -> std::io::Result<Spawned> {
    command.process_group(0);
    let (read_end, write_end) = cloexec_pipe()?;
    let devnull = std::fs::OpenOptions::new().write(true).open("/dev/null")?;
    let watchdog = WatchdogExec::new(spawn_id, read_end.as_raw_fd(), devnull.as_raw_fd())?;
    #[cfg(target_os = "linux")]
    // SAFETY: `getpid` is async-signal-safe and has no preconditions.
    let parent = unsafe { libc::getpid() };
    // SAFETY: the closure calls only async-signal-safe functions (`prctl`, `getppid`,
    // `fork`, and what `run_in_child` documents) and allocates nothing.
    unsafe {
        command.pre_exec(move || {
            #[cfg(target_os = "linux")]
            {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong, 0, 0, 0)
                    == -1
                {
                    return Err(std::io::Error::last_os_error());
                }
                // Kyomi may already have died between fork and prctl.
                if libc::getppid() != parent {
                    return Err(std::io::Error::other("the parent process has exited"));
                }
            }
            match libc::fork() {
                -1 => Err(std::io::Error::last_os_error()),
                0 => watchdog.run_in_child(),
                _ => Ok(()),
            }
        });
    }
    let child = command.spawn()?;
    // The watchdog holds the read end now; Kyomi keeps only the write end.
    drop(read_end);
    drop(devnull);
    let pgid = child.id() as libc::pid_t;
    Ok(Spawned {
        child,
        tree: std::sync::Arc::new(Tree {
            pgid,
            _watchdog_pipe: write_end,
        }),
    })
}

/// A spawn nobody is waiting for: stop it at once.
pub fn discard(mut spawned: Spawned) {
    spawned.tree.kill();
    let _ = spawned.child.wait();
}

/// The waiter thread. Reports the leader's exit without reaping it, then reaps when
/// the controller says so, after its final group kill.
pub fn wait_and_reap(
    mut child: Child,
    tree: &Tree,
    exit_tx: watch::Sender<Option<ExitReport>>,
    reap_rx: std_mpsc::Receiver<()>,
    reaped_tx: oneshot::Sender<()>,
) {
    let report = wait_without_reaping(child.id());
    exit_tx.send_replace(Some(report));
    if reap_rx.recv().is_err() {
        // The controller is gone (the runtime shut down) without its final kill.
        // The leader is still unreaped, so the group is still ours.
        tree.kill();
    }
    let _ = child.wait();
    let _ = reaped_tx.send(());
}

fn wait_without_reaping(pid: u32) -> ExitReport {
    // SAFETY: siginfo_t is plain data; all-zero is a valid value.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    loop {
        // SAFETY: `info` is a valid out-pointer; WNOWAIT leaves the child waitable.
        let rc = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if rc == 0 {
            break;
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(format!("waiting for the agent failed: {error}"));
        }
    }
    #[cfg(target_os = "linux")]
    // SAFETY: waitid succeeded with WEXITED, so si_status is set.
    let status = unsafe { info.si_status() };
    #[cfg(target_os = "macos")]
    let status = info.si_status;
    Ok(match info.si_code {
        libc::CLD_EXITED => ExitInfo {
            code: Some(status),
            signal: None,
        },
        _ => ExitInfo {
            code: None,
            signal: Some(status),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    #[test]
    fn the_watchdog_also_fires_when_kyomi_is_gone_but_its_pipe_leaked() {
        // Kyomi stand-in: a process that ends by itself after a moment.
        let mut kyomi = Command::new("/bin/sleep").arg("1").spawn().expect("stand-in");
        // The watchdog, with a stdin pipe whose write end this test keeps open
        // forever: the leaked-write-end case, in which EOF never comes.
        let mut watchdog = Command::new("/bin/sh")
            .args(["-c", WATCHDOG_SCRIPT, "wd", &kyomi.id().to_string()])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .expect("watchdog");
        let _leaked_write_end = watchdog.stdin.take();
        let mut victim = Command::new("/bin/sleep")
            .arg("300")
            .process_group(watchdog.id() as i32)
            .spawn()
            .expect("victim");
        std::thread::sleep(Duration::from_millis(300));
        assert!(watchdog.try_wait().expect("wait").is_none(), "fired too early");
        assert!(victim.try_wait().expect("wait").is_none(), "fired too early");

        kyomi.wait().expect("stand-in ends");
        let deadline = Instant::now() + Duration::from_secs(10);
        while victim.try_wait().expect("wait").is_none() {
            assert!(Instant::now() < deadline, "the watchdog did not notice Kyomi's end");
            std::thread::sleep(Duration::from_millis(50));
        }
        let status = watchdog.wait().expect("watchdog ends too");
        assert!(!status.success());
    }
}
