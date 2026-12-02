#![allow(
    unsafe_code,
    reason = "wraps the D-PDU API of a loaded vendor library; every call crosses the C ABI (ADR-502)"
)]
//! Rust wrapper for ISO 22900-2 D-PDU API.
//!
//! This crate provides typed wrappers over the native D-PDU C API, including
//! module/link lifecycle, communication primitives, event handling, and IOCTL.

use std::{
    ffi::{CString, c_void},
    fmt,
    mem::{ManuallyDrop, MaybeUninit},
    path::Path,
    ptr::{self},
    sync::Arc,
};

use tracing::{debug, error, info};

use iso22900_sys::bindings::{
    DPduApiSys, PDU_DATA_ITEM, PDU_MODULE_DATA, PDU_MODULE_ITEM, PDU_VERSION_DATA, T_PDU_COPT,
    T_PDU_CPST, T_PDU_ERR_EVT, T_PDU_EVT_DATA, T_PDU_FILTER, T_PDU_OBJT, T_PDU_QUEUE_MODE, UNUM32,
};

// Not under Miri: the allocator steps outside the allocation it hands out, which Miri rejects,
// and Miri checks alignment itself.
#[cfg(all(test, not(miri)))]
mod misaligned_alloc;

#[cfg(all(test, not(miri)))]
#[global_allocator]
static TEST_ALLOCATOR: misaligned_alloc::MisalignedBytes = misaligned_alloc::MisalignedBytes;

mod decode;
mod encode;
mod events;
mod item;
mod library;
mod safety;

// pub use removed: resolve_library_path_from_rdf is now in iso22900-registry

pub use iso22900_sys::bindings::{
    E_PDU_COPT, E_PDU_CPST, E_PDU_ERR_EVT, E_PDU_ERROR, E_PDU_EVT_DATA, E_PDU_FILTER, E_PDU_INFO,
    E_PDU_IT, E_PDU_OBJT, E_PDU_PC, E_PDU_PT, E_PDU_QUEUE_MODE, E_PDU_STATUS, PDU_HANDLE_UNDEF,
    PDU_ID_UNDEF, T_PDU_PC, T_PDU_PT,
};
pub use item::*;

use decode::decode_version_info;
use encode::{
    EncodedComParam, EncodedComPrimitiveControl, EncodedFlagData, EncodedResourceDescriptor,
    EncodedUniqueResponseTable,
};
use events::{ApiTagContext, EventCallback, event_callback_trampoline};
use library::{CallGuard, Library};
use safety::check;

/// Opaque handle for an opened VCI module.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ModuleHandle(pub UNUM32);

/// Opaque handle for a communication logical link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ComLogicalLinkHandle(pub UNUM32);

/// Opaque handle for an active communication primitive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ComPrimitiveHandle(pub UNUM32);

/// Resource identifier returned by the API.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ResourceId(pub UNUM32);

/// Generic object identifier returned by `get_object_id`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ObjectId(pub UNUM32);

/// Generic status code wrapper.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PduStatus(pub UNUM32);

/// Parameter class wrapper used for COM parameter metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ParamClass(pub T_PDU_PC);

impl ParamClass {
    /// Timing-related parameters.
    pub const TIMING: Self = Self(T_PDU_PC::PDU_PC_TIMING);
    /// Initialization parameters.
    pub const INIT: Self = Self(T_PDU_PC::PDU_PC_INIT);
    /// Communication parameters.
    pub const COM: Self = Self(T_PDU_PC::PDU_PC_COM);
    /// Error-handling parameters.
    pub const ERRHDL: Self = Self(T_PDU_PC::PDU_PC_ERRHDL);
    /// Bus-type parameters.
    pub const BUSTYPE: Self = Self(T_PDU_PC::PDU_PC_BUSTYPE);
    /// Unique-identifier parameters.
    pub const UNIQUE_ID: Self = Self(T_PDU_PC::PDU_PC_UNIQUE_ID);
    /// Tester-present behavior parameters.
    pub const TESTER_PRESENT: Self = Self(T_PDU_PC::PDU_PC_TESTER_PRESENT);

    fn as_raw(self) -> T_PDU_PC {
        self.0
    }
}

/// Parameter data type wrapper used for COM parameter encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ParamDataType(pub T_PDU_PT);

impl ParamDataType {
    /// Unsigned 8-bit value.
    pub const U8: Self = Self(T_PDU_PT::PDU_PT_UNUM8);
    /// Signed 8-bit value.
    pub const I8: Self = Self(T_PDU_PT::PDU_PT_SNUM8);
    /// Unsigned 16-bit value.
    pub const U16: Self = Self(T_PDU_PT::PDU_PT_UNUM16);
    /// Signed 16-bit value.
    pub const I16: Self = Self(T_PDU_PT::PDU_PT_SNUM16);
    /// Unsigned 32-bit value.
    pub const U32: Self = Self(T_PDU_PT::PDU_PT_UNUM32);
    /// Signed 32-bit value.
    pub const I32: Self = Self(T_PDU_PT::PDU_PT_SNUM32);
    /// Variable byte-field value.
    pub const BYTE_FIELD: Self = Self(T_PDU_PT::PDU_PT_BYTEFIELD);
    /// Structured field value.
    pub const STRUCT_FIELD: Self = Self(T_PDU_PT::PDU_PT_STRUCTFIELD);
    /// Long-field value.
    pub const LONG_FIELD: Self = Self(T_PDU_PT::PDU_PT_LONGFIELD);

    fn as_raw(self) -> T_PDU_PT {
        self.0
    }
}

/// Communication primitive type wrapper.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ComPrimitiveType(pub T_PDU_COPT);

impl ComPrimitiveType {
    fn as_raw(self) -> T_PDU_COPT {
        self.0
    }
}

/// Object type wrapper used by `get_object_id`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ObjectType(pub T_PDU_OBJT);

impl ObjectType {
    fn as_raw(self) -> T_PDU_OBJT {
        self.0
    }
}

/// Error event code wrapper.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ErrorEventCode(pub UNUM32);

/// IO control item type wrapper.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct IoCtlItemType(pub UNUM32);

/// Event item type wrapper.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EventItemType(pub UNUM32);

/// Notification kind delivered by registered event callbacks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventNotificationType {
    DataAvailable,
    DataLost,
    Unknown(T_PDU_EVT_DATA),
}

impl EventNotificationType {
    fn from_raw(value: T_PDU_EVT_DATA) -> Self {
        match value {
            T_PDU_EVT_DATA::PDU_EVT_DATA_AVAILABLE => Self::DataAvailable,
            T_PDU_EVT_DATA::PDU_EVT_DATA_LOST => Self::DataLost,
            _ => Self::Unknown(value),
        }
    }
}

/// High-level callback payload for link-level events.
///
/// Carries no `cll_tag` field: ADR-204 removed the gRPC-facing
/// `CreateComLogicalLinkRequest.cll_tag` after establishing that no
/// downstream code (in this crate or `iso22900-service`) ever read the
/// native echo, so the field was tracked here purely for a consumer that
/// never existed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventNotification {
    pub event_type: EventNotificationType,
    pub module_handle: ModuleHandle,
    pub logical_link_handle: ComLogicalLinkHandle,
}

