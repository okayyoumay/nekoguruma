//! The reconnection delay of the control channel session (design 5.3, ADR-471).
//!
//! The delay starts at 1 second. Every wait that is taken doubles it, up to 60 seconds. It goes
//! back to 1 second only when a connection lived 60 seconds, counted from `hello` to the last
//! frame received (never to the end, so a silent tail does not count), and a refusal that wants
//! the cap sets it to 60 seconds. The control channel's wait is the delay with jitter
//! ([`Backoff::wait_jittered`], ADR-520 item 5): a uniform share of 50 to 100 percent of it, so
//! that the agents a server restart disconnects at once do not all come back at once. A longer
//! `Retry-After` is never shortened by it.

use std::time::Duration;

use tokio::time::Instant;

/// The first delay, and the one a connection that lived long enough returns to.
pub(crate) const INITIAL: Duration = Duration::from_secs(1);
/// The longest delay.
pub(crate) const CAP: Duration = Duration::from_secs(60);
/// How long a connection must have lived, from `hello` to its last frame, for the delay to
/// reset.
pub(crate) const LIVED: Duration = Duration::from_secs(60);

#[derive(Debug)]
pub(crate) struct Backoff {
    delay: Duration,
}

impl Backoff {
    pub(crate) fn new() -> Self {
        Self { delay: INITIAL }
    }

    /// The delay the next wait uses.
    pub(crate) fn delay(&self) -> Duration {
        self.delay
    }

    /// After a wait was taken: double, up to the cap.
    pub(crate) fn after_wait(&mut self) {
        self.delay = (self.delay * 2).min(CAP);
    }

    /// A connection lived long enough.
    pub(crate) fn reset(&mut self) {
        self.delay = INITIAL;
    }

    /// A refusal that backs off to the cap.
    pub(crate) fn cap(&mut self) {
        self.delay = CAP;
    }

    /// How long the next wait is: the delay, or a longer `Retry-After` the server named.
    pub(crate) fn wait(&self, retry_after_secs: Option<u32>) -> Duration {
        match retry_after_secs {
            Some(secs) => self.delay.max(Duration::from_secs(u64::from(secs))),
            None => self.delay,
        }
    }

    /// The control channel's wait (ADR-520 item 5): [`jittered`] delay, or a longer `Retry-After`
    /// the server named, which the jitter never shortens. `draw` is a uniform random `u32`.
    pub(crate) fn wait_jittered(&self, retry_after_secs: Option<u32>, draw: u32) -> Duration {
        let wait = jittered(self.delay, draw);
        match retry_after_secs {
            Some(secs) => wait.max(Duration::from_secs(u64::from(secs))),
            None => wait,
        }
    }
}

/// `delay` scaled by a share between 50 and 100 percent: `draw` 0 gives half of it, `u32::MAX`
/// all of it, and the values between them are spread evenly.
pub(crate) fn jittered(delay: Duration, draw: u32) -> Duration {
    let half = delay / 2;
    let nanos = (delay - half).as_nanos() * u128::from(draw) / u128::from(u32::MAX);
    // The product is at most the remaining half, which came from a `Duration`.
    let extra = Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX));
    half + extra
}

/// A uniform random `u32` from the operating system's source, for [`Backoff::wait_jittered`].
/// When the source fails the draw is `u32::MAX`, the wait without jitter: a failed draw never
/// shortens a wait.
pub(crate) fn random_draw() -> u32 {
    match shared_crypto::random_32() {
        Ok(bytes) => u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
        Err(error) => {
            tracing::debug!(%error, "no random draw for the reconnection jitter; waiting the whole delay");
            u32::MAX
        }
    }
}

/// Whether a connection lived: from `hello` to the last frame received.
pub(crate) fn lived(hello_at: Instant, last_frame_at: Instant) -> bool {
    last_frame_at.saturating_duration_since(hello_at) >= LIVED
}
