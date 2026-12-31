//! Vehicle simulator (ECU side). For testing per 13.4.
//!
//! Simulates responses to UDS services, negative response codes (NRC), flash session state transitions,
//! response delay and no-response, and security access seed generation.
//! Used for interruption / resumption tests (8.2.5).
//!
//! The services follow ISO 14229-1 (2026 edition). Clause numbers in this crate refer to that
//! edition. Choices the standard leaves to the vehicle manufacturer (which DIDs and routines exist,
//! the seed/key algorithm, the session each service is available in) are listed in
//! `crates/sim-ecu/docs/simulated-ecu.md`.

use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

pub mod persist;
mod services;
#[cfg(test)]
mod tests;

// ---------------------------------------------------------------- Constants

/// Service identifier of a negative response message (clause 7.7, Annex A.1).
pub const NEGATIVE_RESPONSE_SID: u8 = 0x7F;

/// Bit 7 of a SubFunction byte: suppressPosRspMsgIndicationBit.
pub const SUPPRESS_POS_RSP: u8 = 0x80;

/// Offset added to a request SID to form the positive response SID.
pub const POSITIVE_RESPONSE_OFFSET: u8 = 0x40;

pub const DID_ACTIVE_DIAGNOSTIC_SESSION: u16 = 0xF186;
pub const DID_SPARE_PART_NUMBER: u16 = 0xF187;
pub const DID_SOFTWARE_VERSION: u16 = 0xF189;
pub const DID_VIN: u16 = 0xF190;
/// Length in bytes of the answer to [`DID_SPARE_PART_NUMBER`]: `EcuConfig::part_number` padded
/// with spaces. The example ECU definition declares the DID as fixed-length text of this width,
/// since the agent's identity table reads only fixed-length fields.
pub const PART_NUMBER_LENGTH: usize = 11;
/// Length in bytes of the answer to [`DID_SOFTWARE_VERSION`], padded as [`PART_NUMBER_LENGTH`]
/// is.
pub const SW_VERSION_LENGTH: usize = 5;
/// Simulator-specific DID (system supplier range) reporting the flash state, so that a resume can
/// start with a state check (8.2.5). Record: phase code (1 byte), block number (4 bytes) and
/// bytes received of the current download (4 bytes), big endian.
pub const DID_FLASH_STATE: u16 = 0xFD00;
/// Simulator-specific DID (system supplier range) reporting [`SimEcu::power_cycles`] as a
/// 4-byte big-endian count (saturating), so that a test can tell a reset from a passive teardown.
pub const DID_POWER_CYCLES: u16 = 0xFD01;
/// Simulator-specific DID (system supplier range) reporting a fixed battery voltage,
/// [`BATTERY_VOLTAGE_RAW`], as 2 bytes big endian, so that a definition can read a value through
/// a conversion.
pub const DID_BATTERY_VOLTAGE: u16 = 0xFD04;
/// Simulator-specific DID (system supplier range) reporting a fixed boot time,
/// [`BOOT_TIME_RAW`], as 2 bytes big endian, for the same purpose.
pub const DID_BOOT_TIME: u16 = 0xFD05;
/// Simulator-specific DID (system supplier range) reporting that an external supply is
/// connected, as 1 byte (1), so that a definition can read the external-supply precondition from
/// the ECU (design 8.9) where the agent has no runtime input for it.
pub const DID_EXTERNAL_SUPPLY: u16 = 0xFD06;
/// Simulator-specific DID (system supplier range) reporting that the ignition is on, as 1 byte
/// (1), for the ignition precondition in the same way.
pub const DID_IGNITION: u16 = 0xFD07;
/// The raw value [`DID_BATTERY_VOLTAGE`] reports. The example ECU definition reads it in 0.1 V
/// units, as 12.5 V (`crates/diag-frontend/examples/example-ecu`).
pub const BATTERY_VOLTAGE_RAW: u16 = 0x007D;
/// The raw value [`DID_BOOT_TIME`] reports. The example ECU definition reads it in 10 ms units,
/// as 450 ms.
pub const BOOT_TIME_RAW: u16 = 0x002D;

/// eraseMemory routine (Annex F).
pub const RID_ERASE_MEMORY: u16 = 0xFF00;
/// checkProgrammingDependencies routine (Annex F). The simulator uses it as the integrity check
/// after a download.
pub const RID_CHECK_PROGRAMMING_DEPENDENCIES: u16 = 0xFF01;

/// Simulated flash memory window accepted by RequestDownload.
pub const FLASH_START: u32 = 0x0000_0000;
pub const FLASH_SIZE: u32 = 0x0010_0000;

/// maxNumberOfBlockLength reported by RequestDownload: the whole TransferData request,
/// SID and blockSequenceCounter included (clause 14.2.3).
pub const MAX_BLOCK_LENGTH: u16 = 0x0102;

/// Most DIDs accepted in one ReadDataByIdentifier request.
pub const MAX_DIDS_PER_READ: usize = 8;

/// Longest response the simulated transport can carry (ISO-TP on classical CAN).
pub const MAX_RESPONSE_LENGTH: usize = 4095;

/// Most response pending messages one [`Fault::ResponsePending`] sends; larger counts are
/// capped, so a test cannot make the VCI side queue an unbounded chain.
pub const MAX_RESPONSE_PENDING: u32 = 1_000;

/// False sendKey attempts that activate the security delay timer.
pub const MAX_SECURITY_ATTEMPTS: u8 = 3;

/// tS3_Server when `EcuConfig::s3_server_ms` is unset: the value ISO 14229-2 (2021) clause 9.5
/// (Table 5) gives for how long a non-default session stays active without a request.
pub const DEFAULT_S3_SERVER_MS: u32 = 5_000;

/// Security delay when `EcuConfig::security_delay_ms` is unset. ISO 14229-1 (2026) clause 9.4.1
/// leaves the length to the vehicle manufacturer.
pub const DEFAULT_SECURITY_DELAY_MS: u32 = 10_000;

/// Value the simulator XORs with the seed to form the expected key.
pub const SECURITY_KEY_MASK: u32 = 0x5A5A_5A5A;

/// DTCStatusAvailabilityMask: the simulator supports every status bit (Annex D.2).
pub const DTC_STATUS_AVAILABILITY_MASK: u8 = 0xFF;

/// statusOfDTC after a successful ClearDiagnosticInformation: only the two
/// "test not completed" bits (4 and 6) are set (Annex D.2).
pub const DTC_STATUS_AFTER_CLEAR: u8 = 0x50;

/// tP2_Server_Max when `EcuConfig::p2_server_max_ms` is unset: the value ISO 14229-2 (2021)
/// clause 9.2 (Table 4) recommends for the time to start a response.
pub const DEFAULT_P2_SERVER_MAX_MS: u16 = 50;
/// tP2*_Server_Max when `EcuConfig::p2_star_server_max_ms` is unset: the value ISO 14229-2
/// (2021) clause 9.2 (Table 4) recommends for the time to start a response after a response
/// pending message.
pub const DEFAULT_P2_STAR_SERVER_MAX_MS: u32 = 5_000;