/// Version and build metadata returned by `PDUGetVersion`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionInfo {
    pub mvci_part_1_standard_version: UNUM32,
    pub mvci_part_2_standard_version: UNUM32,
    pub hardware_serial_number: UNUM32,
    pub hardware_name: String,
    pub hardware_version: UNUM32,
    pub hardware_date: UNUM32,
    pub hardware_interface: UNUM32,
    pub firmware_name: String,
    pub firmware_version: UNUM32,
    pub firmware_date: UNUM32,
    pub vendor_name: String,
    pub api_software_name: String,
    pub api_software_version: UNUM32,
    pub api_software_date: UNUM32,
}

/// Basic module information returned by module-item decoders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleInfo {
    pub module_type_id: ObjectId,
    pub handle: ModuleHandle,
    pub vendor_module_name: Option<String>,
    pub vendor_additional_info: Option<String>,
    pub status: PduStatus,
}

/// Status entry pairing a module/resource with current status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceStatusEntry {
    pub module_handle: ModuleHandle,
    pub resource_id: ResourceId,
    pub status: PduStatus,
}

/// One physical pin descriptor used in a resource description.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinData {
    pub dlc_pin_number: UNUM32,
    pub dlc_pin_type_id: ObjectId,
}

/// Resource descriptor used to request matching resources.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceDescriptor {
    pub bus_type_id: ObjectId,
    pub protocol_id: ObjectId,
    pub pins: Vec<PinData>,
}

/// Resource selection by explicit id or by descriptor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resource {
    ById(ResourceId),
    ByDescriptor(ResourceDescriptor),
}

/// Resource identifiers grouped per module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleResourceIds {
    pub module_handle: ModuleHandle,
    pub resource_ids: Vec<ResourceId>,
}

/// A module/resource conflict entry returned by conflict queries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictingResource {
    pub module_handle: ModuleHandle,
    pub resource_id: ResourceId,
}

/// Opaque byte flags used by API calls.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FlagData {
    pub bytes: Vec<u8>,
}

/// Typed COM parameter value representation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComParamValue {
    U8(u8),
    I8(i8),
    U16(u16),
    I16(i16),
    U32(u32),
    I32(i32),
    Bytes(Vec<u8>),
    Longs(Vec<u32>),
    StructField {
        struct_type: T_PDU_CPST,
        encoding: StructFieldEncoding,
    },
    Unsupported {
        data_type: ParamDataType,
    },
}

/// One COM parameter entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComParam {
    pub id: ObjectId,
    pub data_type: ParamDataType,
    pub class: ParamClass,
    pub value: ComParamValue,
}

/// Encoded bytes for structured COM parameter payloads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructFieldEncoding {
    pub entry_size: usize,
    pub bytes: Vec<u8>,
}

/// Expected-response matching rule for communication primitives.
///
/// `mask` and `pattern` must have the same length: the D-PDU API has one byte count for both
/// (ISO 22900-2:2022, clause 10.1.4.19), so a call with unequal lengths is refused with
/// [`DPduApiError::InvalidArgument`]. A caller that wants the J2534 worker's rule, comparing the
/// first `min(mask, pattern)` bytes, cuts both to the shorter length first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedResponse {
    pub response_type: UNUM32,
    pub acceptance_id: UNUM32,
    pub mask: Vec<u8>,
    pub pattern: Vec<u8>,
    pub unique_response_ids: Vec<UNUM32>,
}

/// Control block used when starting communication primitives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComPrimitiveControl {
    pub time: UNUM32,
    pub send_cycles: i32,
    pub receive_cycles: i32,
    pub temp_param_update: UNUM32,
    pub tx_flags: FlagData,
    pub expected_responses: Vec<ExpectedResponse>,
}

/// Primitive status triple returned by `get_status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusInfo {
    pub status: PduStatus,
    pub timestamp: UNUM32,
    pub extra_info: UNUM32,
}

/// Last-error details returned by `get_last_error`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LastErrorInfo {
    pub error_code: ErrorEventCode,
    pub com_primitive_handle: ComPrimitiveHandle,
    pub timestamp: UNUM32,
    pub extra_error_info: UNUM32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResultData {
    pub rx_flag: Vec<u8>,
    pub unique_resp_identifier: UNUM32,
    pub acceptance_id: UNUM32,
    pub timestamp_flags: Vec<u8>,
    pub tx_msg_done_timestamp: UNUM32,
    pub start_msg_timestamp: UNUM32,
    pub header_bytes: Vec<u8>,
    pub footer_bytes: Vec<u8>,
    pub data_bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusData {
    pub status: PduStatus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorData {
    pub error_code_id: ErrorEventCode,
    pub extra_error_info_id: UNUM32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InfoData {
    pub info_code: UNUM32,
    pub extra_info_data: UNUM32,
}

/// Typed event payload decoded from `PDUGetEventItem`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventItemData {
    Result(ResultData),
    Status(StatusData),
    Error(ErrorData),
    Info(InfoData),
    Unknown(EventItemType),
}

/// Event item decoded from event queue entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventItem {
    pub item_type: EventItemType,
    pub com_primitive_handle: ComPrimitiveHandle,
    pub cop_tag: usize,
    pub timestamp: UNUM32,
    pub data: EventItemData,
}

/// One unique-response table entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UniqueResponseEntry {
    pub unique_response_id: UNUM32,
    pub params: Vec<ComParam>,
}

/// IOCTL payload for programming-voltage requests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IoProgVoltageData {
    pub prog_voltage_mv: UNUM32,
    pub pin_on_dlc: UNUM32,
}

/// Generic IOCTL byte-array payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IoByteArrayData {
    pub data: Vec<u8>,
}

/// IOCTL payload describing one filter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IoFilterData {
    pub filter_type: T_PDU_FILTER,
    pub filter_number: UNUM32,
    pub filter_compare_size: UNUM32,
    pub filter_mask_message: Vec<u8>,
    pub filter_pattern_message: Vec<u8>,
}

/// IOCTL payload describing multiple filters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IoFilterListData {
    pub filters: Vec<IoFilterData>,
}

/// IOCTL payload for event-queue settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IoEventQueuePropertyData {
    pub queue_size: UNUM32,
    pub queue_mode: T_PDU_QUEUE_MODE,
}

/// IP address entry used by vehicle discovery payloads.
///
/// `address` must be 4 bytes for `ip_version` 4 and 16 bytes for 6 (ISO 22900-2:2022, clause
/// 10.1.4.3.7); any other version or length is refused with [`DPduApiError::InvalidArgument`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IoIpAddrInfo {
    pub ip_version: UNUM32,
    pub address: Vec<u8>,
}

/// IOCTL payload for vehicle ID request configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IoVehicleIdRequestData {
    pub preselection_mode: UNUM32,
    pub preselection_value: Option<String>,
    pub combination_mode: UNUM32,
    pub vehicle_discovery_time: UNUM32,
    pub destination_addresses: Vec<IoIpAddrInfo>,
}

/// IOCTL payload for Ethernet switch state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IoEthSwitchStateData {
    pub ethernet_sense_state: UNUM32,
    pub ethernet_act_pin_number: UNUM32,
}

/// IOCTL payload for DoIP entity addressing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IoEntityAddressData {
    pub logical_address: UNUM32,
    pub doip_ctrl_timeout: UNUM32,
}

/// IOCTL payload for entity status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IoEntityStatusData {
    pub entity_type: UNUM32,
    pub tcp_clients_max: UNUM32,
    pub tcp_clients: UNUM32,
    pub max_data_size: UNUM32,
}

/// One TLS certificate buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IoTlsCertData {
    pub cert_buffer: Vec<u8>,
}

