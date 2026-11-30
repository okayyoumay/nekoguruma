use std::borrow::{Borrow, ToOwned};

use iso22900_sys::bindings::T_PDU_PC;

use super::*;
use crate::encode::StructFieldStorage;

const PARAM_DATA_TYPE_MISMATCH: &str =
    "com parameter data type does not carry the requested payload type";

impl BorrowedParamItem {
    /// Wraps a raw COM parameter item.
    ///
    /// # Safety
    ///
    /// `raw` must be a value the D-PDU library returned, still live (not yet destroyed), or one
    /// that an owned builder of this crate made, valid while that owner lives. Its
    /// `pComParamData` must then be null or point to the payload its `ComParamDataType` names,
    /// and every pointer inside that payload must be null or valid for its type, for as long as
    /// the result is used.
    pub unsafe fn from_raw(raw: PDU_PARAM_ITEM) -> Self {
        Self(raw)
    }

    /// Returns COM parameter identifier.
    pub fn id(&self) -> UNUM32 {
        self.0.ComParamId
    }

    /// Returns COM parameter data type.
    pub fn data_type(&self) -> ParamDataType {
        ParamDataType(self.0.ComParamDataType)
    }

    /// Returns COM parameter class value.
    pub fn class(&self) -> T_PDU_PC {
        self.0.ComParamClass
    }

    fn ensure_data_type(
        &self,
        expected: T_PDU_PT,
        payload_name: &'static str,
    ) -> Result<(), DPduApiError> {
        if self.0.ComParamDataType == expected {
            Ok(())
        } else {
            Err(DPduApiError::Unsupported(payload_name))
        }
    }

    /// Returns unsigned 8-bit parameter payload.
    pub fn unum8_data(&self) -> Result<&u8, DPduApiError> {
        self.ensure_data_type(E_PDU_PT::PDU_PT_UNUM8, "com parameter unum8 payload")?;
        self.data::<u8>()
    }

    /// Returns signed 8-bit parameter payload.
    pub fn snum8_data(&self) -> Result<&i8, DPduApiError> {
        self.ensure_data_type(E_PDU_PT::PDU_PT_SNUM8, "com parameter snum8 payload")?;
        self.data::<i8>()
    }

    /// Returns unsigned 16-bit parameter payload.
    pub fn unum16_data(&self) -> Result<&u16, DPduApiError> {
        self.ensure_data_type(E_PDU_PT::PDU_PT_UNUM16, "com parameter unum16 payload")?;
        self.data::<u16>()
    }

    /// Returns signed 16-bit parameter payload.
    pub fn snum16_data(&self) -> Result<&i16, DPduApiError> {
        self.ensure_data_type(E_PDU_PT::PDU_PT_SNUM16, "com parameter snum16 payload")?;
        self.data::<i16>()
    }

    /// Returns unsigned 32-bit parameter payload.
    pub fn unum32_data(&self) -> Result<&u32, DPduApiError> {
        self.ensure_data_type(E_PDU_PT::PDU_PT_UNUM32, "com parameter unum32 payload")?;
        self.data::<u32>()
    }

    /// Returns signed 32-bit parameter payload.
    pub fn snum32_data(&self) -> Result<&i32, DPduApiError> {
        self.ensure_data_type(E_PDU_PT::PDU_PT_SNUM32, "com parameter snum32 payload")?;
        self.data::<i32>()
    }

    /// Interprets parameter payload pointer as T.
    ///
    /// Fails with [`DPduApiError::InvalidArgument`] when the parameter's data type is not one
    /// that carries a `T` ([`ParamPayload::DATA_TYPES`]), and with [`DPduApiError::NullPointer`]
    /// when the payload pointer is null.
    pub fn data<T: ParamPayload>(&self) -> Result<&T, DPduApiError> {
        ensure_payload_type(
            &self.0.ComParamDataType,
            T::DATA_TYPES,
            PARAM_DATA_TYPE_MISMATCH,
        )?;
        let ptr = self.0.pComParamData.cast::<T>();
        // SAFETY: the item is one the library returned or an owned builder made (the invariant of
        // `BorrowedParamItem`), and for this data type `pComParamData` is null or points to a `T`.
        unsafe { ptr.as_ref() }.ok_or(DPduApiError::NullPointer("com parameter data"))
    }

