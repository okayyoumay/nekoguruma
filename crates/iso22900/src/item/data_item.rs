use std::ffi::CString;

use super::*;

/// RAII wrapper for API-owned item pointers returned by D-PDU functions.
///
/// On drop, `PDUDestroyItem` is called for the underlying raw pointer.
pub struct ApiItem<'a, Item> {
    item: &'a Item,
    sys: &'a Library,
    raw: NonNull<PDU_ITEM>,
    _marker: PhantomData<&'a ()>,
}

impl<Item> std::fmt::Debug for ApiItem<'_, Item> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiItem").finish_non_exhaustive()
    }
}

impl<'a, Item> ApiItem<'a, Item> {
    /// Wraps an item pointer that a D-PDU function returned through an output parameter.
    ///
    /// The null check comes before the pointer is turned into a reference, so a library that
    /// reports success without filling in the item yields `NullPointer` instead of undefined
    /// behaviour.
    ///
    /// # Safety
    ///
    /// `raw` must be null or point to a live item of type `Item` that stays valid until it is
    /// passed to `PDUDestroyItem`.
    pub(crate) unsafe fn from_raw(
        sys: &'a Library,
        raw: *mut PDU_ITEM,
    ) -> Result<Self, DPduApiError> {
        let raw = NonNull::new(raw).ok_or(DPduApiError::NullPointer("PDU item"))?;
        // SAFETY: `raw` is non-null, and the caller guarantees it points to a live `Item`.
        let item = unsafe { raw.cast::<Item>().as_ref() };
        Ok(Self {
            item,
            sys,
            raw,
            _marker: PhantomData,
        })
    }

    /// Returns the borrowed typed item payload.
    pub fn borrowed(&self) -> &Item {
        self.item
    }
}

impl<'a, Item> std::ops::Deref for ApiItem<'a, Item> {
    type Target = Item;

    fn deref(&self) -> &Self::Target {
        self.item
    }
}

impl<'a, Item> Drop for ApiItem<'a, Item> {
    fn drop(&mut self) {
        // SAFETY: `raw` is the non-null item pointer `ApiItem::from_raw` took, which its caller
        // guaranteed live until `PDUDestroyItem`. `drop` runs once and nothing reads the item
        // afterwards, so the item is destroyed exactly once, through the library (`sys`) that
        // returned it.
        unsafe {
            let _call = self.sys.call_guard();
            let _ = self.sys.PDUDestroyItem(self.raw.as_ptr());
        }
    }
}

const DATA_ITEM_TYPE_MISMATCH: &str = "data item type does not carry the requested payload type";

/// Borrowed wrapper around `PDU_DATA_ITEM`.
///
/// A value is either one the D-PDU library returned (live until it is destroyed) or one an
/// [`OwnedDataItem`] holds, so its `pData` is null or points to the payload its item type names,
/// and every pointer inside that payload (and, in turn, inside what those point to) is valid for
/// the payload's type, as the rustdoc of the matching wrapper states: [`BorrowedIoByteArrayData`],
/// [`BorrowedIoFilterListData`], [`BorrowedIoVehicleIdRequestData`] or
/// [`BorrowedIoTlsCertificateData`].
#[repr(transparent)]
#[derive(Debug)]
pub struct BorrowedDataItem(pub(crate) PDU_DATA_ITEM);

impl BorrowedDataItem {
    /// Returns raw item type code.
    pub fn item_type(&self) -> T_PDU_IT {
        self.0.ItemType
    }

    /// Interprets `pData` as `T` and returns an immutable reference.
    ///
    /// Fails with [`DPduApiError::InvalidArgument`] when the item's type is not one that carries
    /// a `T` ([`DataPayload::ITEM_TYPES`]), and with [`DPduApiError::NullPointer`] when `pData`
    /// is null.
    pub fn data<T: DataPayload>(&self) -> Result<&T, DPduApiError> {
        ensure_payload_type(&self.0.ItemType, T::ITEM_TYPES, DATA_ITEM_TYPE_MISMATCH)?;
        // SAFETY: the item is one the library returned or an owned builder made (the invariant of
        // `BorrowedDataItem`), and for that item type `pData` is null or points to a `T`.
        unsafe { (self.0.pData as *const T).as_ref() }
            .ok_or(DPduApiError::NullPointer("data item data"))
    }

