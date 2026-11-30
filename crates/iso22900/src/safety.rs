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
    // SAFETY: `ptr` is non-null (checked above) and `len` is nonzero. The caller of this `unsafe
    // fn` guarantees that `ptr` points to `len` consecutive initialized, aligned `T`s that stay
    // valid and unmodified for `'a`; `len as usize` does not truncate, as `UNUM32` is at most as
    // wide as `usize` on every target.
    Ok(unsafe { std::slice::from_raw_parts(ptr, len as usize) })
}
