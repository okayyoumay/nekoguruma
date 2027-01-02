//! The VCI profile (design 9.3, ADR-614): how to handle one kind of VCI, declared as a TOML file
//! that an administrator installs at a fixed location outside this software.
//!
//! These types are the format. A key the types do not know is refused, so a misspelt key is an
//! error rather than a setting that silently does nothing. [`VciProfile::from_toml_str`] reads a
//! profile and checks what the types alone cannot: the format version and the allowed values of
//! the ABI overrides and the channel count. The format is described in `docs/ngr-vci-profile.md`.

use serde::Deserialize;

/// The format version this crate reads.
pub const SCHEMA_VERSION: u32 = 1;

/// A whole VCI profile.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VciProfile {
    /// The format version; only [`SCHEMA_VERSION`] is read.
    pub schema_version: u32,
    /// Which VCI the profile applies to, matched against what discovery finds.
    #[serde(rename = "match")]
    pub matches: Match,
    /// The API the VCI's library implements.
    pub standard: Standard,
    /// Overrides of the ABI inferred from the library (design 7.1.2).
    #[serde(default)]
    pub abi: Abi,
    #[serde(default)]
    pub capabilities: Capabilities,
    /// How ComParams map onto the J2534 connect flags and `PassThruIoctl` parameters (8.5).
    #[serde(default)]
    pub comparam_mapping: Vec<ComparamMapping>,
    #[serde(default)]
    pub quirks: Quirks,
    #[serde(default)]
    pub constraints: Constraints,
    #[serde(default)]
    pub operations: Operations,
}

/// Which VCI a profile applies to. Every field given must match.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Match {
    pub vendor: Option<String>,
    /// A regular expression over the device name.
    pub name_pattern: Option<String>,
    pub library_file_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Standard {
    pub kind: StandardKind,
    /// The version of the standard, such as `"04.04"`.
    pub version: Option<String>,
}

/// The API a VCI's library implements. The names are the agent's `--api` values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StandardKind {
    J2534,
    Dpdu,
}

