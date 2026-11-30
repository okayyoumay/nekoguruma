use super::*;
use std::borrow::Cow;
use std::ffi::c_void;

/// Resource status entry.
#[repr(transparent)]
#[derive(Debug)]
pub struct BorrowedResourceStatusData(pub(crate) PDU_RSC_STATUS_DATA);

impl BorrowedResourceStatusData {
    /// Returns module handle.
    pub fn module_handle(&self) -> ModuleHandle {
        ModuleHandle(self.0.hMod)
    }

    /// Returns resource identifier.
    pub fn resource_id(&self) -> ResourceId {
        ResourceId(self.0.ResourceId)
    }

    /// Returns resource status code.
    pub fn resource_status(&self) -> UNUM32 {
        self.0.ResourceStatus
    }
}

/// Resource conflict entry.
#[repr(transparent)]
#[derive(Debug)]
pub struct BorrowedResourceConflictData(pub(crate) PDU_RSC_CONFLICT_DATA);

impl BorrowedResourceConflictData {
    /// Wraps raw conflict data.
    ///
    /// # Safety
    ///
    /// `raw` must be a value the D-PDU library returned, still live (not yet destroyed), or one
    /// that an owned builder of this crate made, valid while that owner lives. Every pointer in it
    /// must then be null or valid for the type it points to, for as long as the result is used.
    pub unsafe fn from_raw(raw: PDU_RSC_CONFLICT_DATA) -> Self {
        Self(raw)
    }

    /// Returns module handle.
    pub fn module_handle(&self) -> ModuleHandle {
        ModuleHandle(self.0.hMod)
    }

    /// Returns conflicting resource identifier.
    pub fn resource_id(&self) -> ResourceId {
        ResourceId(self.0.ResourceId)
    }
}

/// Resource-id entry per module.
///
/// A value is either one the D-PDU library returned (live until it is destroyed) or one an owned
/// builder of this crate holds, so `pResourceIdArray` is null or points to `NumIds` ids.
#[repr(transparent)]
#[derive(Debug)]
pub struct BorrowedResourceIdData(pub(crate) PDU_RSC_ID_ITEM_DATA);

impl BorrowedResourceIdData {
    /// Wraps raw resource-id entry.
    ///
    /// # Safety
    ///
    /// `raw` must be a value the D-PDU library returned, still live (not yet destroyed), or one
    /// that an owned builder of this crate made, valid while that owner lives. Every pointer in it
    /// must then be null or valid for the type it points to, for as long as the result is used.
    pub unsafe fn from_raw(raw: PDU_RSC_ID_ITEM_DATA) -> Self {
        Self(raw)
    }

    /// Returns module handle.
    pub fn module_handle(&self) -> UNUM32 {
        self.0.hMod
    }

    /// Returns immutable resource-id list.
    pub fn resource_ids(&self) -> Result<&[UNUM32], DPduApiError> {
        // SAFETY: `self` meets the invariant of `BorrowedResourceIdData` (a library-returned or
        // owner-built entry), so `pResourceIdArray` is null or points to `NumIds` readable
        // `UNUM32`s; `ffi_slice` rejects null with a nonzero count, and the slice borrows `self`.
        unsafe { ffi_slice(self.0.pResourceIdArray, self.0.NumIds, "resource id array") }
    }
}

/// Bytefield parameter payload.
///
/// A value is either one the D-PDU library returned (live until it is destroyed) or one an owned
/// builder of this crate holds, so `pDataArray` is null or valid for `ParamActLen` bytes.
#[repr(transparent)]
#[derive(Debug)]
pub struct BorrowedBytefieldData(pub(crate) PDU_PARAM_BYTEFIELD_DATA);

