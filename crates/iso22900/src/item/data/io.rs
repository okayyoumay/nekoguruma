use super::*;

/// IO-control payload for plain `UNUM32` values.
#[repr(transparent)]
#[derive(Debug)]
pub struct BorrowedIoUnum32Data(pub(crate) UNUM32);

impl BorrowedIoUnum32Data {
    /// Returns scalar value.
    pub fn value(&self) -> UNUM32 {
        self.0
    }
}

/// IO-control payload for programming voltage.
#[repr(transparent)]
#[derive(Debug)]
pub struct BorrowedIoProgVoltageData(pub(crate) PDU_IO_PROG_VOLTAGE_DATA);

impl BorrowedIoProgVoltageData {
    /// Returns programming voltage in mV.
    pub fn prog_voltage_mv(&self) -> UNUM32 {
        self.0.ProgVoltage_mv
    }

    /// Returns target DLC pin.
    pub fn pin_on_dlc(&self) -> UNUM32 {
        self.0.PinOnDLC
    }
}

/// IO-control payload for byte arrays.
///
/// A value is either one the D-PDU library returned (live until it is destroyed) or one an owned
/// builder of this crate holds, so `pData` is null or valid for `DataSize` bytes.
#[repr(transparent)]
#[derive(Debug)]
pub struct BorrowedIoByteArrayData(pub(crate) PDU_IO_BYTEARRAY_DATA);

impl BorrowedIoByteArrayData {
    /// Returns byte-array length.
    pub fn data_size(&self) -> UNUM32 {
        self.0.DataSize
    }

    /// Returns immutable byte-array payload.
    pub fn data_bytes(&self) -> Result<&[u8], DPduApiError> {
        // SAFETY: `self` meets the invariant of `BorrowedIoByteArrayData`, so `pData` is null or
        // valid for `DataSize` bytes; `ffi_slice` rejects null with a nonzero size, and the slice
        // borrows `self`.
        unsafe {
            ffi_slice(
                self.0.pData.cast::<u8>(),
                self.0.DataSize,
                "io bytearray data",
            )
        }
    }
}

/// One IO filter configuration entry.
#[repr(transparent)]
#[derive(Debug)]
pub struct BorrowedIoFilterData(pub(crate) PDU_IO_FILTER_DATA);

impl BorrowedIoFilterData {
    /// Returns filter type code.
    pub fn filter_type(&self) -> UNUM32 {
        self.0.FilterType.0 as UNUM32
    }

    /// Returns filter index/number.
    pub fn filter_number(&self) -> UNUM32 {
        self.0.FilterNumber
    }

    /// Returns compare-size setting.
    pub fn filter_compare_size(&self) -> UNUM32 {
        self.0.FilterCompareSize
    }

    /// Returns filter mask message bytes.
    pub fn filter_mask_message(&self) -> &[u8; 12] {
        &self.0.FilterMaskMessage
    }

    /// Returns filter pattern message bytes.
    pub fn filter_pattern_message(&self) -> &[u8; 12] {
        &self.0.FilterPatternMessage
    }
}

/// IO-control payload containing filter list.
///
/// A value is either one the D-PDU library returned (live until it is destroyed) or one an owned
/// builder of this crate holds, so `pFilterData` is null or points to `NumFilterEntries` filter
/// entries.
#[repr(transparent)]
#[derive(Debug)]
pub struct BorrowedIoFilterListData(pub(crate) PDU_IO_FILTER_LIST);

impl BorrowedIoFilterListData {
    /// Returns number of filter entries.
    pub fn num_filter_entries(&self) -> UNUM32 {
        self.0.NumFilterEntries
    }

    /// Returns immutable filter entries.
    pub fn entries(&self) -> Result<&[BorrowedIoFilterData], DPduApiError> {
        // SAFETY: `self` meets the invariant of `BorrowedIoFilterListData`, so `pFilterData` is
        // null or points to `NumFilterEntries` filter entries; `ffi_slice` rejects null with a
        // nonzero count.
        let raw = unsafe {
            ffi_slice(
                self.0.pFilterData,
                self.0.NumFilterEntries,
                "io filter entries",
            )
        }?;
        // SAFETY: `BorrowedIoFilterData` is `repr(transparent)` over `PDU_IO_FILTER_DATA`
        // (`TransparentOver` pair in `item.rs`), and `raw` is `self`'s entry array with its length
        // and borrow of `self`.
        Ok(unsafe {
            std::slice::from_raw_parts(raw.as_ptr() as *const BorrowedIoFilterData, raw.len())
        })
    }
}

