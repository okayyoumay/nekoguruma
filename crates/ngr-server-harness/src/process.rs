//! Child processes: waiting for one to end within a bound, and ending one a test left running.

use std::io::Read;
use std::process::{Child, ExitStatus, Output};
use std::sync::mpsc::Receiver;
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
            let _ = child.wait();
            panic!("process {} did not exit within {limit:?}", child.id());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Waits up to `limit` for `child` to end and returns its status and captured output; its
/// standard input, if piped, is closed first. Kills it and panics when it is still running then,
/// and panics when something else still holds its output open.
pub fn wait_output(mut child: Child, limit: Duration) -> Output {
    let deadline = Instant::now() + limit;
    drop(child.stdin.take());
    let stdout = read_to_end_aside(child.stdout.take());
    let stderr = read_to_end_aside(child.stderr.take());
    let status = wait_exit(&mut child, limit);
    let id = child.id();
    let collect = |output: Receiver<std::io::Result<Vec<u8>>>| {
        // A second at least, for the readers of a child that ended at the last moment.
        let left = deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_secs(1));
        output
            .recv_timeout(left)
            .unwrap_or_else(|_| panic!("process {id} left its output open beyond {limit:?}"))
            .unwrap_or_else(|e| panic!("read the output of process {id}: {e}"))
    };
    Output {
        status,
        stdout: collect(stdout),
        stderr: collect(stderr),
    }
}

/// Reads `pipe` to its end on a thread of its own; no pipe reads as empty.
fn read_to_end_aside(
    pipe: Option<impl Read + Send + 'static>,
) -> Receiver<std::io::Result<Vec<u8>>> {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let read = pipe.map_or(Ok(0), |mut pipe| pipe.read_to_end(&mut bytes));
        // The receiver is gone once the caller has given up.
        let _ = sender.send(read.map(|_| bytes));
    });
    receiver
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

/// Sends SIGKILL to the process group `child` leads. `child` must not have been reaped: until
/// then the group's id, which is its own, cannot be another process's or group's. A group with
/// no member left is not an error.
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

/// Whether `child` has ended, leaving it unreaped, so that its id is still its own. `child` must
/// not have been reaped.
#[cfg(unix)]
#[expect(
    unsafe_code,
    reason = "libc FFI: std has no wait that leaves the child unreaped (ADR-502)"
)]
pub(crate) fn has_exited(child: &Child) -> std::io::Result<bool> {
    // SAFETY: `siginfo_t` is a plain C structure, for which all zero bytes are a value.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: `waitid` writes `info` alone, which lives across the call.
    let result = unsafe {
        libc::waitid(
            libc::P_PID,
            child.id(),
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if result != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // With `WNOHANG`, a child that still runs leaves the structure as it was.
    Ok(info.si_signo != 0)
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

#[cfg(all(test, unix))]
mod tests {
    use std::io::Read;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::process::{Command, Stdio};
    use std::time::Duration;

    use super::wait_output;

    /// A child that outlives the limit is ended: the other end of its standard output sees the
    /// end of the stream only once it is gone.
    #[test]
    fn a_child_past_the_limit_is_killed() {
        let (mut ours, theirs) = UnixStream::pair().unwrap();
        ours.set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        let child = Command::new("sleep")
            .arg("60")
            .stdout(Stdio::from(OwnedFd::from(theirs)))
            .spawn()
            .unwrap();
        let waited = std::panic::catch_unwind(|| wait_output(child, Duration::from_millis(100)));
        waited.expect_err("the wait gives up");
        assert_eq!(ours.read(&mut [0]).expect("the child is gone"), 0);
    }
}