    /// Dispatches immutable payload handling to a typed visitor.
    pub fn visit<V: DataItemVisitor>(&self, visitor: &mut V) -> Result<V::Output, DPduApiError> {
        match self.0.ItemType {
            E_PDU_IT::PDU_IT_IO_UNUM32 => {
                let data = self.data::<UNUM32>()?;
                // SAFETY: `data` is this item's payload, read as the type its item type carries, so it
                // meets the wrapper's invariant as the item meets its own.
                let wrapped = unsafe { transparent_ref::<UNUM32, BorrowedIoUnum32Data>(data) };
                visitor.visit_io_unum32(wrapped)
            }
            E_PDU_IT::PDU_IT_IO_PROG_VOLTAGE => {
                let data = self.data::<PDU_IO_PROG_VOLTAGE_DATA>()?;
                // SAFETY: `data` is this item's payload, read as the type its item type carries, so it
                // meets the wrapper's invariant as the item meets its own.
                let wrapped = unsafe {
                    transparent_ref::<PDU_IO_PROG_VOLTAGE_DATA, BorrowedIoProgVoltageData>(data)
                };
                visitor.visit_io_prog_voltage(wrapped)
            }
            E_PDU_IT::PDU_IT_IO_BYTEARRAY => {
                let data = self.data::<PDU_IO_BYTEARRAY_DATA>()?;
                // SAFETY: `data` is this item's payload, read as the type its item type carries, so it
                // meets the wrapper's invariant as the item meets its own.
                let wrapped = unsafe {
                    transparent_ref::<PDU_IO_BYTEARRAY_DATA, BorrowedIoByteArrayData>(data)
                };
                visitor.visit_io_bytearray(wrapped)
            }
            E_PDU_IT::PDU_IT_IO_FILTER => {
                let data = self.data::<PDU_IO_FILTER_LIST>()?;
                // SAFETY: `data` is this item's payload, read as the type its item type carries, so it
                // meets the wrapper's invariant as the item meets its own.
                let wrapped = unsafe {
                    transparent_ref::<PDU_IO_FILTER_LIST, BorrowedIoFilterListData>(data)
                };
                visitor.visit_io_filter(wrapped)
            }
            E_PDU_IT::PDU_IT_IO_EVENT_QUEUE_PROPERTY => {
                let data = self.data::<PDU_IO_EVENT_QUEUE_PROPERTY_DATA>()?;
                // SAFETY: `data` is this item's payload, read as the type its item type carries, so it
                // meets the wrapper's invariant as the item meets its own.
                let wrapped = unsafe {
                    transparent_ref::<
                        PDU_IO_EVENT_QUEUE_PROPERTY_DATA,
                        BorrowedIoEventQueuePropertyData,
                    >(data)
                };
                visitor.visit_io_event_queue_property(wrapped)
            }
            E_PDU_IT::PDU_IT_IO_VEHICLE_ID_REQUEST => {
                let data = self.data::<PDU_IO_VEHICLE_ID_REQUEST>()?;
                // SAFETY: `data` is this item's payload, read as the type its item type carries, so it
                // meets the wrapper's invariant as the item meets its own.
                let wrapped = unsafe {
                    transparent_ref::<PDU_IO_VEHICLE_ID_REQUEST, BorrowedIoVehicleIdRequestData>(
                        data,
                    )
                };
                visitor.visit_io_vehicle_id_request(wrapped)
            }
            E_PDU_IT::PDU_IT_IO_ETH_SWITCH_STATE => {
                let data = self.data::<PDU_IO_ETH_SWITCH_STATE>()?;
                // SAFETY: `data` is this item's payload, read as the type its item type carries, so it
                // meets the wrapper's invariant as the item meets its own.
                let wrapped = unsafe {
                    transparent_ref::<PDU_IO_ETH_SWITCH_STATE, BorrowedIoEthSwitchStateData>(data)
                };
                visitor.visit_io_eth_switch_state(wrapped)
            }
            E_PDU_IT::PDU_IT_IO_ENTITY_ADDRESS => {
                let data = self.data::<PDU_IO_ENTITY_ADDRESS_DATA>()?;
                // SAFETY: `data` is this item's payload, read as the type its item type carries, so it
                // meets the wrapper's invariant as the item meets its own.
                let wrapped = unsafe {
                    transparent_ref::<PDU_IO_ENTITY_ADDRESS_DATA, BorrowedIoEntityAddressData>(data)
                };
                visitor.visit_io_entity_address(wrapped)
            }
            E_PDU_IT::PDU_IT_IO_ENTITY_STATUS => {
                let data = self.data::<PDU_IO_ENTITY_STATUS_DATA>()?;
                // SAFETY: `data` is this item's payload, read as the type its item type carries, so it
                // meets the wrapper's invariant as the item meets its own.
                let wrapped = unsafe {
                    transparent_ref::<PDU_IO_ENTITY_STATUS_DATA, BorrowedIoEntityStatusData>(data)
                };
                visitor.visit_io_entity_status(wrapped)
            }
            E_PDU_IT::PDU_IT_IO_TLS_CERTIFICATE => {
                let data = self.data::<PDU_IO_TLS_CERTIFICATE>()?;
                // SAFETY: `data` is this item's payload, read as the type its item type carries, so it
                // meets the wrapper's invariant as the item meets its own.
                let wrapped = unsafe {
                    transparent_ref::<PDU_IO_TLS_CERTIFICATE, BorrowedIoTlsCertificateData>(data)
                };
                visitor.visit_io_tls_certificate(wrapped)
            }
            _ => Err(DPduApiError::NullPointer("unknown data item type")),
        }
    }
}

#[derive(Debug)]
enum DataItemStorage {
    U32(HeapCell<UNUM32>),
    ProgVoltage(HeapCell<PDU_IO_PROG_VOLTAGE_DATA>),
    ByteArray {
        meta: HeapCell<PDU_IO_BYTEARRAY_DATA>,
        bytes: Vec<u8>,
    },
    FilterList {
        meta: HeapCell<PDU_IO_FILTER_LIST>,
        filters: Vec<PDU_IO_FILTER_DATA>,
    },
    EventQueueProperty(HeapCell<PDU_IO_EVENT_QUEUE_PROPERTY_DATA>),
    VehicleIdRequest {
        meta: HeapCell<PDU_IO_VEHICLE_ID_REQUEST>,
        preselection: Option<Vec<u8>>,
        destination_bytes: Vec<Vec<u8>>,
        destinations: Vec<PDU_IP_ADDR_INFO>,
    },
    EthSwitchState(HeapCell<PDU_IO_ETH_SWITCH_STATE>),
    EntityAddress(HeapCell<PDU_IO_ENTITY_ADDRESS_DATA>),
    EntityStatus(HeapCell<PDU_IO_ENTITY_STATUS_DATA>),
    TlsCertificate {
        meta: HeapCell<PDU_IO_TLS_CERTIFICATE>,
        chains: Vec<PDU_IO_TLS_CERT_CHAIN_DATA>,
        certs: Vec<PDU_IO_TLS_CERT_DATA>,
        cert_bytes: Vec<Vec<u8>>,
    },
}

/// Owned data-item wrapper with backing storage for FFI pointers.
#[derive(Debug)]
pub struct OwnedDataItem {
    borrowed: BorrowedDataItem,
    storage: DataItemStorage,
}

impl OwnedDataItem {
    /// Builds an IO-UNUM32 data item.
    pub fn from_unum32(value: UNUM32) -> Self {
        let mut scalar = HeapCell::new(value);
        let borrowed = BorrowedDataItem(PDU_DATA_ITEM {
            ItemType: E_PDU_IT::PDU_IT_IO_UNUM32,
            pData: scalar.as_mut_ptr().cast(),
        });
        Self {
            borrowed,
            storage: DataItemStorage::U32(scalar),
        }
    }