    /// Returns bytefield payload when data type is bytefield.
    pub fn bytefield_data(&self) -> Result<&BorrowedBytefieldData, DPduApiError> {
        self.ensure_data_type(
            E_PDU_PT::PDU_PT_BYTEFIELD,
            "com parameter bytefield payload",
        )?;
        let ptr = self.0.pComParamData.cast::<PDU_PARAM_BYTEFIELD_DATA>();
        // SAFETY: `ensure_data_type` confirmed a bytefield parameter, so `pComParamData` is null
        // (an error below) or points to a live `PDU_PARAM_BYTEFIELD_DATA` value (the invariant of
        // `BorrowedParamItem`); the reference borrows `self`.
        unsafe { ptr.as_ref() }
            // SAFETY: `d` is that structure, and `BorrowedBytefieldData` is `repr(transparent)`
            // over it (`TransparentOver` pair in `item.rs`), so the cast keeps the layout, the
            // borrow and the wrapper's invariant, which the invariant of `BorrowedParamItem` states
            // for a payload of this data type.
            .map(|d| unsafe {
                &*(d as *const PDU_PARAM_BYTEFIELD_DATA as *const BorrowedBytefieldData)
            })
            .ok_or(DPduApiError::NullPointer("com parameter bytefield value"))
    }

    /// Returns longfield payload when data type is longfield.
    pub fn longfield_data(&self) -> Result<&BorrowedLongfieldData, DPduApiError> {
        self.ensure_data_type(
            E_PDU_PT::PDU_PT_LONGFIELD,
            "com parameter longfield payload",
        )?;
        let ptr = self.0.pComParamData.cast::<PDU_PARAM_LONGFIELD_DATA>();
        // SAFETY: `ensure_data_type` confirmed a longfield parameter, so `pComParamData` is null
        // (an error below) or points to a live `PDU_PARAM_LONGFIELD_DATA` value (the invariant of
        // `BorrowedParamItem`); the reference borrows `self`.
        unsafe { ptr.as_ref() }
            // SAFETY: `d` is that structure, and `BorrowedLongfieldData` is `repr(transparent)`
            // over it (`TransparentOver` pair in `item.rs`), so the cast keeps the layout, the
            // borrow and the wrapper's invariant, which the invariant of `BorrowedParamItem` states
            // for a payload of this data type.
            .map(|d| unsafe {
                &*(d as *const PDU_PARAM_LONGFIELD_DATA as *const BorrowedLongfieldData)
            })
            .ok_or(DPduApiError::NullPointer("com parameter longfield value"))
    }

    /// Returns structfield payload when data type is structfield.
    pub fn structfield_data(&self) -> Result<&BorrowedStructfieldData, DPduApiError> {
        self.ensure_data_type(
            E_PDU_PT::PDU_PT_STRUCTFIELD,
            "com parameter structfield payload",
        )?;
        let ptr = self.0.pComParamData.cast::<PDU_PARAM_STRUCTFIELD_DATA>();
        // SAFETY: `ensure_data_type` confirmed a structfield parameter, so `pComParamData` is null
        // (an error below) or points to a live `PDU_PARAM_STRUCTFIELD_DATA` value (the invariant of
        // `BorrowedParamItem`); the reference borrows `self`.
        unsafe { ptr.as_ref() }
            // SAFETY: `d` is that structure, and `BorrowedStructfieldData` is `repr(transparent)`
            // over it (`TransparentOver` pair in `item.rs`), so the cast keeps the layout, the
            // borrow and the wrapper's invariant, which the invariant of `BorrowedParamItem` states
            // for a payload of this data type.
            .map(|d| unsafe {
                &*(d as *const PDU_PARAM_STRUCTFIELD_DATA as *const BorrowedStructfieldData)
            })
            .ok_or(DPduApiError::NullPointer("com parameter structfield value"))
    }