// ---------------------------------------------------------------- Configuration

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct EcuConfig {
    pub vin: String,
    pub part_number: String,
    pub sw_version: String,
    /// Simulated response delay (ms). Used for testing the P2 timeout boundary.
    pub response_delay_ms: u32,
    /// Stop responding at the specified block number (injects an interruption, once: the field is
    /// cleared when it fires). Block numbers count TransferData blocks from 1 across the whole
    /// download.
    pub drop_at_block: Option<u32>,
    /// Whether to require security access.
    pub require_security_access: bool,
    /// Whether to require gateway authentication.
    pub require_gateway_auth: bool,
    /// Make checksum verification fail after the transfer completes.
    pub fail_checksum: bool,
    /// DTCs stored in the ECU at power-up.
    #[serde(default)]
    pub dtcs: Vec<DtcRecord>,
    /// tS3_Server in ms: how long a non-default session stays active without a request.
    /// [`DEFAULT_S3_SERVER_MS`] when unset.
    #[serde(default)]
    pub s3_server_ms: Option<u32>,
    /// tP2_Server_Max in ms, which the DiagnosticSessionControl response reports (1 ms
    /// resolution). [`DEFAULT_P2_SERVER_MAX_MS`] when unset. It is reported only: response
    /// timing is set by `response_delay_ms` and [`Fault::ResponsePending`].
    #[serde(default)]
    pub p2_server_max_ms: Option<u16>,
    /// tP2*_Server_Max in ms, which the DiagnosticSessionControl response reports in 10 ms units
    /// (rounded down, and 0xFFFF past 655 350 ms). [`DEFAULT_P2_STAR_SERVER_MAX_MS`] when unset.
    /// Reported only, as `p2_server_max_ms` is.
    #[serde(default)]
    pub p2_star_server_max_ms: Option<u32>,
    /// How long the security delay timer runs, in ms. [`DEFAULT_SECURITY_DELAY_MS`] when unset.
    #[serde(default)]
    pub security_delay_ms: Option<u32>,
    /// The software version a verified download installs: F189 reports it from the next power
    /// cycle (ECU reset, power loss or [`SimEcu::reconnect`]) on. `None` leaves F189 at
    /// [`Self::sw_version`].
    #[serde(default)]
    pub downloaded_sw_version: Option<String>,
    /// How long the ECU answers nothing after an ECUReset (ms): it is starting up. Requests that
    /// arrive in that time are lost as on a bus error (no armed fault fires on them), and the
    /// time is measured on the ECU's [`Clock`], from when the reset's response goes out (also
    /// when that response is lost). Only an ECUReset starts it: [`SimEcu::reconnect`] and
    /// [`Fault::PowerLoss`] do not (a power loss is silent until `reconnect` anyway, which ends a
    /// startup in progress). `None` answers at once, as the simulator always did.
    #[serde(default)]
    pub startup_ms: Option<u32>,
    /// The value the simulator XORs with the seed to form the expected key. [`SECURITY_KEY_MASK`]
    /// when unset. A JSON number, or a string of hex digits with a `0x` prefix.
    #[serde(default, deserialize_with = "number_form::opt_u32")]
    pub security_key_mask: Option<u32>,
    /// Data identifiers beyond the built-in ones, each with its value, and when it is writable,
    /// the session and security level a write needs. A write replaces the value here, so the
    /// state kept across restarts holds it (ADR-241 item 2).
    #[serde(default)]
    pub dids: Vec<DidConfig>,
    /// Data identifiers that InputOutputControlByIdentifier (clause 12.2) controls in the
    /// extended session. ReadDataByIdentifier reads each one's current state.
    #[serde(default)]
    pub io_controls: Vec<IoControlConfig>,
    /// Routines beyond the built-in FF00 and FF01 that RoutineControl (clause 13.2) runs.
    #[serde(default)]
    pub routines: Vec<RoutineConfig>,
    /// The engine is running: a configured routine with
    /// [`RoutineConfig::requires_engine_stopped`] then refuses to start with NRC 0x83. It is
    /// not tied to any data identifier a configuration declares.
    #[serde(default)]
    pub engine_running: bool,
}

/// A configured routine (clause 13.2). It takes startRoutine, stopRoutine and
/// requestRoutineResults and does nothing but remember that it was started.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoutineConfig {
    /// The routineIdentifier, written as [`DidConfig::did`] is.
    #[serde(deserialize_with = "number_form::u16")]
    pub rid: u16,
    /// The only session the routine exists in.
    pub session: Session,
    /// The security level that must be unlocked. Only 1 is valid. Absent: no security check.
    #[serde(default)]
    pub security_level: Option<u8>,
    /// Length in bytes of the routineControlOptionRecord startRoutine takes. Its content is
    /// not looked at.
    #[serde(default)]
    pub start_option_length: u16,
    /// The routineStatusRecord requestRoutineResults answers with.
    #[serde(deserialize_with = "number_form::bytes")]
    pub results: Vec<u8>,
    /// startRoutine is refused while [`EcuConfig::engine_running`] is set.
    #[serde(default)]
    pub requires_engine_stopped: bool,
    /// How long a started routine stays active, in ms from the last startRoutine, after which
    /// it has ended by itself. Absent: until it is stopped or forgotten.
    #[serde(default)]
    pub run_time_ms: Option<u32>,
}

/// An IO control item (clause 12.2): the signals behind one data identifier, which a tester can
/// take control of and which the ECU takes back when the control ends.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IoControlConfig {
    /// The DID, written as [`DidConfig::did`] is.
    #[serde(deserialize_with = "number_form::u16")]
    pub did: u16,
    /// The state the ECU itself gives the item, which it has whenever no tester controls it.
    /// Its length is the size of the item's state.
    #[serde(deserialize_with = "number_form::bytes")]
    pub value: Vec<u8>,
    /// The state resetToDefault sets, as long as `value`. Absent: `value`.
    #[serde(default, deserialize_with = "number_form::opt_bytes")]
    pub default_state: Option<Vec<u8>>,
    /// The width in bits of each parameter of the state, from the most significant bit of its
    /// first byte on; together they cover the state. With two or more parameters, every request
    /// carries a controlEnableMaskRecord with one bit per parameter. Empty: one parameter and
    /// no mask.
    #[serde(default)]
    pub parameters: Vec<u16>,
    /// The security level that must be unlocked to control the item. Only 1 is valid. Such
    /// control ends when security is relocked. Absent: no security check.
    #[serde(default)]
    pub security_level: Option<u8>,
    /// How long control lasts, in ms from the last request that took control of a parameter of
    /// the item. Absent: no limit.
    #[serde(default)]
    pub time_limit_ms: Option<u32>,
}

impl IoControlConfig {
    /// Length in bytes of the controlEnableMaskRecord a request for this item carries.
    pub(crate) fn mask_length(&self) -> usize {
        if self.parameters.len() < 2 {
            0
        } else {
            self.parameters.len().div_ceil(8)
        }
    }

    /// The bits of the state that `mask` (of [`Self::mask_length`] bytes) selects, as a byte
    /// mask over the state: every bit for an item without a mask. Mask bits past the last
    /// parameter select nothing. `None` when no parameter is selected.
    pub(crate) fn selected_bits(&self, mask: &[u8]) -> Option<Vec<u8>> {
        if mask.is_empty() {
            return Some(vec![0xFF; self.value.len()]);
        }
        let mut bits = vec![0; self.value.len()];
        let mut start = 0;
        let mut any = false;
        for (i, &width) in self.parameters.iter().enumerate() {
            let end = start + usize::from(width);
            if mask
                .get(i / 8)
                .is_some_and(|byte| byte & (0x80 >> (i % 8)) != 0)
            {
                any = true;
                for bit in start..end.min(bits.len() * 8) {
                    bits[bit / 8] |= 0x80 >> (bit % 8);
                }
            }
            start = end;
        }
        any.then_some(bits)
    }
}

/// A configured data identifier (clauses 10.2 and 10.7): its record is `value`, whose length is
/// the DID's length. Without `write` the DID is read-only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DidConfig {
    /// The DID: a JSON number, or a string of hex digits with a `0x` prefix.
    #[serde(deserialize_with = "number_form::u16")]
    pub did: u16,
    /// The record: a JSON array of bytes, or a string of an even number of hex digits.
    #[serde(deserialize_with = "number_form::bytes")]
    pub value: Vec<u8>,
    /// Absent: the DID cannot be written.
    #[serde(default)]
    pub write: Option<DidWrite>,
}

/// What a write to a configured DID needs. The security level, when set, is required whatever
/// `EcuConfig::require_security_access` says (ADR-482).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DidWrite {
    /// The only session the write is accepted in. Absent: every session.
    #[serde(default)]
    pub session: Option<Session>,
    /// The security level that must be unlocked. The simulator has one level, so only 1 is
    /// valid. Absent: no security check.
    #[serde(default)]
    pub security_level: Option<u8>,
}

/// Deserializers that also accept the hex-string form of a number or byte string in human-readable
/// formats. Compact formats (postcard) keep the plain form.
mod number_form {
    use std::fmt;

    use serde::Deserialize;
    use serde::de::{self, Deserializer, SeqAccess, Visitor};

    struct Number(u64);

    struct NumberVisitor;