    /// Builds an IO programming-voltage data item.
    pub fn from_prog_voltage(data: &crate::IoProgVoltageData) -> Self {
        let mut payload = HeapCell::new(PDU_IO_PROG_VOLTAGE_DATA {
            ProgVoltage_mv: data.prog_voltage_mv,
            PinOnDLC: data.pin_on_dlc,
        });
        let borrowed = BorrowedDataItem(PDU_DATA_ITEM {
            ItemType: E_PDU_IT::PDU_IT_IO_PROG_VOLTAGE,
            pData: payload.as_mut_ptr().cast(),
        });
        Self {
            borrowed,
            storage: DataItemStorage::ProgVoltage(payload),
        }
    }

    /// Builds an IO byte-array data item.
    ///
    /// Fails with [`DPduApiError::UnsupportedSize`] when the byte count exceeds `UNUM32`.
    pub fn from_byte_array(mut bytes: Vec<u8>) -> Result<Self, DPduApiError> {
        let mut meta = HeapCell::new(PDU_IO_BYTEARRAY_DATA {
            DataSize: crate::unum32_len(bytes.len(), "DataSize")?,
            pData: vec_ptr_or_null(&mut bytes).cast(),
        });
        let borrowed = BorrowedDataItem(PDU_DATA_ITEM {
            ItemType: E_PDU_IT::PDU_IT_IO_BYTEARRAY,
            pData: meta.as_mut_ptr().cast(),
        });
        Ok(Self {
            borrowed,
            storage: DataItemStorage::ByteArray { meta, bytes },
        })
    }

    /// Builds an IO filter-list data item.
    ///
    /// Fails with [`DPduApiError::UnsupportedSize`] when the filter count exceeds `UNUM32`.
    pub fn from_filter_list(filters: Vec<crate::IoFilterData>) -> Result<Self, DPduApiError> {
        let mut raw_filters: Vec<PDU_IO_FILTER_DATA> = filters
            .into_iter()
            .map(|filter| {
                let mut mask = [0_u8; 12];
                for (idx, byte) in filter.filter_mask_message.into_iter().take(12).enumerate() {
                    mask[idx] = byte;
                }
                let mut pattern = [0_u8; 12];
                for (idx, byte) in filter
                    .filter_pattern_message
                    .into_iter()
                    .take(12)
                    .enumerate()
                {
                    pattern[idx] = byte;
                }
                PDU_IO_FILTER_DATA {
                    FilterType: filter.filter_type,
                    FilterNumber: filter.filter_number,
                    FilterCompareSize: filter.filter_compare_size,
                    FilterMaskMessage: mask,
                    FilterPatternMessage: pattern,
                }
            })
            .collect();

        let mut meta = HeapCell::new(PDU_IO_FILTER_LIST {
            NumFilterEntries: crate::unum32_len(raw_filters.len(), "NumFilterEntries")?,
            pFilterData: vec_ptr_or_null(&mut raw_filters),
        });

        let borrowed = BorrowedDataItem(PDU_DATA_ITEM {
            ItemType: E_PDU_IT::PDU_IT_IO_FILTER,
            pData: meta.as_mut_ptr().cast(),
        });
        Ok(Self {
            borrowed,
            storage: DataItemStorage::FilterList {
                meta,
                filters: raw_filters,
            },
        })
    }

    /// Builds an IO event-queue-property data item.
    pub fn from_event_queue_property(data: &crate::IoEventQueuePropertyData) -> Self {
        let mut payload = HeapCell::new(PDU_IO_EVENT_QUEUE_PROPERTY_DATA {
            QueueSize: data.queue_size,
            QueueMode: data.queue_mode,
        });
        let borrowed = BorrowedDataItem(PDU_DATA_ITEM {
            ItemType: E_PDU_IT::PDU_IT_IO_EVENT_QUEUE_PROPERTY,
            pData: payload.as_mut_ptr().cast(),
        });
        Self {
            borrowed,
            storage: DataItemStorage::EventQueueProperty(payload),
        }
    }

    /// Builds an IO vehicle-id-request data item.
    ///
    /// Returns an error when preselection text contains interior NUL bytes, or when a destination
    /// address has an unknown IP version or a length other than its version's (4 bytes for
    /// version 4, 16 for version 6; ISO 22900-2:2022, clause 10.1.4.3.7), since the library
    /// reads exactly that many bytes.
    pub fn from_vehicle_id_request(
        data: crate::IoVehicleIdRequestData,
    ) -> Result<Self, DPduApiError> {
        for addr in &data.destination_addresses {
            let expected = match addr.ip_version {
                4 => 4,
                6 => 16,
                _ => {
                    return Err(DPduApiError::InvalidArgument(
                        "a destination address has an unknown IP version",
                    ));
                }
            };
            if addr.address.len() != expected {
                return Err(DPduApiError::InvalidArgument(
                    "a destination address's length does not match its IP version",
                ));
            }
        }
        let preselection = match data.preselection_value {
            Some(value) => Some(
                CString::new(value)
                    .map_err(DPduApiError::InvalidShortName)?
                    .into_bytes_with_nul(),
            ),
            None => None,
        };

        let mut destination_bytes: Vec<Vec<u8>> = data
            .destination_addresses
            .iter()
            .map(|addr| addr.address.clone())
            .collect();
        let mut destinations: Vec<PDU_IP_ADDR_INFO> = data
            .destination_addresses
            .into_iter()
            .zip(destination_bytes.iter_mut())
            .map(|(addr, bytes)| PDU_IP_ADDR_INFO {
                IpVersion: addr.ip_version,
                pAddress: vec_ptr_or_null(bytes).cast(),
            })
            .collect();

        let mut meta = HeapCell::new(PDU_IO_VEHICLE_ID_REQUEST {
            PreselectionMode: data.preselection_mode,
            PreselectionValue: c_string_ptr(preselection.as_deref()),
            CombinationMode: data.combination_mode,
            VehicleDiscoveryTime: data.vehicle_discovery_time,
            NumDestinationAddresses: crate::unum32_len(
                destinations.len(),
                "NumDestinationAddresses",
            )?,
            pDestinationAddresses: vec_ptr_or_null(&mut destinations),
        });

        let borrowed = BorrowedDataItem(PDU_DATA_ITEM {
            ItemType: E_PDU_IT::PDU_IT_IO_VEHICLE_ID_REQUEST,
            pData: meta.as_mut_ptr().cast(),
        });
        Ok(Self {
            borrowed,
            storage: DataItemStorage::VehicleIdRequest {
                meta,
                preselection,
                destination_bytes,
                destinations,
            },
        })
    }