/// IOCTL payload containing one or more certificate chains.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IoTlsCertificateData {
    pub cert_chains: Vec<IoTlsCertData>,
}

/// High-level error type for D-PDU operations.
#[derive(Debug)]
pub enum DPduApiError {
    LibLoading(iso22900_sys::libloading::Error),
    PduError(UNUM32),
    /// A short name or other text holds an interior NUL byte; the source is the conversion's
    /// error.
    InvalidShortName(std::ffi::NulError),
    NullPointer(&'static str),
    Unsupported(&'static str),
    /// A caller-supplied value does not satisfy a rule of the D-PDU API (for example a length
    /// that does not match its count), so the call was not made.
    InvalidArgument(&'static str),
    /// A size or count of a payload does not fit its D-PDU API field; the source is the integer
    /// conversion's error.
    UnsupportedSize {
        what: &'static str,
        source: std::num::TryFromIntError,
    },
    /// The callback registry's lock is poisoned; the text is the lock error's.
    CallbackRegistryPoisoned(String),
    /// The call was made from inside an event callback, where only `get_event_item` is allowed
    /// (ISO 22900-2:2022 8.2.4.2), so the library was not called.
    CalledFromEventCallback,
}

impl fmt::Display for DPduApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LibLoading(error) => write!(f, "library loading error: {error}"),
            Self::PduError(code) => write!(f, "PDU error code: {code:#010x}"),
            Self::InvalidShortName(_) => write!(f, "short name contains an interior NUL byte"),
            Self::NullPointer(name) => write!(f, "received null pointer for {name}"),
            Self::InvalidArgument(reason) => write!(f, "invalid argument: {reason}"),
            Self::Unsupported(name) | Self::UnsupportedSize { what: name, .. } => {
                write!(f, "unsupported ISO22900 payload: {name}")
            }
            Self::CallbackRegistryPoisoned(reason) => {
                write!(f, "callback registry is poisoned: {reason}")
            }
            Self::CalledFromEventCallback => write!(
                f,
                "called from inside an event callback; only get_event_item is permitted there (ISO 22900-2:2022 8.2.4.2)"
            ),
        }
    }
}

impl std::error::Error for DPduApiError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::LibLoading(error) => Some(error),
            Self::InvalidShortName(error) => Some(error),
            Self::UnsupportedSize { source, .. } => Some(source),
            Self::PduError(_)
            | Self::NullPointer(_)
            | Self::InvalidArgument(_)
            | Self::Unsupported(_)
            | Self::CallbackRegistryPoisoned(_)
            | Self::CalledFromEventCallback => None,
        }
    }
}

/// Converts a length or count to the `UNUM32` a D-PDU API field holds, or fails with
/// [`DPduApiError::UnsupportedSize`] naming `what` when it does not fit.
pub(crate) fn unum32_len(len: usize, what: &'static str) -> Result<UNUM32, DPduApiError> {
    UNUM32::try_from(len).map_err(|source| DPduApiError::UnsupportedSize { what, source })
}

/// The `UNUM32` for the length of a collection a test built.
#[cfg(test)]
pub(crate) fn test_count(len: usize) -> UNUM32 {
    UNUM32::try_from(len).expect("a test collection holds fewer than UNUM32::MAX entries")
}

/// The error for a poisoned callback registry lock. The guard in the lock error cannot be kept,
/// so its text is.
fn poisoned<T>(error: std::sync::PoisonError<T>) -> DPduApiError {
    DPduApiError::CallbackRegistryPoisoned(error.to_string())
}

impl From<iso22900_sys::libloading::Error> for DPduApiError {
    fn from(value: iso22900_sys::libloading::Error) -> Self {
        Self::LibLoading(value)
    }
}

/// A loaded D-PDU API library, constructed (`PDUConstruct`) and destructed on drop.
///
/// # Thread safety
///
/// `DPduApi` is `Send` and `Sync`: several threads may call the methods of one instance at the
/// same time. That relies on the vendor library accepting concurrent calls, which ISO 22900-2:2022
/// 8.1.1 (9.1.1 in the 2009 edition) requires of an implementation (asynchronous, multi-threaded
/// operation for at least one client). A library that does not meet it is defective. For such a
/// library, the `serialized-calls` feature of this crate lets one thread at a time into it (calls
/// made from inside an event callback of the instance are not serialized, see below). The
/// safety comments at the calls into the library rely on this requirement.
///
/// # Event callbacks
///
/// While a callback registered with [`DPduApi::register_event_callback`] runs, the methods of
/// this type other than [`DPduApi::get_event_item`] return
/// [`DPduApiError::CalledFromEventCallback`] without calling the library (ISO 22900-2:2022
/// 8.2.4.2). The rule is per instance: a callback of one `DPduApi` may call another one. With
/// `serialized-calls`, `get_event_item` and the drop of the item it returned take no lock inside
/// a callback of the instance, so those calls are not serialized with the others.
pub struct DPduApi {
    /// Dropped by `Drop`, after `PDUDestruct`, unless the last handle is dropped inside one of
    /// this instance's own event callbacks (see there).
    sys: ManuallyDrop<Library>,
    /// The library's event tag points into this allocation (`Arc::as_ptr`), so it is kept, and
    /// never moved out, until `PDUDestruct` has run in `Drop`. Dropped by `Drop` with `sys`.
    api_tag_context: ManuallyDrop<Arc<ApiTagContext>>,
}

impl std::fmt::Debug for DPduApi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DPduApi").finish_non_exhaustive()
    }
}

impl DPduApi {
    /// Refuses a call from inside an event callback of this instance.
    fn refuse_inside_callback(&self) -> Result<(), DPduApiError> {
        if self.sys.in_event_callback() {
            return Err(DPduApiError::CalledFromEventCallback);
        }
        Ok(())
    }

