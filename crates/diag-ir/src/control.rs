//! The IO control and routine services of a variant (8.2.2, ADR-605): the rules a document's
//! services must meet, which the loader applies, and which of those services a request is.
//!
//! An IO control service (InputOutputControlByIdentifier) is identified by the data identifier
//! and the control parameter that open its request, a routine service (RoutineControl) by the
//! sub-function and the routine identifier. [`check_services`] makes these unique within a
//! variant, so that [`classify`] can tell from a request's bytes what the request does, however
//! the procedure built it.

use std::collections::{BTreeSet, HashMap, HashSet};

use thiserror::Error;

use crate::declaration::{EcuVariant, Service};
use crate::decode::sent_fields_end;

/// The request SID of InputOutputControlByIdentifier.
const IO_CONTROL: u8 = 0x2F;
/// The request SID of RoutineControl.
const ROUTINE_CONTROL: u8 = 0x31;
/// The inputOutputControlParameter returnControlToECU; every other value takes control.
const RETURN_CONTROL: u8 = 0x00;
/// The routineControlType startRoutine.
const START_ROUTINE: u8 = 0x01;
/// The routineControlType stopRoutine.
const STOP_ROUTINE: u8 = 0x02;
/// The bytes of the constant prefix of either kind: a data identifier and a control parameter,
/// or a sub-function and a routine identifier.
const PREFIX_LEN: usize = 3;

/// Whether a negative response code says nothing about the state of an output or a routine,
/// since the request it answers has not been decided yet: busyRepeatRequest (0x21) asks for the
/// request to be sent again and responsePending (0x78) announces a later response. Neither may
/// be listed in `Service.settling_nrcs`.
pub const fn is_transient_nrc(nrc: u8) -> bool {
    matches!(nrc, 0x21 | 0x78)
}

/// What no two RoutineControl services of a variant may share, given a service's constant request
/// prefix: the sub-function without the suppressPosRspMsgIndicationBit and the routine
/// identifier, whatever constants follow them. A prefix too short to hold both is kept whole.
pub fn routine_key(prefix: &[u8]) -> Vec<u8> {
    match head(ROUTINE_CONTROL, prefix) {
        Some(Head::Routine { sub, rid }) => {
            let [high, low] = rid.to_be_bytes();
            vec![sub, high, low]
        }
        _ => prefix.to_vec(),
    }
}

/// A rule of the IO control and routine services that a variant's document breaks. Services are
/// named by `Service.id`.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ControlRuleError {
    /// An IO control service whose constant request prefix is not a data identifier followed by
    /// a control parameter.
    #[error(
        "IO control service {service}: the request prefix is not a data identifier and a control \
         parameter"
    )]
    IoControlPrefix { service: u32 },
    /// A service that takes control has no time limit.
    #[error("service {service} takes control with no control_time_limit_millis")]
    NoTimeLimit { service: u32 },
    /// A data identifier can be taken control of and has no returnControlToECU service.
    #[error("DID 0x{did:04X} can be taken control of and has no returnControl service")]
    NoReturnControl { did: u16 },
    /// Two IO control services have the same data identifier and control parameter, or two
    /// routine services the same [`routine_key`].
    #[error("services {first} and {second} are selected by the same SID and constant bytes")]
    SamePrefix { first: u32, second: u32 },
    /// A service that does not take control has a time limit.
    #[error("service {service} has a control_time_limit_millis and does not take control")]
    MisplacedTimeLimit { service: u32 },
    /// A settling NRC list holds 0x00, which is no negative response code.
    #[error("service {service}: settling NRC 0x00 is not a negative response code")]
    ZeroSettlingNrc { service: u32 },
    /// A settling NRC list holds a code twice.
    #[error("service {service}: settling NRC 0x{nrc:02X} is listed twice")]
    RepeatedSettlingNrc { service: u32, nrc: u8 },
    /// A RoutineControl service lists settling NRCs and its constant request prefix does not
    /// reach the end of the routine identifier.
    #[error(
        "service {service}: the routine identifier must be a constant for a stop service to be \
         tracked"
    )]
    NoRoutineIdentifier { service: u32 },
    /// A settling NRC list holds a transient NRC ([`is_transient_nrc`]).
    #[error("service {service}: settling NRC 0x{nrc:02X} does not show that anything has ended")]
    TransientSettlingNrc { service: u32, nrc: u8 },
    /// A service that neither returns control nor stops a routine lists settling NRCs.
    #[error(
        "service {service} lists settling NRCs and is neither a returnControl nor a stop service"
    )]
    MisplacedSettlingNrcs { service: u32 },
}

