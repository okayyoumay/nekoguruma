//! The data items `PDUIoCtl` hands out are freed by `PDUDestroyItem` with the layout they were
//! allocated with, and a command that does not name an IO item type is refused with no output.
//!
//! This binary replaces the global allocator with one that records the size of every live
//! allocation made on the calling thread while tracking is on, so a free with another layout, a
//! free of memory the mock did not allocate and a leak all show.

#![allow(
    unsafe_code,
    reason = "a test of the mock's C ABI exports, and the tracking global allocator it needs (ADR-502)"
)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::HashMap;
use std::ptr::{self, NonNull};
use std::sync::Mutex;

use iso22900_mock::{PDUDestroyItem, PDUIoCtl};
use iso22900_sys::bindings::{E_PDU_ERROR, E_PDU_IT, PDU_DATA_ITEM, PDU_ITEM, UNUM32};

/// What the tracking allocator saw while it was on.
#[derive(Default)]
struct Ledger {
    /// Live allocations: address to size.
    live: HashMap<usize, usize>,
    /// Frees of an address that was not live, or with another size than it was allocated with.
    bad_frees: Vec<String>,
}

static LEDGER: Mutex<Option<Ledger>> = Mutex::new(None);

thread_local! {
    /// Whether this thread's allocations are recorded. Const-initialised, so reading it never
    /// allocates.
    static TRACKING: Cell<bool> = const { Cell::new(false) };
}

struct Tracking;

/// Runs `record` on the ledger unless this thread is not tracking or is already inside the
/// ledger (the ledger's own allocations are not recorded).
fn with_ledger(record: impl FnOnce(&mut Ledger)) {
    if !TRACKING.with(Cell::get) {
        return;
    }
    TRACKING.with(|t| t.set(false));
    if let Some(ledger) = LEDGER.lock().unwrap().as_mut() {
        record(ledger);
    }
    TRACKING.with(|t| t.set(true));
}

