//! What a program may send, and what an offline kit may carry (ADR-235 item 8, ADR-247,
//! ADR-342, ADR-523 item 2). The agent judges every job with these checks before it opens a link
//! and again for each request it sends; the server judges a document with
//! [`check_kit_procedure`] before it marks it for the offline kit (design 5.7.2), so that a
//! marked document does not make an agent refuse a kit.

use std::num::TryFromIntError;

use crate::declaration::EcuVariant;
use crate::link::{self, LinkRefusal};
use crate::sources::{ServiceSources, TableError};
use crate::{Op, Program, ProgramError, UDS_READ_ONLY_SERVICES, Vm, VmError, check_declarations};

/// The pending codes the agent's link has the worker absorb.
const SUPPORTED_PENDING: &[u8] = &[0x78];

/// Why a request, or an instruction that would send one, is refused. The agent's host errors of
/// the same names carry these refusals.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RequestRefusal {
    /// The value is not a one-byte service ID.
    #[error("service {0:#x} is not a UDS service ID")]
    BadService(u16, #[source] Option<TryFromIntError>),
    #[error(
        "service {0:#x} is not allowed: the agent's request policy refuses it (ADR-235 item 8, ADR-247)"
    )]
    NotAllowed(u16),
    #[error("TransferData is sent through FlashTransfer (ADR-250)")]
    UseFlashTransfer,
    #[error("{0} is not supported")]
    Unsupported(&'static str),
    #[error("service {0} is not declared with a request and a positive response")]
    UndeclaredService(u32),
    #[error("service {0:#x} may not be sent by a send-receive")]
    DownloadBySendReceive(u8),
    #[error("service {0:#x} would end the tracked transfer")]
    TransferInterrupted(u8),
    #[error("the negative-response shape cannot be used: {0}")]
    BadNegativeShape(&'static str),
}

/// What a job may send, decided per link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Permission {
    /// Only the read-only services of the link's application layer
    /// ([`ApplicationLayer::read_only_services`], ADR-235 item 8, ADR-342).
    ReadOnly,
    /// Any request the host implements, on a simulated VCI of a debug build (ADR-247, ADR-331).
    /// The `FlashTransfer` instruction is covered too (ADR-250). The `SecurityAccess`
    /// instruction is still refused: a standalone agent has no key source (ADR-259).
    #[cfg(debug_assertions)]
    Simulator,
}

/// An application layer there is a read-only list for (ADR-309 item 4, ADR-342). Adding one
/// is a change here, since the match in [`ApplicationLayer::read_only_services`] must name its
/// list; the program never says which of its services are read-only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplicationLayer {
    Uds,
}

impl ApplicationLayer {
    /// The layer a protocol declaration names (`Protocol::application_layer`, ADR-321 item 4),
    /// or `None` when there is no list for it.
    pub fn named(name: &str) -> Option<Self> {
        match name {
            "UDS" => Some(Self::Uds),
            _ => None,
        }
    }

    /// The service identifiers a read-only job may send on this layer.
    pub fn read_only_services(self) -> &'static [u8] {
        match self {
            Self::Uds => UDS_READ_ONLY_SERVICES,
        }
    }

    /// The layer a job's requests are judged by before its link opens: the one every protocol
    /// of its variant names (ADR-309 item 3). `None`, so that a read-only job may send nothing,
    /// when the variant declares no protocol, protocols naming different layers, or a layer
    /// without a list here. A job without a document runs on a link its caller built, which is
    /// UDS on CAN (the agent's `LinkConfig::validate`).
    pub fn of_job(variant: Option<&EcuVariant<'_>>) -> Option<Self> {
        let Some(variant) = variant else {
            return Some(Self::Uds);
        };
        let mut layers = variant
            .protocols()
            .into_iter()
            .flatten()
            .map(|protocol| protocol.application_layer().and_then(Self::named));
        let first = layers.next()??;
        layers.all(|layer| layer == Some(first)).then_some(first)
    }
}

/// The request SID of service `service`, when `variant` declares it with a request and a
/// positive response, the two a send-receive needs (ADR-322 item 1).
pub fn declared_sid(variant: &EcuVariant<'_>, service: u32) -> Option<u8> {
    let declared = variant.services()?.iter().find(|s| s.id() == service)?;
    declared.positive()?;
    Some(declared.request()?.sid())
}

/// Whether a request with this service ID may be sent on a link carrying `layer`. A value that
/// is not a one-byte service ID fails as [`RequestRefusal::BadService`]. A read-only job may send
/// nothing on a layer without a list (`None`).
pub fn check_service(
    service: u16,
    layer: Option<ApplicationLayer>,
    permission: Permission,
) -> Result<(), RequestRefusal> {
    let sid = u8::try_from(service)
        .map_err(|source| RequestRefusal::BadService(service, Some(source)))?;
    match permission {
        Permission::ReadOnly
            if layer.is_some_and(|layer| layer.read_only_services().contains(&sid)) =>
        {
            Ok(())
        }
        Permission::ReadOnly => Err(RequestRefusal::NotAllowed(service)),
        #[cfg(debug_assertions)]
        Permission::Simulator => Ok(()),
    }
}

