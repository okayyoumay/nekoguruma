//! The worker's route to the vendor library (ADR-519).
//!
//! [`NativeApi`] owns the library handle. The service keeps it in an
//! `Arc<Mutex<NativeApi>>` (the `api` fence of ADR-110) and reaches the library
//! through [`NativeApi::call`], which takes the work as a closure over the handle.

use std::ops::{Deref, DerefMut};

use j2534_0404::J2534Api0404;

/// Owner of the loaded J2534 library handle.
pub(crate) struct NativeApi {
    api: J2534Api0404,
}

impl NativeApi {
    /// Takes ownership of a loaded library handle.
    pub(crate) fn new(api: J2534Api0404) -> Self {
        Self { api }
    }

    /// Runs `f` against the library handle and returns its result.
    ///
    /// The closure runs to completion before the returned future resolves, and
    /// it may run on any thread: a caller must not rely on it running on the
    /// calling thread. `&mut self` keeps one guard's sequence of calls atomic
    /// across awaits.
    #[expect(
        dead_code,
        reason = "no call site uses `call` yet; they move to it from the `Deref` bridge"
    )]
    pub(crate) async fn call<R, F>(&mut self, f: F) -> R
    where
        F: FnOnce(&J2534Api0404) -> R + Send + 'static,
        R: Send + 'static,
    {
        f(&self.api)
    }
}

/// Lets existing call sites use the handle directly while they move to
/// [`NativeApi::call`] one module at a time.
impl Deref for NativeApi {
    type Target = J2534Api0404;

    fn deref(&self) -> &J2534Api0404 {
        &self.api
    }
}

/// See the [`Deref`] impl: a bridge for call sites that have not moved to `call`.
impl DerefMut for NativeApi {
    fn deref_mut(&mut self) -> &mut J2534Api0404 {
        &mut self.api
    }
}