    /// Refuses a call from inside an event callback, then takes the guard held across one library
    /// call (a no-op without the `serialized-calls` feature).
    ///
    /// The guard is not reentrant, so no caller-supplied code (an iterator, a callback's `Drop`)
    /// may run while it is held: such code could call this instance again and wait for the guard
    /// its own thread holds. A method that runs caller code calls [`Self::refuse_inside_callback`]
    /// first and takes the guard only once that code has run.
    fn enter(&self) -> Result<CallGuard<'_>, DPduApiError> {
        self.refuse_inside_callback()?;
        Ok(self.sys.call_guard())
    }

    /// Loads the D-PDU shared library and constructs the API context.
    pub fn new(path: &Path) -> Result<Self, DPduApiError> {
        info!(path = %path.display(), "loading D-PDU API library");
        #[cfg(windows)]
        // SAFETY: Loading runs the library's initialisation routines, and unloading its
        // termination routines; libloading requires them to be sound to run, which holds for a
        // vendor D-PDU library that the caller of `new` chose to trust (loading it is the trust
        // step of this crate). `DPduApiSys::from_library` resolves every D-PDU API entry point from
        // the library just loaded by `load_with_flags` and takes ownership of it, so the function
        // pointers stay valid for as long as `sys` lives. Calling them is only sound if the
        // library really exports the D-PDU API with the signatures in `iso22900-sys`.
        let sys = unsafe {
            DPduApiSys::from_library(
                iso22900_sys::libloading::os::windows::Library::load_with_flags(
                    path,
                    iso22900_sys::libloading::os::windows::LOAD_LIBRARY_SEARCH_DEFAULT_DIRS
                        | iso22900_sys::libloading::os::windows::LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
                )?,
            )
        }?;
        #[cfg(not(windows))]
        // SAFETY: Loading runs the library's initialisation routines, and unloading its
        // termination routines; libloading requires them to be sound to run, which holds for a
        // vendor D-PDU library that the caller of `new` chose to trust (loading it is the trust
        // step of this crate). `DPduApiSys::new` loads the library at `path` and resolves every
        // D-PDU API entry point from it. The `Library` is kept inside the returned `sys`, so the
        // function pointers stay valid for as long as `sys` lives. Calling them is only sound if
        // the library really exports the D-PDU API with the signatures in `iso22900-sys`.
        let sys = unsafe { DPduApiSys::new(path) }?;

        // An `Arc` rather than a `Box`: a pointer from `Arc::as_ptr` stays valid while any clone of
        // the `Arc` lives, also after the `Arc` moves, whereas moving a `Box` asserts unique
        // access and would invalidate a raw pointer derived from it earlier.
        let api_tag_context = Arc::new(ApiTagContext::new());
        let context_ptr = Arc::as_ptr(&api_tag_context).cast_mut().cast::<c_void>();
        let sys = Library::new(sys, api_tag_context.id());

        // SAFETY: `sys.PDUConstruct` is the entry point resolved above. The option string is null
        // (no options). `context_ptr` comes from `Arc::as_ptr` on `api_tag_context`, which stays
        // valid when the `Arc` moves into `Self`; `DPduApi` keeps the `Arc` until after
        // `PDUDestruct` ran in `Drop`. The pointer is an opaque tag to the library, which hands it
        // back unchanged to `event_callback_trampoline`, the only code that reads it, and only
        // through a shared reference (`*const ApiTagContext`); the `cast_mut` only fits the C
        // parameter type.
        check(unsafe { sys.PDUConstruct(ptr::null_mut(), context_ptr) })?;
        debug!(path = %path.display(), "D-PDU API library loaded (PDUConstruct OK)");
        Ok(Self {
            sys: ManuallyDrop::new(sys),
            api_tag_context: ManuallyDrop::new(api_tag_context),
        })
    }

    /// Connects to a module handle.
    pub fn module_connect(&self, module_handle: ModuleHandle) -> Result<(), DPduApiError> {
        let _call = self.enter()?;
        info!(module_handle = module_handle.0, "PDUModuleConnect");
        // SAFETY: The call takes only integer handles, no pointer. The handles came from earlier
        // calls to this library (or from the caller), and the D-PDU API answers one it does not
        // know with an error code, which `check` returns. Concurrent calls are as in the
        // thread-safety section of `DPduApi`'s docs.
        check(unsafe { self.sys.PDUModuleConnect(module_handle.0) })
    }

    /// Disconnects a module and clears callbacks registered for it.
    pub fn module_disconnect(&self, module_handle: ModuleHandle) -> Result<(), DPduApiError> {
        self.refuse_inside_callback()?;
        info!(module_handle = module_handle.0, "PDUModuleDisconnect");
        // Removed before the guard is taken, and so dropped after it is released: a callback's
        // `Drop` is caller code and may call this instance.
        let _removed = self.cleanup_event_callbacks_for_module(module_handle);
        let _call = self.sys.call_guard();
        // SAFETY: The call takes only integer handles, no pointer. The handles came from earlier
        // calls to this library (or from the caller), and the D-PDU API answers one it does not
        // know with an error code, which `check` returns. Concurrent calls are as in the
        // thread-safety section of `DPduApi`'s docs.
        check(unsafe { self.sys.PDUModuleDisconnect(module_handle.0) })
    }

    /// Reads the module timestamp counter.
    pub fn get_timestamp(&self, module_handle: ModuleHandle) -> Result<UNUM32, DPduApiError> {
        let _call = self.enter()?;
        let mut timestamp = 0;
        // SAFETY: `sys.PDUGetTimestamp` takes the module handle and one out-pointer. `&mut
        // timestamp` points to a live, writable local `UNUM32` that the library fills in with one
        // value; it is read only after `check` returned success.
        check(unsafe { self.sys.PDUGetTimestamp(module_handle.0, &mut timestamp) })?;
        Ok(timestamp)
    }

    /// Reads module/API version metadata.
    pub fn get_version(&self, module_handle: ModuleHandle) -> Result<VersionInfo, DPduApiError> {
        let _call = self.enter()?;
        // SAFETY: `PDU_VERSION_DATA` is a plain C struct of `UNUM32` fields and `CHAR8` arrays, for
        // which the all-zero bit pattern is a valid value.
        let mut version = unsafe { MaybeUninit::<PDU_VERSION_DATA>::zeroed().assume_init() };
        // SAFETY: `sys.PDUGetVersion` takes the module handle and one out-pointer. `&mut version`
        // points to the live, writable, zero-initialized local above, which has the size and
        // alignment of `PDU_VERSION_DATA`; the library fills it in. The text fields are read
        // afterwards by `decode_version_info`, which does not rely on a NUL terminator.
        check(unsafe { self.sys.PDUGetVersion(module_handle.0, &mut version) })?;
        Ok(decode_version_info(&version))
    }

    /// Returns available module IDs and metadata.
    pub fn get_module_ids(&self) -> Result<ApiItem<'_, BorrowedModuleItem>, DPduApiError> {
        let _call = self.enter()?;
        let mut item_ptr = ptr::null_mut();
        // SAFETY: `sys.PDUGetModuleIds` writes one pointer to an item it allocates. `&mut item_ptr`
        // points to a live, writable local null `*mut PDU_MODULE_ITEM`.
        check(unsafe { self.sys.PDUGetModuleIds(&mut item_ptr) })?;
        // SAFETY: on success the library returns an item of this type, or null (rejected).
        unsafe { ApiItem::from_raw(&self.sys, item_ptr.cast()) }
    }

    /// Queries resource status for a list of `(module, resource)` pairs.
    pub fn get_resource_status<C: IntoIterator<Item = (ModuleHandle, ResourceId)>>(
        &self,
        entries: C,
    ) -> Result<OwnedResourceStatusItem, DPduApiError> {
        self.refuse_inside_callback()?;
        // Collected before the guard is taken: the caller's iterator may call this instance.
        let mut item = OwnedResourceStatusItem::from_entries(entries)?;
        let raw = item.as_mut_raw()?;
        let _call = self.sys.call_guard();
        // SAFETY: `sys.PDUGetResourceStatus` reads the entries of the item and writes each one's
        // status. `raw` is `item`'s item with its entry count and entry pointer refreshed from the
        // vector `item` owns, so the pointer is null for zero entries or points to that many initialized
        // entries; `item` is alive and exclusively borrowed for the call.
        check(unsafe { self.sys.PDUGetResourceStatus(raw) })?;
        Ok(item)
    }

    /// Resolves matching resource IDs for a descriptor on a module.
    pub fn get_resource_ids(
        &self,
        module_handle: ModuleHandle,
        resource_descriptor: &ResourceDescriptor,
    ) -> Result<ApiItem<'_, BorrowedResourceIdItem>, DPduApiError> {
        let _call = self.enter()?;
        let mut descriptor = EncodedResourceDescriptor::new(resource_descriptor)?;
        let mut item_ptr = ptr::null_mut();
        // SAFETY: `sys.PDUGetResourceIds` reads the descriptor and writes one pointer to an item it
        // allocates. `descriptor.ffi` is a `PDU_RSC_DATA` whose pin pointer is null or points to
        // the pin vector (count `NumPinData`) kept in `descriptor`, which outlives the call. `&mut
        // item_ptr` points to a live, writable local null `*mut PDU_RSC_ID_ITEM`.
        check(unsafe {
            self.sys
                .PDUGetResourceIds(module_handle.0, &mut descriptor.ffi, &mut item_ptr)
        })?;
        // SAFETY: on success the library returns an item of this type, or null (rejected).
        unsafe { ApiItem::from_raw(&self.sys, item_ptr.cast()) }
    }

    /// Returns modules currently conflicting with a resource.
    pub fn get_conflicting_resources(
        &self,
        resource_id: ResourceId,
        modules: &[ModuleHandle],
    ) -> Result<ApiItem<'_, BorrowedResourceConflictItem>, DPduApiError> {
        let _call = self.enter()?;
        let mut module_data: Vec<PDU_MODULE_DATA> = Vec::with_capacity(modules.len());
        for module in modules {
            module_data.push(PDU_MODULE_DATA {
                ModuleTypeId: 0,
                hMod: module.0,
                pVendorModuleName: ptr::null_mut(),
                pVendorAdditionalInfo: ptr::null_mut(),
                ModuleStatus: E_PDU_STATUS::PDU_MODST_NOT_AVAIL,
            });
        }
        let mut module_item = PDU_MODULE_ITEM {
            ItemType: E_PDU_IT::PDU_IT_MODULE_ID,
            NumEntries: crate::unum32_len(module_data.len(), "NumEntries")?,
            pModuleData: if module_data.is_empty() {
                ptr::null_mut()
            } else {
                module_data.as_mut_ptr()
            },
        };
        let mut item_ptr = ptr::null_mut();
        // SAFETY: `sys.PDUGetConflictingResources` reads the module list and writes one pointer to
        // an item it allocates. `module_item.pModuleData` is null or points to the first of the
        // `module_data.len()` initialized entries of `module_data`, which is neither resized nor
        // dropped before the call returns; its vendor-name pointers are null. `&mut item_ptr`
        // points to a live, writable local null `*mut PDU_MODULE_ITEM`.
        check(unsafe {
            self.sys
                .PDUGetConflictingResources(resource_id.0, &mut module_item, &mut item_ptr)
        })?;
        // SAFETY: on success the library returns an item of this type, or null (rejected).
        unsafe { ApiItem::from_raw(&self.sys, item_ptr.cast()) }
    }

    /// Creates a communication logical link using a resource id or descriptor.
    pub fn create_com_logical_link(
        &self,
        module_handle: ModuleHandle,
        resource: Resource,
        cll_tag: Option<usize>,
        creation_flags: FlagData,
    ) -> Result<ComLogicalLinkHandle, DPduApiError> {
        let _call = self.enter()?;
        let (mut resource_descriptor, resource_id) = match resource {
            Resource::ById(id) => (None, Some(id)),
            Resource::ByDescriptor(descriptor) => {
                (Some(EncodedResourceDescriptor::new(&descriptor)?), None)
            }
        };
        let mut flags = EncodedFlagData::from_bytes(creation_flags.bytes)?;
        let mut handle = 0;
        // SAFETY: `sys.PDUCreateComLogicalLink` reads the descriptor (when given) and the flags and
        // writes the new handle. The descriptor pointer is null or points to
        // `resource_descriptor`'s `ffi`, whose pin pointer targets a vector it owns; `flags.ffi` is
        // a `PDU_FLAG_DATA` whose byte pointer is null or targets the vector `flags` owns; both
        // locals outlive the call. `&mut handle` points to a live, writable local `UNUM32`. The tag
        // is an integer cast to a pointer that the library stores as an opaque value and never
        // dereferences.
        check(unsafe {
            self.sys.PDUCreateComLogicalLink(
                module_handle.0,
                resource_descriptor
                    .as_mut()
                    .map_or(ptr::null_mut(), |d| &mut d.ffi),
                resource_id.map_or(PDU_ID_UNDEF, |id| id.0),
                cll_tag
                    .map(|tag| tag as *mut c_void)
                    .unwrap_or(ptr::null_mut()),
                &mut handle,
                &mut flags.ffi,
            )
        })?;
        debug!(
            module_handle = module_handle.0,
            cll_handle = handle,
            "PDUCreateComLogicalLink"
        );
        Ok(ComLogicalLinkHandle(handle))
    }

    /// Destroys a communication logical link and removes its callback registration.
    pub fn destroy_com_logical_link(
        &self,
        module_handle: ModuleHandle,
        logical_link_handle: ComLogicalLinkHandle,
    ) -> Result<(), DPduApiError> {
        self.refuse_inside_callback()?;
        debug!(
            module_handle = module_handle.0,
            cll_handle = logical_link_handle.0,
            "PDUDestroyComLogicalLink"
        );
        // Removed before the guard is taken, and so dropped after it is released: a callback's
        // `Drop` is caller code and may call this instance.
        let _removed = self.cleanup_event_callback_for_link(module_handle, logical_link_handle);
        let _call = self.sys.call_guard();
        // SAFETY: The call takes only integer handles, no pointer. The handles came from earlier
        // calls to this library (or from the caller), and the D-PDU API answers one it does not
        // know with an error code, which `check` returns. Concurrent calls are as in the
        // thread-safety section of `DPduApi`'s docs. The callback registered for the link was
        // removed above, so the registry does not outlive the link.
        check(unsafe {
            self.sys
                .PDUDestroyComLogicalLink(module_handle.0, logical_link_handle.0)
        })
    }

    /// Connects a communication logical link.
    pub fn connect_com_logical_link(
        &self,
        module_handle: ModuleHandle,
        logical_link_handle: ComLogicalLinkHandle,
    ) -> Result<(), DPduApiError> {
        let _call = self.enter()?;
        info!(
            module_handle = module_handle.0,
            cll_handle = logical_link_handle.0,
            "PDUConnect"
        );
        // SAFETY: The call takes only integer handles, no pointer. The handles came from earlier
        // calls to this library (or from the caller), and the D-PDU API answers one it does not
        // know with an error code, which `check` returns. Concurrent calls are as in the
        // thread-safety section of `DPduApi`'s docs.
        check(unsafe { self.sys.PDUConnect(module_handle.0, logical_link_handle.0) })
    }

    /// Disconnects a communication logical link.
    pub fn disconnect_com_logical_link(
        &self,
        module_handle: ModuleHandle,
        logical_link_handle: ComLogicalLinkHandle,
    ) -> Result<(), DPduApiError> {
        let _call = self.enter()?;
        info!(
            module_handle = module_handle.0,
            cll_handle = logical_link_handle.0,
            "PDUDisconnect"
        );
        // SAFETY: The call takes only integer handles, no pointer. The handles came from earlier
        // calls to this library (or from the caller), and the D-PDU API answers one it does not
        // know with an error code, which `check` returns. Concurrent calls are as in the
        // thread-safety section of `DPduApi`'s docs.
        check(unsafe {
            self.sys
                .PDUDisconnect(module_handle.0, logical_link_handle.0)
        })
    }

    /// Applies a resource lock mask to a link.
    pub fn lock_resource(
        &self,
        module_handle: ModuleHandle,
        logical_link_handle: ComLogicalLinkHandle,
        lock_mask: UNUM32,
    ) -> Result<(), DPduApiError> {
        let _call = self.enter()?;
        // SAFETY: The call takes only integer handles, no pointer. The handles came from earlier
        // calls to this library (or from the caller), and the D-PDU API answers one it does not
        // know with an error code, which `check` returns. Concurrent calls are as in the
        // thread-safety section of `DPduApi`'s docs. The lock mask is a plain bit mask.
        check(unsafe {
            self.sys
                .PDULockResource(module_handle.0, logical_link_handle.0, lock_mask)
        })
    }

    /// Releases a resource lock mask from a link.
    pub fn unlock_resource(
        &self,
        module_handle: ModuleHandle,
        logical_link_handle: ComLogicalLinkHandle,
        lock_mask: UNUM32,
    ) -> Result<(), DPduApiError> {
        let _call = self.enter()?;
        // SAFETY: The call takes only integer handles, no pointer. The handles came from earlier
        // calls to this library (or from the caller), and the D-PDU API answers one it does not
        // know with an error code, which `check` returns. Concurrent calls are as in the
        // thread-safety section of `DPduApi`'s docs. The lock mask is a plain bit mask.
        check(unsafe {
            self.sys
                .PDUUnlockResource(module_handle.0, logical_link_handle.0, lock_mask)
        })
    }

    /// Reads a COM parameter by id.
    pub fn get_com_param(
        &self,
        module_handle: ModuleHandle,
        logical_link_handle: ComLogicalLinkHandle,
        param_id: ObjectId,
    ) -> Result<ApiItem<'_, BorrowedParamItem>, DPduApiError> {
        let _call = self.enter()?;
        let mut item_ptr = ptr::null_mut();
        // SAFETY: `sys.PDUGetComParam` takes handles and the parameter id and writes one pointer to
        // an item it allocates. `&mut item_ptr` points to a live, writable local null `*mut
        // PDU_PARAM_ITEM`.
        check(unsafe {
            self.sys.PDUGetComParam(
                module_handle.0,
                logical_link_handle.0,
                param_id.0,
                &mut item_ptr,
            )
        })?;
        // SAFETY: on success the library returns an item of this type, or null (rejected).
        unsafe { ApiItem::from_raw(&self.sys, item_ptr.cast()) }
    }

    /// Writes a COM parameter.
    pub fn set_com_param(
        &self,
        module_handle: ModuleHandle,
        logical_link_handle: ComLogicalLinkHandle,
        param: ComParam,
    ) -> Result<(), DPduApiError> {
        let _call = self.enter()?;
        let mut encoded = EncodedComParam::new_owned(param)?;
        // SAFETY: `sys.PDUSetComParam` reads the parameter item. `encoded.ffi` is a
        // `PDU_PARAM_ITEM` whose data pointer targets the heap storage `encoded` owns (a scalar
        // in a `HeapCell`, or a metadata `HeapCell` whose array pointer targets the vector or
        // aligned buffer `encoded` also owns). Those pointers were taken with `as_mut_ptr` and
        // stay valid when `encoded` moved, since a move creates no reference to the heap storage;
        // `encoded` is alive and not otherwise accessed for the call, so the pointers are valid
        // and the data matches the item's data type.
        check(unsafe {
            self.sys
                .PDUSetComParam(module_handle.0, logical_link_handle.0, &mut encoded.ffi)
        })
    }

    /// Starts a communication primitive and returns its handle.
    ///
    /// Fails with [`DPduApiError::InvalidArgument`], without calling the library, when an
    /// expected response's mask and pattern differ in length (see [`ExpectedResponse`]).
    pub fn start_com_primitive(
        &self,
        module_handle: ModuleHandle,
        logical_link_handle: ComLogicalLinkHandle,
        primitive_type: ComPrimitiveType,
        mut cop_data: Vec<u8>,
        control: ComPrimitiveControl,
        cop_tag: usize,
    ) -> Result<ComPrimitiveHandle, DPduApiError> {
        let _call = self.enter()?;
        let mut control = EncodedComPrimitiveControl::new_owned(control)?;
        let cop_data_len = crate::unum32_len(cop_data.len(), "cop_data length")?;
        let mut handle = 0;
        // SAFETY: `sys.PDUStartComPrimitive` reads the primitive data and control block and writes
        // the new handle. `cop_data` is a live vector, so the data pointer is null for zero bytes
        // or points to `cop_data.len()` initialized bytes (the size argument); `control.ffi` is a
        // `PDU_COP_CTRL_DATA` whose flag, expected-response, mask, pattern and unique-id pointers
        // target buffers `control` owns and keeps unmodified (each response's mask and pattern have
        // equal lengths, checked when `control` was encoded); `&mut handle` points to a live,
        // writable local `UNUM32`. The tag is an integer cast to a pointer that the library stores
        // as an opaque value and never dereferences.
        check(unsafe {
            self.sys.PDUStartComPrimitive(
                module_handle.0,
                logical_link_handle.0,
                primitive_type.as_raw(),
                cop_data_len,
                if cop_data.is_empty() {
                    ptr::null_mut()
                } else {
                    cop_data.as_mut_ptr()
                },
                &mut control.ffi,
                cop_tag as *mut c_void,
                &mut handle,
            )
        })?;
        Ok(ComPrimitiveHandle(handle))
    }

    /// Cancels a running communication primitive.
    pub fn cancel_com_primitive(
        &self,
        module_handle: ModuleHandle,
        logical_link_handle: ComLogicalLinkHandle,
        primitive_handle: ComPrimitiveHandle,
    ) -> Result<(), DPduApiError> {
        let _call = self.enter()?;
        // SAFETY: The call takes only integer handles, no pointer. The handles came from earlier
        // calls to this library (or from the caller), and the D-PDU API answers one it does not
        // know with an error code, which `check` returns. Concurrent calls are as in the
        // thread-safety section of `DPduApi`'s docs.
        check(unsafe {
            self.sys.PDUCancelComPrimitive(
                module_handle.0,
                logical_link_handle.0,
                primitive_handle.0,
            )
        })
    }

    /// Returns primitive execution status and timing info.
    pub fn get_status(
        &self,
        module_handle: ModuleHandle,
        logical_link_handle: ComLogicalLinkHandle,
        primitive_handle: ComPrimitiveHandle,
    ) -> Result<StatusInfo, DPduApiError> {
        let _call = self.enter()?;
        let mut status = E_PDU_STATUS::PDU_COPST_IDLE;
        let mut timestamp = 0;
        let mut extra_info = 0;
        // SAFETY: `sys.PDUGetStatus` writes three values. `&mut status`, `&mut timestamp` and `&mut
        // extra_info` point to distinct live, writable locals of the types the library writes
        // (`E_PDU_STATUS`, which accepts any `c_uint` value, and two `UNUM32`); they are read only
        // after `check` returned success.
        check(unsafe {
            self.sys.PDUGetStatus(
                module_handle.0,
                logical_link_handle.0,
                primitive_handle.0,
                &mut status,
                &mut timestamp,
                &mut extra_info,
            )
        })?;
        Ok(StatusInfo {
            status: PduStatus(status.0 as UNUM32),
            timestamp,
            extra_info,
        })
    }

    /// Returns last error details for a logical link.
    pub fn get_last_error(
        &self,
        module_handle: ModuleHandle,
        logical_link_handle: ComLogicalLinkHandle,
    ) -> Result<LastErrorInfo, DPduApiError> {
        let _call = self.enter()?;
        let mut error_code = T_PDU_ERR_EVT::PDU_ERR_EVT_NOERROR;
        let mut primitive_handle = 0;
        let mut timestamp = 0;
        let mut extra_error_info = 0;
        // SAFETY: `sys.PDUGetLastError` writes four values. `&mut error_code`, `&mut
        // primitive_handle`, `&mut timestamp` and `&mut extra_error_info` point to distinct live,
        // writable locals of the types the library writes (`T_PDU_ERR_EVT`, which accepts any
        // `c_uint` value, and three `UNUM32`); they are read only after `check` returned success.
        check(unsafe {
            self.sys.PDUGetLastError(
                module_handle.0,
                logical_link_handle.0,
                &mut error_code,
                &mut primitive_handle,
                &mut timestamp,
                &mut extra_error_info,
            )
        })?;
        Ok(LastErrorInfo {
            error_code: ErrorEventCode(error_code.0 as UNUM32),
            com_primitive_handle: ComPrimitiveHandle(primitive_handle),
            timestamp,
            extra_error_info,
        })
    }

    /// Pops one event item from the logical-link event queue.
    pub fn get_event_item(
        &self,
        module_handle: ModuleHandle,
        logical_link_handle: ComLogicalLinkHandle,
    ) -> Result<ApiItem<'_, BorrowedEventItem>, DPduApiError> {
        // The one call allowed inside an event callback (ISO 22900-2:2022 8.2.4.2), so it does not
        // refuse there; `call_guard` takes no lock there either.
        let _call = self.sys.call_guard();
        let mut item_ptr = ptr::null_mut();
        // SAFETY: `sys.PDUGetEventItem` takes handles and writes one pointer to an item it
        // allocates. `&mut item_ptr` points to a live, writable local null `*mut PDU_EVENT_ITEM`.
        check(unsafe {
            self.sys
                .PDUGetEventItem(module_handle.0, logical_link_handle.0, &mut item_ptr)
        })?;
        // SAFETY: on success the library returns an item of this type, or null (rejected).
        unsafe { ApiItem::from_raw(&self.sys, item_ptr.cast()) }
    }

    /// Registers an event callback for a specific `(module, link)` pair.
    ///
    /// The library calls `callback` on a thread of its own (ISO 22900-2:2022 8.2.4.2), not on the
    /// caller's, and callbacks of different links may be delivered from different library
    /// threads at the same time. This crate runs them one at a time: the callback registry's lock
    /// is held while a callback runs, so a callback should be short.
    ///
    /// The only call into this crate allowed from inside the callback is
    /// [`DPduApi::get_event_item`] (ISO 22900-2:2022 8.2.4.2, 8.4.22.1); every other method of
    /// `DPduApi` returns [`DPduApiError::CalledFromEventCallback`] without calling the library.
    /// Dropping an item that `get_event_item` returned is allowed there. `Drop` cannot refuse, so
    /// when the callback drops the last handle to this `DPduApi`, `Drop` logs an error and skips
    /// `PDUDestruct`, leaving the library loaded and constructed and leaking it and the callback
    /// context, since the delivering library thread still uses them; avoid that by not keeping the
    /// last handle in a callback.
    ///
    /// Replaces a callback registered earlier for the same pair.
    pub fn register_event_callback<F>(
        &self,
        module_handle: ModuleHandle,
        logical_link_handle: ComLogicalLinkHandle,
        callback: F,
    ) -> Result<(), DPduApiError>
    where
        F: FnMut(EventNotification) + Send + 'static,
    {
        self.refuse_inside_callback()?;
        let key = (module_handle, logical_link_handle);
        // Bound before the guard is taken, and so dropped after it is released: a replaced
        // callback's `Drop` is caller code and may call this instance.
        let _replaced = self
            .api_tag_context
            .callbacks
            .lock()
            .map_err(poisoned)?
            .insert(key, Box::new(callback));

        // The guard is released at the end of this block, before a failed registration's
        // callback is removed and dropped below: its `Drop` is caller code and may call this
        // instance.
        let result = {
            let _call = self.sys.call_guard();
            // SAFETY: `sys.PDURegisterEventCallback` takes handles and the callback.
            // `event_callback_trampoline` has the calling convention and signature of the
            // library's `CALLBACKFNC` (stdcall on Windows x86, C elsewhere). The library calls it
            // with the tag given to `PDUConstruct`, which points to `api_tag_context`, alive until
            // the library has been destructed in `Drop`. The registry entry was inserted before
            // this call and its lock is not held here.
            check(unsafe {
                self.sys.PDURegisterEventCallback(
                    module_handle.0,
                    logical_link_handle.0,
                    Some(event_callback_trampoline),
                )
            })
        };
        if result.is_err() {
            let _removed = self
                .api_tag_context
                .callbacks
                .lock()
                .map_err(poisoned)?
                .remove(&key);
        }
        result
    }

    /// Removes the link's callback and returns it, for the caller to drop once no lock is held.
    fn cleanup_event_callback_for_link(
        &self,
        module_handle: ModuleHandle,
        logical_link_handle: ComLogicalLinkHandle,
    ) -> Option<EventCallback> {
        let key = (module_handle, logical_link_handle);
        self.api_tag_context
            .callbacks
            .lock()
            .ok()
            .and_then(|mut callbacks| callbacks.remove(&key))
    }

    /// Removes the module's callbacks and returns them, for the caller to drop once no lock is
    /// held.
    fn cleanup_event_callbacks_for_module(
        &self,
        module_handle: ModuleHandle,
    ) -> Vec<EventCallback> {
        self.api_tag_context
            .callbacks
            .lock()
            .map(|mut callbacks| {
                callbacks
                    .extract_if(|(h_mod, _), _| *h_mod == module_handle)
                    .map(|(_, callback)| callback)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Unregisters a previously registered event callback.
    pub fn unregister_event_callback(
        &self,
        module_handle: ModuleHandle,
        logical_link_handle: ComLogicalLinkHandle,
    ) -> Result<(), DPduApiError> {
        self.refuse_inside_callback()?;
        // Removed before the guard is taken, and so dropped after it is released: the callback's
        // `Drop` is caller code and may call this instance.
        let _removed = self
            .api_tag_context
            .callbacks
            .lock()
            .map_err(poisoned)?
            .remove(&(module_handle, logical_link_handle));
        let _call = self.sys.call_guard();
        // SAFETY: `sys.PDURegisterEventCallback` with `None` takes only integer handles and clears
        // the registration; the library's function pointer is the one resolved at load time.
        check(unsafe {
            self.sys
                .PDURegisterEventCallback(module_handle.0, logical_link_handle.0, None)
        })
    }

    /// Resolves an object ID from object type and short name.
    pub fn get_object_id(
        &self,
        object_type: ObjectType,
        short_name: &str,
    ) -> Result<ObjectId, DPduApiError> {
        let _call = self.enter()?;
        let short_name = CString::new(short_name).map_err(DPduApiError::InvalidShortName)?;
        let mut object_id = 0;
        // SAFETY: `sys.PDUGetObjectId` reads the short name and writes the id. `short_name` is a
        // `CString` local, so the pointer targets a NUL-terminated string that stays alive until
        // the end of this function; `cast_mut` only adapts the binding's `*mut CHAR8` and relies on
        // the library not writing to its input string. `&mut object_id` points to a live, writable
        // local `UNUM32`.
        check(unsafe {
            self.sys.PDUGetObjectId(
                object_type.as_raw(),
                short_name.as_ptr().cast_mut(),
                &mut object_id,
            )
        })?;
        Ok(ObjectId(object_id))
    }

    /// Reads the current unique-response-id table.
    pub fn get_unique_resp_id_table(
        &self,
        module_handle: ModuleHandle,
        logical_link_handle: ComLogicalLinkHandle,
    ) -> Result<ApiItem<'_, BorrowedUniqueRespIdTableItem>, DPduApiError> {
        let _call = self.enter()?;
        let mut item_ptr = ptr::null_mut();
        // SAFETY: `sys.PDUGetUniqueRespIdTable` takes handles and writes one pointer to an item it
        // allocates. `&mut item_ptr` points to a live, writable local null `*mut
        // PDU_UNIQUE_RESP_ID_TABLE_ITEM`.
        check(unsafe {
            self.sys
                .PDUGetUniqueRespIdTable(module_handle.0, logical_link_handle.0, &mut item_ptr)
        })?;
        // SAFETY: on success the library returns an item of this type, or null (rejected).
        unsafe { ApiItem::from_raw(&self.sys, item_ptr.cast()) }
    }

    /// Replaces the unique-response-id table with provided entries.
    pub fn set_unique_resp_id_table(
        &self,
        module_handle: ModuleHandle,
        logical_link_handle: ComLogicalLinkHandle,
        entries: Vec<UniqueResponseEntry>,
    ) -> Result<(), DPduApiError> {
        let _call = self.enter()?;
        let mut table = EncodedUniqueResponseTable::new_owned(entries)?;
        // SAFETY: `sys.PDUSetUniqueRespIdTable` reads the table. `table.ffi` is a
        // `PDU_UNIQUE_RESP_ID_TABLE_ITEM` whose entry pointer targets the entries vector of
        // `table`, whose parameter pointers target `table`'s parameter vector and whose parameter
        // data pointers target `table`'s scalar vectors or the storage of its encoded parameters.
        // Every vector was sized in advance, so none reallocated and no pointer dangles, and each
        // pointer came from `as_mut_ptr` (or a `HeapCell`) of its vector without a reference to
        // the elements, so no later push or move of `table` invalidated an earlier pointer. `&mut
        // table.ffi` borrows only the `ffi` field, not the storage the pointers target, and
        // `table` is alive and not otherwise accessed for the call.
        check(unsafe {
            self.sys
                .PDUSetUniqueRespIdTable(module_handle.0, logical_link_handle.0, &mut table.ffi)
        })
    }

    /// Executes an IOCTL and returns output item data.
    pub fn io_ctl_with_output(
        &self,
        module_handle: ModuleHandle,
        logical_link_handle: ComLogicalLinkHandle,
        io_ctl_command_id: UNUM32,
        input: Option<&BorrowedDataItem>,
    ) -> Result<ApiItem<'_, BorrowedDataItem>, DPduApiError> {
        let _call = self.enter()?;
        let input_ptr = input.map_or(ptr::null_mut(), |item| {
            item as *const BorrowedDataItem as *mut PDU_DATA_ITEM
        });

        let mut output_ptr = ptr::null_mut();
        // SAFETY: `sys.PDUIoCtl` takes handles, the command id, an input item and one out-pointer.
        // `input_ptr` is null or the address of `*input`, a `BorrowedDataItem`, which is
        // `repr(transparent)` over `PDU_DATA_ITEM` and (by its invariant) an item the library
        // returned or an owned builder made, so its data pointer is valid for its item type; an
        // owned builder took that pointer with `as_mut_ptr` from storage it owns, so it stays
        // valid when the builder moves. The item pointer comes from a shared reference, so this
        // relies on the library treating the input item as read-only (the storage behind its data
        // pointer is not borrowed). `&mut output_ptr` points to a live, writable local null `*mut
        // PDU_DATA_ITEM`.
        check(unsafe {
            self.sys.PDUIoCtl(
                module_handle.0,
                logical_link_handle.0,
                io_ctl_command_id,
                input_ptr,
                &mut output_ptr,
            )
        })?;
        // SAFETY: on success the library returns an item of this type, or null (rejected).
        unsafe { ApiItem::from_raw(&self.sys, output_ptr.cast()) }
    }

    /// Executes an IOCTL that does not return output item data.
    pub fn io_ctl_without_output(
        &self,
        module_handle: ModuleHandle,
        logical_link_handle: ComLogicalLinkHandle,
        io_ctl_command_id: UNUM32,
        input: Option<&BorrowedDataItem>,
    ) -> Result<(), DPduApiError> {
        let _call = self.enter()?;
        let input_ptr = input.map_or(ptr::null_mut(), |item| {
            item as *const BorrowedDataItem as *mut PDU_DATA_ITEM
        });
        // SAFETY: `sys.PDUIoCtl` takes handles, the command id and the input item as above
        // (`input_ptr` is null or the address of `*input`, valid by `BorrowedDataItem`'s invariant,
        // including the data pointer of an owned builder, which survives the builder's moves; the
        // library must treat the item as read-only). The output pointer is null, which asks for
        // no output item, so there is nothing to free or write back.
        check(unsafe {
            self.sys.PDUIoCtl(
                module_handle.0,
                logical_link_handle.0,
                io_ctl_command_id,
                input_ptr,
                ptr::null_mut(),
            )
        })
    }
}