/// What the three bytes after the SID of an IO control or routine request say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Head {
    Io {
        did: u16,
        control: u8,
    },
    /// `sub` is the routineControlType without the suppressPosRspMsgIndicationBit.
    Routine {
        sub: u8,
        rid: u16,
    },
}

/// The head of a request with `sid` whose bytes after the SID are `body`, or `None` for another
/// service or a `body` too short to hold one.
fn head(sid: u8, body: &[u8]) -> Option<Head> {
    let &[a, b, c, ..] = body else {
        return None;
    };
    match sid {
        IO_CONTROL => Some(Head::Io {
            did: u16::from_be_bytes([a, b]),
            control: c,
        }),
        ROUTINE_CONTROL => Some(Head::Routine {
            sub: a & 0x7F,
            rid: u16::from_be_bytes([b, c]),
        }),
        _ => None,
    }
}

/// The SID and constant request prefix of a service, if it declares a request.
fn request_of<'a>(service: &Service<'a>) -> Option<(u8, &'a [u8])> {
    let request = service.request()?;
    Some((
        request.sid(),
        request.prefix().map_or(&[][..], |p| p.bytes()),
    ))
}

/// Checks the rules ADR-605 sets for the services of `variant`:
///
/// - an IO control service's constant request prefix is its data identifier and control
///   parameter;
/// - a service that takes control has a time limit, and no other service has one;
/// - a data identifier that can be taken control of has a returnControlToECU service;
/// - no two IO control services have the same data identifier and control parameter, and no
///   two routine services the same [`routine_key`];
/// - only a returnControlToECU or a stopRoutine service lists settling NRCs, none of them 0x00,
///   transient or listed twice.
pub(crate) fn check_services(variant: &EcuVariant<'_>) -> Result<(), ControlRuleError> {
    let mut prefixes: HashMap<(u8, Vec<u8>), u32> = HashMap::new();
    let mut taken = BTreeSet::new();
    let mut returned = HashSet::new();
    for service in variant.services().iter().flatten() {
        let id = service.id();
        let request = request_of(&service);
        let head = request.and_then(|(sid, prefix)| head(sid, prefix));
        if let Some(nrcs) = service.settling_nrcs()
            && !nrcs.is_empty()
        {
            let gives_back = matches!(
                head,
                Some(
                    Head::Io {
                        control: RETURN_CONTROL,
                        ..
                    } | Head::Routine {
                        sub: STOP_ROUTINE,
                        ..
                    }
                )
            );
            if let Some((ROUTINE_CONTROL, prefix)) = request
                && prefix.len() < PREFIX_LEN
            {
                return Err(ControlRuleError::NoRoutineIdentifier { service: id });
            }
            if !gives_back {
                return Err(ControlRuleError::MisplacedSettlingNrcs { service: id });
            }
            if let Some(nrc) = nrcs.iter().find(|&nrc| is_transient_nrc(nrc)) {
                return Err(ControlRuleError::TransientSettlingNrc { service: id, nrc });
            }
            let mut listed = HashSet::new();
            for nrc in nrcs.iter() {
                if nrc == 0 {
                    return Err(ControlRuleError::ZeroSettlingNrc { service: id });
                }
                if !listed.insert(nrc) {
                    return Err(ControlRuleError::RepeatedSettlingNrc { service: id, nrc });
                }
            }
        }
        let takes_control = matches!(
            head,
            Some(Head::Io { control, .. }) if control != RETURN_CONTROL
        );
        if !takes_control && service.control_time_limit_millis() != 0 {
            return Err(ControlRuleError::MisplacedTimeLimit { service: id });
        }
        let Some((sid @ (IO_CONTROL | ROUTINE_CONTROL), prefix)) = request else {
            continue;
        };
        if sid == IO_CONTROL {
            let Some(Head::Io { did, control }) = head.filter(|_| prefix.len() == PREFIX_LEN)
            else {
                return Err(ControlRuleError::IoControlPrefix { service: id });
            };
            if control == RETURN_CONTROL {
                returned.insert(did);
            } else if service.control_time_limit_millis() == 0 {
                return Err(ControlRuleError::NoTimeLimit { service: id });
            } else {
                taken.insert(did);
            }
        }
        let key = if sid == ROUTINE_CONTROL {
            routine_key(prefix)
        } else {
            prefix.to_vec()
        };
        if let Some(first) = prefixes.insert((sid, key), id) {
            return Err(ControlRuleError::SamePrefix { first, second: id });
        }
    }
    match taken.into_iter().find(|did| !returned.contains(did)) {
        Some(did) => Err(ControlRuleError::NoReturnControl { did }),
        None => Ok(()),
    }
}