// SAFETY: every call forwards to `System` with the arguments it was given; the bookkeeping only
// reads the address and size.
unsafe impl GlobalAlloc for Tracking {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller's layout contract is passed on unchanged.
        let ptr = unsafe { System.alloc(layout) };
        with_ledger(|ledger| {
            ledger.live.insert(ptr as usize, layout.size());
        });
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        with_ledger(|ledger| match ledger.live.remove(&(ptr as usize)) {
            Some(size) if size == layout.size() => {}
            Some(size) => ledger.bad_frees.push(format!(
                "freed {} bytes of a {size}-byte allocation",
                layout.size()
            )),
            None => ledger.bad_frees.push(format!(
                "freed {} bytes at an address that was not live",
                layout.size()
            )),
        });
        // SAFETY: the pointer and layout are the caller's, passed on unchanged.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Tracking = Tracking;

/// What one `PDUIoCtl` followed by `PDUDestroyItem` did.
struct Outcome {
    ioctl: E_PDU_ERROR,
    /// The item type of the output, `None` when no output was written.
    output_type: Option<E_PDU_IT>,
    /// The result of `PDUDestroyItem`, `None` when there was nothing to destroy.
    destroy: Option<E_PDU_ERROR>,
    live_after: usize,
    bad_frees: Vec<String>,
}

/// Issues the command `id` with an input item of type `input` (none: no input item), destroys
/// the output item, and reports what the allocator saw. The calls allocate nothing else.
fn run(id: E_PDU_IT, input: Option<E_PDU_IT>) -> Outcome {
    // Only one run records at a time, as the ledger is shared.
    static SERIAL: Mutex<()> = Mutex::new(());
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut input_item = input.map(|item_type| PDU_DATA_ITEM {
        ItemType: item_type,
        pData: ptr::null_mut(),
    });
    let input_ptr = input_item.as_mut().map_or(ptr::null_mut(), ptr::from_mut);
    let mut output: *mut PDU_DATA_ITEM = ptr::null_mut();

    *LEDGER.lock().unwrap() = Some(Ledger::default());
    TRACKING.with(|t| t.set(true));
    // SAFETY: `input_ptr` is null or points to the live `input_item`, and `output` is a live
    // local valid for one pointer write.
    let ioctl = unsafe { PDUIoCtl(1001, 3001, id.0 as UNUM32, input_ptr, &mut output) };
    // An output counts only when the call succeeded and stored a pointer; a refusal leaves it
    // null, which the refusal tests check through `output_type`.
    let stored = NonNull::new(output);
    let (output_type, destroy) = match stored {
        Some(item) if ioctl == E_PDU_ERROR::PDU_STATUS_NOERROR => {
            // SAFETY: `PDUIoCtl` returned success and stored `item`, a data item it allocated
            // that nothing has freed yet.
            let output_type = unsafe { item.as_ref() }.ItemType;
            // SAFETY: `item` is that item, passed once and not used afterwards.
            let destroy = unsafe { PDUDestroyItem(item.as_ptr().cast::<PDU_ITEM>()) };
            (Some(output_type), Some(destroy))
        }
        Some(_) => panic!("PDUIoCtl stored an output item although it answered {ioctl:?}"),
        None => (None, None),
    };
    TRACKING.with(|t| t.set(false));

    let ledger = LEDGER.lock().unwrap().take().unwrap();
    Outcome {
        ioctl,
        output_type,
        destroy,
        live_after: ledger.live.len(),
        bad_frees: ledger.bad_frees,
    }
}

/// The IO item types: `PDU_IT_IO_UNUM32` through `PDU_IT_IO_TLS_CERTIFICATE`, and the vehicle
/// ID request through the entity status. The values are written inside `E_PDU_IT` so that they
/// take the integer type each target's bindings give it (`c_uint`, or `c_int` for MSVC).
const IO_ITEM_TYPES: [E_PDU_IT; 10] = [
    E_PDU_IT(4096),
    E_PDU_IT(4097),
    E_PDU_IT(4098),
    E_PDU_IT(4099),
    E_PDU_IT(4100),
    E_PDU_IT(4101),
    E_PDU_IT(6144),
    E_PDU_IT(6145),
    E_PDU_IT(6146),
    E_PDU_IT(6147),
];

#[test]
fn every_io_item_is_freed_with_the_layout_it_was_allocated_with() {
    for id in IO_ITEM_TYPES {
        for input in [None, Some(id)] {
            let outcome = run(id, input);
            let what = format!("command {id:?}, input {input:?}");
            assert_eq!(outcome.ioctl, E_PDU_ERROR::PDU_STATUS_NOERROR, "{what}");
            assert_eq!(outcome.output_type, Some(id), "{what}");
            assert_eq!(
                outcome.destroy,
                Some(E_PDU_ERROR::PDU_STATUS_NOERROR),
                "{what}"
            );
            assert_eq!(outcome.live_after, 0, "{what}: memory left live");
            assert!(
                outcome.bad_frees.is_empty(),
                "{what}: {:?}",
                outcome.bad_frees
            );
        }
    }
}

/// With an input item the output has the input's type, whatever the command id says.
#[test]
fn an_input_item_decides_the_output_type() {
    let outcome = run(E_PDU_IT(4100), Some(E_PDU_IT(6144)));
    assert_eq!(outcome.ioctl, E_PDU_ERROR::PDU_STATUS_NOERROR);
    assert_eq!(outcome.output_type, Some(E_PDU_IT(6144)));
    assert_eq!(outcome.live_after, 0);
    assert!(outcome.bad_frees.is_empty(), "{:?}", outcome.bad_frees);
}

/// A type that names another kind of item, such as a result, a status or a ComParam, would be
/// freed by `PDUDestroyItem` as that kind, so no output is made for it.
#[test]
fn a_command_that_is_not_an_io_item_type_is_refused_with_no_output() {
    for id in [
        0, 4095, 4102, 4352, 4608, 4864, 4865, 4866, 4867, 5120, 5376, 5632, 5888, 6148,
    ]
    .map(E_PDU_IT)
    {
        for input in [None, Some(id)] {
            let outcome = run(id, input);
            let what = format!("command {id:?}, input {input:?}");
            assert_eq!(
                outcome.ioctl,
                E_PDU_ERROR::PDU_ERR_INVALID_PARAMETERS,
                "{what}"
            );
            assert_eq!(outcome.output_type, None, "{what}: an output was written");
            assert_eq!(outcome.live_after, 0, "{what}: memory left live");
        }
    }
}

/// An input item of a non-IO type is refused too, for any command id.
#[test]
fn an_input_item_that_is_not_an_io_item_is_refused_with_no_output() {
    let outcome = run(E_PDU_IT(4100), Some(E_PDU_IT(4864)));
    assert_eq!(outcome.ioctl, E_PDU_ERROR::PDU_ERR_INVALID_PARAMETERS);
    assert_eq!(outcome.output_type, None);
    assert_eq!(outcome.live_after, 0);
}

/// The mock allocates no information or resource-status item, so destroying one is refused and
/// frees nothing; the stack item here would be undefined behaviour to free.
#[test]
fn an_item_the_mock_never_allocates_is_not_freed() {
    for item_type in [
        E_PDU_IT::PDU_IT_INFO,
        E_PDU_IT::PDU_IT_RSC_STATUS,
        E_PDU_IT(0),
    ] {
        let mut item = PDU_ITEM {
            ItemType: item_type,
        };
        // SAFETY: `item` is a live `PDU_ITEM`; the refusal leaves it alone.
        let status = unsafe { PDUDestroyItem(&mut item) };
        assert_eq!(status, E_PDU_ERROR::PDU_ERR_INVALID_PARAMETERS);
    }
}