/// The first instruction of `program` the runner would refuse: its pc and why. `variant` is the
/// job's document's, which gives a `SendReceive`'s SID (ADR-322 item 1) and the application
/// layer the SIDs are judged by ([`ApplicationLayer::of_job`]); without one, every
/// `SendReceive` is refused.
pub fn check_program(
    program: &Program,
    variant: Option<&EcuVariant<'_>>,
    permission: Permission,
) -> Result<(), (u32, RequestRefusal)> {
    let layer = ApplicationLayer::of_job(variant);
    for (pc, op) in program.code.iter().enumerate() {
        // Exhaustive, so a new instruction that sends something cannot slip past.
        let refused = match op {
            // TransferData goes through `FlashTransfer` and the host's block count (ADR-250),
            // whatever the permission; refused here so it fails before anything is erased.
            Op::ServiceRequest { service: 0x36 } => Some(RequestRefusal::UseFlashTransfer),
            Op::ServiceRequest { service } => check_service(*service, layer, permission).err(),
            // The frontend lowers `diag.read_dtc` to a send-receive (ADR-309 item 4); the agent
            // builds no request for this one (ADR-342), whatever the permission.
            Op::ReadDtc { .. } => Some(RequestRefusal::Unsupported("ReadDtc")),
            // The host sends only a request that starts with the declared service's SID
            // (ADR-322 item 1), so that SID is checked as a `ServiceRequest`'s would be. A
            // download belongs at a recovery plan's boundary, which only a `ServiceRequest`
            // can be (item 2).
            Op::SendReceive { service } => {
                match variant.and_then(|v| declared_sid(v, *service)) {
                    None => Some(RequestRefusal::UndeclaredService(*service)),
                    Some(sid) => check_flash_rules(sid, false)
                        .and_then(|()| check_service(sid.into(), layer, permission))
                        .err(),
                }
            }
            // A routine can erase or actuate; none is read-only by its number alone.
            Op::RoutineControl { .. } => match permission {
                Permission::ReadOnly => Some(RequestRefusal::NotAllowed(0x31)),
                #[cfg(debug_assertions)]
                Permission::Simulator => None,
            },
            // A standalone agent has no key source, whatever the permission (ADR-259).
            Op::SecurityAccess { .. } => Some(RequestRefusal::NotAllowed(0x27)),
            // TransferData rewrites the ECU's memory: simulator only (ADR-250).
            Op::FlashTransfer { .. } => match permission {
                Permission::ReadOnly => Some(RequestRefusal::NotAllowed(0x36)),
                #[cfg(debug_assertions)]
                Permission::Simulator => None,
            },
            // Answered by the agent or the server; nothing reaches the ECU.
            Op::Wait { .. }
            | Op::WaitFromStack
            | Op::LogFromStack { .. }
            | Op::HmiRequest { .. }
            | Op::HmiRequestFromStack { .. }
            | Op::RecordInput { .. }
            | Op::MonitorCapture { .. }
            | Op::SelectTarget { .. }
            | Op::Log { .. } => None,
            Op::PushI64(_)
            | Op::PushF64(_)
            | Op::PushBytes(_)
            | Op::Pop
            | Op::Dup
            | Op::Swap
            | Op::Add
            | Op::Sub
            | Op::Mul
            | Op::Div
            | Op::BitAnd
            | Op::BitOr
            | Op::BitXor
            | Op::Shl
            | Op::Shr
            | Op::CmpEq
            | Op::CmpLt
            | Op::CmpGt
            | Op::Not
            | Op::Jump(_)
            | Op::JumpIfFalse(_)
            | Op::Call(_)
            | Op::Ret
            | Op::LoadLocal(_)
            | Op::StoreLocal(_)
            | Op::LoadGlobal(_)
            | Op::StoreGlobal(_)
            | Op::IndexGet
            | Op::IndexSet
            | Op::Length
            | Op::Rem
            | Op::Neg
            | Op::Concat
            | Op::Slice
            | Op::IntToFloat
            | Op::FloatToInt
            | Op::ShlChecked
            // Decodes in the VM; sends nothing (ADR-316).
            | Op::DecodeField { .. }
            // Reads the artifact through the host; sends nothing (ADR-336 item 12).
            | Op::FlashBlock { .. }
            // Reads a runtime input through the host; sends nothing (ADR-338).
            | Op::ReadInput { .. }
            // Ends the procedure; sends nothing (ADR-280).
            | Op::Fail { .. } => None,
        };
        if let Some(error) = refused {
            // Only reported; a program of 2^32 instructions or more cannot exist, so saturating
            // never hides a real position.
            return Err((u32::try_from(pc).unwrap_or(u32::MAX), error));
        }
    }
    Ok(())
}

