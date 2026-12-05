//! The worker's route to the vendor library (ADR-519).
//!
//! [`NativeApi`] owns one OS thread. The thread loads the library, runs every
//! native call and drops the library handle when the last [`NativeApi`] goes.
//! The service keeps it in an `Arc<Mutex<NativeApi>>` (the `api` fence of
//! ADR-110) and reaches the library through [`NativeApi::call`], which sends
//! the work as a closure over the handle.

use std::any::Any;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};

use j2534_0404::J2534Api0404;
use tokio::sync::{Mutex, MutexGuard, oneshot};

/// One unit of work for the native thread.
type Job = Box<dyn FnOnce(&J2534Api0404) + Send>;

/// Why [`NativeApi::spawn`] failed.
#[derive(Debug)]
pub(crate) enum NativeStartError {
    /// The operating system refused to start the thread.
    Thread(std::io::Error),
    /// The thread could not load the library.
    Load(j2534_0404::Error),
    /// Loading the library panicked; holds the panic's message.
    Panicked(String),
    /// The thread ended before it reported whether the load worked.
    Lost,
}

impl fmt::Display for NativeStartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Thread(e) => write!(f, "starting the native thread failed: {e}"),
            Self::Load(e) => write!(f, "loading the library failed: {e}"),
            Self::Panicked(message) => {
                write!(f, "loading the library panicked: {message}")
            }
            Self::Lost => f.write_str("the native thread ended before it loaded the library"),
        }
    }
}

impl std::error::Error for NativeStartError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Thread(e) => Some(e),
            Self::Load(e) => Some(e),
            Self::Panicked(_) | Self::Lost => None,
        }
    }
}

/// Handle to the thread that owns the loaded J2534 library.
///
/// Dropping it lets the thread finish the jobs already queued, drop the
/// library handle and end. Nothing joins the thread (ADR-519 item 6).
pub(crate) struct NativeApi {
    jobs: mpsc::Sender<Job>,
}

impl NativeApi {
    /// Starts the native thread, which loads the library at `path` itself, and
    /// waits, without holding a runtime worker, for the outcome of the load.
    pub(crate) async fn spawn(path: PathBuf) -> Result<Self, NativeStartError> {
        let (jobs, queue) = mpsc::channel::<Job>();
        let (ready_tx, ready_rx) = oneshot::channel::<Result<(), NativeStartError>>();
        std::thread::Builder::new()
            .name("j2534-ffi".to_owned())
            .spawn(move || {
                match catch_unwind(AssertUnwindSafe(|| J2534Api0404::from_path(&path))) {
                    Ok(Ok(api)) => {
                        let _ = ready_tx.send(Ok(()));
                        run_jobs(&api, &queue);
                    }
                    Ok(Err(e)) => {
                        let _ = ready_tx.send(Err(NativeStartError::Load(e)));
                    }
                    Err(payload) => {
                        let _ = ready_tx.send(Err(NativeStartError::Panicked(panic_message(
                            payload.as_ref(),
                        ))));
                    }
                }
            })
            .map_err(NativeStartError::Thread)?;
        match ready_rx.await {
            Ok(Ok(())) => Ok(Self { jobs }),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(NativeStartError::Lost),
        }
    }

    /// Moves an already loaded handle onto a new native thread. For tests that
    /// load the mock library themselves.
    #[cfg(test)]
    pub(crate) fn new(api: J2534Api0404) -> Self {
        let (jobs, queue) = mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name("j2534-ffi".to_owned())
            .spawn(move || run_jobs(&api, &queue))
            .expect("the operating system should start the native test thread");
        Self { jobs }
    }