impl BorrowedBytefieldData {
    /// Wraps raw bytefield data.
    ///
    /// # Safety
    ///
    /// `raw` must be a value the D-PDU library returned, still live (not yet destroyed), or one
    /// that an owned builder of this crate made, valid while that owner lives. Every pointer in it
    /// must then be null or valid for the type it points to, for as long as the result is used.
    pub unsafe fn from_raw(raw: PDU_PARAM_BYTEFIELD_DATA) -> Self {
        Self(raw)
    }

    /// Returns maximum payload length.
    pub fn param_max_len(&self) -> UNUM32 {
        self.0.ParamMaxLen
    }

    /// Returns actual payload length.
    pub fn param_actual_len(&self) -> UNUM32 {
        self.0.ParamActLen
    }

    /// Returns immutable bytefield payload bytes.
    pub fn data_array(&self) -> Result<&[u8], DPduApiError> {
        // SAFETY: `pDataArray` is null or valid for `ParamActLen` bytes, the count the type's
        // invariant ties to it; `ffi_slice` rejects null with a nonzero count, and the slice
        // borrows `self`.
        unsafe {
            ffi_slice(
                self.0.pDataArray.cast::<u8>(),
                self.0.ParamActLen,
                "bytefield data",
            )
        }
    }
}

/// Longfield parameter payload.
///
/// A value is either one the D-PDU library returned (live until it is destroyed) or one an owned
/// builder of this crate holds, so `pDataArray` is null or valid for `ParamActLen` values.
#[repr(transparent)]
#[derive(Debug)]
pub struct BorrowedLongfieldData(pub(crate) PDU_PARAM_LONGFIELD_DATA);

impl BorrowedLongfieldData {
    /// Wraps raw longfield data.
    ///
    /// # Safety
    ///
    /// `raw` must be a value the D-PDU library returned, still live (not yet destroyed), or one
    /// that an owned builder of this crate made, valid while that owner lives. Every pointer in it
    /// must then be null or valid for the type it points to, for as long as the result is used.
    pub unsafe fn from_raw(raw: PDU_PARAM_LONGFIELD_DATA) -> Self {
        Self(raw)
    }

    /// Returns maximum payload length.
    pub fn param_max_len(&self) -> UNUM32 {
        self.0.ParamMaxLen
    }

    /// Returns actual payload length.
    pub fn param_actual_len(&self) -> UNUM32 {
        self.0.ParamActLen
    }

    /// Returns immutable longfield payload values.
    pub fn data_array(&self) -> Result<&[UNUM32], DPduApiError> {
        // SAFETY: `pDataArray` is null or valid for `ParamActLen` `UNUM32`s (the type's invariant);
        // `ffi_slice` rejects null with a nonzero count, and the slice borrows `self`.
        unsafe { ffi_slice(self.0.pDataArray, self.0.ParamActLen, "longfield data") }
    }
}

/// Structfield parameter payload.
///
/// A value is either one the D-PDU library returned (live until it is destroyed) or one an owned
/// builder of this crate holds, so `pStructArray` is null or valid for `ParamActEntries` values of
/// the struct type `ComParamStructType` names.
#[repr(transparent)]
#[derive(Debug)]
pub struct BorrowedStructfieldData(pub(crate) PDU_PARAM_STRUCTFIELD_DATA);