/// What a request does to the outputs and routines of an ECU, as its variant declares them.
///
/// `mask` is the control enable mask that ends the request, as wide as the parameters of the
/// data identifier's returnControlToECU service, or `None` when that service takes none: the
/// request then acts on the whole data record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlAction<'r> {
    /// A declared service takes control of `did`, which the tool may hold for that service's
    /// `control_time_limit_millis`.
    TakeControl {
        did: u16,
        mask: Option<&'r [u8]>,
        time_limit_millis: u32,
    },
    /// The declared returnControlToECU service of `did`.
    ReturnControl { did: u16, mask: Option<&'r [u8]> },
    /// An IO control request with the data identifier and control parameter of a declared
    /// service, whose other bytes are not the parameters that service declares (too few, too
    /// many, or no value of their fields), so what it acts on is unknown.
    MisshapenControl { did: u16, control: u8 },
    /// An IO control request that takes control and is no declared service of the variant.
    UndeclaredControl { did: u16 },
    /// startRoutine of a routine the variant declares a stop service for.
    StartRoutine { rid: u16 },
    /// stopRoutine of a routine the variant declares a stop service for.
    StopRoutine { rid: u16 },
    /// Any other request. A routine with no declared stop service is one, since nothing can end
    /// it.
    Other,
}

/// The declared service of `variant` with this SID whose constant request prefix says `wanted`.
fn declared<'a>(variant: &EcuVariant<'a>, sid: u8, wanted: Head) -> Option<Service<'a>> {
    variant.services().into_iter().flatten().find(|service| {
        request_of(service).is_some_and(|(service_sid, prefix)| {
            service_sid == sid && head(service_sid, prefix) == Some(wanted)
        })
    })
}

/// The returnControlToECU service `variant` declares for `did`.
pub fn return_control_service<'a>(variant: &EcuVariant<'a>, did: u16) -> Option<Service<'a>> {
    let head = Head::Io {
        did,
        control: RETURN_CONTROL,
    };
    declared(variant, IO_CONTROL, head)
}

/// The stopRoutine service `variant` declares for `rid`.
pub fn stop_routine_service<'a>(variant: &EcuVariant<'a>, rid: u16) -> Option<Service<'a>> {
    let head = Head::Routine {
        sub: STOP_ROUTINE,
        rid,
    };
    declared(variant, ROUTINE_CONTROL, head)
}

/// The data identifier of a request, from its SID on, that takes IO control: the question a
/// caller without a variant can answer, for whom no such service is declared.
pub fn undeclared_take(request: &[u8]) -> Option<u16> {
    let (&sid, body) = request.split_first()?;
    match head(sid, body)? {
        Head::Io { did, control } if control != RETURN_CONTROL => Some(did),
        _ => None,
    }
}

/// The enable mask of `request`, a request of the IO control service `service`: its last bytes,
/// as many as the parameters of `return_control` take. `Err` when `request` does not end where
/// the parameters `service` declares do.
fn enable_mask<'r>(
    service: &Service<'_>,
    return_control: &Service<'_>,
    request: &'r [u8],
) -> Result<Option<&'r [u8]>, Misshapen> {
    // The SID and the constant prefix, which is PREFIX_LEN bytes in a loaded variant.
    let first = 1 + PREFIX_LEN;
    let params = service.request().and_then(|r| r.params());
    if sent_fields_end(params, request, first) != Some(request.len()) {
        return Err(Misshapen);
    }
    match mask_len(return_control) {
        0 => Ok(None),
        len => request
            .len()
            .checked_sub(len)
            .filter(|&at| at >= first)
            .and_then(|at| request.get(at..))
            .map(Some)
            .ok_or(Misshapen),
    }
}