/// Refuses a send-receive whose SID `Program::validate` would refuse as a `ServiceRequest` at
/// the same place (ADR-245, ADR-250, ADR-322 item 2). `Program::validate` sees no SID in a
/// send-receive, so the policy applies this to the declared SID and the host to the sent one.
/// `transfer` is whether the host tracks a transfer.
/// - RequestDownload (0x34) and RequestTransferExit (0x37) belong at a recovery plan's
///   declared boundaries, which only a `ServiceRequest` can be, so they are refused anywhere.
/// - TransferData (0x36) goes through `FlashTransfer`'s block count (ADR-250).
/// - DiagnosticSessionControl (0x10), ECUReset (0x11), RequestUpload (0x35) and
///   RequestFileTransfer (0x38) end the transfer the host tracks, so they are refused while
///   one is.
pub fn check_flash_rules(sid: u8, transfer: bool) -> Result<(), RequestRefusal> {
    match sid {
        0x34 | 0x37 => Err(RequestRefusal::DownloadBySendReceive(sid)),
        0x36 => Err(RequestRefusal::UseFlashTransfer),
        0x10 | 0x11 | 0x35 | 0x38 if transfer => Err(RequestRefusal::TransferInterrupted(sid)),
        _ => Ok(()),
    }
}

/// Refuses a send-receive of a session change, a reset, an upload or a file transfer inside a
/// recovery plan's transfer, from after its RequestDownload to its transfer exit, where
/// `Program::validate` refuses the same `ServiceRequest` (ADR-250, ADR-322 item 2). The SID is
/// the declared one (item 1), so this holds before the program runs; refused only at run time,
/// it would fail after the erase.
fn check_plans(program: &Program, variant: &EcuVariant<'_>) -> Result<(), (u32, RequestRefusal)> {
    for plan in &program.flash {
        let b = &plan.boundaries;
        let mut downloaded = false;
        for pc in b.erase_pc..=b.transfer_exit_pc {
            match program.code.get(pc as usize) {
                Some(Op::ServiceRequest { service: 0x34 }) => downloaded = true,
                Some(Op::SendReceive { service }) if downloaded => {
                    if let Some(sid) = declared_sid(variant, *service) {
                        check_flash_rules(sid, true).map_err(|error| (pc, error))?;
                    }
                }
                _ => {}
            }
        }
    }
    Ok(())
}

/// Refuses the negative-response shape of `variant`'s protocols (ADR-321 item 4) unless each
/// protocol declares one, all the same, and it is the one the workers support (ADR-309 item 5): a
/// `7F` marker, the request's SID after it and the code at the next byte, with the pending
/// codes the link turns on (`SUPPORTED_PENDING`). The document comes from the server, so it is
/// not trusted to be consistent (ADR-322 item 3).
pub fn check_negative_shape(variant: &EcuVariant<'_>) -> Result<(), RequestRefusal> {
    /// A protocol's declared shape.
    #[derive(PartialEq)]
    struct Shape {
        marker: u8,
        echoes_sid: bool,
        code_at: u8,
        pending: Vec<u8>,
    }

    let mut shape: Option<Shape> = None;
    for protocol in variant.protocols().into_iter().flatten() {
        let declared = protocol
            .negative_shape()
            .ok_or(RequestRefusal::BadNegativeShape(
                "a protocol declares no negative-response shape",
            ))?;
        let declared = Shape {
            marker: declared.marker(),
            echoes_sid: declared.echoes_sid(),
            code_at: declared.code_at(),
            pending: declared
                .pending()
                .map(|p| p.iter().collect())
                .unwrap_or_default(),
        };
        match &shape {
            Some(first) if *first != declared => {
                return Err(RequestRefusal::BadNegativeShape(
                    "the protocols declare different negative-response shapes",
                ));
            }
            Some(_) => {}
            None => shape = Some(declared),
        }
    }
    let shape = shape.ok_or(RequestRefusal::BadNegativeShape(
        "the variant declares no protocol",
    ))?;
    // The code follows the marker and any echoed SID.
    if usize::from(shape.code_at) < 1 + usize::from(shape.echoes_sid) {
        return Err(RequestRefusal::BadNegativeShape(
            "the code is placed on the marker or the echoed service identifier",
        ));
    }
    if shape.marker != 0x7F || !shape.echoes_sid || shape.code_at != 2 {
        return Err(RequestRefusal::BadNegativeShape(
            "only a 7F marker, the echoed service identifier and the code after it are supported",
        ));
    }
    if shape.pending != SUPPORTED_PENDING {
        return Err(RequestRefusal::BadNegativeShape(
            "the pending codes must be 0x78 alone, the one the link has the worker absorb",
        ));
    }
    Ok(())
}

