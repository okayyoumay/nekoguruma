use std::borrow::{Borrow, ToOwned};

use super::*;

impl BorrowedResourceStatusItem {
    pub(crate) fn entries_raw(&self) -> Result<&[PDU_RSC_STATUS_DATA], DPduApiError> {
        // SAFETY: `self` meets the invariant of `BorrowedResourceStatusItem`, so
        // `pResourceStatusData` is null or points to `NumEntries` status entries; `ffi_slice`
        // rejects null with a nonzero count, and the slice borrows `self`.
        unsafe {
            ffi_slice(
                self.0.pResourceStatusData,
                self.0.NumEntries,
                "resource status data",
            )
        }
    }

    /// Returns immutable resource-status entries.
    pub fn entries(&self) -> Result<&[BorrowedResourceStatusData], DPduApiError> {
        let raw = self.entries_raw()?;
        // SAFETY: `BorrowedResourceStatusData` is `repr(transparent)` over `PDU_RSC_STATUS_DATA`
        // (`TransparentOver` pair in `item.rs`), and `raw` is `self`'s entry array with its length
        // and borrow of `self`.
        Ok(unsafe {
            std::slice::from_raw_parts(raw.as_ptr() as *const BorrowedResourceStatusData, raw.len())
        })
    }
}

impl OwnedResourceStatusItem {
    pub(crate) fn from_entries<C: IntoIterator<Item = (ModuleHandle, ResourceId)>>(
        entries: C,
    ) -> Result<Self, DPduApiError> {
        let iter = entries.into_iter();
        let (lower_bound, upper_bound) = iter.size_hint();
        let reserve = upper_bound.unwrap_or(lower_bound);
        let mut resource_status_data = Vec::with_capacity(reserve);
        for (module_handle, resource_id) in iter {
            resource_status_data.push(PDU_RSC_STATUS_DATA {
                hMod: module_handle.0,
                ResourceId: resource_id.0,
                ResourceStatus: 0,
            });
        }

        Self::from_resource_status_data(resource_status_data)
    }

    pub(crate) fn as_mut_raw(&mut self) -> Result<&mut PDU_RSC_STATUS_ITEM, DPduApiError> {
        self.borrowed.0.NumEntries =
            crate::unum32_len(self.resource_status_data.len(), "NumEntries")?;
        self.borrowed.0.pResourceStatusData = vec_ptr_or_null(&mut self.resource_status_data);

        Ok(&mut self.borrowed.0)
    }

    fn from_resource_status_data(
        mut resource_status_data: Vec<PDU_RSC_STATUS_DATA>,
    ) -> Result<Self, DPduApiError> {
        let borrowed = BorrowedResourceStatusItem(PDU_RSC_STATUS_ITEM {
            ItemType: iso22900_sys::bindings::E_PDU_IT::PDU_IT_RSC_STATUS,
            NumEntries: crate::unum32_len(resource_status_data.len(), "NumEntries")?,
            pResourceStatusData: vec_ptr_or_null(&mut resource_status_data),
        });

        Ok(Self {
            borrowed,
            resource_status_data,
        })
    }

    fn from_borrowed(item: &BorrowedResourceStatusItem) -> Result<Self, DPduApiError> {
        Self::from_resource_status_data(item.entries_raw()?.to_vec())
    }
}

impl Borrow<BorrowedResourceStatusItem> for OwnedResourceStatusItem {
    fn borrow(&self) -> &BorrowedResourceStatusItem {
        &self.borrowed
    }
}

impl ToOwned for BorrowedResourceStatusItem {
    type Owned = OwnedResourceStatusItem;

    fn to_owned(&self) -> Self::Owned {
        OwnedResourceStatusItem::from_borrowed(self).expect("resource status item is not cloneable")
    }
}

impl BorrowedResourceIdItem {
    pub(crate) fn modules_raw(&self) -> Result<&[PDU_RSC_ID_ITEM_DATA], DPduApiError> {
        // SAFETY: `self` meets the invariant of `BorrowedResourceIdItem`, so `pResourceIdDataArray`
        // is null or points to `NumModules` module entries; `ffi_slice` rejects null with a nonzero
        // count, and the slice borrows `self`.
        unsafe {
            ffi_slice(
                self.0.pResourceIdDataArray,
                self.0.NumModules,
                "resource id data",
            )
        }
    }

    /// Returns immutable module/resource-id groups.
    pub fn modules(&self) -> Result<&[BorrowedResourceIdData], DPduApiError> {
        let raw = self.modules_raw()?;
        // SAFETY: `BorrowedResourceIdData` is `repr(transparent)` over `PDU_RSC_ID_ITEM_DATA`
        // (`TransparentOver` pair in `item.rs`), and `raw` is `self`'s module array with its length
        // and borrow of `self`. The invariant of `BorrowedResourceIdItem` states that each entry
        // meets the invariant of `BorrowedResourceIdData`, so each cast element meets its
        // wrapper's invariant.
        Ok(unsafe {
            std::slice::from_raw_parts(raw.as_ptr() as *const BorrowedResourceIdData, raw.len())
        })
    }
}

