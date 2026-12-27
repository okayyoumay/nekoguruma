//! The agent's tests capture the operational log of the thread they run on through this one
//! helper, so that a test that asserts what was or was not logged sees every event its thread
//! emits.
//!
//! `tracing` caches, per call site, whether any subscriber wants its events. While only one
//! dispatcher is registered, a call site first reached on a thread that has no subscriber (another
//! test's thread, running beside this one) is cached as wanted by nobody, for every thread, and a
//! test that captures on its own thread then misses that call site's events. A [`Capture`]
//! therefore keeps a second dispatcher registered for as long as it lives, so that each call site
//! is asked of every live dispatcher, and rebuilds the cache once its own subscriber is the
//! thread's default, for the call sites already cached before it.

use std::io;
use std::sync::{Arc, Mutex};

use tracing_subscriber::fmt::MakeWriter;

/// A buffer the formatted events are written to.
#[derive(Clone, Default)]
pub(crate) struct Log(Arc<Mutex<Vec<u8>>>);

impl Log {
    /// What has been written so far.
    pub(crate) fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap_or_else(|e| e.into_inner())).into_owned()
    }
}

impl io::Write for Log {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for Log {
    type Writer = Log;

    fn make_writer(&'a self) -> Log {
        self.clone()
    }
}

/// The events of this thread at `level` and above, formatted without colours, for as long as it
/// lives.
pub(crate) struct Capture {
    log: Log,
    _guard: tracing::subscriber::DefaultGuard,
    _second: tracing::Dispatch,
}

impl Capture {
    /// What has been logged so far.
    pub(crate) fn text(&self) -> String {
        self.log.text()
    }

    /// The buffer, which outlives the capture.
    pub(crate) fn log(&self) -> Log {
        self.log.clone()
    }
}

/// Starts capturing this thread's events at `level` and above.
pub(crate) fn capture(level: tracing::Level) -> Capture {
    let log = Log::default();
    // Registered before the capturing subscriber, so that no call site is ever cached while the
    // capturing one is the only dispatcher.
    let second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(log.clone())
            .with_ansi(false)
            .without_time()
            .with_max_level(level)
            .finish(),
    );
    tracing::callsite::rebuild_interest_cache();
    Capture {
        log,
        _guard: guard,
        _second: second,
    }
}