    /// Builds an IO Ethernet-switch-state data item.
    pub fn from_eth_switch_state(data: &crate::IoEthSwitchStateData) -> Self {
        let mut payload = HeapCell::new(PDU_IO_ETH_SWITCH_STATE {
            EthernetSenseState: data.ethernet_sense_state,
            EthernetActPinNumber: data.ethernet_act_pin_number,
        });
        let borrowed = BorrowedDataItem(PDU_DATA_ITEM {
            ItemType: E_PDU_IT::PDU_IT_IO_ETH_SWITCH_STATE,
            pData: payload.as_mut_ptr().cast(),
        });
        Self {
            borrowed,
            storage: DataItemStorage::EthSwitchState(payload),
        }
    }

    /// Builds an IO entity-address data item.
    pub fn from_entity_address(data: &crate::IoEntityAddressData) -> Self {
        let mut payload = HeapCell::new(PDU_IO_ENTITY_ADDRESS_DATA {
            LogicalAddress: data.logical_address,
            DoIPCtrlTimeout: data.doip_ctrl_timeout,
        });
        let borrowed = BorrowedDataItem(PDU_DATA_ITEM {
            ItemType: E_PDU_IT::PDU_IT_IO_ENTITY_ADDRESS,
            pData: payload.as_mut_ptr().cast(),
        });
        Self {
            borrowed,
            storage: DataItemStorage::EntityAddress(payload),
        }
    }

    /// Builds an IO entity-status data item.
    pub fn from_entity_status(data: &crate::IoEntityStatusData) -> Self {
        let mut payload = HeapCell::new(PDU_IO_ENTITY_STATUS_DATA {
            EntityType: data.entity_type,
            TcpClientsMax: data.tcp_clients_max,
            TcpClients: data.tcp_clients,
            MaxDataSize: data.max_data_size,
        });
        let borrowed = BorrowedDataItem(PDU_DATA_ITEM {
            ItemType: E_PDU_IT::PDU_IT_IO_ENTITY_STATUS,
            pData: payload.as_mut_ptr().cast(),
        });
        Self {
            borrowed,
            storage: DataItemStorage::EntityStatus(payload),
        }
    }

    /// Builds an IO TLS-certificate data item.
    ///
    /// Fails with [`DPduApiError::UnsupportedSize`] when a certificate length or the certificate
    /// count exceeds `UNUM32`.
    pub fn from_tls_certificate(data: crate::IoTlsCertificateData) -> Result<Self, DPduApiError> {
        let mut cert_bytes: Vec<Vec<u8>> = data
            .cert_chains
            .into_iter()
            .map(|cert| cert.cert_buffer)
            .collect();
        let mut certs: Vec<PDU_IO_TLS_CERT_DATA> = cert_bytes
            .iter_mut()
            .map(|bytes| {
                Ok(PDU_IO_TLS_CERT_DATA {
                    CertLen: crate::unum32_len(bytes.len(), "CertLen")?,
                    CertBuffer: vec_ptr_or_null(bytes).cast(),
                })
            })
            .collect::<Result<_, DPduApiError>>()?;
        let mut chains = vec![PDU_IO_TLS_CERT_CHAIN_DATA {
            NumCertificates: crate::unum32_len(certs.len(), "NumCertificates")?,
            pTlsCertData: vec_ptr_or_null(&mut certs),
        }];
        let mut meta = HeapCell::new(PDU_IO_TLS_CERTIFICATE {
            NumCertChains: crate::unum32_len(chains.len(), "NumCertChains")?,
            pTlsCertChainData: vec_ptr_or_null(&mut chains),
        });

        let borrowed = BorrowedDataItem(PDU_DATA_ITEM {
            ItemType: E_PDU_IT::PDU_IT_IO_TLS_CERTIFICATE,
            pData: meta.as_mut_ptr().cast(),
        });

        Ok(Self {
            borrowed,
            storage: DataItemStorage::TlsCertificate {
                meta,
                chains,
                certs,
                cert_bytes,
            },
        })
    }

