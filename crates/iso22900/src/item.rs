use std::borrow::{Borrow, ToOwned};
use std::ffi::{CStr, c_void};
use std::marker::PhantomData;
use std::ptr::NonNull;

use iso22900_sys::bindings::{
    CHAR8, E_PDU_CPST, E_PDU_IT, E_PDU_PT, PDU_DATA_ITEM, PDU_ECU_UNIQUE_RESP_DATA, PDU_ERROR_DATA,
    PDU_EVENT_ITEM, PDU_EXTRA_INFO, PDU_FLAG_DATA, PDU_INFO_DATA, PDU_IO_BYTEARRAY_DATA,
    PDU_IO_ENTITY_ADDRESS_DATA, PDU_IO_ENTITY_STATUS_DATA, PDU_IO_ETH_SWITCH_STATE,
    PDU_IO_EVENT_QUEUE_PROPERTY_DATA, PDU_IO_FILTER_DATA, PDU_IO_FILTER_LIST,
    PDU_IO_PROG_VOLTAGE_DATA, PDU_IO_TLS_CERT_CHAIN_DATA, PDU_IO_TLS_CERT_DATA,
    PDU_IO_TLS_CERTIFICATE, PDU_IO_VEHICLE_ID_REQUEST, PDU_IP_ADDR_INFO, PDU_ITEM, PDU_MODULE_DATA,
    PDU_MODULE_ITEM, PDU_PARAM_BYTEFIELD_DATA, PDU_PARAM_ITEM, PDU_PARAM_LONGFIELD_DATA,
    PDU_PARAM_STRUCT_ACCESS_TIMING, PDU_PARAM_STRUCT_SESS_TIMING,
    PDU_PARAM_STRUCT_TLS_VERSION_AND_CIPHER, PDU_PARAM_STRUCTFIELD_DATA, PDU_RESULT_DATA,
    PDU_RSC_CONFLICT_DATA, PDU_RSC_CONFLICT_ITEM, PDU_RSC_ID_ITEM, PDU_RSC_ID_ITEM_DATA,
    PDU_RSC_STATUS_DATA, PDU_RSC_STATUS_ITEM, PDU_STATUS_DATA, PDU_UNIQUE_RESP_ID_TABLE_ITEM,
    T_PDU_CPST, T_PDU_ERR_EVT, T_PDU_INFO, T_PDU_IT, T_PDU_PT, T_PDU_QUEUE_MODE, T_PDU_STATUS,
    UNUM32,
};

use crate::library::Library;
use crate::safety::{HeapCell, ffi_slice};
use crate::{DPduApiError, ModuleHandle, ParamDataType, ResourceId};

// Borrowed/owned wrappers for D-PDU item payloads.
// Type declarations live here, while most impl blocks are split into
// focused submodules by item family.

// Submodules. Each contains impl blocks for corresponding item types.
mod data;
mod data_item;
mod event;
mod module;
mod param;
mod payload;
mod resource;
mod unique_resp;
mod visitor;

// Re-export selected submodule types so crate consumers and sibling submodules
// (via `use super::*`) can access them without naming the submodule path.
pub use data::*;
pub use data_item::*;
pub use module::*;
pub use payload::*;
pub use visitor::*;

// --- Helpers used by multiple submodules ---

/// Copies the string at `ptr`, with its terminating NUL, into a `Vec`, whose heap buffer keeps its
/// address when the `Vec` moves (a `CString` holds a `Box`, which does not; see `HeapCell`).
fn clone_c_string(ptr: *const CHAR8) -> Option<Vec<u8>> {
    if ptr.is_null() {
        None
    } else {
        // SAFETY: `ptr` is non-null (checked above). Every caller passes a string pointer (a
        // vendor name or additional-info text) out of an item the library returned or a builder
        // of this crate made, whose invariant makes it point to a NUL-terminated string that
        // outlives this call; the bytes are copied.
        Some(unsafe { CStr::from_ptr(ptr) }.to_bytes_with_nul().to_vec())
    }
}

/// The address of a string from [`clone_c_string`], or null for `None`.
fn c_string_ptr(value: Option<&[u8]>) -> *mut CHAR8 {
    value.map_or(std::ptr::null_mut(), |text| {
        text.as_ptr().cast::<CHAR8>().cast_mut()
    })
}

fn vec_ptr_or_null<T>(items: &mut Vec<T>) -> *mut T {
    if items.is_empty() {
        std::ptr::null_mut()
    } else {
        items.as_mut_ptr()
    }
}

/// Marks a `#[repr(transparent)]` wrapper whose only non-zero-sized field is a `Raw`, so a
/// reference to a `Raw` can be viewed as a reference to the wrapper.
///
/// # Safety
///
/// `Self` must be `#[repr(transparent)]` over `Raw`: same size, alignment and validity.
unsafe trait TransparentOver<Raw> {}