#[derive(Debug, Clone, Copy)]
pub enum StructfieldStructArrayRef<'a> {
    SessionTiming(&'a [PDU_PARAM_STRUCT_SESS_TIMING]),
    AccessTiming(&'a [PDU_PARAM_STRUCT_ACCESS_TIMING]),
    TlsVersionAndCipher(&'a [PDU_PARAM_STRUCT_TLS_VERSION_AND_CIPHER]),
    VendorSpecific(BorrowedVendorSpecificStructArray<'a>),
}

#[derive(Debug, Clone, Copy)]
pub struct BorrowedVendorSpecificStructArray<'a> {
    struct_type: E_PDU_CPST,
    entries: UNUM32,
    ptr: *const c_void,
    _marker: std::marker::PhantomData<&'a c_void>,
}

impl<'a> BorrowedVendorSpecificStructArray<'a> {
    /// Returns vendor struct type code.
    pub fn struct_type(&self) -> E_PDU_CPST {
        self.struct_type
    }

    /// Returns number of entries.
    pub fn entries(&self) -> UNUM32 {
        self.entries
    }

    /// Returns raw pointer to struct array data.
    pub fn as_ptr(&self) -> *const c_void {
        self.ptr
    }

    /// Returns payload bytes using explicit vendor entry size.
    ///
    /// # Safety
    ///
    /// The native D-PDU API exposes no way to recover a vendor struct type's
    /// true per-entry byte size from the call itself -- `entry_size` must
    /// come from trusted, operator-configured information about the
    /// connected library's real in-memory layout for this struct type (see
    /// `iso22900-service`'s `vendor_struct_types` config, ADR-218 as amended
    /// to remove the vulnerable client-write-learned size source). A
    /// successful native `PDUSetComParam` never validates a caller-declared
    /// entry size against the DLL's actual layout, so `entry_size` supplied
    /// from anything the client controls (directly or indirectly, e.g. a
    /// value cached from a prior client write) is untrustworthy: an
    /// incorrect value causes this function to construct a slice extending
    /// past the native allocation's true length, which the D-PDU API never
    /// exposes -- undefined behavior.
    ///
    /// The bytes are returned as the library holds them, so `entry_size` must also cover only
    /// initialized bytes: a vendor struct type with padding between or after its fields has
    /// uninitialized bytes in each entry, and reading them as `u8` is undefined behavior.
    pub unsafe fn bytes(&self, entry_size: usize) -> Result<&'a [u8], DPduApiError> {
        if entry_size == 0 {
            return Err(DPduApiError::Unsupported(
                "vendor specific structfield entry size must be greater than zero",
            ));
        }
        let byte_len =
            (self.entries as usize)
                .checked_mul(entry_size)
                .ok_or(DPduApiError::Unsupported(
                    "vendor specific structfield byte length overflow",
                ))?;
        let len_unum32 =
            UNUM32::try_from(byte_len).map_err(|source| DPduApiError::UnsupportedSize {
                what: "vendor specific structfield byte length exceeds UNUM32 range",
                source,
            })?;
        // SAFETY: The caller of `bytes` guarantees `entry_size` is the real per-entry size, so
        // `entries * entry_size` bytes are valid at `ptr`. That product is checked for overflow and
        // for the `UNUM32` range above, `ffi_slice` rejects a null `ptr` with a nonzero length, and
        // `'a` is the borrow of the structfield that `struct_array` copied `ptr` from.
        unsafe {
            ffi_slice(
                self.ptr.cast::<u8>(),
                len_unum32,
                "vendor specific structfield data",
            )
        }
    }
}

/// Visitor for typed structfield array payload variants.
pub trait StructfieldStructArrayVisitor {
    type Output;

    fn visit_session_timing(
        &mut self,
        data: &[PDU_PARAM_STRUCT_SESS_TIMING],
    ) -> Result<Self::Output, DPduApiError>;
    fn visit_access_timing(
        &mut self,
        data: &[PDU_PARAM_STRUCT_ACCESS_TIMING],
    ) -> Result<Self::Output, DPduApiError>;
    fn visit_tls_version_and_cipher(
        &mut self,
        data: &[PDU_PARAM_STRUCT_TLS_VERSION_AND_CIPHER],
    ) -> Result<Self::Output, DPduApiError>;
    fn visit_vendor_specific(
        &mut self,
        data: BorrowedVendorSpecificStructArray<'_>,
    ) -> Result<Self::Output, DPduApiError>;
}

impl BorrowedStructfieldData {
    /// Wraps raw structfield data.
    ///
    /// # Safety
    ///
    /// `raw` must be a value the D-PDU library returned, still live (not yet destroyed), or one
    /// that an owned builder of this crate made, valid while that owner lives. Every pointer in it
    /// must then be null or valid for the type it points to, for as long as the result is used.
    pub unsafe fn from_raw(raw: PDU_PARAM_STRUCTFIELD_DATA) -> Self {
        Self(raw)
    }

    /// Returns struct type.
    pub fn param_struct_type(&self) -> T_PDU_CPST {
        self.0.ComParamStructType
    }

    /// Returns maximum number of entries.
    pub fn param_max_entries(&self) -> UNUM32 {
        self.0.ParamMaxEntries
    }

    /// Returns actual number of entries.
    pub fn param_actual_entries(&self) -> UNUM32 {
        self.0.ParamActEntries
    }

    fn ensure_struct_type(
        &self,
        expected: T_PDU_CPST,
        payload_name: &'static str,
    ) -> Result<(), DPduApiError> {
        if self.0.ComParamStructType == expected {
            Ok(())
        } else {
            Err(DPduApiError::Unsupported(payload_name))
        }
    }

    fn struct_array_as<T>(
        &self,
        expected: T_PDU_CPST,
        payload_name: &'static str,
        null_name: &'static str,
    ) -> Result<&[T], DPduApiError> {
        self.ensure_struct_type(expected, payload_name)?;
        // SAFETY: `ensure_struct_type` confirmed `ComParamStructType` is `expected`, and the three
        // callers pair that type with the `T` the library lays out for it, so `pStructArray` is
        // null or valid for `ParamActEntries` values of `T`; `ffi_slice` rejects null with a
        // nonzero count, and the slice borrows `self`.
        unsafe {
            ffi_slice(
                self.0.pStructArray.cast::<T>(),
                self.0.ParamActEntries,
                null_name,
            )
        }
    }

    /// Returns typed view of struct array data.
    pub fn struct_array(&self) -> Result<StructfieldStructArrayRef<'_>, DPduApiError> {
        match self.0.ComParamStructType {
            E_PDU_CPST::PDU_CPST_SESSION_TIMING => Ok(StructfieldStructArrayRef::SessionTiming(
                self.session_timing_structs()?,
            )),
            E_PDU_CPST::PDU_CPST_ACCESS_TIMING => Ok(StructfieldStructArrayRef::AccessTiming(
                self.access_timing_structs()?,
            )),
            E_PDU_CPST::PDU_CPST_TLS_VERSION_AND_CIPHER => Ok(
                StructfieldStructArrayRef::TlsVersionAndCipher(self.tls_version_cipher_structs()?),
            ),
            _ => Ok(StructfieldStructArrayRef::VendorSpecific(
                BorrowedVendorSpecificStructArray {
                    struct_type: self.0.ComParamStructType,
                    entries: self.0.ParamActEntries,
                    ptr: self.0.pStructArray.cast_const().cast(),
                    _marker: std::marker::PhantomData,
                },
            )),
        }
    }

    /// Dispatches struct array variant to a visitor.
    pub fn visit_struct_array<V: StructfieldStructArrayVisitor>(
        &self,
        visitor: &mut V,
    ) -> Result<V::Output, DPduApiError> {
        match self.struct_array()? {
            StructfieldStructArrayRef::SessionTiming(data) => visitor.visit_session_timing(data),
            StructfieldStructArrayRef::AccessTiming(data) => visitor.visit_access_timing(data),
            StructfieldStructArrayRef::TlsVersionAndCipher(data) => {
                visitor.visit_tls_version_and_cipher(data)
            }
            StructfieldStructArrayRef::VendorSpecific(data) => visitor.visit_vendor_specific(data),
        }
    }

    /// Returns struct array bytes for standard struct types, in the structs' memory layout.
    ///
    /// The session- and access-timing structs have no padding and are borrowed as they are. The
    /// TLS struct has one padding byte after its three byte fields, which need not be
    /// initialized, so its bytes are copied field by field with that byte written as zero.
    pub fn struct_array_bytes(&self) -> Result<Cow<'_, [u8]>, DPduApiError> {
        match self.struct_array()? {
            StructfieldStructArrayRef::SessionTiming(data) => {
                let byte_len = std::mem::size_of_val(data);
                // SAFETY: `data` is a valid `&[PDU_PARAM_STRUCT_SESS_TIMING]` borrowed for the
                // result's lifetime, so its pointer is valid for `size_of_val(data)` bytes at
                // alignment 1. The struct is `repr(C)` with fields `UNUM16` plus four `UNUM8` (6
                // bytes, no padding), so every byte is initialized.
                Ok(Cow::Borrowed(unsafe {
                    std::slice::from_raw_parts(data.as_ptr().cast::<u8>(), byte_len)
                }))
            }
            StructfieldStructArrayRef::AccessTiming(data) => {
                let byte_len = std::mem::size_of_val(data);
                // SAFETY: `data` is a valid `&[PDU_PARAM_STRUCT_ACCESS_TIMING]` borrowed for the
                // result's lifetime, so its pointer is valid for `size_of_val(data)` bytes at
                // alignment 1. The struct is six `UNUM8` fields (6 bytes, no padding), so every
                // byte is initialized.
                Ok(Cow::Borrowed(unsafe {
                    std::slice::from_raw_parts(data.as_ptr().cast::<u8>(), byte_len)
                }))
            }
            StructfieldStructArrayRef::TlsVersionAndCipher(data) => {
                Ok(Cow::Owned(tls_version_and_cipher_bytes(data)))
            }
            StructfieldStructArrayRef::VendorSpecific(_) => Err(DPduApiError::Unsupported(
                "vendor specific structfield requires explicit entry size",
            )),
        }
    }

    /// Returns struct array bytes with explicit vendor entry size.
    ///
    /// # Safety
    ///
    /// For a vendor struct type, this defers to
    /// [`BorrowedVendorSpecificStructArray::bytes`] -- see that function's
    /// `# Safety` section for `vendor_entry_size`'s contract. Callers that
    /// know `self` holds a standard struct type may call this safely in
    /// practice (the vendor branch is never reached), but the standard-type
    /// case has no need for this function at all -- prefer
    /// [`Self::struct_array_bytes`] there, which needs no entry size and no
    /// `unsafe`.
    pub unsafe fn struct_array_bytes_with_entry_size(
        &self,
        vendor_entry_size: usize,
    ) -> Result<Cow<'_, [u8]>, DPduApiError> {
        match self.struct_array()? {
            StructfieldStructArrayRef::SessionTiming(_)
            | StructfieldStructArrayRef::AccessTiming(_)
            | StructfieldStructArrayRef::TlsVersionAndCipher(_) => self.struct_array_bytes(),
            // SAFETY: this function's own contract makes `vendor_entry_size` the true per-entry
            // size of the vendor struct type, which is `bytes`'s only requirement; it is passed on
            // unchanged.
            StructfieldStructArrayRef::VendorSpecific(data) => unsafe {
                data.bytes(vendor_entry_size).map(Cow::Borrowed)
            },
        }
    }

    /// Returns session-timing entries.
    pub fn session_timing_structs(&self) -> Result<&[PDU_PARAM_STRUCT_SESS_TIMING], DPduApiError> {
        self.struct_array_as(
            E_PDU_CPST::PDU_CPST_SESSION_TIMING,
            "session timing structfield payload",
            "session timing structs",
        )
    }

    /// Returns access-timing entries.
    pub fn access_timing_structs(&self) -> Result<&[PDU_PARAM_STRUCT_ACCESS_TIMING], DPduApiError> {
        self.struct_array_as(
            E_PDU_CPST::PDU_CPST_ACCESS_TIMING,
            "access timing structfield payload",
            "access timing structs",
        )
    }

    /// Returns TLS version/cipher entries.
    pub fn tls_version_cipher_structs(
        &self,
    ) -> Result<&[PDU_PARAM_STRUCT_TLS_VERSION_AND_CIPHER], DPduApiError> {
        self.struct_array_as(
            E_PDU_CPST::PDU_CPST_TLS_VERSION_AND_CIPHER,
            "tls version and cipher structfield payload",
            "tls version and cipher structs",
        )
    }
}

