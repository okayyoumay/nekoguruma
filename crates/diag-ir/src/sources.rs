//! Where the `EcuService` sources a program reads lie in a variant's declarations (ADR-245,
//! ADR-345): the table the agent reads identity values and preconditions through, built from the
//! job's document. The agent builds it before it runs a job and the server before it marks a
//! document for the offline kit (design 5.7.2), so both refuse the same declarations.

use serde::{Deserialize, Serialize};

use crate::declaration::{ByteOrder, DataKind, EcuVariant, Field, LengthKind, Placement, Shape};
use crate::encode::encode_request;
use crate::{Program, Source};

/// How a response field is turned into a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Encoding {
    /// An unsigned big-endian integer of 1 to 8 bytes that fits an `i64`.
    UnsignedBigEndian,
    /// Printable ASCII (0x20 to 0x7E), at least one non-space character. Spaces around the text
    /// are kept as they are (no trimming); any other byte, padding such as 0x00 included, makes
    /// the field undecodable.
    Ascii,
}

/// Where one `EcuService` field is and how to read it.
///
/// Until the declaration part has a decoder, only one form is accepted: a ReadDataByIdentifier
/// (0x22) request for a single data identifier, `[0x22, hi, lo]`, with `offset` 2. Other
/// services do not echo their request in a form this table can check, and a request for
/// several identifiers lets the ECU leave some out. The response must be exactly the positive
/// SID, the echoed identifier and the field: the echo must equal the request's, and nothing
/// may follow the field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceField {
    /// `Source::EcuService::service_id` (starts at 1).
    pub service_id: u32,
    /// `Source::EcuService::field_id` (starts at 1).
    pub field_id: u32,
    /// The whole request, SID first (as `host::service_request_bytes` builds it): `[0x22, hi,
    /// lo]`.
    pub request: Vec<u8>,
    /// Bytes between the response SID and the field: the echoed data identifier, so 2.
    pub offset: usize,
    /// Length of the field in bytes.
    pub length: usize,
    pub encoding: Encoding,
}

/// Why a table was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TableError {
    #[error("service {service_id} field {field_id} is declared twice")]
    Duplicate { service_id: u32, field_id: u32 },
    #[error(
        "service {service_id} field {field_id}: only a single-identifier ReadDataByIdentifier \
         request ([0x22, hi, lo], offset 2) is supported"
    )]
    Unsupported { service_id: u32, field_id: u32 },
    #[error(
        "service {service_id} field {field_id}: ids start at 1, and a field is 1 byte or longer \
         (at most 8 for an integer)"
    )]
    BadField { service_id: u32, field_id: u32 },
    /// The job's document does not declare the source in the table's shape
    /// ([`ServiceSources::from_variant`]).
    #[error(
        "service {service_id} field {field_id}: the document's declaration cannot be read: {reason}"
    )]
    Document {
        service_id: u32,
        field_id: u32,
        reason: String,
    },
}

/// The table that maps `EcuService` sources to requests and response fields.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Vec<ServiceField>", into = "Vec<ServiceField>")]
pub struct ServiceSources {
    fields: Vec<ServiceField>,
}

impl TryFrom<Vec<ServiceField>> for ServiceSources {
    type Error = TableError;

    fn try_from(fields: Vec<ServiceField>) -> Result<Self, TableError> {
        for (index, field) in fields.iter().enumerate() {
            let (service_id, field_id) = (field.service_id, field.field_id);
            if !matches!(field.request.as_slice(), [0x22, _, _]) || field.offset != 2 {
                return Err(TableError::Unsupported {
                    service_id,
                    field_id,
                });
            }
            let too_long = field.encoding == Encoding::UnsignedBigEndian && field.length > 8;
            if service_id == 0 || field_id == 0 || field.length == 0 || too_long {
                return Err(TableError::BadField {
                    service_id,
                    field_id,
                });
            }
            if fields[..index]
                .iter()
                .any(|f| f.service_id == service_id && f.field_id == field_id)
            {
                return Err(TableError::Duplicate {
                    service_id,
                    field_id,
                });
            }
        }
        Ok(Self { fields })
    }
}

impl From<ServiceSources> for Vec<ServiceField> {
    fn from(table: ServiceSources) -> Self {
        table.fields
    }
}

impl ServiceSources {
    /// Builds a table; refuses a duplicate `(service_id, field_id)` and any entry that is not a
    /// single-identifier ReadDataByIdentifier request with offset 2.
    pub fn new(fields: Vec<ServiceField>) -> Result<Self, TableError> {
        Self::try_from(fields)
    }

