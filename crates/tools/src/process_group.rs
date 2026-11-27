//! Killing a whole process group, needed to stop `bash -c` and its children.
#![allow(unsafe_code)]

use std::sync::atomic::{AtomicI32, Ordering};

use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;

/// Kills the process group `pgid` with `SIGKILL` when dropped, unless disarmed.
///
/// The agent loop drops a tool future on cancel, so the kill must live in
/// `Drop`. `kill_on_drop` alone stops only the shell, not its children.
/// A job's pump and its table share one guard: the first kill, disarm or drop
/// takes the group, so no later one signals an id the system gave again.
pub struct GroupGuard {
    /// The group's id, or 0 once it was killed or disarmed.
    pgid: AtomicI32,
}

impl GroupGuard {
    /// Guards the group led by `pgid`, a child spawned with [`new_session`].
    pub fn new(pgid: i32) -> Self {
        Self {
            pgid: AtomicI32::new(pgid),
        }
    }

    /// Kills the group now and reports whether a process of it was there to
    /// get the signal. Later calls and the drop do nothing.
    pub fn kill(&self) -> bool {
        match self.pgid.swap(0, Ordering::Relaxed) {
            0 => false,
            pgid => killpg(Pid::from_raw(pgid), Signal::SIGKILL).is_ok(),
        }
    }

    /// Leaves the group running. Call it once the leader is reaped, because
    /// its id can then be reused by an unrelated group.
    pub fn disarm(&self) {
        self.pgid.store(0, Ordering::Relaxed);
    }
}

impl Drop for GroupGuard {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Reports whether the process `pid` exists. Signal 0 sends nothing.
#[cfg(test)]
pub fn alive(pid: i32) -> bool {
    nix::sys::signal::kill(Pid::from_raw(pid), None).is_ok()
}

/// Whether the process `pid` is gone within a second.
#[cfg(test)]
pub async fn gone(pid: i32) -> bool {
    for _ in 0..100 {
        if !alive(pid) {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    false
}

/// The pids a test command wrote to the file `pids` in `dir`, one per line,
/// once its last line is whole; empty when none came within five seconds.
#[cfg(test)]
pub async fn pids(dir: &std::path::Path) -> Vec<i32> {
    for _ in 0..500 {
        let text = tokio::fs::read_to_string(dir.join("pids"))
            .await
            .unwrap_or_default();
        if text.ends_with('\n') {
            return text
                .lines()
                .filter_map(|line| line.trim().parse().ok())
                .collect();
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    Vec::new()
}

/// Starts the command's child in a new session, which also makes it the
/// leader of a new process group.
///
/// A new session has no controlling terminal, so a prompt that opens
/// /dev/tty (ssh, sudo, git credentials) fails instead of waiting.
pub fn new_session(command: &mut tokio::process::Command) {
    // SAFETY: the hook runs in the forked child before exec and calls only
    // setsid, which is async-signal-safe and allocates nothing.
    unsafe {
        command.pre_exec(|| {
            nix::unistd::setsid()
                .map(drop)
                .map_err(std::io::Error::from)
        });
    }
}
