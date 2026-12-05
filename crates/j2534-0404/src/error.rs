use std::{fmt, os::raw::c_char};

use j2534_0404_sys::bindings::{self, STATUS_NOERROR};
use j2534_0404_sys::libloading;

/// Status value returned by native J2534 calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StatusCode(pub u32);

impl StatusCode {
    /// Success status code.
    pub const NO_ERROR: Self = Self(STATUS_NOERROR);

    /// Returns the raw numeric status value.
    pub fn as_u32(self) -> u32 {
        self.0
    }

    /// Returns `true` if this code is `STATUS_NOERROR`.
    pub fn is_no_error(self) -> bool {
        self.0 == STATUS_NOERROR
    }

    /// Returns `true` if this code indicates an empty receive buffer.
    pub fn is_buffer_empty(self) -> bool {
        self.0 == bindings::ERR_BUFFER_EMPTY
    }
}

impl fmt::Display for StatusCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self.0 {
            STATUS_NOERROR => "STATUS_NOERROR",
            bindings::ERR_NOT_SUPPORTED => "ERR_NOT_SUPPORTED",
            bindings::ERR_INVALID_CHANNEL_ID => "ERR_INVALID_CHANNEL_ID",
            bindings::ERR_INVALID_PROTOCOL_ID => "ERR_INVALID_PROTOCOL_ID",
            bindings::ERR_NULL_PARAMETER => "ERR_NULL_PARAMETER",
            bindings::ERR_INVALID_IOCTL_VALUE => "ERR_INVALID_IOCTL_VALUE",
            bindings::ERR_INVALID_FLAGS => "ERR_INVALID_FLAGS",
            bindings::ERR_FAILED => "ERR_FAILED",
            bindings::ERR_DEVICE_NOT_CONNECTED => "ERR_DEVICE_NOT_CONNECTED",
            bindings::ERR_TIMEOUT => "ERR_TIMEOUT",
            bindings::ERR_INVALID_MSG => "ERR_INVALID_MSG",
            bindings::ERR_INVALID_TIME_INTERVAL => "ERR_INVALID_TIME_INTERVAL",
            bindings::ERR_EXCEEDED_LIMIT => "ERR_EXCEEDED_LIMIT",
            bindings::ERR_DEVICE_IN_USE => "ERR_DEVICE_IN_USE",
            bindings::ERR_INVALID_IOCTL_ID => "ERR_INVALID_IOCTL_ID",
            bindings::ERR_INVALID_MSG_ID => "ERR_INVALID_MSG_ID",
            bindings::ERR_BUFFER_EMPTY => "ERR_BUFFER_EMPTY",
            bindings::ERR_BUFFER_FULL => "ERR_BUFFER_FULL",
            bindings::ERR_BUFFER_OVERFLOW => "ERR_BUFFER_OVERFLOW",
            bindings::ERR_PIN_INVALID => "ERR_PIN_INVALID",
            bindings::ERR_CHANNEL_IN_USE => "ERR_CHANNEL_IN_USE",
            bindings::ERR_MSG_PROTOCOL_ID => "ERR_MSG_PROTOCOL_ID",
            bindings::ERR_INVALID_FILTER_ID => "ERR_INVALID_FILTER_ID",
            bindings::ERR_NO_FLOW_CONTROL => "ERR_NO_FLOW_CONTROL",
            bindings::ERR_NOT_UNIQUE => "ERR_NOT_UNIQUE",
            bindings::ERR_INVALID_BAUDRATE => "ERR_INVALID_BAUDRATE",
            bindings::ERR_INVALID_DEVICE_ID => "ERR_INVALID_DEVICE_ID",
            bindings::ERR_PIN_IN_USE => "ERR_PIN_IN_USE",
            bindings::ERR_VOLTAGE_IN_USE => "ERR_VOLTAGE_IN_USE",
            bindings::ERR_ADDRESS_NOT_CLAIMED => "ERR_ADDRESS_NOT_CLAIMED",
            bindings::ERR_NO_CONNECTION_ESTABLISHED => "ERR_NO_CONNECTION_ESTABLISHED",
            bindings::ERR_RESOURCE_IN_USE => "ERR_RESOURCE_IN_USE",
            bindings::ERR_INVALID_IOCTL_PARAM_ID => "ERR_INVALID_IOCTL_PARAM_ID",
            _ => "UNKNOWN_STATUS",
        };
        write!(f, "{name} ({:#010x})", self.0)
    }
}

