// SPDX-License-Identifier: AGPL-3.0-or-later

//! Checking on processes, shared by every test crate that starts agents.

use std::time::{Duration, Instant};

pub fn alive(pid: u32) -> bool {
    // SAFETY: signal 0 only probes for existence. A zombie still counts as alive,
    // so `false` means the process is gone and reaped.
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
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
