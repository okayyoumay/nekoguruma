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
    /// Two IO control or routine services send the same SID and constant prefix.
    #[error("services {first} and {second} have the same SID and constant prefix")]
    SamePrefix { first: u32, second: u32 },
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
/// - a service that takes control has a time limit;
/// - a data identifier that can be taken control of has a returnControlToECU service;
/// - no two IO control or routine services have the same SID and constant prefix;
/// - only a returnControlToECU or a stopRoutine service lists settling NRCs, and none of them
///   is transient.
pub(crate) fn check_services(variant: &EcuVariant<'_>) -> Result<(), ControlRuleError> {
    let mut prefixes: HashMap<(u8, &[u8]), u32> = HashMap::new();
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
            if !gives_back {
                return Err(ControlRuleError::MisplacedSettlingNrcs { service: id });
            }
            if let Some(nrc) = nrcs.iter().find(|&nrc| is_transient_nrc(nrc)) {
                return Err(ControlRuleError::TransientSettlingNrc { service: id, nrc });
            }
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
        if let Some(first) = prefixes.insert((sid, prefix), id) {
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
/// `mask` is the control enable mask at the end of the request, as wide as the parameters of the
/// data identifier's returnControlToECU service. It is empty when that service takes none, and
/// when the request is too short to hold one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlAction<'r> {
    /// A declared service takes control of `did`.
    TakeControl { did: u16, mask: &'r [u8] },
    /// The declared returnControlToECU service of `did`.
    ReturnControl { did: u16, mask: &'r [u8] },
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
            let mask = |return_control: Option<Service<'_>>| {
                let parameters = body.get(PREFIX_LEN..).unwrap_or_default();
                return_control
                    .map(|service| mask_len(&service))
                    .and_then(|len| parameters.len().checked_sub(len))
                    .and_then(|at| parameters.get(at..))
                    .unwrap_or_default()
            };
            match (control, io(control)) {
                (RETURN_CONTROL, Some(service)) => ControlAction::ReturnControl {
                    did,
                    mask: mask(Some(service)),
                },
                (RETURN_CONTROL, None) => ControlAction::Other,
                (_, Some(_)) => ControlAction::TakeControl {
                    did,
                    mask: mask(io(RETURN_CONTROL)),
                },
                (_, None) => ControlAction::UndeclaredControl { did },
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
        EcuDocumentT, EcuVariantT, FieldT, LoadError, RequestT, ServiceT, encode_ecu_document,
        load_ecu_document,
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

    fn with_mask(mut service: ServiceT, bits: u32) -> ServiceT {
        let mask = FieldT {
            id: 1,
            short_name: Some("mask".into()),
            bit_length: bits,
            ..Default::default()
        };
        service.request.as_mut().expect("a request").params = Some(vec![mask]);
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
        let fan = || {
            vec![
                with_mask(gives_back(1, 0x1100), 8),
                takes(2, 0x1100, 0x03),
                gives_back(3, 0x2200),
                takes(4, 0x2200, 0x02),
            ]
        };
        for (request, action) in [
            (
                &[0x2F, 0x11, 0x00, 0x03, 80, 1, 0xC0][..],
                ControlAction::TakeControl {
                    did: 0x1100,
                    mask: &[0xC0],
                },
            ),
            (
                &[0x2F, 0x11, 0x00, 0x00, 0x80],
                ControlAction::ReturnControl {
                    did: 0x1100,
                    mask: &[0x80],
                },
            ),
            // An item without a mask.
            (
                &[0x2F, 0x22, 0x00, 0x02],
                ControlAction::TakeControl {
                    did: 0x2200,
                    mask: &[],
                },
            ),
            // Too short to hold the item's mask.
            (
                &[0x2F, 0x11, 0x00, 0x03],
                ControlAction::TakeControl {
                    did: 0x1100,
                    mask: &[],
                },
            ),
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