impl OwnedResourceIdItem {
    fn from_borrowed(item: &BorrowedResourceIdItem) -> Result<Self, DPduApiError> {
        let modules = item.modules_raw()?;
        let mut module_data = Vec::with_capacity(modules.len());
        let total_ids = modules
            .iter()
            .map(|module| module.NumIds as usize)
            .sum::<usize>();
        let mut resource_id_data = Vec::with_capacity(total_ids);

        for module in modules {
            let ids =
                // SAFETY: `module` is an entry of the item's array, so by the invariant of
                // `BorrowedResourceIdItem` it meets the invariant of `BorrowedResourceIdData`:
                // `pResourceIdArray` is null or valid for `NumIds` `UNUM32`s. `ffi_slice` rejects
                // null with a nonzero count, and the ids are copied right away.
                unsafe { ffi_slice(module.pResourceIdArray, module.NumIds, "resource id array") }?;
            let start = resource_id_data.len();
            resource_id_data.extend_from_slice(ids);
            module_data.push(PDU_RSC_ID_ITEM_DATA {
                hMod: module.hMod,
                NumIds: crate::unum32_len(ids.len(), "NumIds")?,
                pResourceIdArray: if ids.is_empty() {
                    std::ptr::null_mut()
                } else {
                    // SAFETY: `ids` is non-empty, so `extend_from_slice` just made `start <
                    // resource_id_data.len()`, and `add(start)` stays inside the allocation. The
                    // capacity reserved for the sum of every `NumIds` means no later
                    // `extend_from_slice` reallocates, so the pointer stays valid.
                    unsafe { resource_id_data.as_mut_ptr().add(start) }
                },
            });
        }

        let mut borrowed = BorrowedResourceIdItem(item.0);
        borrowed.0.pResourceIdDataArray = vec_ptr_or_null(&mut module_data);
        borrowed.0.NumModules = crate::unum32_len(module_data.len(), "NumModules")?;
        Ok(Self {
            borrowed,
            module_data,
            resource_id_data,
        })
    }

    #[inline(never)]
    fn keep_fields_alive(&self) {
        std::hint::black_box(self.module_data.as_ptr());
        std::hint::black_box(self.module_data.len());

        std::hint::black_box(self.resource_id_data.as_ptr());
        std::hint::black_box(self.resource_id_data.len());
    }
}

impl Borrow<BorrowedResourceIdItem> for OwnedResourceIdItem {
    fn borrow(&self) -> &BorrowedResourceIdItem {
        self.keep_fields_alive();
        &self.borrowed
    }
}

impl ToOwned for BorrowedResourceIdItem {
    type Owned = OwnedResourceIdItem;

    fn to_owned(&self) -> Self::Owned {
        OwnedResourceIdItem::from_borrowed(self).expect("resource id item is not cloneable")
    }
}

impl BorrowedResourceConflictItem {
    pub(crate) fn entries_raw(&self) -> Result<&[PDU_RSC_CONFLICT_DATA], DPduApiError> {
        // SAFETY: `self` meets the invariant of `BorrowedResourceConflictItem`, so
        // `pRscConflictData` is null or points to `NumEntries` conflict entries; `ffi_slice`
        // rejects null with a nonzero count, and the slice borrows `self`.
        unsafe {
            ffi_slice(
                self.0.pRscConflictData,
                self.0.NumEntries,
                "conflicting resource data",
            )
        }
    }

    /// Returns immutable conflicting-resource entries.
    pub fn entries(&self) -> Result<&[BorrowedResourceConflictData], DPduApiError> {
        let raw = self.entries_raw()?;
        // SAFETY: `BorrowedResourceConflictData` is `repr(transparent)` over
        // `PDU_RSC_CONFLICT_DATA` (`TransparentOver` pair in `item.rs`), and `raw` is `self`'s
        // entry array with its length and borrow of `self`.
        Ok(unsafe {
            std::slice::from_raw_parts(
                raw.as_ptr() as *const BorrowedResourceConflictData,
                raw.len(),
            )
        })
    }
}

impl OwnedResourceConflictItem {
    fn from_borrowed(item: &BorrowedResourceConflictItem) -> Result<Self, DPduApiError> {
        let mut conflict_data = item.entries_raw()?.to_vec();
        let mut borrowed = BorrowedResourceConflictItem(item.0);
        borrowed.0.pRscConflictData = vec_ptr_or_null(&mut conflict_data);
        borrowed.0.NumEntries = crate::unum32_len(conflict_data.len(), "NumEntries")?;
        Ok(Self {
            borrowed,
            conflict_data,
        })
    }

    #[inline(never)]
    fn keep_fields_alive(&self) {
        std::hint::black_box(self.conflict_data.as_ptr());
        std::hint::black_box(self.conflict_data.len());
    }
}