    /// Runs `f` against the library handle on the native thread and returns
    /// its result.
    ///
    /// The closure runs on the native thread, never on the calling one. It runs
    /// to completion even if the returned future is dropped after its first
    /// poll, which is when the job is sent; its result is then discarded. A
    /// future dropped before that never submits the job. A panic in `f` is resumed here, and the thread survives
    /// it. `&mut self` keeps one guard's sequence of calls atomic across
    /// awaits.
    pub(crate) async fn call<R, F>(&mut self, f: F) -> R
    where
        F: FnOnce(&J2534Api0404) -> R + Send + 'static,
        R: Send + 'static,
    {
        let (reply, answer) = oneshot::channel::<Result<R, Box<dyn Any + Send>>>();
        let job: Job = Box::new(move |api| {
            let outcome = catch_unwind(AssertUnwindSafe(|| f(api)));
            // A caller that was dropped no longer wants the result.
            let _ = reply.send(outcome);
        });
        self.jobs
            .send(job)
            .expect("the native thread outlives every NativeApi that can queue a job");
        match answer.await {
            Ok(Ok(result)) => result,
            Ok(Err(payload)) => resume_unwind(payload),
            Err(_) => panic!("the native thread dropped a job without answering it"),
        }
    }
}

/// The library as one channel's poll task reaches it: the service's `api`
/// fence, refused once the service has closed that channel (ADR-524).
///
/// The service sets the flag when it drops the channel's [`PollStop`], which
/// every teardown does before it takes the `api` fence for PassThruDisconnect.
/// [`ChannelApi::lock`] reads the flag after it has the fence, so a poll task
/// that gets the fence after the disconnect sees the flag and makes no call
/// on the closed channel, or on a later channel the library gives the same
/// id.
#[derive(Clone)]
pub(crate) struct ChannelApi {
    api: Arc<Mutex<NativeApi>>,
    closed: Arc<AtomicBool>,
}

/// The service has closed the channel; no native call was made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ChannelClosed;

impl fmt::Display for ChannelClosed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the service has closed the channel")
    }
}

impl std::error::Error for ChannelClosed {}

impl From<ChannelClosed> for j2534_0404::Error {
    /// The status the library gives for a channel that is not open, with a
    /// description saying the service, not the library, refused the call.
    fn from(_: ChannelClosed) -> Self {
        Self::ApiStatus {
            code: j2534_0404::StatusCode(j2534_0404::ERR_INVALID_CHANNEL_ID),
            description: Some(ChannelClosed.to_string()),
        }
    }
}

impl ChannelApi {
    pub(crate) fn new(api: Arc<Mutex<NativeApi>>, closed: Arc<AtomicBool>) -> Self {
        Self { api, closed }
    }

    /// Takes the `api` fence, or refuses with [`ChannelClosed`] once the
    /// service has closed the channel.
    pub(crate) async fn lock(&self) -> Result<MutexGuard<'_, NativeApi>, ChannelClosed> {
        let guard = self.api.lock().await;
        if self.closed.load(Ordering::Acquire) {
            return Err(ChannelClosed);
        }
        Ok(guard)
    }

    /// The service-wide fence itself, for a test that holds it.
    #[cfg(test)]
    pub(crate) fn fence(&self) -> &Arc<Mutex<NativeApi>> {
        &self.api
    }
}

/// Held by the service for one channel's poll task. Dropping it ends the
/// task's `cancel` receiver and marks the channel closed for its
/// [`ChannelApi`].
pub(crate) struct PollStop {
    _cancel: oneshot::Sender<()>,
    closed: Arc<AtomicBool>,
}

impl PollStop {
    pub(crate) fn new(cancel: oneshot::Sender<()>, closed: Arc<AtomicBool>) -> Self {
        Self {
            _cancel: cancel,
            closed,
        }
    }

    /// A stop for a channel that has no poll task, for tests that build a
    /// `SharedChannel` by hand.
    #[cfg(test)]
    pub(crate) fn unattached() -> Self {
        Self::new(oneshot::channel().0, Arc::default())
    }
}

impl Drop for PollStop {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
    }
}

/// The text of a panic payload, for the usual `&str` and `String` payloads.
fn panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_owned()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "a panic with a payload that is not text".to_owned()
    }
}

