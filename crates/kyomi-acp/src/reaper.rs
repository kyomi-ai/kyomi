// SPDX-License-Identifier: AGPL-3.0-or-later

//! `DATA_DIR/acp/running.json` and the reaper (design §3.4, §4.5), macOS and Linux.
//!
//! If Kyomi crashes or is killed, nothing kills an agent's descendants (Linux
//! `PDEATHSIG` reaches only the direct child; macOS has nothing). So before each
//! spawn a record is written, and at the next start the reaper kills what the
//! records of dead Kyomi instances left behind.
//!
//! Processes are identified **positively, by the spawn marker**
//! ([`SPAWN_MARKER_VAR`]) in their environment, never by pid or process group alone:
//! both are recycled. A process is killed only if its marker equals a dead owner's
//! `spawn_id` and it started no earlier than that record was written; or if it is in
//! the process group of a live process that meets that test (a live member keeps the
//! group id from being recycled). The second rule matters on macOS, which hides the
//! environment of system binaries such as `/bin/sh`.
//!
//! This is only the backstop. The primary guarantee is the per-agent watchdog in
//! [`crate::process`], which kills the group when Kyomi dies, however it dies.
//!
//! Two Kyomi instances can run at once and share `DATA_DIR`, so every read and write
//! of `running.json` happens under an exclusive `flock` on `running.lock`, and an
//! instance only ever removes its own records.

use std::collections::HashMap;
use std::fs::File;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::SPAWN_MARKER_VAR;
use crate::now_ms;
use crate::procinfo;

const FILE_VERSION: u32 = 1;
const RECORDS_FILE: &str = "running.json";
const LOCK_FILE: &str = "running.lock";

/// How much earlier than its record a process may appear to have started and still
/// count as started after it. Linux derives start times from the boot time, which is
/// known to the second only.
const START_TOLERANCE_MS: i64 = 2_000;

#[derive(Debug, thiserror::Error)]
pub enum ReaperError {
    #[error("{} could not be accessed: {source}", path.display())]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{} is not a valid running-agents file: {reason}", path.display())]
    Invalid { path: PathBuf, reason: String },
    #[error("could not read this process's start time")]
    NoOwnStartTime,
    #[error("could not list processes: {0}")]
    ListProcesses(std::io::Error),
}

/// One agent spawn, written before the process exists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SpawnRecord {
    pub spawn_id: String,
    pub recorded_at: i64,
    pub owner_pid: u32,
    pub owner_start_time: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct RecordsFile {
    version: u32,
    records: Vec<SpawnRecord>,
}

/// What a reaper pass did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReapReport {
    /// Pids that were sent SIGKILL.
    pub killed: Vec<u32>,
    /// Records of dead owners that were removed.
    pub records_removed: usize,
}

/// The shared record file, as one Kyomi instance sees it.
#[derive(Debug, Clone)]
pub(crate) struct RunningRegistry {
    dir: PathBuf,
    owner_pid: u32,
    owner_start_time: u64,
}

struct FlockGuard(File);