    impl Visitor<'_> for NumberVisitor {
        type Value = Number;
        fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
            formatter.write_str("a non-negative number or a hex string with a 0x prefix")
        }
        fn visit_u64<E: de::Error>(self, v: u64) -> Result<Number, E> {
            Ok(Number(v))
        }
        fn visit_i64<E: de::Error>(self, v: i64) -> Result<Number, E> {
            u64::try_from(v)
                .map(Number)
                .map_err(|error| E::custom(format!("number must not be negative: {error}")))
        }
        fn visit_str<E: de::Error>(self, v: &str) -> Result<Number, E> {
            let digits = v
                .strip_prefix("0x")
                .ok_or_else(|| E::custom(format!("hex string {v:?} needs a 0x prefix")))?;
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(E::custom(format!("{v:?} is not a hex number")));
            }
            u64::from_str_radix(digits, 16)
                .map(Number)
                .map_err(|error| E::custom(format!("{v:?} is too large: {error}")))
        }
    }

    impl<'de> Deserialize<'de> for Number {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            deserializer.deserialize_any(NumberVisitor)
        }
    }

    fn narrow<T: TryFrom<u64, Error: fmt::Display>, E: de::Error>(n: u64) -> Result<T, E> {
        T::try_from(n).map_err(|error| E::custom(format!("{n} is out of range: {error}")))
    }

    pub fn u16<'de, D: Deserializer<'de>>(d: D) -> Result<u16, D::Error> {
        if d.is_human_readable() {
            narrow(Number::deserialize(d)?.0)
        } else {
            u16::deserialize(d)
        }
    }

    pub fn opt_u32<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u32>, D::Error> {
        if d.is_human_readable() {
            Option::<Number>::deserialize(d)?
                .map(|n| narrow(n.0))
                .transpose()
        } else {
            Option::<u32>::deserialize(d)
        }
    }

    struct BytesVisitor;

    impl<'de> Visitor<'de> for BytesVisitor {
        type Value = Vec<u8>;
        fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
            formatter.write_str("an array of bytes or a string of an even number of hex digits")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<u8>, A::Error> {
            let mut out = Vec::new();
            while let Some(byte) = seq.next_element::<u8>()? {
                out.push(byte);
            }
            Ok(out)
        }
        fn visit_str<E: de::Error>(self, v: &str) -> Result<Vec<u8>, E> {
            if !v.len().is_multiple_of(2) || !v.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(E::custom(format!(
                    "{v:?} is not a string of an even number of hex digits"
                )));
            }
            Ok((0..v.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&v[i..i + 2], 16).expect("hex digits checked"))
                .collect())
        }
    }

    struct Bytes(Vec<u8>);

    impl<'de> Deserialize<'de> for Bytes {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            bytes(deserializer).map(Bytes)
        }
    }

    pub fn opt_bytes<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Vec<u8>>, D::Error> {
        if d.is_human_readable() {
            Ok(Option::<Bytes>::deserialize(d)?.map(|bytes| bytes.0))
        } else {
            Option::<Vec<u8>>::deserialize(d)
        }
    }

    pub fn bytes<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        if d.is_human_readable() {
            d.deserialize_any(BytesVisitor)
        } else {
            Vec::<u8>::deserialize(d)
        }
    }
}

impl EcuConfig {
    /// The key the simulator expects for `seed` (SecurityAccess, clause 9.4).
    pub fn key_for_seed(&self, seed: u32) -> u32 {
        seed ^ self.security_key_mask.unwrap_or(SECURITY_KEY_MASK)
    }

    /// Checks that the VIN is exactly 17 ASCII bytes (F190), and that the part number and the
    /// software versions fit the fixed widths F187 and F189 answer with ([`PART_NUMBER_LENGTH`],
    /// [`SW_VERSION_LENGTH`]): ASCII, at most that long (a shorter value is padded with spaces when read). The loaders of a configuration file
    /// call it; [`SimEcu`] itself cuts an over-long value to the width, so its answers keep the
    /// length either way.
    pub fn validate(&self) -> Result<(), String> {
        let check = |name: &str, value: &str, width: usize| {
            if value.is_ascii() && value.len() <= width {
                Ok(())
            } else {
                Err(format!("{name} must be at most {width} ASCII characters"))
            }
        };
        if self.vin.len() != 17 || !self.vin.is_ascii() {
            return Err("vin must be exactly 17 ASCII characters".into());
        }
        check("part_number", &self.part_number, PART_NUMBER_LENGTH)?;
        check("sw_version", &self.sw_version, SW_VERSION_LENGTH)?;
        if let Some(version) = &self.downloaded_sw_version {
            check("downloaded_sw_version", version, SW_VERSION_LENGTH)?;
        }
        for (i, did) in self.dids.iter().enumerate() {
            let name = format!("dids[{i}] ({:#06X})", did.did);
            if is_builtin_did(did.did) {
                return Err(format!("{name} is a built-in DID"));
            }
            if self.dids[..i].iter().any(|other| other.did == did.did) {
                return Err(format!("{name} is declared more than once"));
            }
            if did.value.is_empty() || did.value.len() > MAX_RESPONSE_LENGTH - 3 {
                return Err(format!(
                    "{name} value must be 1 to {} bytes",
                    MAX_RESPONSE_LENGTH - 3
                ));
            }
            if let Some(write) = &did.write {
                if write.security_level.is_some_and(|level| level != 1) {
                    return Err(format!("{name} security_level must be 1"));
                }
                // Absent means every session, the default one included, where SecurityAccess is
                // not offered: a level needs a non-default session.
                if write.security_level.is_some()
                    && matches!(write.session, None | Some(Session::Default))
                {
                    return Err(format!(
                        "{name} needs a non-default session for its security level"
                    ));
                }
            }
        }
        for (i, item) in self.io_controls.iter().enumerate() {
            let name = format!("io_controls[{i}] ({:#06X})", item.did);
            if is_builtin_did(item.did) {
                return Err(format!("{name} is a built-in DID"));
            }
            if self.dids.iter().any(|other| other.did == item.did)
                || self.io_controls[..i]
                    .iter()
                    .any(|other| other.did == item.did)
            {
                return Err(format!("{name} is declared more than once"));
            }
            // The positive response and the longest request both carry four bytes beside the
            // state; the request carries the mask too.
            let longest = MAX_RESPONSE_LENGTH - 4;
            let length = item.value.len();
            if length == 0 || length.saturating_add(item.mask_length()) > longest {
                return Err(format!(
                    "{name} value and its mask must be 1 to {longest} bytes"
                ));
            }
            if item
                .default_state
                .as_ref()
                .is_some_and(|d| d.len() != length)
            {
                return Err(format!("{name} default_state must be as long as its value"));
            }
            let width: usize = item.parameters.iter().map(|&w| usize::from(w)).sum();
            if !item.parameters.is_empty() && (item.parameters.contains(&0) || width != length * 8)
            {
                return Err(format!(
                    "{name} parameters must be non-zero widths adding up to {} bits",
                    length * 8
                ));
            }
            if item.security_level.is_some_and(|level| level != 1) {
                return Err(format!("{name} security_level must be 1"));
            }
            if item.time_limit_ms == Some(0) {
                return Err(format!("{name} time_limit_ms must not be 0"));
            }
        }
        for (i, routine) in self.routines.iter().enumerate() {
            let name = format!("routines[{i}] ({:#06X})", routine.rid);
            if is_builtin_routine(routine.rid) {
                return Err(format!("{name} is a built-in routine"));
            }
            if self.routines[..i]
                .iter()
                .any(|other| other.rid == routine.rid)
            {
                return Err(format!("{name} is declared more than once"));
            }
            // The positive response carries four bytes beside the status record.
            let longest = MAX_RESPONSE_LENGTH - 4;
            if routine.results.is_empty() || routine.results.len() > longest {
                return Err(format!("{name} results must be 1 to {longest} bytes"));
            }
            if routine.security_level.is_some_and(|level| level != 1) {
                return Err(format!("{name} security_level must be 1"));
            }
            if routine.run_time_ms == Some(0) {
                return Err(format!("{name} run_time_ms must not be 0"));
            }
            if routine.security_level.is_some() && routine.session == Session::Default {
                return Err(format!(
                    "{name} needs a non-default session for its security level"
                ));
            }
        }
        Ok(())
    }
}

/// Whether `rid` is a routine the simulator runs itself, which a configured routine cannot
/// replace.
pub(crate) fn is_builtin_routine(rid: u16) -> bool {
    matches!(rid, RID_ERASE_MEMORY | RID_CHECK_PROGRAMMING_DEPENDENCIES)
}

/// Whether `did` is one the simulator answers itself, which a configured DID cannot replace.
pub(crate) fn is_builtin_did(did: u16) -> bool {
    matches!(
        did,
        DID_ACTIVE_DIAGNOSTIC_SESSION
            | DID_SPARE_PART_NUMBER
            | DID_SOFTWARE_VERSION
            | DID_VIN
            | DID_FLASH_STATE
            | DID_POWER_CYCLES
            | DID_BATTERY_VOLTAGE
            | DID_BOOT_TIME
            | DID_EXTERNAL_SUPPLY
            | DID_IGNITION
    )
}

/// `value` as exactly `width` bytes: padded with spaces, or cut when longer.
pub(crate) fn fixed_width(value: &str, width: usize) -> Vec<u8> {
    let mut bytes = value.as_bytes().to_vec();
    bytes.resize(width, b' ');
    bytes
}

