// SPDX-License-Identifier: AGPL-3.0-or-later

//! Unix process-tree ownership: a process group, observed with `waitid(WNOWAIT)`,
//! and a watchdog that kills the group if Kyomi dies.
//!
//! # The watchdog
//!
//! Nothing kills an agent's descendants when Kyomi crashes or is SIGKILLed: Linux
//! `PDEATHSIG` reaches only the direct child and macOS has no equivalent. And the
//! spawn-marker reaper cannot see processes whose environment macOS hides (system
//! binaries such as `/bin/sh`). So every agent gets a watchdog, forked inside the
//! agent's own pre-exec step: it stays in the agent's process group, holds the read
//! end of a pipe whose write end only Kyomi holds, and on EOF (Kyomi is gone for any
//! reason) SIGKILLs the whole group. Between `fork` and `_exit` it calls only
//! async-signal-safe functions. It ignores SIGTERM and SIGHUP so the graceful phase of
//! a stop cannot take it away; only the group SIGKILL does, and that is also how it
//! ends in every normal stop.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command};
use std::sync::mpsc as std_mpsc;

use tokio::sync::{oneshot, watch};

use super::ExitInfo;

/// Unix has a graceful phase: SIGTERM to the group, then SIGKILL.
pub const GRACEFUL: bool = true;

/// The agent's process group. The agent leads it (`process_group(0)`), so the group
/// id is the leader's pid.
pub struct Tree {
    pgid: libc::pid_t,
    /// The write end of the watchdog's pipe. Closed when the tree is dropped, which
    /// happens only after the leader is reaped and the group is dead.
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
            // not yet close-on-exec; all of this crate's spawns are serialized on one
            // thread, which keeps its own children out of that moment.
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

/// The watchdog body. Runs in the forked child: async-signal-safe calls only.
///
/// # Safety
/// Must be called only in a freshly forked child, which never returns from it.
unsafe fn watchdog(read_fd: libc::c_int, max_fd: libc::c_int) -> ! {
    // SAFETY (whole body): each call is async-signal-safe and takes plain integers.
    unsafe {
        libc::signal(libc::SIGTERM, libc::SIG_IGN);
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
        // Hold nothing of Kyomi's: not its sockets, files or locks, and not the
        // write end of our own pipe, which would keep it from ever reaching EOF.
        let mut fd = 0;
        while fd < max_fd {
            if fd != read_fd {
                libc::close(fd);
            }
            fd += 1;
        }
        let mut byte = 0u8;
        loop {
            let n = libc::read(read_fd, (&mut byte as *mut u8).cast(), 1);
            if n == 0 {
                // Kyomi is gone. The group is ours (we are in it), so kill it all,
                // watchdog included.
                libc::killpg(libc::getpgrp(), libc::SIGKILL);
                libc::_exit(0);
            }
            if n < 0 && *errno_location() != libc::EINTR {
                // The guarantee is lost and there is nothing safe left to do.
                libc::_exit(1);
            }
        }
    }
}

#[cfg(target_os = "linux")]
unsafe fn errno_location() -> *mut libc::c_int {
    // SAFETY: always valid for the calling thread.
    unsafe { libc::__errno_location() }
}

#[cfg(target_os = "macos")]
unsafe fn errno_location() -> *mut libc::c_int {
    // SAFETY: always valid for the calling thread.
    unsafe { libc::__error() }
}

/// Runs on the `acp-spawner` thread.
pub fn spawn(command: &mut Command) -> std::io::Result<Spawned> {
    command.process_group(0);
    let (read_end, write_end) = cloexec_pipe()?;
    let read_fd = read_end.as_raw_fd();
    // SAFETY: sysconf has no preconditions.
    let max_fd = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) }.clamp(256, 1 << 20) as libc::c_int;
    #[cfg(target_os = "linux")]
    // SAFETY: `getpid` is async-signal-safe and has no preconditions.
    let parent = unsafe { libc::getpid() };
    // SAFETY: the closure calls only async-signal-safe functions (`prctl`, `getppid`,
    // `fork`, and what `watchdog` documents) and allocates nothing.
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
                0 => watchdog(read_fd, max_fd),
                _ => Ok(()),
            }
        });
    }
    let child = command.spawn()?;
    // The watchdog and the agent hold the read end now; Kyomi keeps only the write end.
    drop(read_end);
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
    exit_tx: watch::Sender<Option<ExitInfo>>,
    reap_rx: std_mpsc::Receiver<()>,
    reaped_tx: oneshot::Sender<()>,
) {
    let info = wait_without_reaping(child.id());
    exit_tx.send_replace(Some(info));
    if reap_rx.recv().is_err() {
        // The controller is gone (the runtime shut down) without its final kill.
        // The leader is still unreaped, so the group is still ours.
        tree.kill();
    }
    let _ = child.wait();
    let _ = reaped_tx.send(());
}

fn wait_without_reaping(pid: u32) -> ExitInfo {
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
        if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return ExitInfo {
                code: None,
                signal: None,
            };
        }
    }
    #[cfg(target_os = "linux")]
    // SAFETY: waitid succeeded with WEXITED, so si_status is set.
    let status = unsafe { info.si_status() };
    #[cfg(target_os = "macos")]
    let status = info.si_status;
    match info.si_code {
        libc::CLD_EXITED => ExitInfo {
            code: Some(status),
            signal: None,
        },
        _ => ExitInfo {
            code: None,
            signal: Some(status),
        },
    }
}