impl Drop for FlockGuard {
    fn drop(&mut self) {
        // Closing the descriptor releases the lock; the explicit unlock is for clarity.
        // SAFETY: the fd is owned by `self.0` and open.
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

impl RunningRegistry {
    /// The registry in `<data_dir>/acp/`, owned by this process.
    pub(crate) fn new(data_dir: &Path) -> Result<Self, ReaperError> {
        let pid = std::process::id();
        let start = procinfo::start_of(pid).ok_or(ReaperError::NoOwnStartTime)?;
        Ok(Self::with_owner(data_dir, pid, start.stamp))
    }

    pub(crate) fn with_owner(data_dir: &Path, owner_pid: u32, owner_start_time: u64) -> Self {
        Self {
            dir: data_dir.join("acp"),
            owner_pid,
            owner_start_time,
        }
    }

    fn records_path(&self) -> PathBuf {
        self.dir.join(RECORDS_FILE)
    }

    fn io_error(&self, path: &Path) -> impl FnOnce(std::io::Error) -> ReaperError {
        let path = path.to_path_buf();
        move |source| ReaperError::Io { path, source }
    }

    /// Appends a record for a spawn that is about to happen, fsynced before this
    /// returns. The caller then starts the process with `KYOMI_ACP_SPAWN=<spawn_id>`.
    pub(crate) fn record_spawn(&self) -> Result<SpawnRecord, ReaperError> {
        let record = SpawnRecord {
            spawn_id: uuid::Uuid::new_v4().to_string(),
            recorded_at: now_ms(),
            owner_pid: self.owner_pid,
            owner_start_time: self.owner_start_time,
        };
        self.insert(record.clone())?;
        Ok(record)
    }

    pub(crate) fn insert(&self, record: SpawnRecord) -> Result<(), ReaperError> {
        self.update(|records| records.push(record))
    }

    /// Removes this instance's record for `spawn_id`. Other instances' records are
    /// left alone.
    pub(crate) fn remove(&self, spawn_id: &str) -> Result<(), ReaperError> {
        let owner = (self.owner_pid, self.owner_start_time);
        self.update(|records| {
            records.retain(|r| {
                !(r.spawn_id == spawn_id && (r.owner_pid, r.owner_start_time) == owner)
            })
        })
    }

    #[cfg(test)]
    pub(crate) fn records(&self) -> Result<Vec<SpawnRecord>, ReaperError> {
        let _lock = self.lock()?;
        self.read_records()
    }

    /// Kills the processes left behind by instances of Kyomi that are no longer
    /// running, and removes their records. Run it at host start, before any agent is
    /// spawned. A record whose owner is alive (another running instance) is left alone.
    pub(crate) fn reap_orphans(&self) -> Result<ReapReport, ReaperError> {
        let _lock = self.lock()?;
        let records = self.read_records()?;
        let dead: HashMap<String, i64> = records
            .iter()
            .filter(|r| !owner_alive(r))
            .map(|r| (r.spawn_id.clone(), r.recorded_at))
            .collect();
        if dead.is_empty() {
            return Ok(ReapReport::default());
        }

        let own_pid = std::process::id();
        // SAFETY: getpgrp has no preconditions.
        let own_pgid = unsafe { libc::getpgrp() } as u32;
        let pids = procinfo::list_pids().map_err(ReaperError::ListProcesses)?;

        // Pass 1: the processes whose marker names a dead owner's spawn.
        let mut marked: Vec<(u32, procinfo::ProcStart)> = Vec::new();
        for &pid in &pids {
            if pid == own_pid {
                continue;
            }
            let Some(start) = procinfo::start_of(pid) else {
                continue;
            };
            // Unreadable (another user's, or a system binary on macOS) or unmarked.
            let Some(marker) = procinfo::env_var_of(pid, SPAWN_MARKER_VAR) else {
                continue;
            };
            let Some(recorded_at) = marker.to_str().and_then(|m| dead.get(m)) else {
                continue;
            };
            if start.wall_ms + START_TOLERANCE_MS < *recorded_at {
                continue;
            }
            marked.push((pid, start));
        }

        // Pass 2: a group with a live, verified, marked member is ours, and its other
        // members are too, including system binaries whose environment is hidden. The
        // live member keeps the group id from being recycled.
        let mut killed = Vec::new();
        let mut group_of: HashMap<u32, u32> = HashMap::new();
        for &pid in &pids {
            if let Some(pgid) = procinfo::pgid_of(pid) {
                group_of.insert(pid, pgid);
            }
        }
        let still_marked =
            |(pid, start): &(u32, procinfo::ProcStart)| procinfo::start_of(*pid) == Some(*start);
        let mut groups: HashMap<u32, Vec<(u32, procinfo::ProcStart)>> = HashMap::new();
        for entry in &marked {
            if let Some(&pgid) = group_of.get(&entry.0)
                && pgid != own_pgid
            {
                groups.entry(pgid).or_default().push(*entry);
            }
        }
        for (pgid, pins) in &groups {
            if !pins.iter().any(still_marked) {
                continue;
            }
            for (&pid, &g) in &group_of {
                if g == *pgid && pid != own_pid && !pins.iter().any(|(p, _)| *p == pid) {
                    kill_group_member(pid, *pgid, &mut killed);
                }
            }
        }
        for entry in &marked {
            // The pid must still be the process we inspected.
            if still_marked(entry) {
                kill_pid(entry.0, &mut killed);
            }
        }

        let remaining: Vec<SpawnRecord> = records
            .into_iter()
            .filter(|r| !dead.contains_key(&r.spawn_id))
            .collect();
        let removed = dead.len();
        self.write_records(&remaining)?;
        Ok(ReapReport {
            killed,
            records_removed: removed,
        })
    }

    fn update(&self, change: impl FnOnce(&mut Vec<SpawnRecord>)) -> Result<(), ReaperError> {
        let _lock = self.lock()?;
        let mut records = self.read_records()?;
        change(&mut records);
        self.write_records(&records)
    }

    fn lock(&self) -> Result<FlockGuard, ReaperError> {
        crate::fsutil::create_private_dir(&self.dir).map_err(self.io_error(&self.dir))?;
        let path = self.dir.join(LOCK_FILE);
        let file = File::options()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(self.io_error(&path))?;
        loop {
            // SAFETY: the fd is open and owned by `file`.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
                return Ok(FlockGuard(file));
            }
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                return Err(ReaperError::Io { path, source: error });
            }
        }
    }