/// Why a program cannot be run at all.
#[derive(Debug, thiserror::Error)]
pub enum RunRefusal {
    #[error("the VM cannot run the program: {0}")]
    Vm(#[source] VmError),
    #[error("the program is refused: {0}")]
    Program(#[from] ProgramError),
    /// The program lists more than one target, and a job has one link (ADR-325 item 8,
    /// ADR-409).
    #[error("the program lists {0} targets; one link is opened per job")]
    SeveralTargets(usize),
}

/// The checks of a program that need neither the declarations nor the permission: the VM's state
/// check, `Program::validate` and the several-targets refusal (ADR-409).
pub fn check_runnable(program: &Program) -> Result<(), RunRefusal> {
    // A program this VM cannot run must not reach the bus.
    Vm::new(program)
        .check_state(program)
        .map_err(RunRefusal::Vm)?;
    program.validate()?;
    // One link per job (ADR-324): a second target has no link to be served on (ADR-409).
    if program.targets.len() > 1 {
        return Err(RunRefusal::SeveralTargets(program.targets.len()));
    }
    Ok(())
}

/// The checks of what a program's instructions send, at `permission`: with a document's
/// `variant`, the negative-response shape of a program that send-receives and the services its
/// recovery plans send-receive, and then [`check_program`]. The error names the instruction.
pub fn check_requests(
    program: &Program,
    variant: Option<&EcuVariant<'_>>,
    permission: Permission,
) -> Result<(), (u32, RequestRefusal)> {
    if let Some(variant) = variant {
        let first = program
            .code
            .iter()
            .position(|op| matches!(op, Op::SendReceive { .. }));
        if let Some(pc) = first {
            check_negative_shape(variant)
                .map_err(|source| (u32::try_from(pc).unwrap_or(u32::MAX), source))?;
        }
        check_plans(program, variant)?;
    }
    check_program(program, variant, permission)
}

/// Why an offline kit cannot carry a procedure.
#[derive(Debug, thiserror::Error)]
pub enum KitProcedureRefusal {
    #[error(transparent)]
    Run(#[from] RunRefusal),
    #[error("instruction {pc} names what the document does not declare: {source}")]
    Undeclared {
        pc: u32,
        #[source]
        source: VmError,
    },
    #[error("the document does not declare a readable source: {0}")]
    Sources(#[from] TableError),
    #[error("the program reads flash blocks, and a kit carries no artifact")]
    NoArtifact,
    #[error("instruction {pc} is refused: {source}")]
    Request {
        pc: u32,
        #[source]
        source: RequestRefusal,
    },
    #[error("the document declares no usable link: {0}")]
    Link(#[source] LinkRefusal),
    /// It holds an HMI or record instruction, which only the server relays (ADR-340).
    #[error("the procedure needs the server")]
    NeedsServer,
    /// Its author declares it an actuator test, which never starts offline (ADR-558, ADR-576).
    #[error("the procedure is an actuator test")]
    ActuatorTest,
}

/// Whether an offline kit may carry the procedure `program` of a document whose variant is
/// `variant` (design 5.7.2, ADR-593): it can be run, it names only what the document declares,
/// it sends only what [`Permission::ReadOnly`] allows, in every build, the document declares the
/// link it runs on, and it needs no artifact, no server and no actuator. A link that
/// [`link::of_variant`] accepts is one the agent's link set-up accepts too.
pub fn check_kit_procedure(
    program: &Program,
    variant: &EcuVariant<'_>,
) -> Result<(), KitProcedureRefusal> {
    check_runnable(program)?;
    check_declarations(program, variant)
        .map_err(|(pc, source)| KitProcedureRefusal::Undeclared { pc, source })?;
    ServiceSources::from_variant(variant, program)?;
    if program
        .code
        .iter()
        .any(|op| matches!(op, Op::FlashBlock { .. }))
    {
        return Err(KitProcedureRefusal::NoArtifact);
    }
    check_requests(program, Some(variant), Permission::ReadOnly)
        .map_err(|(pc, source)| KitProcedureRefusal::Request { pc, source })?;
    link::of_variant(variant).map_err(KitProcedureRefusal::Link)?;
    // The kit's own rules, which a job the server delivers may break.
    if program.code.iter().any(|op| {
        matches!(
            op,
            Op::HmiRequest { .. } | Op::HmiRequestFromStack { .. } | Op::RecordInput { .. }
        )
    }) {
        return Err(KitProcedureRefusal::NeedsServer);
    }
    if program.actuator_test {
        return Err(KitProcedureRefusal::ActuatorTest);
    }
    Ok(())
}
