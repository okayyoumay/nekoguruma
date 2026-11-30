//! The loaded library's entry points together with the lock the `serialized-calls` feature adds
//! (ADR-517).

#[cfg(not(feature = "serialized-calls"))]
use std::marker::PhantomData;
use std::ops::Deref;
#[cfg(feature = "serialized-calls")]
use std::sync::{Mutex, MutexGuard};

use iso22900_sys::bindings::DPduApiSys;

#[cfg(feature = "serialized-calls")]
use crate::events::in_event_callback;

/// The entry points of a loaded D-PDU API library. Dereferences to them.
///
/// With the `serialized-calls` feature it also holds the lock that lets one thread at a time
/// into the library; without it the type is the entry points alone.
pub(crate) struct Library {
    sys: DPduApiSys,
    #[cfg(feature = "serialized-calls")]
    lock: Mutex<()>,
}

impl Library {
    pub(crate) fn new(sys: DPduApiSys) -> Self {
        Self {
            sys,
            #[cfg(feature = "serialized-calls")]
            lock: Mutex::new(()),
        }
    }

    /// Returns the guard to hold across one library call.
    ///
    /// Without the `serialized-calls` feature the guard holds nothing. With it, the guard holds
    /// the lock, except on a thread that is inside an event callback: that thread may call only
    /// `PDUGetEventItem` and `PDUDestroyItem` of the item it returned, and the thread holding the
    /// lock may be in a library call that waits for the callback, so waiting for the lock there
    /// could deadlock.
    pub(crate) fn call_guard(&self) -> CallGuard<'_> {
        #[cfg(feature = "serialized-calls")]
        {
            if in_event_callback() {
                return CallGuard { _held: None };
            }
            // The mutex guards no data (`()`), so a panic of an earlier holder left nothing
            // inconsistent in it and the poisoned lock is taken as it is.
            CallGuard {
                _held: Some(self.lock.lock().unwrap_or_else(|e| e.into_inner())),
            }
        }
        #[cfg(not(feature = "serialized-calls"))]
        {
            CallGuard { _held: PhantomData }
        }
    }
}

impl Deref for Library {
    type Target = DPduApiSys;

    fn deref(&self) -> &DPduApiSys {
        &self.sys
    }
}

/// Held while one library call runs; see [`Library::call_guard`].
pub(crate) struct CallGuard<'a> {
    #[cfg(feature = "serialized-calls")]
    _held: Option<MutexGuard<'a, ()>>,
    #[cfg(not(feature = "serialized-calls"))]
    _held: PhantomData<&'a ()>,
}