/// Error type for high-level API operations.
#[derive(Debug)]
pub enum Error {
    /// The vendor shared library failed to load.
    LibraryLoad(libloading::Error),
    /// Native API returned a failing status code.
    ///
    /// `description` is the text from `PassThruGetLastError`, fetched
    /// automatically when the failing call is made through
    /// `J2534Api0404::check`. It is `None` when the failing call was
    /// `PassThruGetLastError` itself (to avoid recursing), or when fetching
    /// the description failed or returned an empty string.
    ApiStatus {
        code: StatusCode,
        description: Option<String>,
    },
    /// A caller-provided list or buffer has more elements than the C API's 32-bit count holds.
    CountTooLarge {
        name: &'static str,
        len: usize,
        source: std::num::TryFromIntError,
    },
    /// Caller-provided message data exceeded PASSTHRU_MSG capacity.
    MessageTooLarge { len: usize, max: usize },
    /// Caller supplied an invalid argument.
    InvalidArgument {
        name: &'static str,
        reason: &'static str,
    },
    /// C API returned invalid UTF-8 or malformed text; the source is the UTF-8 error.
    InvalidVersionString(std::str::Utf8Error),
    /// A text buffer the C API filled holds no NUL terminator within its length.
    UnterminatedText { len: usize },
    /// Operation is unavailable for this binding mode.
    OperationNotAvailable { operation: &'static str },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LibraryLoad(err) => write!(f, "failed to load J2534 library: {err}"),
            Self::ApiStatus {
                code,
                description: Some(desc),
            } => {
                write!(f, "J2534 call failed: {code} ({desc})")
            }
            Self::ApiStatus {
                code,
                description: None,
            } => write!(f, "J2534 call failed: {code}"),
            Self::CountTooLarge { name, len, .. } => {
                write!(
                    f,
                    "{name} has {len} elements, more than a 32-bit count holds"
                )
            }
            Self::MessageTooLarge { len, max } => {
                write!(
                    f,
                    "message payload size {len} exceeds PASSTHRU_MSG capacity {max}"
                )
            }
            Self::InvalidArgument { name, reason } => {
                write!(f, "invalid argument {name}: {reason}")
            }
            Self::InvalidVersionString(_) => write!(f, "invalid version string returned by API"),
            Self::UnterminatedText { len } => {
                write!(f, "text returned by API has no NUL within {len} bytes")
            }
            Self::OperationNotAvailable { operation } => {
                write!(f, "operation requires open handle: {operation}")
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidVersionString(error) => Some(error),
            Self::CountTooLarge { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Firmware/DLL/API version triplet reported by the device API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionInfo {
    pub firmware: String,
    pub dll: String,
    pub api: String,
}

/// Checks a raw status code, without fetching `PassThruGetLastError` text.
///
/// Used directly by `last_error_text()` itself (to avoid recursing into
/// `PassThruGetLastError` on its own failure); other call sites should go
/// through `J2534Api0404::check`, which fetches the description too.
pub(crate) fn check(status: ::std::os::raw::c_long) -> Result<(), Error> {
    // A status code is the low 32 bits of the returned `long`: a vendor code at or above
    // 0x8000_0000 arrives negative where `long` is 32 bits, and a library built with a 32-bit
    // return type leaves the upper half of a 64-bit return register undefined.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "the status code is the low 32 bits of the long; truncation fires only where long \
                  is 64 bits"
    )]
    let code = status as u32;
    if code == STATUS_NOERROR {
        Ok(())
    } else {
        Err(Error::ApiStatus {
            code: StatusCode(code),
            description: None,
        })
    }
}

/// Converts an element count handed to the C API into its 32-bit count field.
///
/// `name` is the argument whose length is converted.
pub(crate) fn count_u32(len: usize, name: &'static str) -> Result<u32, Error> {
    u32::try_from(len).map_err(|source| Error::CountTooLarge { name, len, source })
}

/// Converts a text buffer the C API filled into a `String`.
///
/// The text ends at the first NUL; a buffer without one is an error, since the
/// API only requires the caller to supply the space, not the library to
/// terminate the text.
pub(crate) fn c_buf_to_string(buffer: &[c_char]) -> Result<String, Error> {
    let end = buffer
        .iter()
        .position(|&c| c == 0)
        .ok_or(Error::UnterminatedText { len: buffer.len() })?;
    let bytes: Vec<u8> = buffer[..end].iter().map(|&c| c.to_ne_bytes()[0]).collect();
    String::from_utf8(bytes).map_err(|e| Error::InvalidVersionString(e.utf8_error()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn count_u32_accepts_u32_max_and_rejects_more() {
        assert_eq!(count_u32(0, "x").unwrap(), 0);
        assert_eq!(count_u32(u32::MAX as usize, "x").unwrap(), u32::MAX);
        if let Ok(too_big) = usize::try_from(u64::from(u32::MAX) + 1) {
            let err = count_u32(too_big, "configs").unwrap_err();
            assert!(matches!(
                err,
                Error::CountTooLarge {
                    name: "configs",
                    ..
                }
            ));
            assert!(std::error::Error::source(&err).is_some());
        }
    }

    #[test]
    fn check_reads_the_status_code_from_the_low_32_bits() {
        check(0).unwrap();
        let err = check(::std::os::raw::c_long::from(7_i8)).unwrap_err();
        assert!(matches!(err, Error::ApiStatus { code, .. } if code.as_u32() == 7));
        // A vendor code with the top bit set arrives negative where `long` is 32 bits.
        let err = check(-1).unwrap_err();
        assert!(matches!(err, Error::ApiStatus { code, .. } if code.as_u32() == u32::MAX));
        // Where `long` is 64 bits, undefined upper bits do not turn success into a failure.
        #[cfg(all(unix, target_pointer_width = "64"))]
        check(1 << 32).unwrap();
    }

    #[test]
    fn api_status_display_includes_description_when_present() {
        let err = Error::ApiStatus {
            code: StatusCode(bindings::ERR_FAILED),
            description: Some("device unplugged".to_string()),
        };
        assert_eq!(
            err.to_string(),
            "J2534 call failed: ERR_FAILED (0x00000007) (device unplugged)"
        );
    }

    #[test]
    fn api_status_display_omits_parens_when_description_absent() {
        let err = Error::ApiStatus {
            code: StatusCode(bindings::ERR_FAILED),
            description: None,
        };
        assert_eq!(
            err.to_string(),
            "J2534 call failed: ERR_FAILED (0x00000007)"
        );
    }

    #[test]
    fn a_version_string_that_is_not_utf8_keeps_the_utf8_error() {
        let buffer: [c_char; 3] = [c_char::from_ne_bytes([0xC3]), 0, 0];
        let err = c_buf_to_string(&buffer).unwrap_err();
        assert!(matches!(err, Error::InvalidVersionString(_)), "{err:?}");
        assert!(std::error::Error::source(&err).is_some());
        assert_eq!(err.to_string(), "invalid version string returned by API");
    }

    #[test]
    fn a_text_buffer_without_a_nul_is_an_error() {
        let buffer: [c_char; 80] = [c_char::from_ne_bytes(*b"A"); 80];
        let err = c_buf_to_string(&buffer).unwrap_err();
        assert!(
            matches!(err, Error::UnterminatedText { len: 80 }),
            "{err:?}"
        );
    }

    #[test]
    fn a_text_buffer_ends_at_the_first_nul() {
        let mut buffer: [c_char; 80] = [c_char::from_ne_bytes(*b"A"); 80];
        buffer[3] = 0;
        assert_eq!(c_buf_to_string(&buffer).unwrap(), "AAA");
    }
}