impl Borrow<BorrowedResourceConflictItem> for OwnedResourceConflictItem {
    fn borrow(&self) -> &BorrowedResourceConflictItem {
        self.keep_fields_alive();
        &self.borrowed
    }
}

impl ToOwned for BorrowedResourceConflictItem {
    type Owned = OwnedResourceConflictItem;

    fn to_owned(&self) -> Self::Owned {
        OwnedResourceConflictItem::from_borrowed(self).expect("conflict item is not cloneable")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn move_value<T>(value: T) -> T {
        value
    }

    #[test]
    fn owned_resource_status_item_keeps_data_pointer_after_move() {
        let mut owned = OwnedResourceStatusItem::from_entries([(ModuleHandle(1), ResourceId(2))])
            .expect("one entry fits");
        let ptr_before = owned
            .as_mut_raw()
            .expect("one entry fits")
            .pResourceStatusData;
        assert!(!ptr_before.is_null());
        // SAFETY: `ptr_before` was asserted non-null and points to the first of the one status
        // entry `owned` stores in its vector; `owned` is live.
        assert_eq!(unsafe { (*ptr_before).ResourceId }, 2);

        let mut owned = move_value(owned);
        let ptr_after = owned
            .as_mut_raw()
            .expect("one entry fits")
            .pResourceStatusData;
        assert_eq!(ptr_after, ptr_before);
        // SAFETY: `ptr_after` equals `ptr_before` (asserted): moving `owned` leaves the vector's
        // heap allocation in place, and `owned` is still live.
        assert_eq!(unsafe { (*ptr_after).hMod }, 1);
    }

    #[test]
    fn owned_resource_id_item_keeps_nested_pointer_after_move() {
        let mut ids = vec![10_u32, 20_u32];
        let mut module_data = vec![PDU_RSC_ID_ITEM_DATA {
            hMod: 7,
            NumIds: crate::test_count(ids.len()),
            pResourceIdArray: ids.as_mut_ptr(),
        }];
        let borrowed = BorrowedResourceIdItem(PDU_RSC_ID_ITEM {
            ItemType: E_PDU_IT::PDU_IT_RSC_ID,
            NumModules: crate::test_count(module_data.len()),
            pResourceIdDataArray: module_data.as_mut_ptr(),
        });

        let owned = OwnedResourceIdItem::from_borrowed(&borrowed).expect("clone should succeed");
        let ptr_before = owned.borrowed.0.pResourceIdDataArray;
        assert!(!ptr_before.is_null());
        // SAFETY: `ptr_before` was asserted non-null and points to the first module entry in the
        // `module_data` vector `owned` stores; `owned` is live.
        let nested_before = unsafe { (*ptr_before).pResourceIdArray };
        assert!(!nested_before.is_null());
        // SAFETY: `nested_before` was asserted non-null and points into `owned`'s
        // `resource_id_data`, whose first element is the id 10 copied from `ids`.
        assert_eq!(unsafe { *nested_before }, 10);

        let owned = move_value(owned);
        let ptr_after = owned.borrowed.0.pResourceIdDataArray;
        assert_eq!(ptr_after, ptr_before);
        // SAFETY: `ptr_after` equals `ptr_before` (asserted), the unmoved `module_data` allocation
        // of the live `owned`, which has one entry.
        let nested_after = unsafe { (*ptr_after).pResourceIdArray };
        assert_eq!(nested_after, nested_before);
        // SAFETY: `nested_after` equals `nested_before` (asserted) and the entry's `NumIds` is 2,
        // so offset 1 is the second element of `owned`'s `resource_id_data` allocation.
        assert_eq!(unsafe { *nested_after.add(1) }, 20);
    }

    #[test]
    fn owned_resource_conflict_item_keeps_data_pointer_after_move() {
        let mut entries = vec![PDU_RSC_CONFLICT_DATA {
            hMod: 3,
            ResourceId: 4,
        }];
        let borrowed = BorrowedResourceConflictItem(PDU_RSC_CONFLICT_ITEM {
            ItemType: E_PDU_IT::PDU_IT_RSC_CONFLICT,
            NumEntries: crate::test_count(entries.len()),
            pRscConflictData: entries.as_mut_ptr(),
        });

        let owned =
            OwnedResourceConflictItem::from_borrowed(&borrowed).expect("clone should succeed");
        let ptr_before = owned.borrowed.0.pRscConflictData;
        assert!(!ptr_before.is_null());
        // SAFETY: `ptr_before` was asserted non-null and points to the first of the one conflict
        // entry `owned` stores in its vector; `owned` is live.
        assert_eq!(unsafe { (*ptr_before).ResourceId }, 4);

        let owned = move_value(owned);
        let ptr_after = owned.borrowed.0.pRscConflictData;
        assert_eq!(ptr_after, ptr_before);
        // SAFETY: `ptr_after` equals `ptr_before` (asserted): moving `owned` leaves the vector's
        // heap allocation in place, and `owned` is still live.
        assert_eq!(unsafe { (*ptr_after).hMod }, 3);
    }
}
