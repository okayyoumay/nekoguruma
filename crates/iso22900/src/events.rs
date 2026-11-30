use std::{cell::Cell, collections::HashMap, ffi::c_void, sync::Mutex};

use iso22900_sys::bindings::{T_PDU_EVT_DATA, UNUM32};

use crate::{ComLogicalLinkHandle, EventNotification, EventNotificationType, ModuleHandle};

pub(crate) type EventCallback = Box<dyn FnMut(EventNotification) + Send + 'static>;

pub(crate) struct ApiTagContext {
    pub(crate) callbacks: Mutex<HashMap<(ModuleHandle, ComLogicalLinkHandle), EventCallback>>,
}

impl ApiTagContext {
    /// The address of this context, which names the instance that owns it. It is never null, so 0
    /// can mean "none"; it is only compared, never turned back into a pointer.
    pub(crate) fn id(&self) -> usize {
        std::ptr::from_ref(self).addr()
    }

    pub(crate) fn new() -> Self {
        Self {
            callbacks: Mutex::new(HashMap::new()),
        }
    }
}

thread_local! {
    /// The instance (see [`ApiTagContext::id`]) whose registered callback this thread is running,
    /// or 0 when it runs none.
    static IN_EVENT_CALLBACK_OF: Cell<usize> = const { Cell::new(0) };
}

/// Whether the calling thread is inside a callback of the instance `instance` (ISO 22900-2:2022
/// 8.2.4.2: the only API function the application may call there is `PDUGetEventItem`). A
/// callback of another instance does not count: it is another library load with its own rule.
pub(crate) fn in_event_callback_of(instance: usize) -> bool {
    IN_EVENT_CALLBACK_OF.get() == instance
}

/// Sets the instance [`in_event_callback_of`] reads for its lifetime and restores the earlier one
/// on drop.
struct InCallback {
    previous: usize,
}

impl InCallback {
    fn enter(instance: usize) -> Self {
        Self {
            previous: IN_EVENT_CALLBACK_OF.replace(instance),
        }
    }
}

impl Drop for InCallback {
    fn drop(&mut self) {
        IN_EVENT_CALLBACK_OF.set(self.previous);
    }
}

unsafe fn dispatch_event_callback(
    event_type: T_PDU_EVT_DATA,
    h_mod: UNUM32,
    h_cll: UNUM32,
    // Retained in the signature to mirror the native callback's own
    // parameter list (this fn is the shared body both calling-convention
    // trampolines below delegate to), but the value itself is unused: no
    // downstream reader exists for a CLL-scoped tag (ADR-204 removed the
    // gRPC-facing `cll_tag` field after confirming this).
    _p_cll_tag: *mut c_void,
    p_api_tag: *mut c_void,
) {
    if p_api_tag.is_null() {
        return;
    }

    // SAFETY: `p_api_tag` is non-null (checked above). The only tag this crate gives the library is
    // the pointer `DPduApi::new` passed to `PDUConstruct`: `Arc::as_ptr` of the `ApiTagContext`
    // in the `Arc` that `DPduApi` keeps until after `PDUDestruct`, and the
    // library hands that tag back unchanged to the registered callback. A shared reference is
    // enough: the only field is a `Mutex`, which is `Sync`.
    let context = unsafe { &*(p_api_tag as *const ApiTagContext) };

    let notification = EventNotification {
        event_type: EventNotificationType::from_raw(event_type),
        module_handle: ModuleHandle(h_mod),
        logical_link_handle: ComLogicalLinkHandle(h_cll),
    };

    if let Ok(mut callbacks) = context.callbacks.lock()
        && let Some(callback) =
            callbacks.get_mut(&(ModuleHandle(h_mod), ComLogicalLinkHandle(h_cll)))
    {
        let _in_callback = InCallback::enter(context.id());
        callback(notification);
    }
}

#[cfg(all(windows, target_arch = "x86"))]
pub(crate) unsafe extern "stdcall" fn event_callback_trampoline(
    event_type: T_PDU_EVT_DATA,
    h_mod: UNUM32,
    h_cll: UNUM32,
    p_cll_tag: *mut c_void,
    p_api_tag: *mut c_void,
) {
    // SAFETY: This is the stdcall variant of the callback, compiled only for Windows x86, where the
    // library's callback type is stdcall. The library calls it only through
    // `PDURegisterEventCallback` in `DPduApi::register_event_callback`, with the arguments the
    // callback signature names: the tag it received in `PDUConstruct` (a pointer to a live
    // `ApiTagContext`, or null, which `dispatch_event_callback` handles) and the link's own tag,
    // which is not read. The arguments are passed on unchanged.
    unsafe { dispatch_event_callback(event_type, h_mod, h_cll, p_cll_tag, p_api_tag) }
}

#[cfg(not(all(windows, target_arch = "x86")))]
pub(crate) unsafe extern "C" fn event_callback_trampoline(
    event_type: T_PDU_EVT_DATA,
    h_mod: UNUM32,
    h_cll: UNUM32,
    p_cll_tag: *mut c_void,
    p_api_tag: *mut c_void,
) {
    // SAFETY: The library calls this function only through `PDURegisterEventCallback` in
    // `DPduApi::register_event_callback`, with the arguments the callback signature names: the tag
    // it received in `PDUConstruct` (a pointer to a live `ApiTagContext`, or null, which
    // `dispatch_event_callback` handles) and the link's own tag, which is not read. The arguments
    // are passed on unchanged.
    unsafe { dispatch_event_callback(event_type, h_mod, h_cll, p_cll_tag, p_api_tag) }
}
