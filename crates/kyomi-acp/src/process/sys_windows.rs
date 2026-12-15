// SPDX-License-Identifier: AGPL-3.0-or-later

//! Windows process-tree ownership: a Job Object with `KILL_ON_JOB_CLOSE`.
//!
//! The process must be in the job before it runs any code, or a grandchild it starts
//! at once escapes the job. So it is created suspended, assigned, then resumed.

use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::process::{Child, Command};
use std::sync::mpsc as std_mpsc;

use tokio::sync::{oneshot, watch};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, OpenThread, ResumeThread, THREAD_SUSPEND_RESUME,
};

use super::{ExitInfo, ExitReport};

/// Windows has no graceful phase: the whole job is terminated.
pub const GRACEFUL: bool = false;

/// A job is terminated in one step, so one attempt is enough.
pub const KILL_ATTEMPTS: usize = 1;
pub const KILL_SETTLE: std::time::Duration = std::time::Duration::from_millis(0);

/// The agent's Job Object. Closing the last handle kills every process in it.
pub struct Tree {
    // Stored as an integer so the type is plainly `Send + Sync`.
    job: usize,
}

pub struct Spawned {
    pub child: Child,
    pub tree: std::sync::Arc<Tree>,
}

impl Tree {
    /// No graceful phase on Windows.
    pub fn terminate(&self) {}

    /// Terminates every process in the job, atomically: nothing can escape it.
    pub fn only_leader_left(&self) -> bool {
        true
    }

    /// Same as [`kill`](Self::kill): a job is terminated in one step.
    pub fn kill_until_clear(&self) {
        self.kill();
    }

    /// Terminates every process in the job.
    pub fn kill(&self) {
        // SAFETY: `job` is a job handle owned by this value until it is dropped.
        unsafe {
            TerminateJobObject(self.job as HANDLE, 1);
        }
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        // SAFETY: the handle is owned by this value and closed exactly once.
        unsafe {
            CloseHandle(self.job as HANDLE);
        }
    }
}

fn new_job() -> std::io::Result<Tree> {
    // SAFETY: null attributes and name create an unnamed job with default security.
    let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if job.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    let tree = Tree { job: job as usize };
    // SAFETY: plain data; all-zero is a valid value.
    let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: `info` is a valid JOBOBJECT_EXTENDED_LIMIT_INFORMATION of the size passed.
    let ok = unsafe {
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(tree)
}

/// Resumes the (single) suspended thread of a process created with `CREATE_SUSPENDED`.
/// std does not expose the thread handle, so the thread is found by snapshot.
fn resume_main_thread(pid: u32) -> std::io::Result<()> {
    // SAFETY: documented Win32 calls with valid arguments; every handle opened here is
    // closed before returning.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error());
        }
        let mut entry: THREADENTRY32 = std::mem::zeroed();
        entry.dwSize = size_of::<THREADENTRY32>() as u32;
        let mut more = Thread32First(snapshot, &mut entry);
        let mut resumed = false;
        while more != 0 {
            if entry.th32OwnerProcessID == pid {
                let thread = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID);
                if thread.is_null() {
                    let error = std::io::Error::last_os_error();
                    CloseHandle(snapshot);
                    return Err(error);
                }
                let previous = ResumeThread(thread);
                CloseHandle(thread);
                if previous == u32::MAX {
                    let error = std::io::Error::last_os_error();
                    CloseHandle(snapshot);
                    return Err(error);
                }
                resumed = true;
                break;
            }
            more = Thread32Next(snapshot, &mut entry);
        }
        CloseHandle(snapshot);
        if resumed {
            Ok(())
        } else {
            Err(std::io::Error::other("the new process has no thread to resume"))
        }
    }
}

/// Runs on the `acp-spawner` thread.
pub fn spawn(command: &mut Command, _spawn_id: &str) -> std::io::Result<Spawned> {
    let tree = new_job()?;
    command.creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW);
    let mut child = command.spawn()?;
    // SAFETY: both handles are valid; the child handle outlives the call.
    let assigned = unsafe { AssignProcessToJobObject(tree.job as HANDLE, child.as_raw_handle() as HANDLE) };
    if assigned == 0 {
        let error = std::io::Error::last_os_error();
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    if let Err(error) = resume_main_thread(child.id()) {
        tree.kill();
        let _ = child.wait();
        return Err(error);
    }
    Ok(Spawned {
        child,
        tree: std::sync::Arc::new(tree),
    })
}

/// A spawn nobody is waiting for: stop it at once.
pub fn discard(mut spawned: Spawned) {
    spawned.tree.kill();
    let _ = spawned.child.wait();
}

/// The waiter thread. There is no reaping on Windows; the shape matches Unix so the
/// controller is shared.
pub fn wait_and_reap(
    mut child: Child,
    _tree: &Tree,
    exit_tx: watch::Sender<Option<ExitReport>>,
    reap_rx: std_mpsc::Receiver<()>,
    reaped_tx: oneshot::Sender<()>,
) {
    let report = child
        .wait()
        .map(|status| ExitInfo {
            code: status.code(),
            signal: None,
        })
        .map_err(|error| format!("waiting for the agent failed: {error}"));
    exit_tx.send_replace(Some(report));
    // Either way (told to, or the controller is gone) there is nothing left to do.
    let _ = reap_rx.recv();
    let _ = reaped_tx.send(());
}