    fn from_borrowed(item: &BorrowedDataItem) -> Result<Self, DPduApiError> {
        match item.item_type() {
            E_PDU_IT::PDU_IT_IO_UNUM32 => Ok(Self::from_unum32(*item.data::<UNUM32>()?)),
            E_PDU_IT::PDU_IT_IO_PROG_VOLTAGE => {
                let data = item.data::<PDU_IO_PROG_VOLTAGE_DATA>()?;
                Ok(Self::from_prog_voltage(&crate::IoProgVoltageData {
                    prog_voltage_mv: data.ProgVoltage_mv,
                    pin_on_dlc: data.PinOnDLC,
                }))
            }
            E_PDU_IT::PDU_IT_IO_BYTEARRAY => {
                let data = item.data::<PDU_IO_BYTEARRAY_DATA>()?;
                // SAFETY: `data` is the `PDU_IO_BYTEARRAY_DATA` payload `data` returned for a
                // bytearray item, so by the payload clause of the invariant of `BorrowedDataItem`
                // (that of `BorrowedIoByteArrayData`) `pData` is null or valid for `DataSize`
                // bytes; `ffi_slice` rejects null with a nonzero size, and the bytes are copied.
                let bytes = unsafe {
                    ffi_slice(data.pData.cast::<u8>(), data.DataSize, "io bytearray data")
                }?
                .to_vec();
                Self::from_byte_array(bytes)
            }
            E_PDU_IT::PDU_IT_IO_FILTER => {
                let data = item.data::<PDU_IO_FILTER_LIST>()?;
                // SAFETY: `data` is the `PDU_IO_FILTER_LIST` payload of a filter item, so by the
                // payload clause of the invariant of `BorrowedDataItem` (that of
                // `BorrowedIoFilterListData`) `pFilterData` is null or valid for
                // `NumFilterEntries` entries; `ffi_slice` rejects null with a nonzero count, and
                // `entries` (plain data, no pointers) is only read in this arm.
                let entries = unsafe {
                    ffi_slice(data.pFilterData, data.NumFilterEntries, "io filter entries")
                }?;
                let filters = entries
                    .iter()
                    .map(|entry| crate::IoFilterData {
                        filter_type: entry.FilterType,
                        filter_number: entry.FilterNumber,
                        filter_compare_size: entry.FilterCompareSize,
                        filter_mask_message: entry.FilterMaskMessage.to_vec(),
                        filter_pattern_message: entry.FilterPatternMessage.to_vec(),
                    })
                    .collect();
                Self::from_filter_list(filters)
            }
            E_PDU_IT::PDU_IT_IO_EVENT_QUEUE_PROPERTY => {
                let data = item.data::<PDU_IO_EVENT_QUEUE_PROPERTY_DATA>()?;
                Ok(Self::from_event_queue_property(
                    &crate::IoEventQueuePropertyData {
                        queue_size: data.QueueSize,
                        queue_mode: data.QueueMode,
                    },
                ))
            }
            E_PDU_IT::PDU_IT_IO_VEHICLE_ID_REQUEST => {
                let data = item.data::<PDU_IO_VEHICLE_ID_REQUEST>()?;
                let preselection_value = if data.PreselectionValue.is_null() {
                    None
                } else {
                    Some(
                        // SAFETY: `PreselectionValue` is non-null (checked just above) and, by the
                        // payload clause of the invariant of `BorrowedDataItem` (that of
                        // `BorrowedIoVehicleIdRequestData`), points to a NUL-terminated string; it
                        // is copied here.
                        unsafe { CStr::from_ptr(data.PreselectionValue) }
                            .to_string_lossy()
                            .to_string(),
                    )
                };

                // SAFETY: `data` is the `PDU_IO_VEHICLE_ID_REQUEST` payload of this item, so by the
                // payload clause of the invariant of `BorrowedDataItem` (that of
                // `BorrowedIoVehicleIdRequestData`) `pDestinationAddresses` is null or valid for
                // `NumDestinationAddresses` entries; `ffi_slice` rejects null with a nonzero
                // count.
                let destinations = unsafe {
                    ffi_slice(
                        data.pDestinationAddresses,
                        data.NumDestinationAddresses,
                        "vehicle id destination addresses",
                    )
                }?;

                let destination_addresses = destinations
                    .iter()
                    .map(|addr| {
                        let len = match addr.IpVersion {
                            4 => 4,
                            6 => 16,
                            _ => {
                                return Err(DPduApiError::InvalidArgument(
                                    "a destination address has an unknown IP version",
                                ));
                            }
                        };
                        // SAFETY: `addr` is an entry of that array, so it meets the invariant of
                        // `BorrowedIoIpAddrInfo` that `BorrowedIoVehicleIdRequestData` states for
                        // its entries: `pAddress` is null or valid for the 4 or 16 bytes
                        // `IpVersion` names. `len` was just derived from `IpVersion` that way (any
                        // other version returned an error); `ffi_slice` rejects null, and the bytes
                        // are copied.
                        let bytes = unsafe {
                            ffi_slice(addr.pAddress.cast::<u8>(), len, "ip address bytes")
                        }?
                        .to_vec();
                        Ok(crate::IoIpAddrInfo {
                            ip_version: addr.IpVersion,
                            address: bytes,
                        })
                    })
                    .collect::<Result<Vec<_>, DPduApiError>>()?;

                Self::from_vehicle_id_request(crate::IoVehicleIdRequestData {
                    preselection_mode: data.PreselectionMode,
                    preselection_value,
                    combination_mode: data.CombinationMode,
                    vehicle_discovery_time: data.VehicleDiscoveryTime,
                    destination_addresses,
                })
            }
            E_PDU_IT::PDU_IT_IO_ETH_SWITCH_STATE => {
                let data = item.data::<PDU_IO_ETH_SWITCH_STATE>()?;
                Ok(Self::from_eth_switch_state(&crate::IoEthSwitchStateData {
                    ethernet_sense_state: data.EthernetSenseState,
                    ethernet_act_pin_number: data.EthernetActPinNumber,
                }))
            }
            E_PDU_IT::PDU_IT_IO_ENTITY_ADDRESS => {
                let data = item.data::<PDU_IO_ENTITY_ADDRESS_DATA>()?;
                Ok(Self::from_entity_address(&crate::IoEntityAddressData {
                    logical_address: data.LogicalAddress,
                    doip_ctrl_timeout: data.DoIPCtrlTimeout,
                }))
            }
            E_PDU_IT::PDU_IT_IO_ENTITY_STATUS => {
                let data = item.data::<PDU_IO_ENTITY_STATUS_DATA>()?;
                Ok(Self::from_entity_status(&crate::IoEntityStatusData {
                    entity_type: data.EntityType,
                    tcp_clients_max: data.TcpClientsMax,
                    tcp_clients: data.TcpClients,
                    max_data_size: data.MaxDataSize,
                }))
            }
            E_PDU_IT::PDU_IT_IO_TLS_CERTIFICATE => {
                let data = item.data::<PDU_IO_TLS_CERTIFICATE>()?;
                // SAFETY: `data` is the `PDU_IO_TLS_CERTIFICATE` payload of this item, so by the
                // payload clause of the invariant of `BorrowedDataItem` (that of
                // `BorrowedIoTlsCertificateData`) `pTlsCertChainData` is null or valid for
                // `NumCertChains` chain entries; `ffi_slice` rejects null with a nonzero count.
                let chains = unsafe {
                    ffi_slice(
                        data.pTlsCertChainData,
                        data.NumCertChains,
                        "tls cert chain list",
                    )
                }?;
                let mut cert_chain_entries = Vec::new();
                for chain in chains {
                    // SAFETY: `chain` is an entry of that chain array, so it meets the invariant of
                    // `BorrowedIoTlsCertChainData` that `BorrowedIoTlsCertificateData` states for
                    // its entries: `pTlsCertData` is null or valid for `NumCertificates` entries.
                    // `ffi_slice` rejects null with a nonzero count.
                    let certs = unsafe {
                        ffi_slice(
                            chain.pTlsCertData,
                            chain.NumCertificates,
                            "tls cert chain data",
                        )
                    }?;
                    for cert in certs {
                        // SAFETY: `cert` is an entry of that certificate array, so it meets the
                        // invariant of `BorrowedIoTlsCertData` that `BorrowedIoTlsCertChainData`
                        // states for its entries: `CertBuffer` is null or valid for `CertLen`
                        // bytes. `ffi_slice` rejects null with a nonzero length, and the bytes are
                        // copied.
                        let bytes = unsafe {
                            ffi_slice(cert.CertBuffer.cast::<u8>(), cert.CertLen, "tls cert bytes")
                        }?
                        .to_vec();
                        cert_chain_entries.push(crate::IoTlsCertData { cert_buffer: bytes });
                    }
                }
                Self::from_tls_certificate(crate::IoTlsCertificateData {
                    cert_chains: cert_chain_entries,
                })
            }
            _ => Err(DPduApiError::Unsupported("data item type")),
        }
    }
}