/// ABI overrides. A field left out keeps the inferred value.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Abi {
    /// The width of C's `long` in bytes: 4 or 8.
    pub long_size: Option<u8>,
    pub calling_convention: Option<CallingConvention>,
    /// The alignment of the library's structures in bytes: 1, 2, 4 or 8.
    pub struct_alignment: Option<u8>,
    pub symbol_decoration: Option<SymbolDecoration>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallingConvention {
    C,
    Stdcall,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolDecoration {
    None,
    /// The 32-bit Windows `_Name@N` form.
    StdcallSuffix,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Capabilities {
    pub protocols: Vec<String>,
    pub baud_rates: Vec<u32>,
    /// At least 1 when given.
    pub max_channels: Option<u32>,
    /// Whether several devices can be open at once (8.8.1).
    pub concurrent_open: bool,
    /// Whether the VCI's own buttons can be read (10.4).
    pub button_events: bool,
    /// Whether the battery voltage can be read for the precondition checks (8.9.1).
    pub reads_battery_voltage: bool,
}

impl Default for Capabilities {
    fn default() -> Self {
        Self {
            protocols: Vec::new(),
            baud_rates: Vec::new(),
            max_channels: None,
            concurrent_open: false,
            button_events: false,
            reads_battery_voltage: true,
        }
    }
}

/// One ComParam's mapping. Each target names the fields it needs, so a mapping cannot leave out
/// the flag bit or the IOCTL it maps to.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "target", rename_all = "snake_case", deny_unknown_fields)]
pub enum ComparamMapping {
    /// A bit of the `PassThruConnect` flags.
    ConnectFlag { comparam: String, flag_bit: u8 },
    /// A `PassThruIoctl` parameter, the ComParam's value multiplied by `scale`.
    Ioctl {
        comparam: String,
        ioctl_id: u32,
        parameter_id: u32,
        #[serde(default = "one")]
        scale: f64,
    },
    /// The ComParam is not passed to the library.
    Ignore { comparam: String },
}

fn one() -> f64 {
    1.0
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Quirks {
    /// The calls needed after the device is opened, in order.
    pub init_sequence: Vec<String>,
    pub post_call_delays: Vec<PostCallDelay>,
    pub unsupported_apis: Vec<UnsupportedApi>,
    /// Error codes after which the device is opened again.
    pub reopen_after_error: Vec<u32>,
}

/// A wait the library needs after a call.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PostCallDelay {
    pub api: String,
    pub delay_millis: u32,
}

/// A call the library does not provide, and what takes its place.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnsupportedApi {
    pub api: String,
    /// Without one the feature is turned off.
    pub fallback: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Constraints {
    /// Which threads may call the library (3.4).
    pub thread_affinity: ThreadAffinity,
    /// A rough upper bound of the monitoring period; measured values win (10.3).
    pub min_monitor_period_millis: Option<u32>,
    /// The default look-back window of a capture (4.6).
    pub ring_buffer_default_seconds: u32,
}

impl Default for Constraints {
    fn default() -> Self {
        Self {
            thread_affinity: ThreadAffinity::DeviceThread,
            min_monitor_period_millis: None,
            ring_buffer_default_seconds: 60,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadAffinity {
    /// Each device's calls stay on its own thread.
    DeviceThread,
    /// Every call goes through one thread.
    SingleThread,
    /// Any thread may call.
    Free,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Operations {
    /// Whether the library works when the agent runs as a service (design 6.2).
    pub machine_mode_supported: bool,
    /// Who checks signatures of what is written (11.3).
    pub signature_verifier: SignatureVerifier,
    pub firmware_update: FirmwareUpdate,
}

impl Default for Operations {
    fn default() -> Self {
        Self {
            machine_mode_supported: true,
            signature_verifier: SignatureVerifier::EcuOnly,
            firmware_update: FirmwareUpdate::VendorToolOnly,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignatureVerifier {
    Library,
    Adapter,
    EcuOnly,
}

/// How the VCI's own firmware is updated (8.9.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FirmwareUpdate {
    /// Only with the vendor's own tool; this software only checks the version.
    VendorToolOnly,
}

/// Why a profile was refused.
#[derive(Debug, thiserror::Error)]
pub enum ProfileError {
    #[error("the VCI profile is not valid TOML for this format")]
    Parse(#[source] toml::de::Error),
    #[error("the VCI profile's schema_version is {found}; this build reads {SCHEMA_VERSION}")]
    SchemaVersion { found: u32 },
    #[error("the VCI profile's {field} is {value}; allowed: {allowed}")]
    Value {
        field: &'static str,
        value: u64,
        allowed: &'static str,
    },
}

impl VciProfile {
    /// Reads a profile from its TOML text and checks it.
    pub fn from_toml_str(text: &str) -> Result<Self, ProfileError> {
        let profile: Self = toml::from_str(text).map_err(ProfileError::Parse)?;
        profile.check()?;
        Ok(profile)
    }

    fn check(&self) -> Result<(), ProfileError> {
        if self.schema_version != SCHEMA_VERSION {
            return Err(ProfileError::SchemaVersion {
                found: self.schema_version,
            });
        }
        if let Some(size) = self.abi.long_size
            && !matches!(size, 4 | 8)
        {
            return Err(ProfileError::Value {
                field: "abi.long_size",
                value: u64::from(size),
                allowed: "4 or 8",
            });
        }
        if let Some(alignment) = self.abi.struct_alignment
            && !matches!(alignment, 1 | 2 | 4 | 8)
        {
            return Err(ProfileError::Value {
                field: "abi.struct_alignment",
                value: u64::from(alignment),
                allowed: "1, 2, 4 or 8",
            });
        }
        if self.capabilities.max_channels == Some(0) {
            return Err(ProfileError::Value {
                field: "capabilities.max_channels",
                value: 0,
                allowed: "1 or more",
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