    /// Dispatches immutable parameter payload to a visitor.
    pub fn visit<V: ParamItemVisitor>(&self, visitor: &mut V) -> Result<V::Output, DPduApiError> {
        match self.0.ComParamDataType {
            E_PDU_PT::PDU_PT_UNUM8 => visitor.visit_unum8(self.unum8_data()?),
            E_PDU_PT::PDU_PT_SNUM8 => visitor.visit_snum8(self.snum8_data()?),
            E_PDU_PT::PDU_PT_UNUM16 => visitor.visit_unum16(self.unum16_data()?),
            E_PDU_PT::PDU_PT_SNUM16 => visitor.visit_snum16(self.snum16_data()?),
            E_PDU_PT::PDU_PT_UNUM32 => visitor.visit_unum32(self.unum32_data()?),
            E_PDU_PT::PDU_PT_SNUM32 => visitor.visit_snum32(self.snum32_data()?),
            E_PDU_PT::PDU_PT_BYTEFIELD => visitor.visit_bytefield(self.bytefield_data()?),
            E_PDU_PT::PDU_PT_STRUCTFIELD => visitor.visit_structfield(self.structfield_data()?),
            E_PDU_PT::PDU_PT_LONGFIELD => visitor.visit_longfield(self.longfield_data()?),
            _ => Err(DPduApiError::Unsupported("com parameter data type")),
        }
    }

    /// Clones parameter into owned storage with explicit vendor struct entry size.
    ///
    /// # Safety
    ///
    /// `vendor_entry_size` is only consulted for a vendor (non-standard)
    /// `PDU_PT_STRUCTFIELD` with a nonzero entry count; when it is, the
    /// caller must supply the connected library's true per-entry byte
    /// layout for that struct type, from trusted (operator-configured)
    /// information -- never from client-controlled input, directly or
    /// indirectly (a value learned from a prior client write is NOT trusted
    /// information, since a successful native write never validates the
    /// caller's declared size against the DLL's real layout; ADR-218 as
    /// amended). An incorrect value is undefined behavior: this function has
    /// no way to check it against the native allocation's actual size,
    /// since the D-PDU API surfaces no self-describing metadata for a
    /// vendor struct type (Codex review, PR #133 ninth round).
    pub unsafe fn to_owned_with_vendor_entry_size(
        &self,
        vendor_entry_size: usize,
    ) -> Result<OwnedParamItem, DPduApiError> {
        let (raw, storage) =
            OwnedParamItem::from_borrowed_parts_with_vendor_entry_size(self, vendor_entry_size)?;
        Ok(OwnedParamItem {
            borrowed: BorrowedParamItem(raw),
            storage,
        })
    }
}

impl ParamStorage {
    fn as_mut_ptr(&mut self) -> *mut c_void {
        match self {
            Self::U8(value) => (&mut **value as *mut u8).cast(),
            Self::I8(value) => (&mut **value as *mut i8).cast(),
            Self::U16(value) => (&mut **value as *mut u16).cast(),
            Self::I16(value) => (&mut **value as *mut i16).cast(),
            Self::U32(value) => (&mut **value as *mut u32).cast(),
            Self::I32(value) => (&mut **value as *mut i32).cast(),
            Self::ByteField { meta, .. } => (&mut **meta as *mut PDU_PARAM_BYTEFIELD_DATA).cast(),
            Self::LongField { meta, .. } => (&mut **meta as *mut PDU_PARAM_LONGFIELD_DATA).cast(),
            Self::StructField { meta, .. } => {
                (&mut **meta as *mut PDU_PARAM_STRUCTFIELD_DATA).cast()
            }
            Self::Unsupported => std::ptr::null_mut(),
        }
    }