    fn read_records(&self) -> Result<Vec<SpawnRecord>, ReaperError> {
        let path = self.records_path();
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(self.io_error(&path)(e)),
        };
        let file: RecordsFile =
            serde_json::from_str(&text).map_err(|e| ReaperError::Invalid {
                path: path.clone(),
                reason: e.to_string(),
            })?;
        if file.version != FILE_VERSION {
            return Err(ReaperError::Invalid {
                path,
                reason: format!("version {} is not supported", file.version),
            });
        }
        Ok(file.records)
    }

    fn write_records(&self, records: &[SpawnRecord]) -> Result<(), ReaperError> {
        let path = self.records_path();
        let body = serde_json::to_vec_pretty(&RecordsFile {
            version: FILE_VERSION,
            records: records.to_vec(),
        })
        .map_err(|e| ReaperError::Invalid {
            path: path.clone(),
            reason: e.to_string(),
        })?;
        crate::fsutil::write_atomic(&path, &body).map_err(self.io_error(&path))
    }
}

/// Kills `pid` if it is still in process group `pgid`. The group list is a snapshot,
/// and a pid can have been reused by an unrelated process since: the group is checked
/// again immediately before the signal.
fn kill_group_member(pid: u32, pgid: u32, killed: &mut Vec<u32>) {
    if procinfo::pgid_of(pid) == Some(pgid) {
        kill_pid(pid, killed);
    }
}

fn kill_pid(pid: u32, killed: &mut Vec<u32>) {
    // SAFETY: plain syscall on a pid verified moments ago, or on a member of a group
    // pinned by a verified process.
    if unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) } == 0 {
        killed.push(pid);
    }
}