// ---------------------------------------------------------------- Clock

/// The time source of the ECU's timers (design 13.4, clock substitution). [`SimEcu::new`] uses
/// [`SystemClock`]; tests that need to control time use [`ManualClock`].
pub trait Clock: Send {
    /// Time elapsed since a fixed origin. Never goes backwards.
    fn now(&self) -> Duration;
}

/// Real time, measured from when the clock was created.
#[derive(Debug)]
pub struct SystemClock {
    origin: Instant,
}

impl Default for SystemClock {
    fn default() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl Clock for SystemClock {
    fn now(&self) -> Duration {
        self.origin.elapsed()
    }
}

/// A clock that moves only when [`ManualClock::advance`] is called. Clones share the same time,
/// so a test keeps one clone and hands another to [`SimEcu::with_clock`].
#[derive(Clone, Default, Debug)]
pub struct ManualClock(Arc<Mutex<Duration>>);

impl ManualClock {
    pub fn advance(&self, by: Duration) {
        let mut now = self.0.lock().unwrap_or_else(|e| e.into_inner());
        *now = now.saturating_add(by);
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Duration {
        *self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DtcRecord {
    /// 3-byte DTC number (the top byte is ignored).
    pub dtc: u32,
    pub status: u8,
}

// ---------------------------------------------------------------- State

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Session {
    Default,
    Extended,
    Programming,
}

impl Session {
    /// diagnosticSessionType value (clause 9.2.2).
    pub fn code(self) -> u8 {
        match self {
            Session::Default => 0x01,
            Session::Programming => 0x02,
            Session::Extended => 0x03,
        }
    }

    pub fn from_code(code: u8) -> Option<Self> {
        match code {
            0x01 => Some(Session::Default),
            0x02 => Some(Session::Programming),
            0x03 => Some(Session::Extended),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FlashPhase {
    Idle,
    Erased,
    Transferring {
        next_block: u32,
    },
    TransferComplete,
    Verified,
    /// Interrupted mid-transfer. Reported on reconnection (8.2.5 "resumption starts with a state check").
    Interrupted {
        last_block: u32,
    },
}

impl FlashPhase {
    /// Encoding used by [`DID_FLASH_STATE`]: phase code and block number.
    pub fn encode(self) -> [u8; 5] {
        let (code, block) = match self {
            FlashPhase::Idle => (0x00, 0),
            FlashPhase::Erased => (0x01, 0),
            FlashPhase::Transferring { next_block } => (0x02, next_block),
            FlashPhase::TransferComplete => (0x03, 0),
            FlashPhase::Verified => (0x04, 0),
            FlashPhase::Interrupted { last_block } => (0x05, last_block),
        };
        let b = block.to_be_bytes();
        [code, b[0], b[1], b[2], b[3]]
    }
}

/// An accepted RequestDownload. Survives a reconnection so that the transfer can resume.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Download {
    /// Start address and total size of the image, from the first RequestDownload.
    start: u32,
    size: u32,
    /// Bytes stored so far.
    received: u32,
    /// blockSequenceCounter the next new block must carry.
    expected_bsc: u8,
    /// blockSequenceCounter and length of the last stored block, for accepting a repeated request.
    last_bsc: Option<u8>,
    last_len: u32,
    /// Whether the transfer was opened or resumed with `require_security_access` set.
    secured: bool,
}

/// What a tester controls of one IO control item.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct HeldIo {
    did: u16,
    /// The bits of the state under tester control.
    controlled: Vec<u8>,
    /// The values of those bits.
    state: Vec<u8>,
    /// Whether the item needs security access, so that a relock ends the control.
    secured: bool,
}

/// A configured routine that was started and that no session start has forgotten since.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct StartedRoutine {
    rid: u16,
    /// Neither stopped nor ended by its run time: stopRoutine needs this,
    /// requestRoutineResults does not.
    active: bool,
}

#[derive(Debug)]
struct Routine {
    started: StartedRoutine,
    /// When the routine's run time ends it, on the ECU clock's time line.
    until: Option<Duration>,
}

/// What a tester controls of one IO control item, from [`SimEcu::controlled_dids`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlledDid {
    pub did: u16,
    /// The bits of the item's state under tester control, one bit per bit of the state.
    pub controlled: Vec<u8>,
    /// The values those bits are held at; every other bit is zero.
    pub state: Vec<u8>,
}

#[derive(Debug)]
struct IoControl {
    held: HeldIo,
    /// When the item's time limit ends the control, on the ECU clock's time line.
    until: Option<Duration>,
}

pub struct SimEcu {
    pub config: EcuConfig,
    pub session: Session,
    pub flash: FlashPhase,
    pub security_unlocked: bool,
    /// Set by the test to stand for a gateway authentication; the ECU never clears it.
    pub gateway_authenticated: bool,
    pub dtcs: Vec<DtcRecord>,
    /// The software version F189 reports. Starts as [`EcuConfig::sw_version`].
    pub running_sw_version: String,
    /// The version a verified download installs at the next power cycle; cleared by an erase
    /// or a failed check.
    pending_sw_version: Option<String>,
    seed_counter: u32,
    pending_seed: Option<u32>,
    failed_attempts: u8,
    /// When the running security delay ends, on [`Self::clock`]'s time line.
    security_delay_until: Option<Duration>,
    /// When the non-default session times out (tS3_Server), on [`Self::clock`]'s time line.
    /// `None` in the default session.
    s3_deadline: Option<Duration>,
    /// When the last response handed to the VCI side goes out, on [`Self::clock`]'s time line.
    /// A response delayed past a later request's response still restarts tS3_Server when it
    /// goes out.
    last_response_at: Duration,
    /// When the startup after an ECUReset ends ([`EcuConfig::startup_ms`]), on [`Self::clock`]'s
    /// time line: requests before it are lost.
    startup_until: Option<Duration>,
    clock: Box<dyn Clock>,
    download: Option<Download>,
    image: Vec<u8>,
    /// The IO control items a tester controls now, one entry per DID.
    io_controls: Vec<IoControl>,
    /// The configured routines that are started, one entry per identifier.
    routines: Vec<Routine>,
    /// Set by `drop_at_block` and [`Fault::PowerLoss`]: the ECU answers nothing until
    /// [`SimEcu::reconnect`].
    silent: bool,
    /// Faults armed by [`SimEcu::inject`] that have not fired yet, in injection order.
    armed: Vec<Fault>,
    /// Faults waiting for a request that starts with given bytes
    /// ([`SimEcu::inject_for_request`]), in injection order.
    armed_for_request: Vec<RequestFault>,
    /// Power cycles so far (power loss, ECU reset, reconnection).
    power_cycles: u64,
    /// Set by [`SimEcu::hold_session`]: the non-default session does not time out until the
    /// next request reaches the ECU.
    session_held: bool,
}

impl std::fmt::Debug for SimEcu {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SimEcu").finish_non_exhaustive()
    }
}

/// The whole state of a [`SimEcu`], from [`SimEcu::snapshot`]. Timers are kept as the time left
/// when the snapshot was taken, since the clock they ran on ends with the process.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EcuSnapshot {
    config: EcuConfig,
    session: Session,
    flash: FlashPhase,
    security_unlocked: bool,
    gateway_authenticated: bool,
    dtcs: Vec<DtcRecord>,
    running_sw_version: String,
    pending_sw_version: Option<String>,
    seed_counter: u32,
    pending_seed: Option<u32>,
    failed_attempts: u8,
    security_delay_left: Option<Duration>,
    s3_left: Option<Duration>,
    /// How long until the last response handed to the VCI side goes out (zero if it has).
    last_response_in: Duration,
    /// How long until the startup after an ECUReset ends.
    #[serde(default)]
    startup_left: Option<Duration>,
    download: Option<Download>,
    image: Vec<u8>,
    /// The IO controls in force, each with the time left of its limit.
    #[serde(default)]
    io_controls: Vec<(HeldIo, Option<Duration>)>,
    /// The started routines, each with the time left of its run.
    #[serde(default)]
    routines: Vec<(StartedRoutine, Option<Duration>)>,
    silent: bool,
    armed: Vec<Fault>,
    #[serde(default)]
    armed_for_request: Vec<RequestFault>,
    power_cycles: u64,
    session_held: bool,
}

/// Why [`SimEcu::restore`] refused a snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidSnapshot(&'static str);

impl std::fmt::Display for InvalidSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "invalid ECU snapshot: {}", self.0)
    }
}