    #[inline(never)]
    pub(crate) fn keep_alive(&self) {
        match self {
            Self::U8(value) => {
                std::hint::black_box(&**value as *const u8);
            }
            Self::I8(value) => {
                std::hint::black_box(&**value as *const i8);
            }
            Self::U16(value) => {
                std::hint::black_box(&**value as *const u16);
            }
            Self::I16(value) => {
                std::hint::black_box(&**value as *const i16);
            }
            Self::U32(value) => {
                std::hint::black_box(&**value as *const u32);
            }
            Self::I32(value) => {
                std::hint::black_box(&**value as *const i32);
            }
            Self::ByteField { meta, data } => {
                std::hint::black_box(&**meta as *const PDU_PARAM_BYTEFIELD_DATA);
                std::hint::black_box(data.as_ptr());
                std::hint::black_box(data.len());
            }
            Self::LongField { meta, data } => {
                std::hint::black_box(&**meta as *const PDU_PARAM_LONGFIELD_DATA);
                std::hint::black_box(data.as_ptr());
                std::hint::black_box(data.len());
            }
            Self::StructField { meta, entries } => {
                std::hint::black_box(&**meta as *const PDU_PARAM_STRUCTFIELD_DATA);
                std::hint::black_box(entries);
            }
            Self::Unsupported => {}
        }
    }
}

impl OwnedParamItem {
    /// `vendor_entry_size`, when `Some`, has an uncheckable precondition:
    /// the caller must supply the connected library's true per-entry byte
    /// layout for `item`'s vendor `ComParamStructType`, from trusted
    /// (operator-configured) information -- never from client-controlled
    /// input, directly or indirectly (e.g. a value learned from a prior
    /// client write is NOT trusted information, since a successful native
    /// write never validates the caller's declared size against the DLL's
    /// real layout; ADR-218 as amended). An incorrect value is undefined
    /// behavior at the lower-level slice construction this eventually calls
    /// (`BorrowedStructfieldData::struct_array_bytes_with_entry_size`).
    fn from_borrowed_parts_impl(
        item: &BorrowedParamItem,
        vendor_entry_size: Option<usize>,
    ) -> Result<(PDU_PARAM_ITEM, ParamStorage), DPduApiError> {
        let mut storage = match item.0.ComParamDataType {
            iso22900_sys::bindings::E_PDU_PT::PDU_PT_UNUM8 => {
                ParamStorage::U8(Box::new(*item.unum8_data()?))
            }
            iso22900_sys::bindings::E_PDU_PT::PDU_PT_SNUM8 => {
                ParamStorage::I8(Box::new(*item.snum8_data()?))
            }
            iso22900_sys::bindings::E_PDU_PT::PDU_PT_UNUM16 => {
                ParamStorage::U16(Box::new(*item.unum16_data()?))
            }
            iso22900_sys::bindings::E_PDU_PT::PDU_PT_SNUM16 => {
                ParamStorage::I16(Box::new(*item.snum16_data()?))
            }
            iso22900_sys::bindings::E_PDU_PT::PDU_PT_UNUM32 => {
                ParamStorage::U32(Box::new(*item.unum32_data()?))
            }
            iso22900_sys::bindings::E_PDU_PT::PDU_PT_SNUM32 => {
                ParamStorage::I32(Box::new(*item.snum32_data()?))
            }
            iso22900_sys::bindings::E_PDU_PT::PDU_PT_BYTEFIELD => {
                let data = item.bytefield_data()?;
                let mut bytes = data.data_array()?.to_vec();
                let mut meta = Box::new(PDU_PARAM_BYTEFIELD_DATA {
                    ParamMaxLen: data.param_max_len(),
                    ParamActLen: data.param_actual_len(),
                    pDataArray: std::ptr::null_mut(),
                });
                meta.pDataArray = vec_ptr_or_null(&mut bytes);
                ParamStorage::ByteField { meta, data: bytes }
            }
            iso22900_sys::bindings::E_PDU_PT::PDU_PT_LONGFIELD => {
                let data = item.longfield_data()?;
                let mut longs = data.data_array()?.to_vec();
                let mut meta = Box::new(PDU_PARAM_LONGFIELD_DATA {
                    ParamMaxLen: data.param_max_len(),
                    ParamActLen: data.param_actual_len(),
                    pDataArray: std::ptr::null_mut(),
                });
                meta.pDataArray = vec_ptr_or_null(&mut longs);
                ParamStorage::LongField { meta, data: longs }
            }
            iso22900_sys::bindings::E_PDU_PT::PDU_PT_STRUCTFIELD => {
                let data = item.structfield_data()?;
                let struct_type = data.param_struct_type();
                let (entry_size, bytes) = match StructFieldStorage::standard_entry_size(struct_type)
                {
                    Some(entry_size) => (entry_size, data.struct_array_bytes()?),
                    None => {
                        let size = vendor_entry_size.ok_or(DPduApiError::Unsupported(
                            "vendor specific structfield clone requires explicit entry size",
                        ))?;
                        // Safety: `vendor_entry_size` is an uncheckable
                        // precondition of this function -- the caller must
                        // supply the connected library's true per-entry byte
                        // layout from trusted (operator-configured)
                        // information, never from client-controlled input.
                        // See `BorrowedStructfieldData::struct_array_bytes_with_entry_size`'s
                        // `# Safety` section (ADR-218 as amended).
                        (size, unsafe {
                            data.struct_array_bytes_with_entry_size(size)
                        }?)
                    }
                };
                // The entries are copied into storage aligned for the struct type, as the encoder
                // of outgoing parameters does.
                let mut entries = StructFieldStorage::from_bytes(struct_type, entry_size, &bytes)?;
                let meta = Box::new(PDU_PARAM_STRUCTFIELD_DATA {
                    ComParamStructType: struct_type,
                    ParamMaxEntries: data.param_max_entries(),
                    ParamActEntries: data.param_actual_entries(),
                    pStructArray: entries.as_mut_ptr().cast(),
                });
                ParamStorage::StructField { meta, entries }
            }
            _ => ParamStorage::Unsupported,
        };

        let mut raw = item.0;
        raw.pComParamData = storage.as_mut_ptr();
        Ok((raw, storage))
    }

