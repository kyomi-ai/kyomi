// SPDX-License-Identifier: AGPL-3.0-or-later

//! Reading other processes' start time and environment, for the reaper (design §4.5).
//!
//! Linux reads `/proc`; macOS uses `proc_pidinfo` and `sysctl(KERN_PROCARGS2)`.
//! Every function returns `None`/an empty value for a process that is gone or that
//! this user may not inspect: such a process is not ours and is skipped.

use std::ffi::OsString;

/// When a process started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcStart {
    /// Identifies this process among those that ever had its pid: equal stamps mean
    /// the same process. Not comparable with wall-clock time.
    pub stamp: u64,
    /// Start time as milliseconds since the Unix epoch.
    pub wall_ms: i64,
}

/// Wall-clock now as milliseconds since the Unix epoch.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(target_os = "linux")]
pub use linux::{env_var_of, list_pids, live_pgid_of, pgid_of, start_of};
#[cfg(target_os = "macos")]
pub use macos::{env_var_of, list_pids, live_pgid_of, pgid_of, start_of};

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::os::unix::ffi::OsStringExt;

    pub fn list_pids() -> std::io::Result<Vec<u32>> {
        Ok(std::fs::read_dir("/proc")?
            .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
            .collect())
    }

    pub fn start_of(pid: u32) -> Option<ProcStart> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // The command name is in parentheses and may contain spaces and parentheses;
        // everything after the last ')' is plain fields, starting at field 3 (state).
        let after = &stat[stat.rfind(')')? + 1..];
        let ticks: u64 = after.split_whitespace().nth(19)?.parse().ok()?;
        let btime: i64 = std::fs::read_to_string("/proc/stat")
            .ok()?
            .lines()
            .find_map(|l| l.strip_prefix("btime ")?.trim().parse().ok())?;
        // SAFETY: sysconf has no preconditions.
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        if hz <= 0 {
            return None;
        }
        Some(ProcStart {
            stamp: ticks,
            wall_ms: btime * 1000 + (ticks as i64 * 1000) / hz,
        })
    }

    pub fn pgid_of(pid: u32) -> Option<u32> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let after = &stat[stat.rfind(')')? + 1..];
        // Fields after the command name: state, ppid, pgrp.
        after.split_whitespace().nth(2)?.parse().ok()
    }

    /// Like [`pgid_of`], but `None` for a zombie (or dead) process: it can no longer
    /// run, fork or be signalled to any effect, and stays only until its parent reaps it.
    pub fn live_pgid_of(pid: u32) -> Option<u32> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let after = &stat[stat.rfind(')')? + 1..];
        let mut fields = after.split_whitespace();
        let state = fields.next()?;
        if state.starts_with('Z') || state.starts_with('X') {
            return None;
        }
        fields.nth(1)?.parse().ok()
    }

    pub fn env_var_of(pid: u32, name: &str) -> Option<OsString> {
        let environ = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
        let prefix = format!("{name}=").into_bytes();
        environ
            .split(|b| *b == 0)
            .find_map(|entry| entry.strip_prefix(prefix.as_slice()))
            .map(|value| OsString::from_vec(value.to_vec()))
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use std::os::unix::ffi::OsStringExt;

    pub fn list_pids() -> std::io::Result<Vec<u32>> {
        // SAFETY: a null buffer asks for the byte count only.
        let bytes = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
        if bytes <= 0 {
            return Err(std::io::Error::last_os_error());
        }
        // Room for processes that start between the two calls.
        let capacity = bytes as usize / size_of::<libc::c_int>() + 64;
        let mut pids = vec![0 as libc::c_int; capacity];
        // SAFETY: the buffer is `capacity` ints and its byte size is passed.
        let written = unsafe {
            libc::proc_listallpids(
                pids.as_mut_ptr().cast(),
                (capacity * size_of::<libc::c_int>()) as libc::c_int,
            )
        };
        if written <= 0 {
            return Err(std::io::Error::last_os_error());
        }
        pids.truncate(written as usize / size_of::<libc::c_int>());
        Ok(pids.into_iter().filter(|p| *p > 0).map(|p| p as u32).collect())
    }

    pub fn start_of(pid: u32) -> Option<ProcStart> {
        let info = bsdinfo(pid)?;
        Some(ProcStart {
            stamp: info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec,
            wall_ms: (info.pbi_start_tvsec * 1000 + info.pbi_start_tvusec / 1000) as i64,
        })
    }

    pub fn pgid_of(pid: u32) -> Option<u32> {
        Some(bsdinfo(pid)?.pbi_pgid)
    }

    /// `p_stat` value of a zombie (`SZOMB`).
    const SZOMB: u32 = 5;

    /// Like [`pgid_of`], but `None` for a zombie: it can no longer run, fork or be
    /// signalled to any effect, and stays only until its parent reaps it.
    pub fn live_pgid_of(pid: u32) -> Option<u32> {
        let info = bsdinfo(pid)?;
        (info.pbi_status != SZOMB).then_some(info.pbi_pgid)
    }

    fn bsdinfo(pid: u32) -> Option<libc::proc_bsdinfo> {
        // SAFETY: proc_bsdinfo is plain data; all-zero is a valid value.
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
        // SAFETY: the buffer is one proc_bsdinfo and its size is passed.
        let got = unsafe {
            libc::proc_pidinfo(
                pid as libc::c_int,
                libc::PROC_PIDTBSDINFO,
                0,
                (&mut info as *mut libc::proc_bsdinfo).cast(),
                size,
            )
        };
        (got == size).then_some(info)
    }

    pub fn env_var_of(pid: u32, name: &str) -> Option<OsString> {
        let raw = procargs2(pid)?;
        let prefix = format!("{name}=").into_bytes();
        environment_of_procargs2(&raw)
            .into_iter()
            .find_map(|entry| entry.strip_prefix(prefix.as_slice()))
            .map(|value| OsString::from_vec(value.to_vec()))
    }

    fn procargs2(pid: u32) -> Option<Vec<u8>> {
        let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as libc::c_int];
        let mut size: libc::size_t = 0;
        // SAFETY: a null output buffer asks for the size only.
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as libc::c_uint,
                std::ptr::null_mut(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 || size == 0 {
            return None;
        }
        // The data can grow between the calls.
        let mut buf = vec![0u8; size + 4096];
        let mut size = buf.len();
        // SAFETY: `buf` is `size` bytes.
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as libc::c_uint,
                buf.as_mut_ptr().cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 {
            return None;
        }
        buf.truncate(size);
        Some(buf)
    }

    /// `KERN_PROCARGS2` layout: `argc: i32`, the executable path, NUL padding, `argc`
    /// NUL-terminated arguments, then NUL-terminated `NAME=value` strings.
    pub(super) fn environment_of_procargs2(raw: &[u8]) -> Vec<&[u8]> {
        let Some(head) = raw.get(..4) else {
            return Vec::new();
        };
        let argc = i32::from_ne_bytes([head[0], head[1], head[2], head[3]]).max(0) as usize;
        let mut rest = &raw[4..];
        // Executable path, then its padding.
        let Some(end) = rest.iter().position(|b| *b == 0) else {
            return Vec::new();
        };
        rest = &rest[end..];
        let pad = rest.iter().take_while(|b| **b == 0).count();
        rest = &rest[pad..];
        for _ in 0..argc {
            let Some(end) = rest.iter().position(|b| *b == 0) else {
                return Vec::new();
            };
            rest = &rest[end + 1..];
        }
        rest.split(|b| *b == 0)
            .take_while(|entry| !entry.is_empty())
            .collect()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn procargs2_environment_is_found_after_the_arguments() {
            let mut raw = 2i32.to_ne_bytes().to_vec();
            raw.extend_from_slice(b"/bin/sh\0\0\0");
            raw.extend_from_slice(b"sh\0-c\0");
            raw.extend_from_slice(b"A=1\0KYOMI_ACP_SPAWN=abc\0\0\0");
            let env = environment_of_procargs2(&raw);
            assert_eq!(env, vec![b"A=1".as_slice(), b"KYOMI_ACP_SPAWN=abc".as_slice()]);
        }

        #[test]
        fn a_truncated_buffer_has_no_environment() {
            assert!(environment_of_procargs2(&[1, 0]).is_empty());
            assert!(environment_of_procargs2(&3i32.to_ne_bytes()).is_empty());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_process_has_a_start_time_just_before_now() {
        let me = std::process::id();
        let start = start_of(me).expect("own start time");
        let now = now_ms();
        assert!(start.wall_ms <= now + 2000, "{} vs {now}", start.wall_ms);
        assert!(start.wall_ms > now - 24 * 3600 * 1000);
        assert_eq!(start_of(me), Some(start), "stable across reads");
    }

    #[test]
    fn this_process_is_listed_and_its_environment_is_readable() {
        assert!(list_pids().expect("pids").contains(&std::process::id()));
        // Our own environment as of exec: PATH is virtually always set.
        let path = kyomi_core::env_vars::var_os(kyomi_core::env_name!("PATH")).expect("PATH");
        assert_eq!(env_var_of(std::process::id(), "PATH"), Some(path));
        assert_eq!(env_var_of(std::process::id(), "KYOMI_NOT_SET_ANYWHERE"), None);
    }

    #[test]
    fn this_process_has_a_process_group() {
        // SAFETY: getpgrp has no preconditions.
        let mine = unsafe { libc::getpgrp() } as u32;
        assert_eq!(pgid_of(std::process::id()), Some(mine));
        assert_eq!(pgid_of(u32::MAX - 1), None);
    }

    #[test]
    fn a_gone_pid_is_none() {
        // Pids are bounded well below u32::MAX on both platforms.
        assert_eq!(start_of(u32::MAX - 1), None);
        assert_eq!(env_var_of(u32::MAX - 1, "PATH"), None);
    }
}
