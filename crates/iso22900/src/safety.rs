use iso22900_sys::bindings::{T_PDU_ERROR, UNUM32};

use crate::DPduApiError;

#[inline]
pub(crate) fn check(code: T_PDU_ERROR) -> Result<(), DPduApiError> {
    if code == T_PDU_ERROR::PDU_STATUS_NOERROR {
        Ok(())
    } else {
        Err(DPduApiError::PduError(code.0 as UNUM32))
    }
}

/// Views `len` values at `ptr` as a slice; a zero `len` gives an empty slice whatever `ptr` is, a
/// null `ptr` with a nonzero `len` is an error.
///
/// # Safety
///
/// When `len` is not zero, `ptr` must point to `len` consecutive, aligned, initialized `T`s that
/// stay valid, and are not modified, for `'a`. When `len` is zero, nothing is required of `ptr`.
pub(crate) unsafe fn ffi_slice<'a, T>(
    ptr: *const T,
    len: UNUM32,
    name: &'static str,
) -> Result<&'a [T], DPduApiError> {
    if len == 0 {
        return Ok(&[]);
    }
    if ptr.is_null() {
        return Err(DPduApiError::NullPointer(name));
    }
    // SAFETY: `ptr` is non-null (checked above) and `len` is nonzero, so the `# Safety` section of
    // this function applies: the caller guarantees `len` consecutive, aligned, initialized `T`s
    // valid and unmodified for `'a`. `len as usize` does not truncate, as `UNUM32` is at most as
    // wide as `usize` on every target.
    Ok(unsafe { std::slice::from_raw_parts(ptr, len as usize) })
}

/// One value on the heap at an address that stays valid when the `HeapCell` moves, for storage
/// that an FFI structure points into.
///
/// A `Box<T>` does not do this under Rust's aliasing rules: moving a `Box` asserts unique access
/// to its contents, which invalidates a raw pointer taken from it earlier. A pointer from
/// [`Vec::as_mut_ptr`] is not invalidated when the `Vec` moves, and `as_mut_ptr` creates no
/// reference to the elements. The `Vec` holds exactly one element and nothing pushes to it, so it
/// never reallocates.
pub(crate) struct HeapCell<T>(Vec<T>);

/// Prints the one value, as the `Box` this replaces did.
impl<T: std::fmt::Debug> std::fmt::Debug for HeapCell<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0.as_slice() {
            [value] => value.fmt(f),
            values => panic!(
                "a HeapCell holds exactly one value, but this one holds {}",
                values.len()
            ),
        }
    }
}

impl<T> HeapCell<T> {
    pub(crate) fn new(value: T) -> Self {
        Self(vec![value])
    }

    /// The address of the value, valid for as long as this cell lives, moves included.
    pub(crate) fn as_mut_ptr(&mut self) -> *mut T {
        self.0.as_mut_ptr()
    }

    /// The address of the value, valid for as long as this cell lives, moves included.
    pub(crate) fn as_ptr(&self) -> *const T {
        self.0.as_ptr()
    }
}

/// Appends `value` to `arena` and returns the address it was stored at, for an arena whose
/// capacity was reserved for every value it will hold.
///
/// The pointer comes from [`Vec::as_mut_ptr`], not from a `&mut` to the new element or to the
/// whole vector's contents, so it does not invalidate the pointers returned for earlier values.
/// Each pointer stays valid while the arena lives and is not pushed to beyond its reserved
/// capacity; a move of the `Vec` does not change it.
///
/// # Panics
///
/// When `arena` is full: a push then would reallocate and leave the earlier pointers dangling.
pub(crate) fn push_reserved<T>(arena: &mut Vec<T>, value: T) -> *mut T {
    assert!(
        arena.len() < arena.capacity(),
        "arena of capacity {} is full ({} values) and would reallocate",
        arena.capacity(),
        arena.len(),
    );
    arena.push(value);
    let last = arena.len() - 1;
    // SAFETY: `last` is the index of the value just pushed, so it is inside the allocation, and
    // the push did not reallocate (capacity was checked above), so `as_mut_ptr` is the address of
    // the buffer that holds the earlier values too.
    unsafe { arena.as_mut_ptr().add(last) }
}