    pub(crate) fn from_borrowed_parts(
        item: &BorrowedParamItem,
    ) -> Result<(PDU_PARAM_ITEM, ParamStorage), DPduApiError> {
        Self::from_borrowed_parts_impl(item, None)
    }

    /// See [`Self::from_borrowed_parts_impl`]'s doc comment for
    /// `vendor_entry_size`'s uncheckable precondition.
    pub(crate) fn from_borrowed_parts_with_vendor_entry_size(
        item: &BorrowedParamItem,
        vendor_entry_size: usize,
    ) -> Result<(PDU_PARAM_ITEM, ParamStorage), DPduApiError> {
        Self::from_borrowed_parts_impl(item, Some(vendor_entry_size))
    }

    pub(crate) fn from_borrowed(item: &BorrowedParamItem) -> Result<Self, DPduApiError> {
        let (raw, storage) = Self::from_borrowed_parts(item)?;
        Ok(Self {
            borrowed: BorrowedParamItem(raw),
            storage,
        })
    }
}

impl Borrow<BorrowedParamItem> for OwnedParamItem {
    fn borrow(&self) -> &BorrowedParamItem {
        self.storage.keep_alive();
        &self.borrowed
    }
}

impl ToOwned for BorrowedParamItem {
    type Owned = OwnedParamItem;