impl Borrow<BorrowedDataItem> for OwnedDataItem {
    fn borrow(&self) -> &BorrowedDataItem {
        match &self.storage {
            DataItemStorage::U32(value) => {
                std::hint::black_box(value.as_ptr());
            }
            DataItemStorage::ProgVoltage(value) => {
                std::hint::black_box(value.as_ptr());
            }
            DataItemStorage::ByteArray { meta, bytes } => {
                std::hint::black_box(meta.as_ptr());
                std::hint::black_box(bytes.as_ptr());
            }
            DataItemStorage::FilterList { meta, filters } => {
                std::hint::black_box(meta.as_ptr());
                std::hint::black_box(filters.as_ptr());
            }
            DataItemStorage::EventQueueProperty(value) => {
                std::hint::black_box(value.as_ptr());
            }
            DataItemStorage::VehicleIdRequest {
                meta,
                preselection,
                destination_bytes,
                destinations,
            } => {
                std::hint::black_box(meta.as_ptr());
                std::hint::black_box(preselection.as_ref().map(|s| s.as_ptr()));
                std::hint::black_box(destination_bytes.as_ptr());
                std::hint::black_box(destinations.as_ptr());
            }
            DataItemStorage::EthSwitchState(value) => {
                std::hint::black_box(value.as_ptr());
            }
            DataItemStorage::EntityAddress(value) => {
                std::hint::black_box(value.as_ptr());
            }
            DataItemStorage::EntityStatus(value) => {
                std::hint::black_box(value.as_ptr());
            }
            DataItemStorage::TlsCertificate {
                meta,
                chains,
                certs,
                cert_bytes,
            } => {
                std::hint::black_box(meta.as_ptr());
                std::hint::black_box(chains.as_ptr());
                std::hint::black_box(certs.as_ptr());
                std::hint::black_box(cert_bytes.as_ptr());
            }
        }
        &self.borrowed
    }
}

impl BorrowedDataItem {
    /// Copies the item into storage of its own.
    ///
    /// Fails when the item's payload cannot be copied: an item type this crate has no payload
    /// layout for ([`DPduApiError::Unsupported`]), a null array pointer with a non-zero count, or a
    /// destination address with an IP version other than 4 or 6. A library returns such an
    /// item only if it is broken, so callers that handle library output should use this and not
    /// [`ToOwned::to_owned`].
    pub fn try_to_owned(&self) -> Result<OwnedDataItem, DPduApiError> {
        OwnedDataItem::from_borrowed(self)
    }

    /// The IP versions of a vehicle ID request's destination addresses, for messages.
    fn destination_ip_versions(&self) -> Vec<UNUM32> {
        if self.0.ItemType != E_PDU_IT::PDU_IT_IO_VEHICLE_ID_REQUEST {
            return Vec::new();
        }
        let Ok(data) = self.data::<PDU_IO_VEHICLE_ID_REQUEST>() else {
            return Vec::new();
        };
        // SAFETY: as for the other reads of this item's arrays.
        unsafe {
            ffi_slice(
                data.pDestinationAddresses,
                data.NumDestinationAddresses,
                "vehicle id destination addresses",
            )
        }
        .map(|addresses| addresses.iter().map(|addr| addr.IpVersion).collect())
        .unwrap_or_default()
    }
}

impl ToOwned for BorrowedDataItem {
    type Owned = OwnedDataItem;

    /// Copies the item into storage of its own.
    ///
    /// # Panics
    /// Panics when the item cannot be copied (an unknown item type, or a payload that
    /// [`BorrowedDataItem::try_to_owned`] refuses); the message names the item type and, for a
    /// vehicle ID request, its destination IP versions. Use `try_to_owned` for an item a library
    /// returned.
    fn to_owned(&self) -> Self::Owned {
        self.try_to_owned().unwrap_or_else(|error| {
            panic!(
                "cannot copy data item of type {:?} (destination IP versions {:?}): {error}",
                self.item_type(),
                self.destination_ip_versions()
            )
        })
    }
}

