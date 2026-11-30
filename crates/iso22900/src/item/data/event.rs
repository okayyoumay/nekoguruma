use super::*;

/// Event/result flag payload wrapper.
///
/// A value is either one the D-PDU library returned (live until it is destroyed) or one an owned
/// builder of this crate holds, so `pFlagData` is null or valid for `NumFlagBytes` bytes.
#[repr(transparent)]
#[derive(Debug)]
pub struct BorrowedFlagData(pub(crate) PDU_FLAG_DATA);

impl BorrowedFlagData {
    /// Returns number of flag bytes.
    pub fn num_flag_bytes(&self) -> UNUM32 {
        self.0.NumFlagBytes
    }

    /// Returns immutable flag bytes.
    pub fn bytes(&self) -> Result<&[u8], DPduApiError> {
        // SAFETY: `self` meets the invariant of `BorrowedFlagData`, so `pFlagData` is null or valid
        // for `NumFlagBytes` bytes; `ffi_slice` rejects null with a nonzero count, and the slice
        // borrows `self`.
        unsafe {
            ffi_slice(
                self.0.pFlagData.cast::<u8>(),
                self.0.NumFlagBytes,
                "event flag bytes",
            )
        }
    }
}

/// Extra-info payload for result events.
///
/// A value is either one the D-PDU library returned (live until it is destroyed) or one an owned
/// builder of this crate holds, so `pHeaderBytes` and `pFooterBytes` are null or valid for
/// `NumHeaderBytes` and `NumFooterBytes` bytes.
#[repr(transparent)]
#[derive(Debug)]
pub struct BorrowedExtraInfoData(pub(crate) PDU_EXTRA_INFO);

impl BorrowedExtraInfoData {
    /// Returns number of header bytes.
    pub fn num_header_bytes(&self) -> UNUM32 {
        self.0.NumHeaderBytes
    }

    /// Returns number of footer bytes.
    pub fn num_footer_bytes(&self) -> UNUM32 {
        self.0.NumFooterBytes
    }

    /// Returns immutable header bytes.
    pub fn header_bytes(&self) -> Result<&[u8], DPduApiError> {
        // SAFETY: `self` meets the invariant of `BorrowedExtraInfoData`, so `pHeaderBytes` is null
        // or valid for `NumHeaderBytes` bytes; `ffi_slice` rejects null with a nonzero count, and
        // the slice borrows `self`.
        unsafe {
            ffi_slice(
                self.0.pHeaderBytes.cast::<u8>(),
                self.0.NumHeaderBytes,
                "event header bytes",
            )
        }
    }

    /// Returns immutable footer bytes.
    pub fn footer_bytes(&self) -> Result<&[u8], DPduApiError> {
        // SAFETY: `self` meets the invariant of `BorrowedExtraInfoData`, so `pFooterBytes` is null
        // or valid for `NumFooterBytes` bytes; `ffi_slice` rejects null with a nonzero count, and
        // the slice borrows `self`.
        unsafe {
            ffi_slice(
                self.0.pFooterBytes.cast::<u8>(),
                self.0.NumFooterBytes,
                "event footer bytes",
            )
        }
    }
}

/// Result-event payload.
///
/// A value is either one the D-PDU library returned (live until it is destroyed) or one an owned
/// builder of this crate holds, so `pDataBytes` is null or valid for `NumDataBytes` bytes,
/// `pExtraInfo` is null or points to a live extra-info structure meeting the invariant of
/// [`BorrowedExtraInfoData`], and its `RxFlag` and `TimestampFlags` each meet the invariant of
/// [`BorrowedFlagData`] (their pointers are null or valid for their byte counts).
///
/// A copy of a result event made by `ToOwned for BorrowedEventItem` is shallow and meets this
/// invariant only while the library item it was copied from is not destroyed.
#[repr(transparent)]
#[derive(Debug)]
pub struct BorrowedResultData(pub(crate) PDU_RESULT_DATA);

impl BorrowedResultData {
    /// Returns received flag data.
    pub fn rx_flag(&self) -> &BorrowedFlagData {
        // SAFETY: `BorrowedFlagData` is `repr(transparent)` over `PDU_FLAG_DATA` (`TransparentOver`
        // pair in `item.rs`), and `RxFlag` is a field of `self`, so the reference has the field's
        // lifetime. `self` meets the invariant of `BorrowedResultData`, which states that its
        // `RxFlag` meets the invariant of `BorrowedFlagData`, so the cast value meets the
        // wrapper's invariant.
        unsafe { &*(&self.0.RxFlag as *const PDU_FLAG_DATA as *const BorrowedFlagData) }
    }