/// IO-control payload for event queue properties.
#[repr(transparent)]
#[derive(Debug)]
pub struct BorrowedIoEventQueuePropertyData(pub(crate) PDU_IO_EVENT_QUEUE_PROPERTY_DATA);

impl BorrowedIoEventQueuePropertyData {
    /// Returns queue size.
    pub fn queue_size(&self) -> UNUM32 {
        self.0.QueueSize
    }

    /// Returns queue mode code.
    pub fn queue_mode(&self) -> T_PDU_QUEUE_MODE {
        self.0.QueueMode
    }
}

/// IP address entry used by IO vehicle-id request payloads.
///
/// A value is either one the D-PDU library returned (live until it is destroyed) or one an owned
/// builder of this crate holds, so `pAddress` is null or points to the 4 or 16 address bytes that
/// `IpVersion` names.
#[repr(transparent)]
#[derive(Debug)]
pub struct BorrowedIoIpAddrInfo(pub(crate) PDU_IP_ADDR_INFO);

impl BorrowedIoIpAddrInfo {
    /// Returns IP version (`4` or `6`).
    pub fn ip_version(&self) -> UNUM32 {
        self.0.IpVersion
    }

    fn address_size(&self) -> Result<UNUM32, DPduApiError> {
        match self.0.IpVersion {
            4 => Ok(4),
            6 => Ok(16),
            _ => Err(DPduApiError::Unsupported("ip address version")),
        }
    }

    /// Returns immutable address bytes.
    pub fn address_bytes(&self) -> Result<&[u8], DPduApiError> {
        let len = self.address_size()?;
        // SAFETY: `address_size` chose `len` from `IpVersion` (4 or 16 bytes), the size the
        // invariant of `BorrowedIoIpAddrInfo` gives `pAddress`; `ffi_slice` rejects null, and the
        // slice borrows `self`.
        unsafe { ffi_slice(self.0.pAddress.cast::<u8>(), len, "ip address bytes") }
    }
}

/// IO-control payload for vehicle-id request settings.
///
/// A value is either one the D-PDU library returned (live until it is destroyed) or one an owned
/// builder of this crate holds, so `PreselectionValue` is null or a NUL-terminated string, and
/// `pDestinationAddresses` is null or points to `NumDestinationAddresses` address entries, each
/// meeting the invariant of [`BorrowedIoIpAddrInfo`].
#[repr(transparent)]
#[derive(Debug)]
pub struct BorrowedIoVehicleIdRequestData(pub(crate) PDU_IO_VEHICLE_ID_REQUEST);

impl BorrowedIoVehicleIdRequestData {
    /// Returns preselection mode.
    pub fn preselection_mode(&self) -> UNUM32 {
        self.0.PreselectionMode
    }

    /// Returns optional preselection value if valid UTF-8.
    pub fn preselection_value(&self) -> Option<&str> {
        if self.0.PreselectionValue.is_null() {
            None
        } else {
            // SAFETY: `PreselectionValue` is non-null (checked above) and, by the invariant of
            // `BorrowedIoVehicleIdRequestData`, points to a NUL-terminated string that lives as
            // long as `self`; the `&str` borrows `self`.
            unsafe {
                std::ffi::CStr::from_ptr(self.0.PreselectionValue)
                    .to_str()
                    .ok()
            }
        }
    }

    /// Returns combination mode.
    pub fn combination_mode(&self) -> UNUM32 {
        self.0.CombinationMode
    }

    /// Returns vehicle discovery time.
    pub fn vehicle_discovery_time(&self) -> UNUM32 {
        self.0.VehicleDiscoveryTime
    }