/// A request that does not fit the parameters its service declares.
struct Misshapen;

/// The bytes the enable mask of a returnControlToECU service takes.
fn mask_len(return_control: &Service<'_>) -> usize {
    let bits: u64 = return_control
        .request()
        .and_then(|request| request.params())
        .into_iter()
        .flatten()
        .map(|field| u64::from(field.bit_length()))
        .sum();
    usize::try_from(bits.div_ceil(8)).unwrap_or(usize::MAX)
}

/// Says what `request`, a whole request message from its SID on, does, judged by its SID and the
/// data identifier and control parameter, or the sub-function and routine identifier, that
/// follow it. `variant` is one the loader accepted, so at most one declared service matches.
pub fn classify<'r>(variant: &EcuVariant<'_>, request: &'r [u8]) -> ControlAction<'r> {
    let Some((&sid, body)) = request.split_first() else {
        return ControlAction::Other;
    };
    match head(sid, body) {
        Some(Head::Io { did, control }) => {
            let io = |control| declared(variant, sid, Head::Io { did, control });
            let Some(service) = io(control) else {
                return if control == RETURN_CONTROL {
                    ControlAction::Other
                } else {
                    ControlAction::UndeclaredControl { did }
                };
            };
            let return_control = io(RETURN_CONTROL).expect(
                "a loaded variant has a returnControl service for every DID it takes control of",
            );
            match enable_mask(&service, &return_control, request) {
                Ok(mask) if control == RETURN_CONTROL => ControlAction::ReturnControl { did, mask },
                Ok(mask) => ControlAction::TakeControl {
                    did,
                    mask,
                    time_limit_millis: service.control_time_limit_millis(),
                },
                Err(Misshapen) => ControlAction::MisshapenControl { did, control },
            }
        }
        Some(Head::Routine { sub, rid }) => {
            let stop = Head::Routine {
                sub: STOP_ROUTINE,
                rid,
            };
            match sub {
                START_ROUTINE if declared(variant, sid, stop).is_some() => {
                    ControlAction::StartRoutine { rid }
                }
                STOP_ROUTINE if declared(variant, sid, stop).is_some() => {
                    ControlAction::StopRoutine { rid }
                }
                _ => ControlAction::Other,
            }
        }
        None => ControlAction::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::IR_SCHEMA_VERSION;
    use crate::declaration::{
        EcuDocumentT, EcuVariantT, FieldT, LengthKind, LoadError, Placement, RequestT, ServiceT,
        encode_ecu_document, load_ecu_document,
    };

    fn service(id: u32, sid: u8, prefix: &[u8]) -> ServiceT {
        ServiceT {
            id,
            request: Some(Box::new(RequestT {
                sid,
                prefix: Some(prefix.to_vec()),
                ..Default::default()
            })),
            ..Default::default()
        }
    }

    /// `service` with request parameters of these widths, each following the one before.
    fn with_params(mut service: ServiceT, widths: &[u32]) -> ServiceT {
        let params = (1..)
            .zip(widths)
            .map(|(id, &bit_length)| FieldT {
                id,
                short_name: Some(format!("p{id}")),
                placement: Placement::AfterPrevious,
                bit_length,
                ..Default::default()
            })
            .collect();
        service.request.as_mut().expect("a request").params = Some(params);
        service
    }

    fn takes(id: u32, did: u16, control: u8) -> ServiceT {
        let [high, low] = did.to_be_bytes();
        let mut service = service(id, IO_CONTROL, &[high, low, control]);
        service.control_time_limit_millis = 1000;
        service
    }

    fn gives_back(id: u32, did: u16) -> ServiceT {
        let [high, low] = did.to_be_bytes();
        service(id, IO_CONTROL, &[high, low, RETURN_CONTROL])
    }

    fn routine(id: u32, sub: u8, rid: u16) -> ServiceT {
        let [high, low] = rid.to_be_bytes();
        service(id, ROUTINE_CONTROL, &[sub, high, low])
    }

    fn settling(mut service: ServiceT, nrcs: &[u8]) -> ServiceT {
        service.settling_nrcs = Some(nrcs.to_vec());
        service
    }

    fn encoded(services: Vec<ServiceT>) -> Vec<u8> {
        let variant = EcuVariantT {
            services: Some(services),
            ..Default::default()
        };
        encode_ecu_document(&EcuDocumentT {
            schema_version: IR_SCHEMA_VERSION,
            source_format: Some("test".into()),
            source_digest: Some("00".into()),
            variant: Some(Box::new(variant)),
            ..Default::default()
        })
    }

    /// The rule the loader reports for a document of `services`.
    fn refusal(services: Vec<ServiceT>) -> ControlRuleError {
        match load_ecu_document(&encoded(services)) {
            Err(LoadError::Control(error)) => error,
            other => panic!("expected a control rule error, got {:?}", other.err()),
        }
    }

    #[test]
    fn a_service_that_takes_control_needs_a_time_limit() {
        for control in [0x01, 0x02, 0x03, 0x04] {
            let mut unlimited = takes(2, 0x1100, control);
            unlimited.control_time_limit_millis = 0;
            assert_eq!(
                refusal(vec![gives_back(1, 0x1100), unlimited]),
                ControlRuleError::NoTimeLimit { service: 2 },
                "control {control}"
            );
        }
    }

    #[test]
    fn a_did_that_can_be_taken_needs_its_own_return_control() {
        assert_eq!(
            refusal(vec![gives_back(1, 0x1101), takes(2, 0x1100, 0x03)]),
            ControlRuleError::NoReturnControl { did: 0x1100 }
        );
    }

    #[test]
    fn an_io_control_prefix_is_a_did_and_a_control_parameter() {
        for prefix in [&[][..], &[0x11, 0x00], &[0x11, 0x00, 0x00, 0x00]] {
            assert_eq!(
                refusal(vec![service(7, IO_CONTROL, prefix)]),
                ControlRuleError::IoControlPrefix { service: 7 },
                "{prefix:02X?}"
            );
        }
    }

    #[test]
    fn io_control_and_routine_services_have_prefixes_of_their_own() {
        for twins in [
            [gives_back(1, 0x1100), gives_back(2, 0x1100)],
            [routine(1, 0x01, 0x0210), routine(2, 0x01, 0x0210)],
        ] {
            assert_eq!(
                refusal(twins.to_vec()),
                ControlRuleError::SamePrefix {
                    first: 1,
                    second: 2
                }
            );
        }
        // Other services are not held to it.
        let others = vec![service(1, 0x22, &[0xF1]), service(2, 0x22, &[0xF1])];
        load_ecu_document(&encoded(others)).expect("loads");
    }

    #[test]
    fn routine_services_differ_in_more_than_what_classification_ignores() {
        let twin = [0x02, 0x02, 0x10];
        for other in [&[0x82, 0x02, 0x10][..], &[0x02, 0x02, 0x10, 0x00]] {
            assert_eq!(
                refusal(vec![
                    service(1, ROUTINE_CONTROL, other),
                    service(2, ROUTINE_CONTROL, &twin),
                ]),
                ControlRuleError::SamePrefix {
                    first: 1,
                    second: 2
                },
                "{other:02X?}"
            );
        }
    }

    #[test]
    fn only_a_service_that_takes_control_has_a_time_limit() {
        for mut other in [
            gives_back(1, 0x1100),
            routine(1, START_ROUTINE, 0x0210),
            service(1, 0x22, &[0xF1, 0x90]),
        ] {
            other.control_time_limit_millis = 1000;
            assert_eq!(
                refusal(vec![other]),
                ControlRuleError::MisplacedTimeLimit { service: 1 }
            );
        }
    }

    #[test]
    fn a_settling_nrc_is_a_code_listed_once() {
        assert_eq!(
            refusal(vec![settling(gives_back(1, 0x1100), &[0x31, 0x00])]),
            ControlRuleError::ZeroSettlingNrc { service: 1 }
        );
        assert_eq!(
            refusal(vec![settling(gives_back(1, 0x1100), &[0x31, 0x33, 0x31])]),
            ControlRuleError::RepeatedSettlingNrc {
                service: 1,
                nrc: 0x31
            }
        );
    }

    #[test]
    fn a_stop_with_settling_nrcs_needs_a_constant_routine_identifier() {
        let short = service(1, ROUTINE_CONTROL, &[STOP_ROUTINE]);
        let error = refusal(vec![settling(short, &[0x24])]);
        assert_eq!(error, ControlRuleError::NoRoutineIdentifier { service: 1 });
        assert!(
            error
                .to_string()
                .contains("routine identifier must be a constant")
        );
    }

    #[test]
    fn settling_nrcs_are_those_of_a_return_control_or_a_stop_and_are_not_transient() {
        for nrc in [0x21, 0x78] {
            for gives in [gives_back(1, 0x1100), routine(1, STOP_ROUTINE, 0x0210)] {
                assert_eq!(
                    refusal(vec![settling(gives, &[0x31, nrc])]),
                    ControlRuleError::TransientSettlingNrc { service: 1, nrc }
                );
            }
        }
        for other in [
            takes(1, 0x1100, 0x03),
            routine(1, START_ROUTINE, 0x0210),
            service(1, 0x22, &[0xF1, 0x90]),
        ] {
            assert_eq!(
                refusal(vec![settling(other, &[0x31])]),
                ControlRuleError::MisplacedSettlingNrcs { service: 1 }
            );
        }
    }

    #[test]
    fn settling_nrcs_are_read_back_as_written() {
        let bytes = encoded(vec![
            settling(gives_back(1, 0x1100), &[0x31, 0x33]),
            settling(routine(2, STOP_ROUTINE, 0x0210), &[0x24]),
            routine(3, START_ROUTINE, 0x0210),
        ]);
        let document = load_ecu_document(&bytes).expect("loads");
        let variant = document.variant().expect("a variant");
        let read: Vec<Option<Vec<u8>>> = variant
            .services()
            .into_iter()
            .flatten()
            .map(|s| s.settling_nrcs().map(|n| n.iter().collect()))
            .collect();
        assert_eq!(read, [Some(vec![0x31, 0x33]), Some(vec![0x24]), None]);
    }

    fn classified(services: Vec<ServiceT>, request: &[u8]) -> ControlAction<'_> {
        let bytes = encoded(services);
        let document = load_ecu_document(&bytes).expect("loads");
        classify(&document.variant().expect("a variant"), request)
    }

    #[test]
    fn an_io_control_request_is_classified_by_its_did_and_control_parameter() {
        // DID 0x1100: a record of two bytes and a mask of one. DID 0x2200: no mask.
        let fan = || {
            vec![
                with_params(gives_back(1, 0x1100), &[8]),
                with_params(takes(2, 0x1100, 0x03), &[8, 8, 8]),
                gives_back(3, 0x2200),
                takes(4, 0x2200, 0x02),
                with_params(takes(5, 0x2200, 0x03), &[16]),
            ]
        };
        let misshapen = |did, control| ControlAction::MisshapenControl { did, control };
        for (request, action) in [
            (
                &[0x2F, 0x11, 0x00, 0x03, 80, 1, 0xC0][..],
                ControlAction::TakeControl {
                    did: 0x1100,
                    mask: Some(&[0xC0]),
                    time_limit_millis: 1000,
                },
            ),
            (
                &[0x2F, 0x11, 0x00, 0x00, 0x80],
                ControlAction::ReturnControl {
                    did: 0x1100,
                    mask: Some(&[0x80]),
                },
            ),
            // An item without a mask, with and without a record.
            (
                &[0x2F, 0x22, 0x00, 0x02],
                ControlAction::TakeControl {
                    did: 0x2200,
                    mask: None,
                    time_limit_millis: 1000,
                },
            ),
            (
                &[0x2F, 0x22, 0x00, 0x03, 1, 2],
                ControlAction::TakeControl {
                    did: 0x2200,
                    mask: None,
                    time_limit_millis: 1000,
                },
            ),
            // The mask missing: the last bytes are the record's, not a mask.
            (&[0x2F, 0x11, 0x00, 0x03, 80, 1], misshapen(0x1100, 0x03)),
            (&[0x2F, 0x11, 0x00, 0x03], misshapen(0x1100, 0x03)),
            (&[0x2F, 0x11, 0x00, 0x00], misshapen(0x1100, 0x00)),
            // Longer than declared.
            (
                &[0x2F, 0x11, 0x00, 0x03, 80, 1, 0xC0, 0],
                misshapen(0x1100, 0x03),
            ),
            (&[0x2F, 0x22, 0x00, 0x02, 0x80], misshapen(0x2200, 0x02)),
            (&[0x2F, 0x22, 0x00, 0x00, 0x80], misshapen(0x2200, 0x00)),
            // A control parameter, then a DID, that no declared service has.
            (
                &[0x2F, 0x11, 0x00, 0x02, 0xC0],
                ControlAction::UndeclaredControl { did: 0x1100 },
            ),
            (
                &[0x2F, 0x33, 0x00, 0x03],
                ControlAction::UndeclaredControl { did: 0x3300 },
            ),
            (&[0x2F, 0x33, 0x00, 0x00], ControlAction::Other),
            (&[0x2F, 0x11, 0x00], ControlAction::Other),
            (&[0x22, 0x11, 0x00, 0x03], ControlAction::Other),
            (&[], ControlAction::Other),
        ] {
            assert_eq!(classified(fan(), request), action, "{request:02X?}");
        }
    }

    #[test]
    fn the_mask_follows_a_record_of_variable_length() {
        let mut adjust = with_params(takes(2, 0x1100, 0x03), &[8, 8]);
        let params = adjust.request.as_mut().and_then(|r| r.params.as_mut());
        let record = &mut params.expect("parameters")[0];
        record.length_kind = LengthKind::LeadingLength;
        record.kind = crate::declaration::DataKind::Bytes;
        let services = vec![with_params(gives_back(1, 0x1100), &[8]), adjust];
        let bytes = encoded(services);
        let document = load_ecu_document(&bytes).expect("loads");
        let variant = document.variant().expect("a variant");
        assert_eq!(
            classify(&variant, &[0x2F, 0x11, 0x00, 0x03, 2, 0xAA, 0xBB, 0x40]),
            ControlAction::TakeControl {
                did: 0x1100,
                mask: Some(&[0x40]),
                time_limit_millis: 1000,
            }
        );
        assert_eq!(
            classify(&variant, &[0x2F, 0x11, 0x00, 0x03, 2, 0xAA, 0xBB]),
            ControlAction::MisshapenControl {
                did: 0x1100,
                control: 0x03,
            }
        );
    }

    #[test]
    fn a_routine_is_followed_only_when_it_has_a_stop_service() {
        let routines = || {
            vec![
                routine(1, START_ROUTINE, 0x0210),
                routine(2, STOP_ROUTINE, 0x0210),
                routine(3, START_ROUTINE, 0x0201),
                // A stop with no declared start.
                routine(4, STOP_ROUTINE, 0x0401),
            ]
        };
        for (request, action) in [
            (
                &[0x31, 0x01, 0x02, 0x10][..],
                ControlAction::StartRoutine { rid: 0x0210 },
            ),
            // With the positive response suppressed, the routine still starts and stops.
            (
                &[0x31, 0x81, 0x02, 0x10, 0x05],
                ControlAction::StartRoutine { rid: 0x0210 },
            ),
            (
                &[0x31, 0x82, 0x02, 0x10],
                ControlAction::StopRoutine { rid: 0x0210 },
            ),
            (
                &[0x31, 0x01, 0x04, 0x01],
                ControlAction::StartRoutine { rid: 0x0401 },
            ),
            (&[0x31, 0x01, 0x02, 0x01], ControlAction::Other),
            (&[0x31, 0x02, 0x02, 0x01], ControlAction::Other),
            (&[0x31, 0x03, 0x02, 0x10], ControlAction::Other),
            (&[0x31, 0x01, 0x02], ControlAction::Other),
        ] {
            assert_eq!(classified(routines(), request), action, "{request:02X?}");
        }
    }
}