    /// Builds the table of `program`'s `EcuService` sources (identity and precondition sources)
    /// from the variant `variant`, the job's document's, one entry per distinct source (ADR-345).
    /// A source's service is a single-identifier ReadDataByIdentifier: its request is
    /// encoded as the runtime encodes it (`diag_ir::encode::encode_request`), the positive
    /// response echoes the identifier as its prefix, and the source's field is a fixed-length,
    /// byte-aligned ASCII text or unsigned big-endian integer that follows the echo and is the
    /// last byte of the response. The field's conversion is not applied (ADR-345 item 1). A source
    /// must also suit what reads it: the VIN is 17 bytes of ASCII text, a precondition is an
    /// unsigned integer (ADR-345 item 3). A source the document does not declare, or
    /// declares in another shape (a terminated or variable-length field among them), is an
    /// error, and so is one the table's own checks refuse ([`ServiceSources::new`]).
    pub fn from_variant(variant: &EcuVariant<'_>, program: &Program) -> Result<Self, TableError> {
        // Each distinct source with the roles that read it.
        let mut named: Vec<(u32, u32, Vec<Role>)> = Vec::new();
        for (source, role) in program_sources(program) {
            if let Source::EcuService {
                service_id,
                field_id,
                ..
            } = source
            {
                match named
                    .iter_mut()
                    .find(|(s, f, _)| (*s, *f) == (service_id, field_id))
                {
                    Some((_, _, roles)) => roles.push(role),
                    None => named.push((service_id, field_id, vec![role])),
                }
            }
        }
        let fields = named
            .into_iter()
            .map(|(service_id, field_id, roles)| {
                let document_error = |reason: String| TableError::Document {
                    service_id,
                    field_id,
                    reason,
                };
                // The VIN role has its own entry, which an identification plan's VIN sources go
                // through as well (ADR-399).
                let field = if roles.contains(&Role::Vin) {
                    vin_source_field(variant, service_id, field_id)
                } else {
                    declared_field(variant, service_id, field_id)
                }
                .map_err(document_error)?;
                // A source used in two roles must suit both.
                for role in roles.into_iter().filter(|role| *role != Role::Vin) {
                    role.accepts(&field).map_err(document_error)?;
                }
                Ok(field)
            })
            .collect::<Result<Vec<_>, TableError>>()?;
        Self::new(fields)
    }

    pub fn get(&self, service_id: u32, field_id: u32) -> Option<&ServiceField> {
        self.fields
            .iter()
            .find(|f| f.service_id == service_id && f.field_id == field_id)
    }
}

/// What reads a source: it decides the kind of field the source may name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    /// The VIN identity: 17 bytes of ASCII text.
    Vin,
    /// The hardware part number or software version identity: ASCII text or an unsigned integer.
    Version,
    /// A precondition's value, compared with a range: an unsigned integer.
    Precondition,
}

impl Role {
    fn accepts(self, field: &ServiceField) -> Result<(), String> {
        // The agent holds an unsigned value as a signed 64-bit integer, which every value of up
        // to seven bytes fits (`csv-tables.md` 4.13).
        if field.encoding == Encoding::UnsignedBigEndian && field.length > 7 {
            return Err("an unsigned source is at most 7 bytes".to_owned());
        }
        match (self, field.encoding) {
            (Role::Vin, Encoding::Ascii) if field.length == 17 => Ok(()),
            (Role::Vin, _) => Err("the VIN source must be 17 bytes of ASCII text".to_owned()),
            (Role::Version, _) => Ok(()),
            (Role::Precondition, Encoding::UnsignedBigEndian) => Ok(()),
            (Role::Precondition, _) => {
                Err("a precondition source must be an unsigned integer".to_owned())
            }
        }
    }
}

/// Every source `program` declares with the role that reads it: the identity sources and the
/// default- and programming-session sources of the preconditions.
fn program_sources(program: &Program) -> Vec<(Source, Role)> {
    let identity = &program.identity;
    let preconditions = &program.preconditions;
    let mut sources: Vec<(Source, Role)> = Vec::new();
    sources.extend(identity.vin.map(|s| (s, Role::Vin)));
    for source in [identity.hardware_part_number, identity.software_version]
        .into_iter()
        .flatten()
    {
        sources.push((source, Role::Version));
    }
    for precondition in [
        &preconditions.voltage_mv,
        &preconditions.external_supply,
        &preconditions.ignition,
        &preconditions.engine,
        &preconditions.vehicle_speed,
    ]
    .into_iter()
    .flatten()
    {
        for source in [
            precondition.default_session,
            precondition.programming_session,
        ]
        .into_iter()
        .flatten()
        {
            sources.push((source, Role::Precondition));
        }
    }
    sources
}