    /// Returns number of destination addresses.
    pub fn num_destination_addresses(&self) -> UNUM32 {
        self.0.NumDestinationAddresses
    }

    /// Returns immutable destination address entries.
    pub fn destination_addresses(&self) -> Result<&[BorrowedIoIpAddrInfo], DPduApiError> {
        // SAFETY: `self` meets the invariant of `BorrowedIoVehicleIdRequestData`, so
        // `pDestinationAddresses` is null or points to `NumDestinationAddresses` address entries;
        // `ffi_slice` rejects null with a nonzero count.
        let raw = unsafe {
            ffi_slice(
                self.0.pDestinationAddresses,
                self.0.NumDestinationAddresses,
                "vehicle id destination addresses",
            )
        }?;
        // SAFETY: `BorrowedIoIpAddrInfo` is `repr(transparent)` over `PDU_IP_ADDR_INFO`
        // (`TransparentOver` pair in `item.rs`), and `raw` is `self`'s address array with its
        // length and borrow of `self`. The invariant of `BorrowedIoVehicleIdRequestData` states
        // that each entry meets the invariant of `BorrowedIoIpAddrInfo`, so each cast element
        // meets its wrapper's invariant.
        Ok(unsafe {
            std::slice::from_raw_parts(raw.as_ptr() as *const BorrowedIoIpAddrInfo, raw.len())
        })
    }
}

/// IO-control payload for Ethernet switch state.
#[repr(transparent)]
#[derive(Debug)]
pub struct BorrowedIoEthSwitchStateData(pub(crate) PDU_IO_ETH_SWITCH_STATE);

impl BorrowedIoEthSwitchStateData {
    /// Returns Ethernet sense-state value.
    pub fn ethernet_sense_state(&self) -> UNUM32 {
        self.0.EthernetSenseState
    }

    /// Returns Ethernet activation pin number.
    pub fn ethernet_act_pin_number(&self) -> UNUM32 {
        self.0.EthernetActPinNumber
    }
}

/// IO-control payload for entity address.
#[repr(transparent)]
#[derive(Debug)]
pub struct BorrowedIoEntityAddressData(pub(crate) PDU_IO_ENTITY_ADDRESS_DATA);

impl BorrowedIoEntityAddressData {
    /// Returns logical address.
    pub fn logical_address(&self) -> UNUM32 {
        self.0.LogicalAddress
    }

    /// Returns DoIP control timeout.
    pub fn doip_ctrl_timeout(&self) -> UNUM32 {
        self.0.DoIPCtrlTimeout
    }
}

/// IO-control payload for entity status.
#[repr(transparent)]
#[derive(Debug)]
pub struct BorrowedIoEntityStatusData(pub(crate) PDU_IO_ENTITY_STATUS_DATA);

impl BorrowedIoEntityStatusData {
    /// Returns entity type.
    pub fn entity_type(&self) -> UNUM32 {
        self.0.EntityType
    }

    /// Returns max TCP clients.
    pub fn tcp_clients_max(&self) -> UNUM32 {
        self.0.TcpClientsMax
    }

    /// Returns current TCP clients.
    pub fn tcp_clients(&self) -> UNUM32 {
        self.0.TcpClients
    }

    /// Returns maximum payload size.
    pub fn max_data_size(&self) -> UNUM32 {
        self.0.MaxDataSize
    }
}

/// IO-control payload for a single TLS certificate.
///
/// A value is either one the D-PDU library returned (live until it is destroyed) or one an owned
/// builder of this crate holds, so `CertBuffer` is null or valid for `CertLen` bytes.
#[repr(transparent)]
#[derive(Debug)]
pub struct BorrowedIoTlsCertData(pub(crate) PDU_IO_TLS_CERT_DATA);

impl BorrowedIoTlsCertData {
    /// Returns certificate length.
    pub fn cert_len(&self) -> UNUM32 {
        self.0.CertLen
    }