impl AsRef<BorrowedDataItem> for OwnedDataItem {
    fn as_ref(&self) -> &BorrowedDataItem {
        self.borrow()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owned_data_item_from_unum32_exposes_value() {
        let owned = OwnedDataItem::from_unum32(42);
        let borrowed = owned.as_ref();

        assert_eq!(borrowed.item_type(), E_PDU_IT::PDU_IT_IO_UNUM32);
        assert_eq!(*borrowed.data::<UNUM32>().expect("unum32 payload"), 42);
    }

    /// Every item type the builders make is read back as its own payload type: copying the item
    /// reads its payload through `data::<T>()`, which refuses a type the payload mapping does not
    /// pair with the item type, so a wrong pair in `payload.rs` fails here.
    #[test]
    fn every_built_item_reads_back_as_its_own_payload_type() {
        let items = [
            OwnedDataItem::from_unum32(7),
            OwnedDataItem::from_prog_voltage(&crate::IoProgVoltageData {
                prog_voltage_mv: 12_000,
                pin_on_dlc: 13,
            }),
            OwnedDataItem::from_byte_array(vec![1, 2, 3]).expect("a small byte array"),
            OwnedDataItem::from_filter_list(Vec::new()).expect("an empty filter list"),
            OwnedDataItem::from_event_queue_property(&crate::IoEventQueuePropertyData {
                queue_size: 4,
                queue_mode: T_PDU_QUEUE_MODE::PDU_QUE_CIRCULAR,
            }),
            OwnedDataItem::from_vehicle_id_request(crate::IoVehicleIdRequestData {
                preselection_mode: 0,
                preselection_value: None,
                combination_mode: 0,
                vehicle_discovery_time: 100,
                destination_addresses: vec![crate::IoIpAddrInfo {
                    ip_version: 4,
                    address: vec![192, 168, 0, 10],
                }],
            })
            .expect("a well-formed vehicle-ID request"),
            OwnedDataItem::from_eth_switch_state(&crate::IoEthSwitchStateData {
                ethernet_sense_state: 1,
                ethernet_act_pin_number: 8,
            }),
            OwnedDataItem::from_entity_address(&crate::IoEntityAddressData {
                logical_address: 0x0E00,
                doip_ctrl_timeout: 2_000,
            }),
            OwnedDataItem::from_entity_status(&crate::IoEntityStatusData {
                entity_type: 0,
                tcp_clients_max: 1,
                tcp_clients: 0,
                max_data_size: 4_096,
            }),
            OwnedDataItem::from_tls_certificate(crate::IoTlsCertificateData {
                cert_chains: vec![crate::IoTlsCertData {
                    cert_buffer: vec![0x30, 0x82],
                }],
            })
            .expect("a small certificate"),
        ];
        // The message names the builder's position only: the items carry payloads (a TLS
        // certificate among them), which a test log should not print.
        for (index, owned) in items.iter().enumerate() {
            let borrowed = owned.as_ref();
            let Ok(copy) = borrowed.try_to_owned() else {
                panic!("built item {index} does not read back");
            };
            assert_eq!(
                copy.as_ref().item_type(),
                borrowed.item_type(),
                "item {index}"
            );
        }
    }

    #[test]
    fn data_refuses_a_payload_type_the_item_type_does_not_carry() {
        let owned = OwnedDataItem::from_unum32(42);
        let item = &owned.borrowed;

        assert!(matches!(
            item.data::<PDU_IO_BYTEARRAY_DATA>(),
            Err(DPduApiError::InvalidArgument(_))
        ));
        assert!(matches!(
            item.data::<PDU_IO_FILTER_LIST>(),
            Err(DPduApiError::InvalidArgument(_))
        ));
        assert_eq!(*item.data::<UNUM32>().expect("unum32 payload"), 42);
    }

    #[test]
    fn data_checks_the_item_type_before_the_null_pointer() {
        let item = BorrowedDataItem(PDU_DATA_ITEM {
            ItemType: E_PDU_IT::PDU_IT_IO_UNUM32,
            pData: std::ptr::null_mut(),
        });

        assert!(matches!(
            item.data::<PDU_IO_PROG_VOLTAGE_DATA>(),
            Err(DPduApiError::InvalidArgument(_))
        ));
        assert!(matches!(
            item.data::<UNUM32>(),
            Err(DPduApiError::NullPointer(_))
        ));
    }

    #[test]
    fn copying_a_data_item_of_an_unknown_type_is_refused() {
        let item = BorrowedDataItem(PDU_DATA_ITEM {
            ItemType: E_PDU_IT::PDU_IT_RESULT,
            pData: std::ptr::null_mut(),
        });

        assert!(matches!(
            item.try_to_owned(),
            Err(DPduApiError::Unsupported(_))
        ));
    }

    #[test]
    fn borrowed_bytearray_to_owned_is_deep_copy() {
        let mut source = vec![1_u8, 2, 3, 4];
        let raw = PDU_IO_BYTEARRAY_DATA {
            DataSize: crate::test_count(source.len()),
            pData: source.as_mut_ptr().cast(),
        };
        let item = BorrowedDataItem(PDU_DATA_ITEM {
            ItemType: E_PDU_IT::PDU_IT_IO_BYTEARRAY,
            pData: (&raw as *const PDU_IO_BYTEARRAY_DATA).cast_mut().cast(),
        });

        #[expect(
            clippy::redundant_clone,
            reason = "`to_owned` here is `BorrowedDataItem`'s own conversion into an owned copy of the bytes, which the test checks against the later change of `source` (ADR-502)"
        )]
        let owned = item.to_owned();
        source[0] = 99;

        let owned_meta = owned
            .as_ref()
            .data::<PDU_IO_BYTEARRAY_DATA>()
            .expect("owned bytearray meta");
        // SAFETY: `owned_meta` is the owned copy's payload, whose `pData` points to `DataSize`
        // bytes the still-live `owned` item stores; the slice is only read before `owned` drops.
        let owned_bytes = unsafe {
            std::slice::from_raw_parts(owned_meta.pData.cast::<u8>(), owned_meta.DataSize as usize)
        };