macro_rules! transparent_over {
    ($($wrapper:ty => $raw:ty),+ $(,)?) => {$(
        // SAFETY: the wrapper is declared `#[repr(transparent)]` with this raw type as its field.
        unsafe impl TransparentOver<$raw> for $wrapper {}
        // A pair named here by mistake fails to compile when the sizes or alignments differ.
        const _: () = assert!(
            std::mem::size_of::<$wrapper>() == std::mem::size_of::<$raw>()
                && std::mem::align_of::<$wrapper>() == std::mem::align_of::<$raw>()
        );
    )+};
}

transparent_over! {
    BorrowedEcuUniqueRespData => PDU_ECU_UNIQUE_RESP_DATA,
    BorrowedResourceStatusItem => PDU_RSC_STATUS_ITEM,
    BorrowedResourceIdItem => PDU_RSC_ID_ITEM,
    BorrowedResourceConflictItem => PDU_RSC_CONFLICT_ITEM,
    BorrowedParamItem => PDU_PARAM_ITEM,
    BorrowedUniqueRespIdTableItem => PDU_UNIQUE_RESP_ID_TABLE_ITEM,
    BorrowedEventItem => PDU_EVENT_ITEM,
    BorrowedDataItem => PDU_DATA_ITEM,
    BorrowedModuleData => PDU_MODULE_DATA,
    BorrowedModuleItem => PDU_MODULE_ITEM,
    BorrowedResourceStatusData => PDU_RSC_STATUS_DATA,
    BorrowedResourceConflictData => PDU_RSC_CONFLICT_DATA,
    BorrowedResourceIdData => PDU_RSC_ID_ITEM_DATA,
    BorrowedBytefieldData => PDU_PARAM_BYTEFIELD_DATA,
    BorrowedLongfieldData => PDU_PARAM_LONGFIELD_DATA,
    BorrowedStructfieldData => PDU_PARAM_STRUCTFIELD_DATA,
    BorrowedFlagData => PDU_FLAG_DATA,
    BorrowedExtraInfoData => PDU_EXTRA_INFO,
    BorrowedResultData => PDU_RESULT_DATA,
    BorrowedStatusData => PDU_STATUS_DATA,
    BorrowedErrorData => PDU_ERROR_DATA,
    BorrowedInfoData => PDU_INFO_DATA,
    BorrowedIoUnum32Data => UNUM32,
    BorrowedIoProgVoltageData => PDU_IO_PROG_VOLTAGE_DATA,
    BorrowedIoByteArrayData => PDU_IO_BYTEARRAY_DATA,
    BorrowedIoFilterData => PDU_IO_FILTER_DATA,
    BorrowedIoFilterListData => PDU_IO_FILTER_LIST,
    BorrowedIoEventQueuePropertyData => PDU_IO_EVENT_QUEUE_PROPERTY_DATA,
    BorrowedIoIpAddrInfo => PDU_IP_ADDR_INFO,
    BorrowedIoVehicleIdRequestData => PDU_IO_VEHICLE_ID_REQUEST,
    BorrowedIoEthSwitchStateData => PDU_IO_ETH_SWITCH_STATE,
    BorrowedIoEntityAddressData => PDU_IO_ENTITY_ADDRESS_DATA,
    BorrowedIoEntityStatusData => PDU_IO_ENTITY_STATUS_DATA,
    BorrowedIoTlsCertData => PDU_IO_TLS_CERT_DATA,
    BorrowedIoTlsCertChainData => PDU_IO_TLS_CERT_CHAIN_DATA,
    BorrowedIoTlsCertificateData => PDU_IO_TLS_CERTIFICATE,
}

/// Views `value` as the wrapper `U` over it.
///
/// # Safety
///
/// `TransparentOver` makes the layouts agree, but a wrapper also promises that the pointers in
/// its raw value are valid for its type: `value` must meet that invariant, as an item the library
/// returned or a builder of this crate made does (the condition of the wrappers' `from_raw`).
unsafe fn transparent_ref<T, U: TransparentOver<T>>(value: &T) -> &U {
    // SAFETY: `U: TransparentOver<T>` says `U` has the layout of `T`, the caller guarantees the
    // value meets `U`'s invariant, and the reference keeps its lifetime and shared access.
    unsafe { &*(value as *const T as *const U) }
}

// --- Struct declarations for item types whose impls live in the submodules above ---

#[repr(transparent)]
#[derive(Debug)]
/// Borrowed wrapper for one unique-response table ECU entry.
///
/// A value is either one the D-PDU library returned (live until it is destroyed) or one an owned
/// builder of this crate holds, so `pParams` is null or points to `NumParamItems` parameter items,
/// each meeting the invariant of [`BorrowedParamItem`].
pub struct BorrowedEcuUniqueRespData(pub(crate) PDU_ECU_UNIQUE_RESP_DATA);

#[repr(transparent)]
#[derive(Debug)]
/// Borrowed resource-status item returned by the native API.
///
/// A value is either one the D-PDU library returned (live until it is destroyed) or one an owned
/// builder of this crate holds, so `pResourceStatusData` is null or points to `NumEntries` status
/// entries.
pub struct BorrowedResourceStatusItem(pub(crate) PDU_RSC_STATUS_ITEM);