    fn to_owned(&self) -> Self::Owned {
        OwnedParamItem::from_borrowed(self).expect("com parameter item is not cloneable")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn move_value<T>(value: T) -> T {
        value
    }

    fn vendor_struct_type(raw: u32) -> T_PDU_CPST {
        // SAFETY: `T_PDU_CPST` is a `repr(transparent)` newtype over a 32-bit integer (vendor
        // codes are not enum variants), so every `u32` bit pattern is a valid value and the sizes
        // match.
        unsafe { std::mem::transmute_copy::<u32, T_PDU_CPST>(&raw) }
    }

    #[test]
    fn unum32_data_rejects_wrong_type() {
        let raw = PDU_PARAM_ITEM {
            ItemType: E_PDU_IT::PDU_IT_PARAM,
            ComParamId: 0,
            ComParamDataType: E_PDU_PT::PDU_PT_UNUM8,
            ComParamClass: iso22900_sys::bindings::E_PDU_PC::PDU_PC_COM,
            pComParamData: std::ptr::null_mut(),
        };
        let item = BorrowedParamItem(raw);

        let err = item.unum32_data().expect_err("expected type mismatch");
        match err {
            DPduApiError::Unsupported(name) => assert_eq!(name, "com parameter unum32 payload"),
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn unum32_data_detects_null_payload() {
        let raw = PDU_PARAM_ITEM {
            ItemType: E_PDU_IT::PDU_IT_PARAM,
            ComParamId: 0,
            ComParamDataType: E_PDU_PT::PDU_PT_UNUM32,
            ComParamClass: iso22900_sys::bindings::E_PDU_PC::PDU_PC_COM,
            pComParamData: std::ptr::null_mut(),
        };
        let item = BorrowedParamItem(raw);

        let err = item.unum32_data().expect_err("expected null payload error");
        match err {
            DPduApiError::NullPointer(name) => assert_eq!(name, "com parameter data"),
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn data_refuses_a_payload_type_the_data_type_does_not_carry() {
        let mut value = 0x1122_3344_u32;
        let item = BorrowedParamItem(PDU_PARAM_ITEM {
            ItemType: E_PDU_IT::PDU_IT_PARAM,
            ComParamId: 1,
            ComParamDataType: E_PDU_PT::PDU_PT_UNUM32,
            ComParamClass: iso22900_sys::bindings::E_PDU_PC::PDU_PC_COM,
            pComParamData: (&mut value as *mut u32).cast(),
        });

        assert!(matches!(
            item.data::<u8>(),
            Err(DPduApiError::InvalidArgument(_))
        ));
        assert!(matches!(
            item.data::<i32>(),
            Err(DPduApiError::InvalidArgument(_))
        ));
        assert_eq!(*item.data::<u32>().expect("u32 payload"), 0x1122_3344);
    }

    #[test]
    fn owned_param_item_keeps_data_pointer_after_move() {
        let mut value = 0x1122_3344_u32;
        let borrowed = BorrowedParamItem(PDU_PARAM_ITEM {
            ItemType: E_PDU_IT::PDU_IT_PARAM,
            ComParamId: 1,
            ComParamDataType: E_PDU_PT::PDU_PT_UNUM32,
            ComParamClass: iso22900_sys::bindings::E_PDU_PC::PDU_PC_COM,
            pComParamData: (&mut value as *mut u32).cast(),
        });

        let owned = OwnedParamItem::from_borrowed(&borrowed).expect("clone should succeed");
        let ptr_before = owned.borrowed.0.pComParamData.cast::<u32>();
        assert!(!ptr_before.is_null());
        // SAFETY: `ptr_before` was asserted non-null and points to the boxed `u32` that `owned`
        // stores as its parameter storage; `owned` is live.
        assert_eq!(unsafe { *ptr_before }, 0x1122_3344);

        let owned = move_value(owned);
        let ptr_after = owned.borrowed.0.pComParamData.cast::<u32>();
        assert_eq!(ptr_after, ptr_before);
        // SAFETY: `ptr_after` equals `ptr_before` (asserted): moving `owned` leaves the box's heap
        // value in place, and `owned` is still live.
        assert_eq!(unsafe { *ptr_after }, 0x1122_3344);
    }

    #[test]
    fn vendor_structfield_clone_requires_entry_size() {
        let mut vendor_payload = vec![0xAA_u8, 0xBB, 0xCC, 0xDD];
        let mut structfield = PDU_PARAM_STRUCTFIELD_DATA {
            ComParamStructType: vendor_struct_type(0x8000_0001),
            ParamMaxEntries: 2,
            ParamActEntries: 2,
            pStructArray: vendor_payload.as_mut_ptr().cast(),
        };

        let borrowed = BorrowedParamItem(PDU_PARAM_ITEM {
            ItemType: E_PDU_IT::PDU_IT_PARAM,
            ComParamId: 1,
            ComParamDataType: E_PDU_PT::PDU_PT_STRUCTFIELD,
            ComParamClass: iso22900_sys::bindings::E_PDU_PC::PDU_PC_COM,
            pComParamData: (&mut structfield as *mut PDU_PARAM_STRUCTFIELD_DATA).cast(),
        });

        let err = OwnedParamItem::from_borrowed(&borrowed)
            .expect_err("vendor structfield clone should require entry size");
        match err {
            DPduApiError::Unsupported(name) => {
                assert_eq!(
                    name,
                    "vendor specific structfield clone requires explicit entry size"
                )
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn vendor_structfield_clone_preserves_payload_with_entry_size() {
        let mut vendor_payload = vec![0x10_u8, 0x20, 0x30, 0x40];
        let mut structfield = PDU_PARAM_STRUCTFIELD_DATA {
            ComParamStructType: vendor_struct_type(0x8000_0001),
            ParamMaxEntries: 2,
            ParamActEntries: 2,
            pStructArray: vendor_payload.as_mut_ptr().cast(),
        };

        let borrowed = BorrowedParamItem(PDU_PARAM_ITEM {
            ItemType: E_PDU_IT::PDU_IT_PARAM,
            ComParamId: 7,
            ComParamDataType: E_PDU_PT::PDU_PT_STRUCTFIELD,
            ComParamClass: iso22900_sys::bindings::E_PDU_PC::PDU_PC_COM,
            pComParamData: (&mut structfield as *mut PDU_PARAM_STRUCTFIELD_DATA).cast(),
        });

        let (raw, storage) =
            OwnedParamItem::from_borrowed_parts_with_vendor_entry_size(&borrowed, 2)
                .expect("vendor structfield clone should succeed with entry size");

        // SAFETY: `raw` was built by `from_borrowed_parts_with_vendor_entry_size` for a
        // structfield, so `pComParamData` points to the boxed `PDU_PARAM_STRUCTFIELD_DATA` held by
        // `storage`, which is dropped only after this read.
        let raw_meta = unsafe { &*raw.pComParamData.cast::<PDU_PARAM_STRUCTFIELD_DATA>() };
        assert_eq!(
            raw_meta.ComParamStructType,
            E_PDU_CPST(0x8000_0001_u32 as _)
        );
        assert_eq!(raw_meta.ParamActEntries, 2);
        assert!(!raw_meta.pStructArray.is_null());

        // SAFETY: `pStructArray` points to the 4 bytes `storage` holds, which is still live.
        let copied = unsafe { std::slice::from_raw_parts(raw_meta.pStructArray.cast::<u8>(), 4) };
        assert_eq!(copied, [0x10, 0x20, 0x30, 0x40]);
        assert!(matches!(storage, ParamStorage::StructField { .. }));
    }

    /// Builds an owned copy of a structfield parameter whose source holds `entries` of `T`.
    fn clone_structfield<T>(
        struct_type: E_PDU_CPST,
        entries: &mut [T],
    ) -> (OwnedParamItem, BorrowedParamItem) {
        let mut structfield = PDU_PARAM_STRUCTFIELD_DATA {
            ComParamStructType: struct_type,
            ParamMaxEntries: entries.len() as UNUM32,
            ParamActEntries: entries.len() as UNUM32,
            pStructArray: entries.as_mut_ptr().cast(),
        };
        let source = BorrowedParamItem(PDU_PARAM_ITEM {
            ItemType: E_PDU_IT::PDU_IT_PARAM,
            ComParamId: 3,
            ComParamDataType: E_PDU_PT::PDU_PT_STRUCTFIELD,
            ComParamClass: iso22900_sys::bindings::E_PDU_PC::PDU_PC_COM,
            pComParamData: (&mut structfield as *mut PDU_PARAM_STRUCTFIELD_DATA).cast(),
        });
        let owned = OwnedParamItem::from_borrowed(&source).expect("standard structfield clones");
        (owned, source)
    }

    #[test]
    fn session_timing_clone_reads_back_through_typed_and_byte_views_in_aligned_storage() {
        let mut source = [
            PDU_PARAM_STRUCT_SESS_TIMING {
                session: 0x1234,
                P2Max_high: 1,
                P2Max_low: 2,
                P2Star_high: 3,
                P2Star_low: 4,
            },
            PDU_PARAM_STRUCT_SESS_TIMING {
                session: 0x0506,
                P2Max_high: 5,
                P2Max_low: 6,
                P2Star_high: 7,
                P2Star_low: 8,
            },
        ];
        let (owned, _source) = clone_structfield(E_PDU_CPST::PDU_CPST_SESSION_TIMING, &mut source);

        let data = owned.borrowed.structfield_data().expect("structfield");
        let typed = data.session_timing_structs().expect("typed view");
        assert_eq!(typed.len(), 2);
        assert_eq!(typed[0].session, 0x1234);
        assert_eq!(typed[1].session, 0x0506);
        assert_eq!(
            typed.as_ptr() as usize % std::mem::align_of::<PDU_PARAM_STRUCT_SESS_TIMING>(),
            0
        );
        let bytes = data.struct_array_bytes().expect("bytes view");
        assert_eq!(
            bytes.len(),
            2 * std::mem::size_of::<PDU_PARAM_STRUCT_SESS_TIMING>()
        );
        // SAFETY: the structs have no padding, so viewing the typed slice as bytes reads
        // initialized memory; `typed` is live.
        let expected = unsafe {
            std::slice::from_raw_parts(typed.as_ptr().cast::<u8>(), std::mem::size_of_val(typed))
        };
        assert_eq!(&*bytes, expected);
    }

    #[test]
    fn tls_clone_reads_back_through_typed_and_byte_views_in_aligned_storage() {
        let mut source = [PDU_PARAM_STRUCT_TLS_VERSION_AND_CIPHER {
            TlsMajorVersion: 3,
            TlsMinorVersion: 4,
            CipherActEntries: 2,
            CipherList: [0x1301, 0x1302, 0, 0, 0],
        }];
        let (owned, _source) =
            clone_structfield(E_PDU_CPST::PDU_CPST_TLS_VERSION_AND_CIPHER, &mut source);

        let data = owned.borrowed.structfield_data().expect("structfield");
        let typed = data.tls_version_cipher_structs().expect("typed view");
        assert_eq!(typed.len(), 1);
        assert_eq!(typed[0].CipherList, [0x1301, 0x1302, 0, 0, 0]);
        assert_eq!(
            typed.as_ptr() as usize
                % std::mem::align_of::<PDU_PARAM_STRUCT_TLS_VERSION_AND_CIPHER>(),
            0
        );
        let bytes = data.struct_array_bytes().expect("bytes view");
        assert_eq!(bytes[..4], [3, 4, 2, 0]);
    }

    #[test]
    fn empty_standard_structfield_clones() {
        let mut source: [PDU_PARAM_STRUCT_ACCESS_TIMING; 0] = [];
        let (owned, _source) = clone_structfield(E_PDU_CPST::PDU_CPST_ACCESS_TIMING, &mut source);
        let data = owned.borrowed.structfield_data().expect("structfield");
        assert!(data.access_timing_structs().expect("typed view").is_empty());
    }
}