        assert_eq!(owned_bytes, &[1, 2, 3, 4]);
    }

    #[test]
    fn vehicle_id_constructor_rejects_nul_preselection() {
        let result = OwnedDataItem::from_vehicle_id_request(crate::IoVehicleIdRequestData {
            preselection_mode: 1,
            preselection_value: Some("bad\0input".to_string()),
            combination_mode: 2,
            vehicle_discovery_time: 3,
            destination_addresses: vec![],
        });

        assert!(matches!(result, Err(DPduApiError::InvalidShortName(_))));
    }

    fn vehicle_id_with_address(
        ip_version: UNUM32,
        len: usize,
    ) -> Result<OwnedDataItem, DPduApiError> {
        OwnedDataItem::from_vehicle_id_request(crate::IoVehicleIdRequestData {
            preselection_mode: 0,
            preselection_value: None,
            combination_mode: 0,
            vehicle_discovery_time: 0,
            destination_addresses: vec![crate::IoIpAddrInfo {
                ip_version,
                address: vec![0; len],
            }],
        })
    }

    #[test]
    fn vehicle_id_constructor_accepts_the_address_length_of_each_ip_version() {
        for (version, len) in [(4, 4), (6, 16)] {
            let owned = vehicle_id_with_address(version, len).expect("a matching length");
            let data = owned
                .as_ref()
                .data::<PDU_IO_VEHICLE_ID_REQUEST>()
                .expect("vehicle id payload");
            assert_eq!(data.NumDestinationAddresses, 1);
        }
        let none = OwnedDataItem::from_vehicle_id_request(crate::IoVehicleIdRequestData {
            preselection_mode: 0,
            preselection_value: None,
            combination_mode: 0,
            vehicle_discovery_time: 0,
            destination_addresses: vec![],
        });
        assert!(none.is_ok(), "no destination address is allowed");
    }

    #[test]
    fn vehicle_id_constructor_refuses_a_length_that_does_not_match_the_ip_version() {
        for (version, len) in [
            (4, 0),
            (4, 3),
            (4, 5),
            (4, 16),
            (6, 0),
            (6, 4),
            (6, 15),
            (6, 17),
        ] {
            let result = vehicle_id_with_address(version, len);
            assert!(
                matches!(result, Err(DPduApiError::InvalidArgument(_))),
                "version {version}, {len} bytes"
            );
        }
    }

    #[test]
    fn vehicle_id_constructor_refuses_an_unknown_ip_version() {
        for version in [0, 5, 7] {
            for len in [0, 4, 16] {
                let result = vehicle_id_with_address(version, len);
                assert!(
                    matches!(result, Err(DPduApiError::InvalidArgument(_))),
                    "version {version}, {len} bytes"
                );
            }
        }
    }

    /// A vehicle ID request item as a library might return it, with one destination address.
    fn borrowed_vehicle_id(addresses: &mut [PDU_IP_ADDR_INFO]) -> Box<PDU_IO_VEHICLE_ID_REQUEST> {
        Box::new(PDU_IO_VEHICLE_ID_REQUEST {
            PreselectionMode: 0,
            PreselectionValue: std::ptr::null_mut(),
            CombinationMode: 0,
            VehicleDiscoveryTime: 0,
            NumDestinationAddresses: crate::test_count(addresses.len()),
            pDestinationAddresses: addresses.as_mut_ptr(),
        })
    }

    #[test]
    fn copying_a_borrowed_vehicle_id_request_refuses_a_library_address_it_cannot_read() {
        let mut bytes = [0u8; 4];
        // An IP version that is neither 4 nor 6, with a readable buffer.
        let mut unknown = [PDU_IP_ADDR_INFO {
            IpVersion: 0,
            pAddress: bytes.as_mut_ptr(),
        }];
        // A version-4 address whose pointer is null.
        let mut null_address = [PDU_IP_ADDR_INFO {
            IpVersion: 4,
            pAddress: std::ptr::null_mut(),
        }];
        // A well-formed address.
        let mut fine = [PDU_IP_ADDR_INFO {
            IpVersion: 4,
            pAddress: bytes.as_mut_ptr(),
        }];
        for (name, addresses, ok) in [
            ("version 0", &mut unknown, false),
            ("null address", &mut null_address, false),
            ("version 4 with 4 bytes", &mut fine, true),
        ] {
            let mut meta = borrowed_vehicle_id(addresses);
            let borrowed = BorrowedDataItem(PDU_DATA_ITEM {
                ItemType: E_PDU_IT::PDU_IT_IO_VEHICLE_ID_REQUEST,
                pData: (&mut *meta as *mut PDU_IO_VEHICLE_ID_REQUEST).cast(),
            });
            let result = borrowed.try_to_owned();
            assert_eq!(result.is_ok(), ok, "{name}: {:?}", result.err());
            if !ok {
                assert!(
                    matches!(
                        result,
                        Err(DPduApiError::InvalidArgument(_) | DPduApiError::NullPointer(_))
                    ),
                    "{name}"
                );
            }
        }
    }

    #[test]
    fn tls_certificate_constructor_sets_chain_and_cert_counts() {
        let owned = OwnedDataItem::from_tls_certificate(crate::IoTlsCertificateData {
            cert_chains: vec![
                crate::IoTlsCertData {
                    cert_buffer: vec![0xAA, 0xBB],
                },
                crate::IoTlsCertData {
                    cert_buffer: vec![0xCC],
                },
            ],
        })
        .expect("small certificates");

        let tls = owned
            .as_ref()
            .data::<PDU_IO_TLS_CERTIFICATE>()
            .expect("tls payload");
        assert_eq!(tls.NumCertChains, 1);

        // SAFETY: `tls` is the owned item's payload (`NumCertChains` was just asserted to be 1), so
        // `pTlsCertChainData` points to that many entries stored in the still-live `owned`.
        let chains = unsafe {
            std::slice::from_raw_parts(tls.pTlsCertChainData, tls.NumCertChains as usize)
        };
        assert_eq!(chains[0].NumCertificates, 2);
    }
}