#[derive(Debug)]
/// Owned resource-status item with backing storage for FFI pointers.
pub struct OwnedResourceStatusItem {
    borrowed: BorrowedResourceStatusItem,
    resource_status_data: Vec<PDU_RSC_STATUS_DATA>,
}

#[repr(transparent)]
#[derive(Debug)]
/// Borrowed resource-id item returned by the native API.
///
/// A value is either one the D-PDU library returned (live until it is destroyed) or one an owned
/// builder of this crate holds, so `pResourceIdDataArray` is null or points to `NumModules` module
/// entries, each meeting the invariant of [`BorrowedResourceIdData`].
pub struct BorrowedResourceIdItem(pub(crate) PDU_RSC_ID_ITEM);

#[derive(Debug)]
/// Owned resource-id item with stable backing allocations.
pub struct OwnedResourceIdItem {
    borrowed: BorrowedResourceIdItem,
    module_data: Vec<PDU_RSC_ID_ITEM_DATA>,
    resource_id_data: Vec<UNUM32>,
}

#[repr(transparent)]
#[derive(Debug)]
/// Borrowed resource-conflict item returned by the native API.
///
/// A value is either one the D-PDU library returned (live until it is destroyed) or one an owned
/// builder of this crate holds, so `pRscConflictData` is null or points to `NumEntries` conflict
/// entries.
pub struct BorrowedResourceConflictItem(pub(crate) PDU_RSC_CONFLICT_ITEM);

#[derive(Debug)]
/// Owned resource-conflict item with backing storage.
pub struct OwnedResourceConflictItem {
    borrowed: BorrowedResourceConflictItem,
    conflict_data: Vec<PDU_RSC_CONFLICT_DATA>,
}

#[repr(transparent)]
#[derive(Debug)]
/// Borrowed COM parameter item returned by the native API.
///
/// A value is either one the D-PDU library returned (live until it is destroyed) or one an
/// [`OwnedParamItem`] holds, so its `pComParamData` is null or points to the value its
/// `ComParamDataType` names. When `ComParamDataType` is a bytefield, longfield or structfield, that
/// value meets the invariant of [`BorrowedBytefieldData`], [`BorrowedLongfieldData`] or
/// [`BorrowedStructfieldData`] (its `pDataArray` or `pStructArray` is valid for the entries it
/// names).
pub struct BorrowedParamItem(pub(crate) PDU_PARAM_ITEM);

#[derive(Debug)]
/// Internal storage variants used to back encoded parameter values.
pub(crate) enum ParamStorage {
    U8(HeapCell<u8>),
    I8(HeapCell<i8>),
    U16(HeapCell<u16>),
    I16(HeapCell<i16>),
    U32(HeapCell<u32>),
    I32(HeapCell<i32>),
    ByteField {
        meta: HeapCell<PDU_PARAM_BYTEFIELD_DATA>,
        data: Vec<u8>,
    },
    LongField {
        meta: HeapCell<PDU_PARAM_LONGFIELD_DATA>,
        data: Vec<UNUM32>,
    },
    StructField {
        meta: HeapCell<PDU_PARAM_STRUCTFIELD_DATA>,
        entries: crate::encode::StructFieldStorage,
    },
    Unsupported,
}

#[derive(Debug)]
/// Owned COM parameter item with associated value storage.
pub struct OwnedParamItem {
    borrowed: BorrowedParamItem,
    storage: ParamStorage,
}

#[repr(transparent)]
#[derive(Debug)]
/// Borrowed unique-response-id table item returned by the native API.
///
/// A value is either one the D-PDU library returned (live until it is destroyed) or one an owned
/// builder of this crate holds, so `pUniqueData` is null or points to `NumEntries` entries, each
/// meeting the invariant of [`BorrowedEcuUniqueRespData`].
pub struct BorrowedUniqueRespIdTableItem(pub(crate) PDU_UNIQUE_RESP_ID_TABLE_ITEM);

#[derive(Debug)]
/// Owned unique-response-id table with stable backing data.
pub struct OwnedUniqueRespIdTableItem {
    borrowed: BorrowedUniqueRespIdTableItem,
    unique_data: Vec<PDU_ECU_UNIQUE_RESP_DATA>,
    param_items: Vec<PDU_PARAM_ITEM>,
    param_storages: Vec<ParamStorage>,
    scalar_u8_data: Vec<u8>,
    scalar_i8_data: Vec<i8>,
    scalar_u16_data: Vec<u16>,
    scalar_i16_data: Vec<i16>,
    scalar_u32_data: Vec<u32>,
    scalar_i32_data: Vec<i32>,
}

#[repr(transparent)]
#[derive(Debug)]
/// Borrowed event item returned by the native API.
///
/// A value is the one the D-PDU library returned (live until it is destroyed), so its `pData` is
/// null or points to the payload its item type names, and that payload's own pointers are valid
/// for it (for a result event, as [`BorrowedResultData`] states). There is no owned copy of an
/// event item.
pub struct BorrowedEventItem(pub(crate) PDU_EVENT_ITEM);