/// The TLS version-and-cipher structs as their memory layout would read with the padding byte
/// after `CipherActEntries` zeroed: the three byte fields, one zero byte, then the cipher list in
/// native byte order. The layout is checked at compile time below, so a binding whose struct
/// differs fails to build instead of producing other bytes.
fn tls_version_and_cipher_bytes(data: &[PDU_PARAM_STRUCT_TLS_VERSION_AND_CIPHER]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(std::mem::size_of_val(data));
    for entry in data {
        bytes.extend_from_slice(&[
            entry.TlsMajorVersion,
            entry.TlsMinorVersion,
            entry.CipherActEntries,
            0,
        ]);
        for cipher in entry.CipherList {
            bytes.extend_from_slice(&cipher.to_ne_bytes());
        }
    }
    bytes
}

const _: () = assert!(
    std::mem::size_of::<PDU_PARAM_STRUCT_TLS_VERSION_AND_CIPHER>() == 14
        && std::mem::offset_of!(PDU_PARAM_STRUCT_TLS_VERSION_AND_CIPHER, CipherList) == 4
);

#[cfg(test)]
mod tls_bytes_tests {
    use super::*;

    /// The bytes have the struct's layout, with the padding byte after the three byte fields
    /// written as zero, so no uninitialized byte is read.
    #[test]
    fn tls_entries_are_copied_field_by_field_with_the_padding_zeroed() {
        let entry = PDU_PARAM_STRUCT_TLS_VERSION_AND_CIPHER {
            TlsMajorVersion: 3,
            TlsMinorVersion: 4,
            CipherActEntries: 2,
            CipherList: [0x1301, 0x1302, 0, 0, 0],
        };
        let bytes = tls_version_and_cipher_bytes(&[entry, entry]);
        let mut expected = vec![3, 4, 2, 0];
        for cipher in [0x1301u16, 0x1302, 0, 0, 0] {
            expected.extend_from_slice(&cipher.to_ne_bytes());
        }
        assert_eq!(bytes.len(), 28);
        assert_eq!(&bytes[..14], expected.as_slice());
        assert_eq!(&bytes[14..], expected.as_slice());
    }