/// The table entry for the VIN source field `field_id` of service `service_id` in `variant`: the
/// declaration in the table's shape (`declared_field`) that is also 17 bytes of ASCII text
/// (`Role::Vin`), or what keeps it from that. Both [`ServiceSources::from_variant`] and an
/// identification plan's check go through it (ADR-345 item 3, ADR-399).
pub fn vin_source_field(
    variant: &EcuVariant<'_>,
    service_id: u32,
    field_id: u32,
) -> Result<ServiceField, String> {
    let field = declared_field(variant, service_id, field_id)?;
    Role::Vin.accepts(&field)?;
    Ok(field)
}

/// The table entry for field `field_id` of service `service_id` in `variant`, or what keeps the
/// declaration from the table's shape.
fn declared_field(
    variant: &EcuVariant<'_>,
    service_id: u32,
    field_id: u32,
) -> Result<ServiceField, String> {
    let service = variant
        .services()
        .and_then(|services| services.iter().find(|s| s.id() == service_id))
        .ok_or("the document declares no such service")?;
    let request = service.request().ok_or("the service declares no request")?;
    let positive = service
        .positive()
        .ok_or("the service declares no positive response")?;
    // The operand, after the SID; a request with parameters has no values to encode here.
    let operand = encode_request(&request, &std::collections::HashMap::new())
        .map_err(|error| format!("the request cannot be encoded without parameters: {error}"))?;
    let mut bytes = vec![request.sid()];
    bytes.extend_from_slice(&operand);
    let prefix = positive.prefix().map_or(&[][..], |p| p.bytes());
    if positive.sid() != request.sid().wrapping_add(0x40) || prefix != operand.as_slice() {
        return Err("the positive response does not echo the request".to_owned());
    }
    // Where each field of the response lies, in bytes from the SID.
    let mut edge = 1 + prefix.len();
    let mut end_of_response = 0;
    let mut target = None;
    for field in positive.fields().into_iter().flatten() {
        if field.shape_type() != Shape::NONE || field.length_kind() != LengthKind::Fixed {
            return Err("the response has a field that is not of fixed length".to_owned());
        }
        let (byte, bit) = match field.placement() {
            Placement::Absolute => ((field.bit_offset() / 8) as usize, field.bit_offset() % 8),
            Placement::AfterPrevious if field.bit_offset() <= 7 => (edge, field.bit_offset()),
            _ => return Err("the response has a field with an unusable placement".to_owned()),
        };
        let width = field.bit_length();
        let span = usize::try_from((u64::from(bit) + u64::from(width)).div_ceil(8))
            .map_err(|error| format!("the response has a field too wide for this host: {error}"))?;
        edge = byte + span;
        end_of_response = end_of_response.max(edge);
        if field.id() == field_id {
            // The VM decodes the first field of an id (`diag_ir`); a second one would make the
            // table and the procedure read different bytes for the same source.
            if target.is_some() {
                return Err("the response declares the field twice".to_owned());
            }
            target = Some((field, byte, bit, edge));
        }
    }
    let (field, byte, bit, end) = target.ok_or("the service's response declares no such field")?;
    if bit != 0 || field.bit_length() == 0 || field.bit_length() % 8 != 0 {
        return Err("the field is not a whole number of bytes at a byte edge".to_owned());
    }
    if end != end_of_response {
        return Err("another field of the response reaches past the field".to_owned());
    }
    let encoding = field_encoding(&field)?;
    Ok(ServiceField {
        service_id,
        field_id,
        request: bytes,
        // From the byte after the SID; the table checks it is the echo's length.
        offset: byte.saturating_sub(1),
        length: (field.bit_length() / 8) as usize,
        encoding,
    })
}

/// The table's encoding of `field`: ASCII text or a big-endian unsigned integer, as stored. The
/// field's conversion, if any, is not applied: the table reads the raw bytes (ADR-345 item 1).
fn field_encoding(field: &Field<'_>) -> Result<Encoding, String> {
    match field.kind() {
        DataKind::Ascii => Ok(Encoding::Ascii),
        DataKind::Uint if field.byte_order() == ByteOrder::Big => Ok(Encoding::UnsignedBigEndian),
        _ => Err("the field is neither ASCII text nor a big-endian unsigned integer".to_owned()),
    }
}