/// Runs queued jobs until every sender is gone, then returns so the caller
/// drops the library handle on this thread.
fn run_jobs(api: &J2534Api0404, queue: &mpsc::Receiver<Job>) {
    while let Ok(job) = queue.recv() {
        job(api);
    }
}

/// Reads one of the mock library's per-thread call counters on the native
/// thread, the only thread whose calls it counts. `symbol` is the NUL-terminated
/// name of a `__mock_get_*_count_on_current_thread` export.
#[cfg(test)]
#[expect(
    unsafe_code,
    reason = "loads the mock library and looks up a `__mock_*` test-control symbol; libloading's `Library::new` and `get` are unsafe (ADR-502)"
)]
pub(crate) async fn mock_thread_counter(
    api: &tokio::sync::Mutex<NativeApi>,
    symbol: &'static [u8],
) -> usize {
    api.lock()
        .await
        .call(move |_| {
            let lib_path =
                j2534_0404_mock::mock_library_path().expect("mock cdylib should be built");
            // SAFETY: the mock cdylib exports every `*_count_on_current_thread` symbol with the
            // signature the `Symbol` type below declares, and `lib` stays loaded until the block
            // ends, so the symbol is valid for the call. The path names the file the service
            // loaded, so the loader returns the same loaded module.
            unsafe {
                let lib = j2534_0404_sys::libloading::Library::new(&lib_path)
                    .expect("mock library should be loadable");
                let f: j2534_0404_sys::libloading::Symbol<unsafe extern "system" fn() -> usize> =
                    lib.get(symbol)
                        .expect("the counter symbol should be exported");
                f()
            }
        })
        .await
}

#[cfg(test)]
mod channel_api_tests {
    use super::*;

    fn mock_fence() -> Arc<Mutex<NativeApi>> {
        let lib_path = j2534_0404_mock::mock_library_path().expect("mock cdylib should be built");
        let api = J2534Api0404::from_path(&lib_path).expect("mock cdylib should load");
        Arc::new(Mutex::new(NativeApi::new(api)))
    }

    /// The flag is read once the fence is held, not when the lock is asked
    /// for: a poll task already waiting behind a teardown's disconnect is
    /// refused when the fence reaches it (ADR-524).
    #[tokio::test]
    async fn a_lock_waiting_behind_the_close_is_refused_when_it_gets_the_fence() {
        let fence = mock_fence();
        let closed = Arc::new(AtomicBool::new(false));
        let stop = PollStop::new(oneshot::channel().0, Arc::clone(&closed));
        let channel = ChannelApi::new(Arc::clone(&fence), closed);
        assert!(
            channel.lock().await.is_ok(),
            "an open channel's lock should be granted"
        );

        // The teardown holds the fence for its disconnect.
        let teardown = fence.lock().await;
        let waiter = tokio::spawn(async move { channel.lock().await.map(drop) });
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        assert!(
            !waiter.is_finished(),
            "the poll task's lock should wait behind the teardown's fence"
        );
        drop(stop);
        drop(teardown);

        assert_eq!(
            waiter.await.expect("the waiting task should not panic"),
            Err(ChannelClosed),
            "a lock granted after the stop was dropped should be refused"
        );
    }

    /// A refused call reads, to the code that maps it, as the library's own
    /// answer for a channel that is not open, and says who refused it.
    #[test]
    fn a_refusal_maps_to_an_invalid_channel_status_naming_the_service() {
        let error = j2534_0404::Error::from(ChannelClosed);
        let j2534_0404::Error::ApiStatus { code, description } = error else {
            panic!("a refusal should map to an ApiStatus, got {error:?}");
        };
        assert_eq!(code.as_u32(), j2534_0404::ERR_INVALID_CHANNEL_ID);
        assert_eq!(
            description.as_deref(),
            Some("the service has closed the channel")
        );
    }
}