/// `true` when a live process has the record's owner pid and start time.
fn owner_alive(record: &SpawnRecord) -> bool {
    procinfo::start_of(record.owner_pid).map(|s| s.stamp) == Some(record.owner_start_time)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    /// A dead owner: a pid that exited, so no live process has that pid and stamp.
    fn dead_owner() -> (u32, u64) {
        (u32::MAX - 7, 12345)
    }

    /// A process this test started, which reports its own death through `try_wait`
    /// (a killed child stays a zombie, and a zombie still answers `kill(pid, 0)`).
    ///
    /// It is a copy of this test binary asked to sleep, not `/bin/sleep`: macOS does
    /// not show the environment of system (SIP) binaries, so the spawn marker can only
    /// be read from other programs.
    struct Sleeper(std::process::Child);

    impl Sleeper {
        fn start(marker: Option<&str>) -> Self {
            let mut command = Command::new(std::env::current_exe().expect("exe"));
            command
                .args(["--exact", "reaper::tests::sleeper_helper", "--nocapture"])
                .env("KYOMI_REAPER_TEST_SLEEP", "1")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .process_group(0);
            if let Some(marker) = marker {
                command.env(SPAWN_MARKER_VAR, marker);
            }
            Self(command.spawn().expect("start sleeper"))
        }

        fn pid(&self) -> u32 {
            self.0.id()
        }

        fn alive(&mut self) -> bool {
            self.0.try_wait().expect("try_wait").is_none()
        }

        fn wait_until_dead(&mut self) {
            let deadline = Instant::now() + Duration::from_secs(10);
            while self.alive() {
                assert!(Instant::now() < deadline, "the process was not killed");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    impl Drop for Sleeper {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// Not a test: the body of the processes `Sleeper` starts.
    #[test]
    fn sleeper_helper() {
        if kyomi_core::env_vars::var_os(kyomi_core::env_name!("KYOMI_REAPER_TEST_SLEEP")).is_some() {
            std::thread::sleep(Duration::from_secs(300));
        }
    }

    fn registry(dir: &Path) -> RunningRegistry {
        RunningRegistry::new(dir).expect("registry")
    }

    fn record(spawn_id: &str, recorded_at: i64, owner: (u32, u64)) -> SpawnRecord {
        SpawnRecord {
            spawn_id: spawn_id.into(),
            recorded_at,
            owner_pid: owner.0,
            owner_start_time: owner.1,
        }
    }

    #[test]
    fn a_marked_grandchild_whose_leader_is_dead_is_killed() {
        let dir = tempfile::tempdir().expect("dir");
        let reg = registry(dir.path());
        reg.insert(record("spawn-A", now_ms() - 1000, dead_owner())).expect("insert");
        let mut marked = Sleeper::start(Some("spawn-A"));
        assert!(marked.alive());

        let report = reg.reap_orphans().expect("reap");
        assert!(report.killed.contains(&marked.pid()), "{report:?}");
        assert_eq!(report.records_removed, 1);
        marked.wait_until_dead();
        assert!(reg.records().expect("records").is_empty());
    }

    #[test]
    fn system_binaries_in_the_group_of_a_marked_process_are_killed_too() {
        // macOS hides the environment of /bin/sleep, so it carries no readable
        // marker; its group has a live marked member, which is enough.
        let dir = tempfile::tempdir().expect("dir");
        let reg = registry(dir.path());
        reg.insert(record("spawn-G", now_ms() - 1000, dead_owner())).expect("insert");
        let mut leader = Sleeper::start(Some("spawn-G"));
        let mut sibling = Sleeper(
            Command::new("/bin/sleep")
                .arg("1000")
                .process_group(leader.pid() as i32)
                .spawn()
                .expect("start sleep"),
        );
        let mut elsewhere = Sleeper(Command::new("/bin/sleep").arg("1000").spawn().expect("sleep"));

        let report = reg.reap_orphans().expect("reap");
        assert!(report.killed.contains(&sibling.pid()), "{report:?}");
        leader.wait_until_dead();
        sibling.wait_until_dead();
        // A system binary in another group has nothing to do with it.
        assert!(elsewhere.alive());
    }

    #[test]
    fn a_pid_that_left_the_group_since_the_snapshot_is_not_killed() {
        // The snapshot said `pid` was in group `pgid`; it is not (a reused pid).
        let mut bystander = Sleeper::start(None);
        let mut killed = Vec::new();
        let wrong_group = bystander.pid() + 1;
        kill_group_member(bystander.pid(), wrong_group, &mut killed);
        assert!(killed.is_empty());
        assert!(bystander.alive());
        // Its real group is accepted.
        let real_group = procinfo::pgid_of(bystander.pid()).expect("pgid");
        kill_group_member(bystander.pid(), real_group, &mut killed);
        assert_eq!(killed, vec![bystander.pid()]);
        bystander.wait_until_dead();
    }

    #[test]
    fn a_process_without_the_marker_is_left_alone() {
        // A recycled pid or group: same ids as a record, but not marked.
        let dir = tempfile::tempdir().expect("dir");
        let reg = registry(dir.path());
        reg.insert(record("spawn-B", now_ms() - 1000, dead_owner())).expect("insert");
        let mut unmarked = Sleeper::start(None);
        let mut other_marker = Sleeper::start(Some("some-other-spawn"));

        let report = reg.reap_orphans().expect("reap");
        assert!(report.killed.is_empty(), "{report:?}");
        assert!(unmarked.alive() && other_marker.alive());
        // The record of the dead owner is still removed.
        assert_eq!(report.records_removed, 1);
    }

    #[test]
    fn a_marker_older_than_its_record_is_left_alone() {
        let dir = tempfile::tempdir().expect("dir");
        let reg = registry(dir.path());
        let mut marked = Sleeper::start(Some("spawn-C"));
        // The record claims to have been written an hour after the process started.
        reg.insert(record("spawn-C", now_ms() + 3_600_000, dead_owner())).expect("insert");

        let report = reg.reap_orphans().expect("reap");
        assert!(report.killed.is_empty(), "{report:?}");
        assert!(marked.alive());
    }

    #[test]
    fn a_record_whose_owner_is_alive_is_left_alone() {
        let dir = tempfile::tempdir().expect("dir");
        let reg = registry(dir.path());
        // The owner is this very test process, still running.
        let mut marked = Sleeper::start(Some("spawn-D"));
        let me = procinfo::start_of(std::process::id()).expect("own start");
        reg.insert(record("spawn-D", now_ms() - 1000, (std::process::id(), me.stamp)))
            .expect("insert");

        let report = reg.reap_orphans().expect("reap");
        assert_eq!(report, ReapReport::default());
        assert!(marked.alive());
        assert_eq!(reg.records().expect("records").len(), 1);
    }

    #[test]
    fn an_owner_pid_reused_by_another_process_counts_as_dead() {
        let dir = tempfile::tempdir().expect("dir");
        let reg = registry(dir.path());
        let mut marked = Sleeper::start(Some("spawn-E"));
        // Our own pid, but not our start time: that process is a different one.
        reg.insert(record("spawn-E", now_ms() - 1000, (std::process::id(), 1))).expect("insert");
        let report = reg.reap_orphans().expect("reap");
        assert!(report.killed.contains(&marked.pid()), "{report:?}");
        marked.wait_until_dead();
    }

    #[test]
    fn record_spawn_then_remove_only_touches_this_owner() {
        let dir = tempfile::tempdir().expect("dir");
        let reg = registry(dir.path());
        let other = RunningRegistry::with_owner(dir.path(), dead_owner().0, dead_owner().1);
        let mine = reg.record_spawn().expect("record");
        let theirs = other.record_spawn().expect("other record");
        assert_eq!(reg.records().expect("records").len(), 2);
        // Removing the other instance's record through this instance does nothing.
        reg.remove(&theirs.spawn_id).expect("remove foreign");
        assert_eq!(reg.records().expect("records").len(), 2);
        reg.remove(&mine.spawn_id).expect("remove own");
        assert_eq!(reg.records().expect("records"), vec![theirs]);
    }

    #[test]
    fn concurrent_writers_do_not_lose_records() {
        let dir = tempfile::tempdir().expect("dir");
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let path = dir.path().to_path_buf();
                std::thread::spawn(move || {
                    // Each thread has its own registry value, as separate
                    // instances would; the lock is on the shared file.
                    let reg = RunningRegistry::new(&path).expect("registry");
                    for _ in 0..25 {
                        reg.record_spawn().expect("record");
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().expect("join");
        }
        let reg = registry(dir.path());
        let records = reg.records().expect("records");
        assert_eq!(records.len(), 200);
        let mut ids: Vec<_> = records.iter().map(|r| r.spawn_id.clone()).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), 200);
    }

    #[test]
    fn concurrent_writers_in_separate_processes_do_not_lose_records() {
        // Real processes, as two desktop instances would be: re-run this test binary
        // as a writer.
        if let Ok(dir) = kyomi_core::env_vars::var(kyomi_core::env_name!("KYOMI_REAPER_TEST_WRITER_DIR")) {
            let reg = RunningRegistry::new(Path::new(&dir)).expect("registry");
            for _ in 0..25 {
                reg.record_spawn().expect("record");
            }
            return;
        }
        let dir = tempfile::tempdir().expect("dir");
        let exe = std::env::current_exe().expect("exe");
        let children: Vec<_> = (0..4)
            .map(|_| {
                Command::new(&exe)
                    .args([
                        "--exact",
                        "reaper::tests::concurrent_writers_in_separate_processes_do_not_lose_records",
                    ])
                    .env("KYOMI_REAPER_TEST_WRITER_DIR", dir.path())
                    .stdout(Stdio::null())
                    .spawn()
                    .expect("spawn writer")
            })
            .collect();
        for mut child in children {
            assert!(child.wait().expect("wait").success());
        }
        assert_eq!(registry(dir.path()).records().expect("records").len(), 100);
    }

    #[test]
    fn a_corrupt_records_file_is_an_error_and_is_left_alone() {
        let dir = tempfile::tempdir().expect("dir");
        let reg = registry(dir.path());
        std::fs::create_dir_all(dir.path().join("acp")).expect("mkdir");
        std::fs::write(dir.path().join("acp/running.json"), "garbage").expect("write");
        assert!(matches!(reg.record_spawn(), Err(ReaperError::Invalid { .. })));
        assert!(matches!(reg.reap_orphans(), Err(ReaperError::Invalid { .. })));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("acp/running.json")).expect("read"),
            "garbage"
        );
    }

    #[test]
    fn nothing_to_do_without_records() {
        let dir = tempfile::tempdir().expect("dir");
        assert_eq!(registry(dir.path()).reap_orphans().expect("reap"), ReapReport::default());
    }
}
