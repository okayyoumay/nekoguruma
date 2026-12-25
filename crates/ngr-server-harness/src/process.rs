//! Child processes: waiting for one to end within a bound, and ending one a test left running.

use std::process::{Child, ExitStatus, Output};
use std::time::{Duration, Instant};

/// Waits up to `limit` for `child` to end and returns how it ended; kills it and panics when it
/// is still running then.
pub fn wait_exit(child: &mut Child, limit: Duration) -> ExitStatus {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait().expect("ask whether the child has ended") {
            return status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("process {} did not exit within {limit:?}", child.id());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Waits up to `limit` for `child` to end and returns its status and captured output; panics
/// when it is still running then.
pub fn wait_output(child: Child, limit: Duration) -> Output {
    let id = child.id();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    match rx.recv_timeout(limit) {
        Ok(output) => output.unwrap_or_else(|e| panic!("wait for process {id}: {e}")),
        Err(_) => panic!("process {id} did not exit within {limit:?}"),
    }
}

/// The last 30 lines of a process's log.
pub fn log_tail(log: &str) -> String {
    let lines: Vec<&str> = log.lines().collect();
    lines[lines.len().saturating_sub(30)..].join("\n")
}

/// Sends SIGTERM to `child`, which must not have been reaped, so that its id is still its own.
#[cfg(unix)]
#[expect(
    unsafe_code,
    reason = "libc FFI with no safe std equivalent: `kill` sends a signal (ADR-502)"
)]
pub(crate) fn send_sigterm(child: &Child) {
    let Ok(pid) = libc::pid_t::try_from(child.id()) else {
        return;
    };
    // SAFETY: `kill` reads no memory of ours.
    unsafe {
        libc::kill(pid, libc::SIGTERM);
    }
}

/// Sends SIGKILL to the process group `child` leads. A group with no member left is not an
/// error; its id stays taken while it has one, so no stranger's group is signalled.
#[cfg(unix)]
#[expect(
    unsafe_code,
    reason = "libc FFI with no safe std equivalent: `killpg` sends a signal (ADR-502)"
)]
pub(crate) fn kill_group(child: &Child) {
    let Ok(group) = libc::pid_t::try_from(child.id()) else {
        return;
    };
    // SAFETY: `killpg` takes a process group id and a signal number and touches no memory.
    unsafe {
        libc::killpg(group, libc::SIGKILL);
    }
}

/// Kills and reaps the child when dropped, so that a failed assertion leaves none running.
#[derive(Debug)]
pub struct KillOnDrop(Child);

impl KillOnDrop {
    pub fn new(child: Child) -> KillOnDrop {
        KillOnDrop(child)
    }

    /// How the child ended, if it has.
    pub fn status(&mut self) -> Option<ExitStatus> {
        self.0.try_wait().expect("ask whether the child has ended")
    }

    /// Ends the child the way a service manager does (SIGTERM; elsewhere a kill) and waits up to
    /// 30 seconds for it.
    pub fn stop_with_sigterm(&mut self) -> ExitStatus {
        #[cfg(unix)]
        send_sigterm(&self.0);
        #[cfg(not(unix))]
        let _ = self.0.kill();
        wait_exit(&mut self.0, Duration::from_secs(30))
    }
}

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