impl Drop for DPduApi {
    fn drop(&mut self) {
        if self.sys.in_event_callback() {
            // The last handle went away inside a callback of this instance (the library thread
            // that delivers it holds the callback registry's lock and uses `api_tag_context`).
            // `PDUDestruct` is not allowed there (ISO 22900-2:2022 8.2.4.2), and unloading the
            // library or freeing the context would pull them from under that thread, so both are
            // left alone: the library stays loaded and constructed, and the memory is leaked.
            error!(
                "the last handle to a DPduApi was dropped inside its own event callback; PDUDestruct is skipped and the library and its callback context are leaked"
            );
            return;
        }
        // SAFETY: `sys.PDUDestruct` takes no argument. `drop` runs once, so the library is
        // destructed once, and `sys` and `api_tag_context` are dropped only after this block, so
        // the library stays loaded and the event tag stays valid while it runs. After it returns,
        // `DPduApi` makes no further call into the library.
        unsafe {
            let _call = self.sys.call_guard();
            let _ = self.sys.PDUDestruct();
        }
        // SAFETY: `drop` runs once and nothing uses the two fields afterwards; they are dropped in
        // the order of declaration, the library first and the context it points into after it.
        unsafe {
            ManuallyDrop::drop(&mut self.sys);
            ManuallyDrop::drop(&mut self.api_tag_context);
        }
    }
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<DPduApi>();
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error as _;

    #[test]
    fn unum32_len_passes_a_length_that_fits() {
        assert_eq!(unum32_len(0, "n").expect("zero fits"), 0);
        assert_eq!(
            unum32_len(UNUM32::MAX as usize, "n").expect("the largest UNUM32 fits"),
            UNUM32::MAX
        );
    }

    /// A length above `UNUM32::MAX` exists only where `usize` is wider than 32 bits.
    #[cfg(target_pointer_width = "64")]
    #[test]
    fn unum32_len_refuses_a_length_above_the_field_and_keeps_the_cause() {
        let error = unum32_len(UNUM32::MAX as usize + 1, "NumFlagBytes")
            .expect_err("a length one above UNUM32::MAX does not fit");
        assert!(matches!(
            error,
            DPduApiError::UnsupportedSize {
                what: "NumFlagBytes",
                ..
            }
        ));
        assert!(
            error.source().is_some(),
            "the conversion error is the source"
        );
        assert!(error.to_string().contains("NumFlagBytes"));
    }
}