impl std::error::Error for InvalidSnapshot {}

impl EcuSnapshot {
    /// What the ECU keeps true of its own state: the values TransferData and RequestDownload
    /// index or add up agree, and each IO control is one the ECU could be holding.
    fn check(&self) -> Result<(), InvalidSnapshot> {
        let invalid = |reason| Err(InvalidSnapshot(reason));
        let image_len = self.image.len() as u64;
        if image_len > u64::from(FLASH_SIZE) {
            return invalid("the image is larger than the flash window");
        }
        if let Some(dl) = &self.download {
            let flash_end = u64::from(FLASH_START) + u64::from(FLASH_SIZE);
            if dl.size == 0
                || u64::from(dl.start) < u64::from(FLASH_START)
                || u64::from(dl.start) + u64::from(dl.size) > flash_end
            {
                return invalid("the download lies outside the flash window");
            }
            if dl.received > dl.size || u64::from(dl.received) != image_len {
                return invalid("the bytes received disagree with the download or the image");
            }
            if dl.last_len > dl.received || (dl.last_bsc.is_none() && dl.last_len != 0) {
                return invalid("the last block is longer than the data received");
            }
        }
        match self.flash {
            FlashPhase::Transferring { next_block } => {
                if self.download.is_none() || next_block == 0 || next_block == u32::MAX {
                    return invalid("a running transfer without a download or a valid block");
                }
            }
            FlashPhase::Interrupted { last_block } => {
                if self.download.is_none() || last_block == u32::MAX {
                    return invalid("an interrupted transfer without a download or a valid block");
                }
            }
            FlashPhase::Idle
            | FlashPhase::Erased
            | FlashPhase::TransferComplete
            | FlashPhase::Verified => {}
        }
        if self.session != Session::Extended && !self.io_controls.is_empty() {
            return invalid("IO control outside the extended session");
        }
        for (held, _) in &self.io_controls {
            let Some(item) = self.config.io_controls.iter().find(|i| i.did == held.did) else {
                return invalid("IO control of a DID that is no IO control item");
            };
            let length = item.value.len();
            if held.controlled.len() != length || held.state.len() != length {
                return invalid("IO control of another length than its item");
            }
        }
        for (started, _) in &self.routines {
            let Some(routine) = self
                .config
                .routines
                .iter()
                .find(|r| r.rid == started.rid && r.session == self.session)
            else {
                return invalid("a started routine the session does not have");
            };
            if routine.security_level.is_some() && !self.security_unlocked {
                return invalid("a started secured routine while security is locked");
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------- Responses

/// ISO 14229 NRCs (Annex A.1). Used as expected values in tests, and by [`Fault::NegativeResponse`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum Nrc {
    ServiceNotSupported = 0x11,
    SubFunctionNotSupported = 0x12,
    IncorrectMessageLengthOrInvalidFormat = 0x13,
    ResponseTooLong = 0x14,
    ConditionsNotCorrect = 0x22,
    RequestSequenceError = 0x24,
    RequestOutOfRange = 0x31,
    SecurityAccessDenied = 0x33,
    AuthenticationRequired = 0x34,
    InvalidKey = 0x35,
    ExceededNumberOfAttempts = 0x36,
    RequiredTimeDelayNotExpired = 0x37,
    TransferDataSuspended = 0x71,
    GeneralProgrammingFailure = 0x72,
    WrongBlockSequenceCounter = 0x73,
    ResponsePending = 0x78,
    SubFunctionNotSupportedInActiveSession = 0x7E,
    ServiceNotSupportedInActiveSession = 0x7F,
    EngineIsRunning = 0x83,
}

impl Nrc {
    /// NRCs that a server never sends for a functionally addressed request (clause 7.7.1).
    fn suppressed_on_functional(self) -> bool {
        matches!(
            self,
            Nrc::ServiceNotSupported
                | Nrc::ServiceNotSupportedInActiveSession
                | Nrc::SubFunctionNotSupported
                | Nrc::SubFunctionNotSupportedInActiveSession
                | Nrc::RequestOutOfRange
        )
    }
}

/// Addressing mode of a request (clause 7.7.3 / 7.7.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Addressing {
    Physical,
    Functional,
}

#[derive(Debug, PartialEq, Eq)]
pub enum SimResponse {
    /// Positive response message, response SID included.
    Positive(Vec<u8>),
    /// Negative response to the request with service identifier `sid`.
    Negative { sid: u8, nrc: Nrc },
    /// No response: suppressed by the request, suppressed for functional addressing,
    /// or a simulated timeout.
    NoResponse,
}

impl SimResponse {
    /// The bytes on the wire, or `None` when nothing is sent.
    pub fn to_bytes(&self) -> Option<Vec<u8>> {
        match self {
            SimResponse::Positive(bytes) => Some(bytes.clone()),
            SimResponse::Negative { sid, nrc } => {
                Some(vec![NEGATIVE_RESPONSE_SID, *sid, *nrc as u8])
            }
            SimResponse::NoResponse => None,
        }
    }
}

/// A response and the delay before it is sent, from [`SimEcu::exchange`].
#[derive(Debug, PartialEq, Eq)]
pub struct Exchange {
    pub response: SimResponse,
    /// Milliseconds between the request and the response. Zero when there is no response.
    pub delay_ms: u32,
    /// Response pending messages (`7F SID 78`) sent before the response, each with its delay
    /// from the request in milliseconds, in order ([`Fault::ResponsePending`]).
    pub pending: Vec<(u32, Vec<u8>)>,
    /// Messages sent after the response, each with its delay from the request in milliseconds,
    /// in order ([`Fault::RepeatResponse`]).
    pub after: Vec<(u32, Vec<u8>)>,
    /// Whether the request reached the ECU. It does not while the ECU is off, starting up after
    /// a reset, when a [`Fault::BusError`] loses it, or when `EcuConfig::drop_at_block` loses
    /// the block; the ECU then takes no part in the
    /// transfer, so a segmented request gets no flow control from it.
    pub reached: bool,
}

impl Exchange {
    /// Every message the exchange sends, each with its delay from the request in milliseconds:
    /// the response pending messages, then the response itself (if there is one), then the
    /// messages sent after it.
    pub fn into_sends(self) -> impl Iterator<Item = (u32, Vec<u8>)> {
        let response = self.response.to_bytes().map(|bytes| (self.delay_ms, bytes));
        self.pending.into_iter().chain(response).chain(self.after)
    }

    fn none() -> Self {
        Self {
            response: SimResponse::NoResponse,
            delay_ms: 0,
            pending: Vec::new(),
            after: Vec::new(),
            reached: false,
        }
    }
}

/// Result of a service handler: `Ok(None)` means no message is sent.
type ServiceResult = Result<Option<Vec<u8>>, Nrc>;

impl SimEcu {
    /// An ECU whose timers run on real time ([`SystemClock`]).
    pub fn new(config: EcuConfig) -> Self {
        Self::with_clock(config, SystemClock::default())
    }

    /// An ECU whose timers run on `clock`.
    pub fn with_clock(config: EcuConfig, clock: impl Clock + 'static) -> Self {
        let dtcs = config.dtcs.clone();
        let running_sw_version = config.sw_version.clone();
        Self {
            config,
            session: Session::Default,
            flash: FlashPhase::Idle,
            security_unlocked: false,
            gateway_authenticated: false,
            dtcs,
            running_sw_version,
            pending_sw_version: None,
            seed_counter: 0,
            pending_seed: None,
            failed_attempts: 0,
            security_delay_until: None,
            s3_deadline: None,
            last_response_at: Duration::ZERO,
            startup_until: None,
            clock: Box::new(clock),
            download: None,
            image: Vec::new(),
            io_controls: Vec::new(),
            routines: Vec::new(),
            silent: false,
            armed: Vec::new(),
            armed_for_request: Vec::new(),
            power_cycles: 0,
            session_held: false,
        }
    }

    /// Holds a non-default session that has not timed out: tS3_Server stops until the next
    /// request reaches the ECU, which handles it in that session and restarts the timer as
    /// usual. A test harness uses it so that the time another process takes to start does not
    /// count against the session. A session that has timed out, or the default session, is
    /// left as it is.
    pub fn hold_session(&mut self) {
        self.check_timers();
        self.session_held = self.session != Session::Default;
    }

    /// Simulates reconnection after a power loss or communication loss.
    /// The session, the unlock state, IO control and started routines are lost, but flash progress
    /// is retained. Gateway
    /// authentication is the gateway's state and is kept.
    pub fn reconnect(&mut self) {
        self.silent = false;
        self.startup_until = None;
        self.power_cycle();
    }

    /// The key the simulator expects for `seed` (SecurityAccess, clause 9.4).
    pub fn key_for_seed(&self, seed: u32) -> u32 {
        self.config.key_for_seed(seed)
    }

    /// Ends the security delay timer started by too many false keys at once, as if it had run
    /// out.
    pub fn expire_security_delay(&mut self) {
        self.security_delay_until = None;
        self.failed_attempts = 0;
    }

    /// Whether the security delay timer is running.
    pub fn security_delay_active(&mut self) -> bool {
        self.check_timers();
        self.security_delay_until.is_some()
    }

    /// The IO control items a tester controls now, ordered by DID. Timers that have run out are
    /// applied first.
    pub fn controlled_dids(&mut self) -> Vec<ControlledDid> {
        self.check_timers();
        let mut dids: Vec<ControlledDid> = self
            .io_controls
            .iter()
            .map(|IoControl { held, .. }| ControlledDid {
                did: held.did,
                controlled: held.controlled.clone(),
                state: held
                    .state
                    .iter()
                    .zip(&held.controlled)
                    .map(|(value, mask)| value & mask)
                    .collect(),
            })
            .collect();
        dids.sort_unstable_by_key(|held| held.did);
        dids
    }

    /// The routine identifiers of the configured routines that are active now (started, and
    /// neither stopped, ended by their run time nor forgotten), in ascending order. Timers that
    /// have run out are applied first.
    pub fn active_routines(&mut self) -> Vec<u16> {
        self.check_timers();
        let mut rids: Vec<u16> = self
            .routines
            .iter()
            .filter(|routine| routine.started.active)
            .map(|routine| routine.started.rid)
            .collect();
        rids.sort_unstable();
        rids
    }

    /// Applies the timers that have run out by now: a non-default session whose tS3_Server
    /// expired falls back to the default session, an IO control past its time limit returns to
    /// the ECU, a routine past its run time is no longer active, and an expired security delay
    /// ends.
    /// [`SimEcu::exchange`] does this before it handles a request; a test that reads the state
    /// directly after advancing its clock calls it first.
    pub fn check_timers(&mut self) {
        let now = self.clock.now();
        if !self.session_held && self.s3_deadline.is_some_and(|deadline| now >= deadline) {
            self.s3_deadline = None;
            if self.session != Session::Default {
                self.enter_session(Session::Default);
            }
        }
        self.io_controls
            .retain(|control| control.until.is_none_or(|until| now < until));
        for routine in &mut self.routines {
            if routine.until.is_some_and(|until| now >= until) {
                routine.started.active = false;
                routine.until = None;
            }
        }
        if self.security_delay_until.is_some_and(|until| now >= until) {
            self.expire_security_delay();
        }
    }

    /// Starts the security delay timer for its full length.
    pub(crate) fn start_security_delay(&mut self) {
        let delay = self
            .config
            .security_delay_ms
            .unwrap_or(DEFAULT_SECURITY_DELAY_MS);
        self.security_delay_until = Some(
            self.clock
                .now()
                .saturating_add(Duration::from_millis(delay.into())),
        );
    }

    /// Restarts tS3_Server after a request was handled: it runs from when the response goes out
    /// (`delay_ms` from now), or from now when there is none, and only in a non-default session
    /// (ISO 14229-2 (2021) clause 9.5, Table 6; ADR-239).
    fn restart_s3(&mut self, delay_ms: u32) {
        let sent_at = self
            .clock
            .now()
            .saturating_add(Duration::from_millis(delay_ms.into()));
        // Responses can go out in a different order from their requests; the timer restarts
        // when the last one of them has gone out.
        self.last_response_at = self.last_response_at.max(sent_at);
        let s3 = self.config.s3_server_ms.unwrap_or(DEFAULT_S3_SERVER_MS);
        self.s3_deadline = (self.session != Session::Default).then(|| {
            self.last_response_at
                .saturating_add(Duration::from_millis(s3.into()))
        });
    }

    /// Everything the ECU holds, for [`SimEcu::restore`] in another process (ADR-241). Timers
    /// that have run out are applied first; the running ones are recorded as the time left.
    pub fn snapshot(&mut self) -> EcuSnapshot {
        self.check_timers();
        let now = self.clock.now();
        let left = |at: Duration| at.saturating_sub(now);
        EcuSnapshot {
            config: self.config.clone(),
            session: self.session,
            flash: self.flash,
            security_unlocked: self.security_unlocked,
            gateway_authenticated: self.gateway_authenticated,
            dtcs: self.dtcs.clone(),
            running_sw_version: self.running_sw_version.clone(),
            pending_sw_version: self.pending_sw_version.clone(),
            seed_counter: self.seed_counter,
            pending_seed: self.pending_seed,
            failed_attempts: self.failed_attempts,
            security_delay_left: self.security_delay_until.map(left),
            s3_left: self.s3_deadline.map(left),
            last_response_in: left(self.last_response_at),
            startup_left: self.startup_until.map(left),
            download: self.download,
            image: self.image.clone(),
            io_controls: self
                .io_controls
                .iter()
                .map(|control| (control.held.clone(), control.until.map(left)))
                .collect(),
            routines: self
                .routines
                .iter()
                .map(|routine| (routine.started, routine.until.map(left)))
                .collect(),
            silent: self.silent,
            armed: self.armed.clone(),
            armed_for_request: self.armed_for_request.clone(),
            power_cycles: self.power_cycles,
            session_held: self.session_held,
        }
    }

    /// The ECU `snapshot` recorded, with its timers on `clock`, `elapsed` after the snapshot was
    /// taken: every running timer has `elapsed` less to go, and one that has run out by then
    /// takes effect at once (a session that timed out has ended when this returns).
    ///
    /// A snapshot comes from a file another process wrote, so it is checked first: one whose
    /// download, image or block numbers contradict each other, or exceed the flash window, is
    /// refused rather than left to fail a later request.
    pub fn restore(
        snapshot: EcuSnapshot,
        clock: impl Clock + 'static,
        elapsed: Duration,
    ) -> Result<Self, InvalidSnapshot> {
        snapshot.check()?;
        let now = clock.now();
        let at = |left: Duration| now.saturating_add(left.saturating_sub(elapsed));
        let mut ecu = Self::with_clock(snapshot.config, clock);
        ecu.session = snapshot.session;
        ecu.flash = snapshot.flash;
        ecu.security_unlocked = snapshot.security_unlocked;
        ecu.gateway_authenticated = snapshot.gateway_authenticated;
        ecu.dtcs = snapshot.dtcs;
        ecu.running_sw_version = snapshot.running_sw_version;
        ecu.pending_sw_version = snapshot.pending_sw_version;
        ecu.seed_counter = snapshot.seed_counter;
        ecu.pending_seed = snapshot.pending_seed;
        ecu.failed_attempts = snapshot.failed_attempts;
        ecu.security_delay_until = snapshot.security_delay_left.map(at);
        ecu.s3_deadline = snapshot.s3_left.map(at);
        ecu.last_response_at = at(snapshot.last_response_in);
        ecu.startup_until = snapshot.startup_left.map(at);
        ecu.download = snapshot.download;
        ecu.image = snapshot.image;
        ecu.io_controls = snapshot
            .io_controls
            .into_iter()
            .map(|(held, left)| IoControl {
                held,
                until: left.map(at),
            })
            .collect();
        ecu.routines = snapshot
            .routines
            .into_iter()
            .map(|(started, left)| Routine {
                started,
                until: left.map(at),
            })
            .collect();
        ecu.silent = snapshot.silent;
        ecu.armed = snapshot.armed;
        ecu.armed_for_request = snapshot.armed_for_request;
        ecu.power_cycles = snapshot.power_cycles;
        ecu.session_held = snapshot.session_held;
        ecu.check_timers();
        Ok(ecu)
    }

    /// Data stored by TransferData since the last erase.
    pub fn image(&self) -> &[u8] {
        &self.image
    }

    /// Handles one physically addressed request. `message` starts with the SID.
    pub fn request(&mut self, message: &[u8]) -> SimResponse {
        self.request_with(Addressing::Physical, message)
    }

    /// Handles one request. `message` starts with the SID.
    pub fn request_with(&mut self, addressing: Addressing, message: &[u8]) -> SimResponse {
        self.exchange(addressing, message).response
    }

    /// Handles one request and reports how long after the request the response goes out, for the
    /// VCI side to apply. The delay is `EcuConfig::response_delay_ms` plus any
    /// [`Fault::DelayResponse`] that fires on this request, plus the response pending messages
    /// of a [`Fault::ResponsePending`] that fires on it.
    pub fn exchange(&mut self, addressing: Addressing, message: &[u8]) -> Exchange {
        self.check_timers();
        if self.silent {
            return Exchange::none();
        }
        if self
            .startup_until
            .is_some_and(|until| self.clock.now() < until)
        {
            // Still starting up after an ECUReset: the request is lost.
            return Exchange::none();
        }
        if self.take_armed(|f| matches!(f, Fault::BusError)).is_some() {
            // The request never reaches the ECU.
            return Exchange::none();
        }
        // Only now has the request reached the ECU: the faults waiting for it are armed for it.
        if self.arm_for_request(message) {
            if self.silent {
                // A power loss waiting for this request: it finds the ECU off.
                return Exchange::none();
            }
            if self.take_armed(|f| matches!(f, Fault::BusError)).is_some() {
                // A bus error waiting for this request loses it.
                return Exchange::none();
            }
        }
        let power_cycles = self.power_cycles;
        let delay_before = self.security_delay_until;
        let (mut exchange, sent_after_ms) = self.handle(addressing, message);
        // `drop_at_block` loses its block and silences the ECU inside `handle`, as a power loss
        // armed for the request does before it.
        exchange.reached = !self.silent;
        if self.power_cycles != power_cycles {
            // The ECU applies a reset at once, but on a vehicle it follows the response, so a
            // security delay the reset restarts runs from when the response goes out, and one
            // that runs out before then ends at its own time and is not restarted.
            let reset_at = self
                .clock
                .now()
                .saturating_add(Duration::from_millis(sent_after_ms.into()));
            if delay_before.is_some_and(|until| until <= reset_at) {
                self.security_delay_until = delay_before;
            } else if let Some(until) = &mut self.security_delay_until {
                *until = until.saturating_add(Duration::from_millis(sent_after_ms.into()));
            }
            // Only an ECUReset gets here: the ECU then starts up for `startup_ms`, from the
            // response.
            self.startup_until = self
                .config
                .startup_ms
                .map(|ms| reset_at.saturating_add(Duration::from_millis(ms.into())));
        }
        // Any request that reaches the ECU restarts tS3_Server, supported or not, and ends a
        // hold.
        self.session_held = false;
        self.restart_s3(sent_after_ms);
        exchange
    }

    /// [`SimEcu::exchange`] for a request that has reached the ECU. Also returns when the
    /// response finished going out, in ms from now: tS3_Server restarts then, even for a
    /// response lost on the way ([`Fault::DropResponse`]), and at once when none is sent.
    fn handle(&mut self, addressing: Addressing, message: &[u8]) -> (Exchange, u32) {
        let mut delay_ms = self.config.response_delay_ms;
        while let Some(Fault::DelayResponse { ms }) =
            self.take_armed(|f| matches!(f, Fault::DelayResponse { .. }))
        {
            delay_ms = delay_ms.saturating_add(ms);
        }
        let refused = match message.first() {
            Some(&sid) => self
                .take_armed(|f| matches!(f, Fault::NegativeResponse { .. }))
                .and_then(|fault| match fault {
                    Fault::NegativeResponse { nrc } => Some(SimResponse::Negative { sid, nrc }),
                    _ => None,
                }),
            None => None,
        };
        // After a response pending message the ECU owes its final response, whatever the
        // suppress bit says (clause 7.7.3.2): a request with the bit that a pending fault fires
        // on is handled as if the client had not set it, so its positive response is sent last.
        let owed = services::has_sub_function(message)
            && message[1] & SUPPRESS_POS_RSP != 0
            && self
                .armed
                .iter()
                .find(|f| matches!(f, Fault::ResponsePending { .. }))
                .is_some_and(|f| matches!(f, Fault::ResponsePending { count, .. } if *count > 0));
        let response = match refused {
            Some(response) => response,
            None if owed => {
                let mut owing = message.to_vec();
                owing[1] &= !SUPPRESS_POS_RSP;
                self.respond(addressing, &owing)
            }
            None => self.respond(addressing, message),
        };
        let response = match response {
            SimResponse::Positive(mut bytes) => {
                if let Some(Fault::TruncateResponse { len }) =
                    self.take_armed(|f| matches!(f, Fault::TruncateResponse { .. }))
                {
                    bytes.truncate(len.max(1));
                }
                SimResponse::Positive(bytes)
            }
            other => other,
        };
        let dropped = self
            .take_armed(|f| matches!(f, Fault::DropResponse))
            .is_some();
        if response == SimResponse::NoResponse {
            return (Exchange::none(), 0);
        }
        // Response pending messages (NRC 78, Annex A.1) go out from the original delay on,
        // and the response follows the last of them.
        let mut pending = Vec::new();
        if let Some(Fault::ResponsePending { count, interval_ms }) =
            self.take_armed(|f| matches!(f, Fault::ResponsePending { .. }))
        {
            let sid = message[0];
            for i in 0..count.min(MAX_RESPONSE_PENDING) {
                let at = delay_ms.saturating_add(interval_ms.saturating_mul(i));
                pending.push((
                    at,
                    vec![NEGATIVE_RESPONSE_SID, sid, Nrc::ResponsePending as u8],
                ));
            }
            delay_ms = delay_ms
                .saturating_add(interval_ms.saturating_mul(count.min(MAX_RESPONSE_PENDING)));
        }
        if dropped {
            // The request was handled; only its response is lost.
            let exchange = Exchange {
                pending,
                ..Exchange::none()
            };
            return (exchange, delay_ms);
        }
        // The response goes out again `interval_ms` after the first time; the ECU's timers run
        // from the first.
        let mut after = Vec::new();
        if let Some(Fault::RepeatResponse { interval_ms }) =
            self.take_armed(|f| matches!(f, Fault::RepeatResponse { .. }))
            && let Some(bytes) = response.to_bytes()
        {
            after.push((delay_ms.saturating_add(interval_ms), bytes));
        }
        let exchange = Exchange {
            response,
            delay_ms,
            pending,
            after,
            reached: true,
        };
        (exchange, delay_ms)
    }

    /// Arms a fault (13.4). [`Fault::PowerLoss`] takes effect at once; the others fire on a later
    /// request, once each, as described on each variant.
    pub fn inject(&mut self, fault: Fault) {
        match fault {
            Fault::PowerLoss => {
                self.power_cycle();
                self.silent = true;
            }
            _ => self.armed.push(fault),
        }
    }

    /// Arms `fault` (as [`SimEcu::inject`] does) once a request of service `sid` reaches the ECU:
    /// [`SimEcu::inject_for_request`] with the one-byte prefix `[sid]`.
    pub fn inject_for_service(&mut self, sid: u8, fault: Fault) {
        self.inject_for_request(&[sid], fault);
    }

    /// Arms `fault` (as [`SimEcu::inject`] does) once a request that starts with `prefix` (its
    /// service identifier and the bytes after it, such as `22 F1 86` for a read of DID F186)
    /// reaches the ECU, so that it fires on that request: other requests pass it by. A request
    /// lost on the way (the ECU off or still starting up after an ECUReset, or a
    /// [`Fault::BusError`] armed by [`SimEcu::inject`]) does not count, and the fault keeps
    /// waiting. Faults that wait for the same request are armed together, in injection order
    /// and ahead of the faults [`SimEcu::inject`] armed; from then on they are armed faults like
    /// those, so one that does not fire on that request waits for the next request of any
    /// kind. [`Fault::PowerLoss`] then takes effect at once, so that request gets no answer. An
    /// empty prefix matches the next request that reaches the ECU.
    pub fn inject_for_request(&mut self, prefix: &[u8], fault: Fault) {
        self.inject_for_nth_request(prefix, NonZeroU32::MIN, fault);
    }

    /// Arms `fault` for the `n`-th request that starts with `prefix` and reaches the ECU, counted
    /// from now: the fault counts the matching requests that reach the ECU on its own, so an
    /// earlier match is answered as it would be without this fault (it may still get another armed
    /// fault), and the `n`-th gets the fault as in [`SimEcu::inject_for_request`] (which is
    /// `n` = 1), after which the fault is spent. Requests that do not match, and requests lost on
    /// the way (including to a bus error or power loss armed for that very request), do not
    /// count. The count is part of the snapshot.
    pub fn inject_for_nth_request(&mut self, prefix: &[u8], n: NonZeroU32, fault: Fault) {
        self.armed_for_request.push(RequestFault {
            prefix: prefix.to_vec(),
            fault,
            matches_left: n,
        });
    }

    /// Faults waiting for a request ([`SimEcu::inject_for_request`]), with the prefix each waits
    /// for and how many matching requests are left before it fires.
    pub fn faults_for_request(&self) -> &[RequestFault] {
        &self.armed_for_request
    }

    /// Arms the faults whose turn `message` is, ahead of the others, for the request at hand, and
    /// counts `message` for the faults that wait for a later match, unless a fault that fires on
    /// it loses it (a bus error or a power loss), since a lost request does not reach the ECU.
    /// Whether any was armed.
    fn arm_for_request(&mut self, message: &[u8]) -> bool {
        let lost = self.armed_for_request.iter().any(|waiting| {
            waiting.matches_left == NonZeroU32::MIN
                && message.starts_with(&waiting.prefix)
                && matches!(waiting.fault, Fault::BusError | Fault::PowerLoss)
        });
        let mut now = Vec::new();
        self.armed_for_request.retain_mut(|waiting| {
            if !message.starts_with(&waiting.prefix) {
                return true;
            }
            match NonZeroU32::new(waiting.matches_left.get() - 1) {
                Some(left) => {
                    if !lost {
                        waiting.matches_left = left;
                    }
                    true
                }
                None => {
                    now.push(waiting.fault);
                    false
                }
            }
        });
        let armed = !now.is_empty();
        let mut position = 0;
        for fault in now {
            if fault == Fault::PowerLoss {
                self.inject(fault);
            } else {
                self.armed.insert(position, fault);
                position += 1;
            }
        }
        armed
    }

    /// Number of power cycles (power loss, ECU reset, [`SimEcu::reconnect`]) so far. A response
    /// the VCI side is still delaying when this changes was never sent.
    pub fn power_cycles(&self) -> u64 {
        self.power_cycles
    }

    /// Faults armed by [`SimEcu::inject`] that have not fired yet.
    pub fn armed_faults(&self) -> &[Fault] {
        &self.armed
    }

    /// Removes and returns the first armed fault matching `pred`.
    fn take_armed(&mut self, pred: impl Fn(&Fault) -> bool) -> Option<Fault> {
        let i = self.armed.iter().position(pred)?;
        Some(self.armed.remove(i))
    }

    fn respond(&mut self, addressing: Addressing, message: &[u8]) -> SimResponse {
        let Some(&sid) = message.first() else {
            return SimResponse::NoResponse;
        };
        match self.dispatch(sid, message) {
            Ok(Some(bytes)) => SimResponse::Positive(bytes),
            Ok(None) => SimResponse::NoResponse,
            Err(nrc) if addressing == Addressing::Functional && nrc.suppressed_on_functional() => {
                SimResponse::NoResponse
            }
            Err(nrc) => SimResponse::Negative { sid, nrc },
        }
    }

    /// Session, security, IO control and transfer state after a power cycle or ECU reset.
    /// The false-attempt counter starts again at zero (Annex I, transition 1); an active
    /// security delay starts again for its full length, as on power-up. A verified download
    /// becomes the running software.
    fn power_cycle(&mut self) {
        // A delay that ran out before the power cycle stays over, whether or not a request
        // arrived in the meantime to notice it.
        self.check_timers();
        self.power_cycles += 1;
        self.enter_session(Session::Default);
        self.s3_deadline = None;
        self.session_held = false;
        // Responses still being delayed are never sent (the VCI side discards them).
        self.last_response_at = self.clock.now();
        self.failed_attempts = 0;
        if self.security_delay_until.is_some() {
            self.start_security_delay();
        }
        if let Some(version) = self.pending_sw_version.take() {
            self.running_sw_version = version;
        }
    }

    /// What every start of a session does, a restart of the active one included (clause 9.2.1):
    /// security is relocked, which ends the IO controls that needed it and forgets the started
    /// routines that did; a started routine that needed none stays only when the session is the
    /// one it exists in and is not the default one; the other IO controls
    /// go on only in the extended session, the one that has the service; and a running download
    /// stops when the new session does not support it, or when it was opened behind the
    /// security access the relock takes away.
    fn enter_session(&mut self, target: Session) {
        self.security_unlocked = false;
        self.pending_seed = None;
        let routines = &self.config.routines;
        self.routines.retain(|Routine { started, .. }| {
            target != Session::Default
                && routines.iter().any(|r| {
                    r.rid == started.rid && r.session == target && r.security_level.is_none()
                })
        });
        if target == Session::Extended {
            self.io_controls.retain(|control| !control.held.secured);
        } else {
            self.io_controls.clear();
        }
        let secured = self.download.is_some_and(|dl| dl.secured);
        if target != Session::Programming || secured {
            self.interrupt_transfer();
        }
        self.session = target;
    }

    /// The current state of an IO control item: the ECU's own, with the parameters a tester
    /// controls replaced by what it holds them at.
    fn io_state(&self, item: &IoControlConfig) -> Vec<u8> {
        let mut state = item.value.clone();
        if let Some(control) = self.io_controls.iter().find(|c| c.held.did == item.did) {
            let held = control.held.controlled.iter().zip(&control.held.state);
            for (byte, (&mask, &value)) in state.iter_mut().zip(held) {
                *byte = (*byte & !mask) | (value & mask);
            }
        }
        state
    }

    /// A running transfer stops; the data received so far is kept so the transfer can resume.
    fn interrupt_transfer(&mut self) {
        if let FlashPhase::Transferring { next_block } = self.flash {
            self.flash = FlashPhase::Interrupted {
                last_block: next_block.saturating_sub(1),
            };
        }
    }
}

// ---------------------------------------------------------------- Fault injection

/// A fault waiting for a request ([`SimEcu::inject_for_request`],
/// [`SimEcu::inject_for_nth_request`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestFault {
    /// The bytes the request starts with.
    pub prefix: Vec<u8>,
    /// The fault armed when the request comes.
    pub fault: Fault,
    /// Requests that start with `prefix` still to come, the one that fires the fault included:
    /// 1 means the next one.
    pub matches_left: NonZeroU32,
}

/// Events injected during tests with [`SimEcu::inject`]. Corresponds to 13.4 "injecting delays,
/// disconnects, crashes, and write failures". Serialized in snake case (`"power_loss"`,
/// `{"delay_response": {"ms": 500}}`), the form `sim-vci`'s control commands take.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Fault {
    /// The response to the next request goes out `ms` later than configured.
    DelayResponse { ms: u32 },
    /// The next request is handled (its state changes apply) but its response is lost.
    DropResponse,
    /// The ECU loses power now: session, security and a running transfer are lost as in a power
    /// cycle, and the ECU answers nothing until [`SimEcu::reconnect`].
    PowerLoss,
    /// The next request is lost on the bus: the ECU neither handles nor answers it.
    BusError,
    /// Writing TransferData block `block` (counted from 1 over the whole download, as
    /// `EcuConfig::drop_at_block`) fails: the ECU answers NRC 72 and stores nothing, so the
    /// client may send the block again. Fires when that block arrives.
    CorruptBlock { block: u32 },
    /// The next request the ECU answers gets `count` response pending messages (NRC 78) before
    /// its response: the first when the response was due, the others `interval_ms` apart, and
    /// the response `interval_ms` after the last. A request with the suppress bit gets its
    /// positive response after the last message, since a final response is owed after one
    /// (clause 7.7.3.2); a request without a response (not for this ECU to answer) leaves the
    /// fault armed. `count` is capped at
    /// [`MAX_RESPONSE_PENDING`]; zero uses the fault up without sending any.
    ResponsePending { count: u32, interval_ms: u32 },
    /// The next request that reaches the ECU is refused with this NRC and has no effect: the
    /// ECU does not dispatch it, so no state changes. The refusal is sent whatever the
    /// addressing and the request's suppress bit.
    NegativeResponse { nrc: Nrc },
    /// The next positive response the ECU sends is cut to its first `len` bytes, as a response
    /// that does not answer its request (ADR-359): the request is handled as usual. A request
    /// with no positive response leaves the fault armed; a `len` at or above the response's
    /// length uses the fault up without cutting anything. A `len` of 0 leaves a message no
    /// transport carries, so the response is cut to its service identifier instead. With
    /// [`Fault::DropResponse`] armed too, both fire on the response: it is cut, then lost.
    TruncateResponse { len: usize },
    /// The next final response the ECU sends goes out twice, the second copy `interval_ms` after
    /// the first, as a second ECU answering the same request on the same identifier would. A
    /// request with no response leaves the fault armed; with [`Fault::DropResponse`] armed too,
    /// both copies are lost and the fault stays armed.
    RepeatResponse { interval_ms: u32 },
}
