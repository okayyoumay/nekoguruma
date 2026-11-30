use crate::DPduApiError;
use iso22900_sys::bindings::{
    E_PDU_IT, E_PDU_PT, PDU_ERROR_DATA, PDU_INFO_DATA, PDU_IO_BYTEARRAY_DATA,
    PDU_IO_ENTITY_ADDRESS_DATA, PDU_IO_ENTITY_STATUS_DATA, PDU_IO_ETH_SWITCH_STATE,
    PDU_IO_EVENT_QUEUE_PROPERTY_DATA, PDU_IO_FILTER_LIST, PDU_IO_PROG_VOLTAGE_DATA,
    PDU_IO_TLS_CERTIFICATE, PDU_IO_VEHICLE_ID_REQUEST, PDU_RESULT_DATA, PDU_STATUS_DATA, T_PDU_IT,
    T_PDU_PT, UNUM32,
};

// Payload types that the `data` accessors of the borrowed item types may read. Each item type
// (or COM parameter data type) names the C struct its payload pointer holds; the accessors compare
// the item's own type against `ITEM_TYPES` / `DATA_TYPES` before they read the pointer as `T`, so
// a safe caller cannot read it as another type. The traits are sealed: only this crate decides
// which C type goes with which item type.

mod sealed {
    pub trait Sealed {}
}

/// A C type that the payload pointer of a data item (`PDU_DATA_ITEM`) can hold.
///
/// Sealed: implemented for the payload types of the IO data item types only.
pub trait DataPayload: sealed::Sealed {
    /// The data item types whose `pData` points to a `Self`.
    const ITEM_TYPES: &'static [T_PDU_IT];
}

/// A C type that the payload pointer of an event item (`PDU_EVENT_ITEM`) can hold.
///
/// Sealed: implemented for the payload types of the result, status, error and info items only.
pub trait EventPayload: sealed::Sealed {
    /// The event item types whose `pData` points to a `Self`.
    const ITEM_TYPES: &'static [T_PDU_IT];
}

/// A C type that the value pointer of a COM parameter item (`PDU_PARAM_ITEM`) can hold.
///
/// Sealed: implemented for the scalar value types of the COM parameter data types only.
pub trait ParamPayload: sealed::Sealed {
    /// The COM parameter data types whose `pComParamData` points to a `Self`.
    const DATA_TYPES: &'static [T_PDU_PT];
}

macro_rules! data_payloads {
    ($($ty:ty => $item_type:expr),+ $(,)?) => {$(
        impl DataPayload for $ty {
            const ITEM_TYPES: &'static [T_PDU_IT] = &[$item_type];
        }
    )+};
}

macro_rules! event_payloads {
    ($($ty:ty => $item_type:expr),+ $(,)?) => {$(
        impl EventPayload for $ty {
            const ITEM_TYPES: &'static [T_PDU_IT] = &[$item_type];
        }
    )+};
}

macro_rules! param_payloads {
    ($($ty:ty => $data_type:expr),+ $(,)?) => {$(
        impl ParamPayload for $ty {
            const DATA_TYPES: &'static [T_PDU_PT] = &[$data_type];
        }
    )+};
}

data_payloads! {
    UNUM32 => E_PDU_IT::PDU_IT_IO_UNUM32,
    PDU_IO_PROG_VOLTAGE_DATA => E_PDU_IT::PDU_IT_IO_PROG_VOLTAGE,
    PDU_IO_BYTEARRAY_DATA => E_PDU_IT::PDU_IT_IO_BYTEARRAY,
    PDU_IO_FILTER_LIST => E_PDU_IT::PDU_IT_IO_FILTER,
    PDU_IO_EVENT_QUEUE_PROPERTY_DATA => E_PDU_IT::PDU_IT_IO_EVENT_QUEUE_PROPERTY,
    PDU_IO_VEHICLE_ID_REQUEST => E_PDU_IT::PDU_IT_IO_VEHICLE_ID_REQUEST,
    PDU_IO_ETH_SWITCH_STATE => E_PDU_IT::PDU_IT_IO_ETH_SWITCH_STATE,
    PDU_IO_ENTITY_ADDRESS_DATA => E_PDU_IT::PDU_IT_IO_ENTITY_ADDRESS,
    PDU_IO_ENTITY_STATUS_DATA => E_PDU_IT::PDU_IT_IO_ENTITY_STATUS,
    PDU_IO_TLS_CERTIFICATE => E_PDU_IT::PDU_IT_IO_TLS_CERTIFICATE,
}

// One `Sealed` implementation per payload type, since a type such as `u32` (also `UNUM32`) can be
// the payload of a data item and of a COM parameter.
macro_rules! seal {
    ($($ty:ty),+ $(,)?) => {$(impl sealed::Sealed for $ty {})+};
}
seal!(
    u8,
    i8,
    u16,
    i16,
    u32,
    i32,
    PDU_IO_PROG_VOLTAGE_DATA,
    PDU_IO_BYTEARRAY_DATA,
    PDU_IO_FILTER_LIST,
    PDU_IO_EVENT_QUEUE_PROPERTY_DATA,
    PDU_IO_VEHICLE_ID_REQUEST,
    PDU_IO_ETH_SWITCH_STATE,
    PDU_IO_ENTITY_ADDRESS_DATA,
    PDU_IO_ENTITY_STATUS_DATA,
    PDU_IO_TLS_CERTIFICATE,
    PDU_RESULT_DATA,
    PDU_STATUS_DATA,
    PDU_ERROR_DATA,
    PDU_INFO_DATA,
);

event_payloads! {
    PDU_RESULT_DATA => E_PDU_IT::PDU_IT_RESULT,
    PDU_STATUS_DATA => E_PDU_IT::PDU_IT_STATUS,
    PDU_ERROR_DATA => E_PDU_IT::PDU_IT_ERROR,
    PDU_INFO_DATA => E_PDU_IT::PDU_IT_INFO,
}

param_payloads! {
    u8 => E_PDU_PT::PDU_PT_UNUM8,
    i8 => E_PDU_PT::PDU_PT_SNUM8,
    u16 => E_PDU_PT::PDU_PT_UNUM16,
    i16 => E_PDU_PT::PDU_PT_SNUM16,
    u32 => E_PDU_PT::PDU_PT_UNUM32,
    i32 => E_PDU_PT::PDU_PT_SNUM32,
}

/// Refuses an item whose own type `actual` is not one of `allowed`, the types that carry the
/// payload the caller asked for.
pub(super) fn ensure_payload_type<V: PartialEq>(
    actual: &V,
    allowed: &[V],
    reason: &'static str,
) -> Result<(), DPduApiError> {
    if allowed.contains(actual) {
        Ok(())
    } else {
        Err(DPduApiError::InvalidArgument(reason))
    }
}