    /// Through the public view, the padding byte of a TLS struct array reads as zero even when
    /// the library's memory holds another value there.
    #[test]
    fn struct_array_bytes_of_a_tls_structfield_zeroes_the_padding_byte() {
        #[repr(C, align(2))]
        struct Entry([u8; 14]);
        let mut entry = Entry([3, 4, 1, 0xFF, 0x01, 0x13, 0, 0, 0, 0, 0, 0, 0, 0]);
        // SAFETY: `raw` points to `entry`, a 14-byte, 2-aligned buffer with the layout of one
        // `PDU_PARAM_STRUCT_TLS_VERSION_AND_CIPHER` (checked at compile time above), and `entry`
        // outlives `data`.
        let data = unsafe {
            BorrowedStructfieldData::from_raw(PDU_PARAM_STRUCTFIELD_DATA {
                ComParamStructType: E_PDU_CPST::PDU_CPST_TLS_VERSION_AND_CIPHER,
                ParamMaxEntries: 1,
                ParamActEntries: 1,
                pStructArray: (&mut entry as *mut Entry).cast(),
            })
        };

        let bytes = data.struct_array_bytes().expect("tls bytes");

        assert_eq!(bytes.len(), 14);
        assert_eq!(bytes[..3], [3, 4, 1]);
        assert_eq!(bytes[3], 0);
        assert_eq!(bytes[4..6], [0x01, 0x13]);
    }
}