    /// Returns unique response identifier.
    pub fn unique_resp_identifier(&self) -> UNUM32 {
        self.0.UniqueRespIdentifier
    }

    /// Returns acceptance id.
    pub fn acceptance_id(&self) -> UNUM32 {
        self.0.AcceptanceId
    }

    /// Returns timestamp flag data.
    pub fn timestamp_flags(&self) -> &BorrowedFlagData {
        // SAFETY: `BorrowedFlagData` is `repr(transparent)` over `PDU_FLAG_DATA`, and
        // `TimestampFlags` is a field of `self`, so the reference has the field's lifetime. `self`
        // meets the invariant of `BorrowedResultData`, which states that its `TimestampFlags`
        // meets the invariant of `BorrowedFlagData`, so the cast value meets the wrapper's
        // invariant.
        unsafe { &*(&self.0.TimestampFlags as *const PDU_FLAG_DATA as *const BorrowedFlagData) }
    }

    /// Returns tx-done timestamp.
    pub fn tx_msg_done_timestamp(&self) -> UNUM32 {
        self.0.TxMsgDoneTimestamp
    }

    /// Returns start-message timestamp.
    pub fn start_msg_timestamp(&self) -> UNUM32 {
        self.0.StartMsgTimestamp
    }

    /// Returns optional extra-info payload.
    pub fn extra_info(&self) -> Option<&BorrowedExtraInfoData> {
        // SAFETY: `self` meets the invariant of `BorrowedResultData`, so `pExtraInfo` is null or
        // points to a live `PDU_EXTRA_INFO`; the reference borrows `self`.
        unsafe { self.0.pExtraInfo.as_ref() }.map(|data|
            // SAFETY: `BorrowedExtraInfoData` is `repr(transparent)` over `PDU_EXTRA_INFO`
            // (`TransparentOver` pair in `item.rs`), and the invariant of `BorrowedResultData`
            // states that the structure `pExtraInfo` points to meets the invariant of
            // `BorrowedExtraInfoData`.
            unsafe {
            &*(data as *const PDU_EXTRA_INFO as *const BorrowedExtraInfoData)
        })
    }

    /// Returns number of payload data bytes.
    pub fn num_data_bytes(&self) -> UNUM32 {
        self.0.NumDataBytes
    }

    /// Returns immutable result payload bytes.
    pub fn data_bytes(&self) -> Result<&[u8], DPduApiError> {
        // SAFETY: `pDataBytes` is null or valid for `NumDataBytes` bytes (the invariant of
        // `BorrowedResultData`); `ffi_slice` rejects null with a nonzero count, and the slice
        // borrows `self`.
        unsafe {
            ffi_slice(
                self.0.pDataBytes.cast::<u8>(),
                self.0.NumDataBytes,
                "result payload bytes",
            )
        }
    }
}

/// Status-event payload.
#[repr(transparent)]
#[derive(Debug)]
pub struct BorrowedStatusData(pub(crate) PDU_STATUS_DATA);

impl BorrowedStatusData {
    /// Returns status code.
    pub fn status(&self) -> UNUM32 {
        self.0.0 as UNUM32
    }
}

/// Error-event payload.
#[repr(transparent)]
#[derive(Debug)]
pub struct BorrowedErrorData(pub(crate) PDU_ERROR_DATA);

impl BorrowedErrorData {
    /// Returns error-code identifier.
    pub fn error_code_id(&self) -> T_PDU_ERR_EVT {
        self.0.ErrorCodeId
    }

    /// Returns extra error-info identifier.
    pub fn extra_error_info_id(&self) -> UNUM32 {
        self.0.ExtraErrorInfoId
    }
}

/// Info-event payload.
#[repr(transparent)]
#[derive(Debug)]
pub struct BorrowedInfoData(pub(crate) PDU_INFO_DATA);

impl BorrowedInfoData {
    /// Returns info code.
    pub fn info_code(&self) -> T_PDU_INFO {
        self.0.InfoCode
    }

    /// Returns extra info data value.
    pub fn extra_info_data(&self) -> UNUM32 {
        self.0.ExtraInfoData
    }
}