    /// Returns immutable certificate bytes.
    pub fn cert_bytes(&self) -> Result<&[u8], DPduApiError> {
        // SAFETY: `self` meets the invariant of `BorrowedIoTlsCertData`, so `CertBuffer` is null or
        // valid for `CertLen` bytes; `ffi_slice` rejects null with a nonzero length, and the slice
        // borrows `self`.
        unsafe {
            ffi_slice(
                self.0.CertBuffer.cast::<u8>(),
                self.0.CertLen,
                "tls cert bytes",
            )
        }
    }
}

/// IO-control payload for one TLS certificate chain.
///
/// A value is either one the D-PDU library returned (live until it is destroyed) or one an owned
/// builder of this crate holds, so `pTlsCertData` is null or points to `NumCertificates`
/// certificate entries, each meeting the invariant of [`BorrowedIoTlsCertData`].
#[repr(transparent)]
#[derive(Debug)]
pub struct BorrowedIoTlsCertChainData(pub(crate) PDU_IO_TLS_CERT_CHAIN_DATA);

impl BorrowedIoTlsCertChainData {
    /// Returns number of certificates in chain.
    pub fn num_certificates(&self) -> UNUM32 {
        self.0.NumCertificates
    }

    /// Returns immutable certificate entries.
    pub fn certificates(&self) -> Result<&[BorrowedIoTlsCertData], DPduApiError> {
        // SAFETY: `self` meets the invariant of `BorrowedIoTlsCertChainData`, so `pTlsCertData` is
        // null or points to `NumCertificates` certificate entries; `ffi_slice` rejects null with a
        // nonzero count.
        let raw = unsafe {
            ffi_slice(
                self.0.pTlsCertData,
                self.0.NumCertificates,
                "tls cert chain data",
            )
        }?;
        // SAFETY: `BorrowedIoTlsCertData` is `repr(transparent)` over `PDU_IO_TLS_CERT_DATA`
        // (`TransparentOver` pair in `item.rs`), and `raw` is `self`'s certificate array with its
        // length and borrow of `self`. The invariant of `BorrowedIoTlsCertChainData` states that
        // each entry meets the invariant of `BorrowedIoTlsCertData`, so each cast element meets
        // its wrapper's invariant.
        Ok(unsafe {
            std::slice::from_raw_parts(raw.as_ptr() as *const BorrowedIoTlsCertData, raw.len())
        })
    }
}

/// IO-control payload containing certificate chains.
///
/// A value is either one the D-PDU library returned (live until it is destroyed) or one an owned
/// builder of this crate holds, so `pTlsCertChainData` is null or points to `NumCertChains` chain
/// entries, each meeting the invariant of [`BorrowedIoTlsCertChainData`] (and so, in turn, its
/// certificate entries that of [`BorrowedIoTlsCertData`]).
#[repr(transparent)]
#[derive(Debug)]
pub struct BorrowedIoTlsCertificateData(pub(crate) PDU_IO_TLS_CERTIFICATE);

impl BorrowedIoTlsCertificateData {
    /// Returns number of certificate chains.
    pub fn num_cert_chains(&self) -> UNUM32 {
        self.0.NumCertChains
    }

    /// Returns immutable certificate chain entries.
    pub fn cert_chains(&self) -> Result<&[BorrowedIoTlsCertChainData], DPduApiError> {
        // SAFETY: `self` meets the invariant of `BorrowedIoTlsCertificateData`, so
        // `pTlsCertChainData` is null or points to `NumCertChains` chain entries; `ffi_slice`
        // rejects null with a nonzero count.
        let raw = unsafe {
            ffi_slice(
                self.0.pTlsCertChainData,
                self.0.NumCertChains,
                "tls cert chain list",
            )
        }?;
        // SAFETY: `BorrowedIoTlsCertChainData` is `repr(transparent)` over
        // `PDU_IO_TLS_CERT_CHAIN_DATA` (`TransparentOver` pair in `item.rs`), and `raw` is `self`'s
        // chain array with its length and borrow of `self`. The invariant of
        // `BorrowedIoTlsCertificateData` states that each entry meets the invariant of
        // `BorrowedIoTlsCertChainData`, so each cast element meets its wrapper's invariant.
        Ok(unsafe {
            std::slice::from_raw_parts(raw.as_ptr() as *const BorrowedIoTlsCertChainData, raw.len())
        })
    }
}
