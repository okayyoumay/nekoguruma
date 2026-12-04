//! Network faults for tests (design 13.4, ADR-522). Built only into a debug agent.
//!
//! When `NGR_AGENT_NET_FAULT_FILE` names a file, every connection [`super::LoopbackPorts`] opens
//! goes through [`FaultStream`], and the file says which faults are on. A test rewrites the file
//! while the agent runs. Each line is `<port> cut`, `<port> delay <milliseconds>` or the same with
//! `*` for every port; blank lines and lines starting with `#` are ignored. A missing or empty
//! file means no fault. A line the parser does not take is ignored with a warning, so a test's
//! typo shows in the agent's log.
//!
//! - **cut**: a connect to the port is refused, and a connection that is open fails its next
//!   read, write or flush with a reset. A connection that failed stays failed after the line is
//!   removed, as a reset connection does; the agent must dial again.
//! - **delay**: each read and each write on a connection to the port waits that long before it
//!   is done, so the peer sees a slow link. With several lines for a port, the longest delay
//!   counts, and a cut wins over a delay.
//!
//! The file is read at most once per [`REREAD`] per connection, on that connection's I/O, and a
//! read that waits on the peer is woken every [`REREAD`] to look again, so a change takes effect
//! within about that time, on an idle connection too.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use super::Stream;

/// The variable that names the fault file.
pub(crate) const FAULT_FILE_VAR: &str = "NGR_AGENT_NET_FAULT_FILE";

/// How long a connection keeps what it read from the file.
pub(crate) const REREAD: Duration = Duration::from_millis(20);

/// The fault file `var` names, when it names one (a non-empty value).
pub(crate) fn fault_file(var: &dyn Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    var(FAULT_FILE_VAR)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// What the file says about one port.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Fault {
    pub(crate) cut: bool,
    pub(crate) delay: Duration,
}

/// The faults of the file's text for `port`.
pub(crate) fn parse(text: &str, port: u16) -> Fault {
    let mut fault = Fault::default();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let words: Vec<&str> = line.split_whitespace().collect();
        let applies = match words.first() {
            Some(&"*") => true,
            Some(word) => match word.parse::<u16>() {
                Ok(p) => p == port,
                Err(_) => {
                    tracing::warn!(line, "a network fault line names no port; it is ignored");
                    continue;
                }
            },
            None => continue,
        };
        match words.get(1..) {
            Some(["cut"]) => fault.cut |= applies,
            Some(["delay", ms]) => match ms.parse::<u64>() {
                Ok(ms) if applies => fault.delay = fault.delay.max(Duration::from_millis(ms)),
                Ok(_) => {}
                Err(_) => {
                    tracing::warn!(line, "a network fault delay is not a number; it is ignored")
                }
            },
            _ => tracing::warn!(
                line,
                "a network fault line is not understood; it is ignored"
            ),
        }
    }
    fault
}

/// Reads the file; a file that cannot be read means no fault.
fn read(file: &Path, port: u16) -> Fault {
    match std::fs::read_to_string(file) {
        Ok(text) => parse(&text, port),
        Err(_) => Fault::default(),
    }
}

/// Whether a connect to `port` is refused now.
pub(crate) fn refuses(file: &Path, port: u16) -> bool {
    read(file, port).cut
}

/// What a connection last read from the file, and when.
struct Seen {
    fault: Fault,
    at: Instant,
}

/// One direction of a connection: when its operation under way started waiting, and the timer
/// that wakes it to look at the file again.
#[derive(Default)]
struct Direction {
    since: Option<Instant>,
    tick: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl Direction {
    /// Wakes the task within `wait` (at most [`REREAD`]): `Pending` once a timer is armed.
    fn wake_within(&mut self, cx: &mut Context<'_>, wait: Duration) -> Poll<()> {
        let wait = wait.min(REREAD);
        loop {
            let tick = self
                .tick
                .get_or_insert_with(|| Box::pin(tokio::time::sleep(wait)));
            if tick.as_mut().poll(cx).is_pending() {
                return Poll::Pending;
            }
            self.tick = None;
        }
    }

    /// The operation is done: the next one waits afresh.
    fn done(&mut self) {
        self.since = None;
        self.tick = None;
    }
}

/// A connection whose I/O obeys the fault file.
pub(crate) struct FaultStream {
    inner: Stream,
    file: PathBuf,
    port: u16,
    seen: Option<Seen>,
    /// The connection was cut; it fails from now on.
    broken: bool,
    read: Direction,
    write: Direction,
}

fn reset() -> io::Error {
    io::Error::new(
        io::ErrorKind::ConnectionReset,
        "the connection was cut by a test fault (ADR-522)",
    )
}

impl FaultStream {
    pub(crate) fn new(inner: Stream, file: PathBuf, port: u16) -> FaultStream {
        FaultStream {
            inner,
            file,
            port,
            seen: None,
            broken: false,
            read: Direction::default(),
            write: Direction::default(),
        }
    }

    fn fault(&mut self) -> Fault {
        match &self.seen {
            Some(s) if s.at.elapsed() < REREAD => s.fault,
            _ => {
                let fault = read(&self.file, self.port);
                self.seen = Some(Seen {
                    fault,
                    at: Instant::now(),
                });
                fault
            }
        }
    }

    /// Fails a cut connection, and holds the operation under way until the delay the file names
    /// now has passed since it began waiting: `Ready` when it may go ahead. While it waits, the
    /// task is woken every [`REREAD`] at most, so a cut, or a delay shortened or lifted, applies
    /// to an operation that is already waiting.
    fn gate(&mut self, cx: &mut Context<'_>, reading: bool) -> Poll<io::Result<()>> {
        let fault = self.fault();
        if fault.cut {
            self.broken = true;
        }
        if self.broken {
            return Poll::Ready(Err(reset()));
        }
        let direction = if reading {
            &mut self.read
        } else {
            &mut self.write
        };
        let waited = direction.since.get_or_insert_with(Instant::now).elapsed();
        if waited >= fault.delay {
            return Poll::Ready(Ok(()));
        }
        ready!(direction.wake_within(cx, fault.delay - waited));
        Poll::Pending
    }
}

impl AsyncRead for FaultStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        ready!(self.gate(cx, true))?;
        match Pin::new(&mut self.inner).poll_read(cx, buf) {
            Poll::Ready(result) => {
                // This read is done (data, an end or an error): the next one waits again.
                self.read.done();
                Poll::Ready(result)
            }
            // Nothing from the peer yet: come back within `REREAD`, so that a cut written
            // meanwhile fails this read although no byte arrives.
            Poll::Pending => {
                ready!(self.read.wake_within(cx, REREAD));
                Poll::Pending
            }
        }
    }
}

impl AsyncWrite for FaultStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        ready!(self.gate(cx, false))?;
        match Pin::new(&mut self.inner).poll_write(cx, buf) {
            Poll::Ready(result) => {
                self.write.done();
                Poll::Ready(result)
            }
            // The peer does not take more yet: look at the file again meanwhile.
            Poll::Pending => {
                ready!(self.write.wake_within(cx, REREAD));
                Poll::Pending
            }
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.fault().cut || self.broken {
            self.broken = true;
            return Poll::Ready(Err(reset()));
        }
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests;
