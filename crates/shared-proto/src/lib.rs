//! Protocol types shared by the server, agent, and worker.
//!
//! Design document sections: 5.1 job kinds / 5.3 handling disconnects / 9.5 capabilities /
//! 11.1 job instructions / 5.7.2 offline kit and offline token / 5.2 control channel messages (ADR-466) / 6.4 answer proof header names (ADR-504)
//!
//! These types are also used for worker IPC, so only fixed-width types are used.
//! `usize` / `isize` / `c_long` must not appear in public types (7.4).

use serde::{Deserialize, Serialize};

mod answer_proof;
mod approval;
pub use answer_proof::{
    BEGIN_RESULTS, COMPLETE_RESULTS, DOWNLOAD_RESULTS, NONCE_HEADER, PART_URL_RESULTS,
    PROOF_HEADER, SESSION_RESULTS, STATUS_RESULTS, UPGRADE_RESULTS,
};
pub use approval::{
    APPROVAL_TOKEN_VERSION, ApprovalRefusal, ApprovalToken, ApprovalTokenError, DEFAULT_LOCAL_PORT,
    MAX_APPROVAL_TOKEN_LEN, OnSiteDecision,
};
mod control;
pub use control::{
    AbiInterpretation, AgentEventKind, AgentEventMessage, AgentMessage, CLOSE_CODE_BINARY,
    CLOSE_CODE_GOING_AWAY, CLOSE_CODE_IDLE, CLOSE_CODE_PROTOCOL, CLOSE_CODE_REPLACED,
    CLOSE_CODE_REVOKED, CLOSE_CODE_TOO_BIG, CLOSE_CODES, CONTROL_PROTOCOL_VERSION,
    CONTROL_SUBPROTOCOL, CapabilitiesReport, ControlError, DEFAULT_HEARTBEAT_SECS,
    HEARTBEAT_MISSED_LIMIT, HmiRequestBody, LogUploadOutcome, MAX_CAPABILITY_SCHEMA_VERSIONS,
    MAX_CAPABILITY_TEXT_LEN, MAX_CAPABILITY_VCIS, MAX_CAPABILITY_WORKERS, MAX_CONTROL_MESSAGE_LEN,
    MAX_HEARTBEAT_SECS, MAX_PROGRESS_PERMILLE, MAX_RECONCILE_HELD_JOBS, MIN_HEARTBEAT_SECS,
    OfflineKitOutcome, ReportedMode, ReportedOs, ReportedPlatform, ReportedSigner, ReportedVci,
    ReportedWorker, ServerMessage, VciApi, VciReason, WorkerReason, close_reason,
};
mod instruction;
pub use instruction::{
    INSTRUCTION_VERSION, InstructionError, InstructionRejectReason, JOB_ID_LEN, JobInstruction,
    MAX_ARTIFACT_BYTES, MAX_DOCUMENT_BYTES, MAX_INSTRUCTION_LEN, MAX_STRING_LEN, is_canonical_uuid,
};
mod offline_kit;
pub use offline_kit::{
    MAX_KIT_RUNS, MAX_KIT_VALIDITY_SECS, MAX_OFFLINE_KIT_LEN, OFFLINE_KIT_VERSION, OfflineKit,
    OfflineKitError,
};
mod offline_token;
pub use offline_token::{
    MAX_OFFLINE_TOKEN_LEN, OFFLINE_TOKEN_VERSION, OfflineToken, OfflineTokenError,
};

pub const PROTOCOL_VERSION: u32 = 1;

// ---------------------------------------------------------------- Identifiers

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct JobId(pub String); // UUIDv7

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AgentId(pub String);

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct VciId(pub String); // Stable identifier from discovery results

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Vin(pub String);

/// Whether `text` is a well-formed VIN: 17 characters, each an ASCII digit or upper-case letter
/// other than I, O and Q. The agent's guards and the server's job creation apply this one rule
/// (ADR-261, ADR-262).
pub fn is_well_formed_vin(text: &str) -> bool {
    text.len() == 17
        && text.bytes().all(|b| {
            b.is_ascii_digit() || (b.is_ascii_uppercase() && !matches!(b, b'I' | b'O' | b'Q'))
        })
}

// ---------------------------------------------------------------- Jobs

/// Job kinds from 5.1.
///
/// The job instruction carries the kind in its postcard encoding, which numbers the variants
/// in declaration order: a new kind is a new body version, added at the end, and the order
/// never changes (ADR-461).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobKind {
    Acquire,
    MonitorSession,
    MonitorCapture,
    RunSequence,
    WriteSettings,
    Reprogram,
    /// Vehicle identification (design 16.3, ADR-327).
    Identify,
    /// A procedure its author declares an actuator test (design 5.1, ADR-558).
    ActuatorTest,
}

/// How a job is confirmed before it starts (design 6.3), the level a job instruction carries.
/// The variants' order is the instruction's layout; add new ones at the end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ConfirmationLevel {
    /// The operator is told.
    NotifyOnly,
    /// The job starts once a grace period has run out.
    GracePeriod,
    /// A person at the vehicle approves the job.
    OnSiteApproval,
    /// Two people approve the job.
    TwoPerson,
}

impl ConfirmationLevel {
    /// Every level, in the layout's order.
    pub const ALL: [ConfirmationLevel; 4] = [
        ConfirmationLevel::NotifyOnly,
        ConfirmationLevel::GracePeriod,
        ConfirmationLevel::OnSiteApproval,
        ConfirmationLevel::TwoPerson,
    ];

    /// The level's name in camelCase, as the server stores and answers it.
    pub fn name(self) -> &'static str {
        match self {
            ConfirmationLevel::NotifyOnly => "notifyOnly",
            ConfirmationLevel::GracePeriod => "gracePeriod",
            ConfirmationLevel::OnSiteApproval => "onSiteApproval",
            ConfirmationLevel::TwoPerson => "twoPerson",
        }
    }

    /// The level a name stands for, the reverse of [`ConfirmationLevel::name`].
    pub fn from_name(name: &str) -> Option<ConfirmationLevel> {
        ConfirmationLevel::ALL
            .into_iter()
            .find(|level| level.name() == name)
    }
}

// ---------------------------------------------------------------- Events

/// Agent -> server. Delivery is guaranteed via a sequence-numbered Outbox (5.3).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentEvent {
    pub agent_id: AgentId,
    pub seq: u64,
    pub body: EventBody,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum EventBody {
    /// Must-deliver event.
    JobStateChanged { job_id: JobId, state: JobState },
    /// Event that may be thinned out (5.4).
    Progress {
        job_id: JobId,
        permille: u16,
        phase: String,
    },
    /// HMI request (8.6). The response comes back as a command.
    HmiRequest {
        job_id: JobId,
        request_id: String,
        form: String,
    },
}

/// Corresponds to the state transitions in 5.6.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobState {
    // The variants' order is part of the agent's outcome record (postcard); add new ones at the end.
    Received,
    Precheck,
    Ready,
    Running,
    Verifying,
    AwaitingHmi,
    CancelRequested,
    Completed,
    /// `procedure_code` is the code the procedure gave when it ended itself as failed, with
    /// `code` [`FailureCode::Procedure`]: the procedure's code travels apart from the agent's
    /// own, so it never reads as one (5.6, ADR-475). It is 1 to [`MAX_PROCEDURE_CODE_LEN`]
    /// bytes of UTF-8 and is `None` for every other failure.
    Failed {
        code: FailureCode,
        detail: String,
        procedure_code: Option<String>,
    },
    Cancelled,
    Expired,
    PreconditionFailed {
        code: FailureCode,
        detail: String,
    },
    NeedsOnSiteRecovery {
        detail: String,
    },
}

/// The longest procedure code a `jobState` event carries (5.6): the bound `diag.fail`'s code
/// has in the IR.
pub const MAX_PROCEDURE_CODE_LEN: usize = 128;

impl JobState {
    /// The state's name in camelCase, as the control channel's `jobState` event spells it (5.2).
    pub fn wire_name(&self) -> &'static str {
        match self {
            JobState::Received => "received",
            JobState::Precheck => "precheck",
            JobState::Ready => "ready",
            JobState::Running => "running",
            JobState::Verifying => "verifying",
            JobState::AwaitingHmi => "awaitingHmi",
            JobState::CancelRequested => "cancelRequested",
            JobState::Completed => "completed",
            JobState::Failed { .. } => "failed",
            JobState::Cancelled => "cancelled",
            JobState::Expired => "expired",
            JobState::PreconditionFailed { .. } => "preconditionFailed",
            JobState::NeedsOnSiteRecovery { .. } => "needsOnSiteRecovery",
        }
    }

    /// The state a `jobState` event's name stands for, the reverse of [`JobState::wire_name`], or
    /// `None` for a name that is not one. A state that carries a payload comes back with an empty
    /// one (code [`FailureCode::Other`], empty detail, no procedure code): the name is all the
    /// lookup reads. The codec stays loose and keeps the name as the agent wrote it (5.2).
    pub fn from_wire_name(name: &str) -> Option<JobState> {
        Some(match name {
            "received" => JobState::Received,
            "precheck" => JobState::Precheck,
            "ready" => JobState::Ready,
            "running" => JobState::Running,
            "verifying" => JobState::Verifying,
            "awaitingHmi" => JobState::AwaitingHmi,
            "cancelRequested" => JobState::CancelRequested,
            "completed" => JobState::Completed,
            "failed" => JobState::Failed {
                code: FailureCode::Other,
                detail: String::new(),
                procedure_code: None,
            },
            "cancelled" => JobState::Cancelled,
            "expired" => JobState::Expired,
            "preconditionFailed" => JobState::PreconditionFailed {
                code: FailureCode::Other,
                detail: String::new(),
            },
            "needsOnSiteRecovery" => JobState::NeedsOnSiteRecovery {
                detail: String::new(),
            },
            _ => return None,
        })
    }

    /// Whether the state ends the job as 5.6 draws it: completed, failed, cancelled, expired,
    /// preconditionFailed and needsOnSiteRecovery. (The last one an operator's recovery may
    /// follow; the server treats it as an end that a later report may replace, ADR-481.)
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            JobState::Completed
                | JobState::Failed { .. }
                | JobState::Cancelled
                | JobState::Expired
                | JobState::PreconditionFailed { .. }
                | JobState::NeedsOnSiteRecovery { .. }
        )
    }

    /// The state as a `jobState` event of `job_id` for the control channel (5.2, 5.6). An empty
    /// `detail` is left out of the event rather than sent as an empty string.
    pub fn to_event_kind(&self, job_id: JobId) -> AgentEventKind {
        let (failure_code, procedure_code, detail) = match self {
            JobState::Failed {
                code,
                detail,
                procedure_code,
            } => (Some(code), procedure_code.clone(), Some(detail.clone())),
            JobState::PreconditionFailed { code, detail } => {
                (Some(code), None, Some(detail.clone()))
            }
            JobState::NeedsOnSiteRecovery { detail } => (None, None, Some(detail.clone())),
            _ => (None, None, None),
        };
        let detail = detail.filter(|detail| !detail.is_empty());
        AgentEventKind::JobState {
            job_id,
            state: self.wire_name().to_owned(),
            failure_code: failure_code.map(|code| code.wire_name().to_owned()),
            procedure_code,
            detail,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FailureCode {
    // The variants' order is part of the agent's outcome record (postcard); add new ones at the end.
    DeviceLocked,
    VehicleLocked,
    VinMismatch,
    VariantMismatch,
    PowerCondition,
    SignatureInvalid,
    LibraryLoadFailed,
    UnsupportedAbi,
    Runtime32BitMissing,
    CpuOrKernelNo32Bit,
    GatewayAuthExpired,
    TicketExpired,
    /// The procedure ended itself as failed (`diag.fail`); its own code is the `Failed`
    /// state's `procedure_code` (5.6, ADR-475).
    Procedure,
    /// The procedure ran into an error of its own: the VM refused an instruction, or the run
    /// reached its step limit (5.6, ADR-475).
    ProcedureError,
    /// The agent refused the job's data or program before sending anything (5.6, ADR-475).
    JobRefused,
    /// The link to the vehicle could not be opened (5.6, ADR-475).
    LinkNotOpened,
    /// An exchange with the vehicle failed. Asserts neither a fault of the vehicle nor of the
    /// diagnostic system; the communication log tells which (8.11, ADR-375, ADR-475).
    ExchangeFailed,
    /// A fault in the agent itself, or in the server for a job it ends itself (an instruction
    /// too large to send, ADR-476). The only code that asserts a fault on the diagnostic
    /// system's side (5.6, ADR-475).
    Internal,
    /// The agent refused the delivered command (5.3, ADR-476); the failure's detail is the agent's
    /// coarse reason.
    InstructionRejected,
    /// The job's instruction was signed by a key that is no longer the server's active one, so
    /// it is not sent again (5.3, ADR-462, ADR-476, ADR-591).
    InstructionKeyRetired,
    /// The agent refused the job because its operator is not one the agent allows: on the
    /// `personal` and `personalRemote` presets, any operator but the registered owner (5.3, 6.6,
    /// ADR-483). The job state carries no detail.
    OperatorNotAllowed,
    Other,
    /// The agent's resume of a held job found that the recorded instruction no longer verifies:
    /// a newer agent build refuses it (an unsupported version or a stricter body check), or the
    /// recorded envelope is damaged or was replaced (5.3, 5.6, ADR-513). The job state carries
    /// no detail; the reason goes to the agent's log only.
    ///
    /// Declared after `Other`: the agent's outcome record stores a `JobState` with its code in
    /// postcard, which encodes a variant by its position, so a new variant goes at the end.
    InstructionNoLongerVerifies,
    /// The server's own, never an agent's: on reconnection the agent's `reconcile` did not name
    /// a read-only job whose delivery it had acknowledged on an earlier connection, so the server
    /// ended the job as failed (5.3, ADR-520 item 4). The server also writes it on the
    /// `needsOnSiteRecovery` end it gives every other kind under the same rule, which marks that
    /// end as final.
    NotHeldByAgent,
    /// An actuator test was interrupted, by a lost path, a host error or a panic, and every IO
    /// control and routine it held was given back (5.6, ADR-605). Declared last, as above.
    InterruptedOutputsReturned,
}

impl FailureCode {
    /// The code's name in camelCase, as the control channel's `failureCode` spells it (5.2).
    pub fn wire_name(&self) -> &'static str {
        match self {
            FailureCode::DeviceLocked => "deviceLocked",
            FailureCode::VehicleLocked => "vehicleLocked",
            FailureCode::VinMismatch => "vinMismatch",
            FailureCode::VariantMismatch => "variantMismatch",
            FailureCode::PowerCondition => "powerCondition",
            FailureCode::SignatureInvalid => "signatureInvalid",
            FailureCode::LibraryLoadFailed => "libraryLoadFailed",
            FailureCode::UnsupportedAbi => "unsupportedAbi",
            FailureCode::Runtime32BitMissing => "runtime32BitMissing",
            FailureCode::CpuOrKernelNo32Bit => "cpuOrKernelNo32Bit",
            FailureCode::GatewayAuthExpired => "gatewayAuthExpired",
            FailureCode::TicketExpired => "ticketExpired",
            FailureCode::Procedure => "procedure",
            FailureCode::ProcedureError => "procedureError",
            FailureCode::JobRefused => "jobRefused",
            FailureCode::LinkNotOpened => "linkNotOpened",
            FailureCode::ExchangeFailed => "exchangeFailed",
            FailureCode::Internal => "internal",
            FailureCode::InstructionRejected => "instructionRejected",
            FailureCode::InstructionKeyRetired => "instructionKeyRetired",
            FailureCode::OperatorNotAllowed => "operatorNotAllowed",
            FailureCode::InstructionNoLongerVerifies => "instructionNoLongerVerifies",
            FailureCode::NotHeldByAgent => "notHeldByAgent",
            FailureCode::InterruptedOutputsReturned => "interruptedOutputsReturned",
            FailureCode::Other => "other",
        }
    }

    /// The code a `failureCode` name stands for, the reverse of [`FailureCode::wire_name`], or
    /// `None` for a name that is not one (5.2).
    pub fn from_wire_name(name: &str) -> Option<FailureCode> {
        Some(match name {
            "deviceLocked" => FailureCode::DeviceLocked,
            "vehicleLocked" => FailureCode::VehicleLocked,
            "vinMismatch" => FailureCode::VinMismatch,
            "variantMismatch" => FailureCode::VariantMismatch,
            "powerCondition" => FailureCode::PowerCondition,
            "signatureInvalid" => FailureCode::SignatureInvalid,
            "libraryLoadFailed" => FailureCode::LibraryLoadFailed,
            "unsupportedAbi" => FailureCode::UnsupportedAbi,
            "runtime32BitMissing" => FailureCode::Runtime32BitMissing,
            "cpuOrKernelNo32Bit" => FailureCode::CpuOrKernelNo32Bit,
            "gatewayAuthExpired" => FailureCode::GatewayAuthExpired,
            "ticketExpired" => FailureCode::TicketExpired,
            "procedure" => FailureCode::Procedure,
            "procedureError" => FailureCode::ProcedureError,
            "jobRefused" => FailureCode::JobRefused,
            "linkNotOpened" => FailureCode::LinkNotOpened,
            "exchangeFailed" => FailureCode::ExchangeFailed,
            "internal" => FailureCode::Internal,
            "instructionRejected" => FailureCode::InstructionRejected,
            "instructionKeyRetired" => FailureCode::InstructionKeyRetired,
            "operatorNotAllowed" => FailureCode::OperatorNotAllowed,
            "instructionNoLongerVerifies" => FailureCode::InstructionNoLongerVerifies,
            "notHeldByAgent" => FailureCode::NotHeldByAgent,
            "interruptedOutputsReturned" => FailureCode::InterruptedOutputsReturned,
            "other" => FailureCode::Other,
            _ => return None,
        })
    }
}

#[cfg(test)]
mod vin_tests {
    use super::is_well_formed_vin;

    #[test]
    fn a_vin_is_17_digits_or_upper_case_letters_without_i_o_and_q() {
        assert!(is_well_formed_vin("1HGCM82633A004352"));
        for bad in [
            "",
            "1HGCM82633A00435",
            "1HGCM82633A0043521",
            "1hgcm82633a004352",
            "1HGCM82633A00435I",
            "1HGCM82633A00435O",
            "1HGCM82633A00435Q",
            "1HGCM82633A00435-",
            "1HGCM82633A00435\u{e9}",
        ] {
            assert!(!is_well_formed_vin(bad), "{bad:?}");
        }
    }
}

#[cfg(test)]
mod wire_name_tests {
    use super::{FailureCode, JobState};

    // J1: every state and failure code reads back from its own wire name, and only the ends
    // are terminal.
    #[test]
    fn every_job_state_name_reads_back_and_only_the_ends_are_terminal() {
        let states: [(JobState, bool); 13] = [
            (JobState::Received, false),
            (JobState::Precheck, false),
            (JobState::Ready, false),
            (JobState::Running, false),
            (JobState::Verifying, false),
            (JobState::AwaitingHmi, false),
            (JobState::CancelRequested, false),
            (JobState::Completed, true),
            (
                JobState::Failed {
                    code: FailureCode::Other,
                    detail: "d".to_owned(),
                    procedure_code: None,
                },
                true,
            ),
            (JobState::Cancelled, true),
            (JobState::Expired, true),
            (
                JobState::PreconditionFailed {
                    code: FailureCode::Other,
                    detail: "d".to_owned(),
                },
                true,
            ),
            (
                JobState::NeedsOnSiteRecovery {
                    detail: "d".to_owned(),
                },
                true,
            ),
        ];
        for (state, terminal) in states {
            let back = JobState::from_wire_name(state.wire_name())
                .unwrap_or_else(|| panic!("{}", state.wire_name()));
            assert_eq!(back.wire_name(), state.wire_name());
            assert_eq!(back.is_terminal(), terminal, "{}", state.wire_name());
            assert_eq!(state.is_terminal(), terminal);
        }
        for bad in ["", "Received", "RUNNING", "run", "running ", "progress"] {
            assert!(JobState::from_wire_name(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn every_failure_code_name_reads_back() {
        use FailureCode::*;
        let codes = [
            DeviceLocked,
            VehicleLocked,
            VinMismatch,
            VariantMismatch,
            PowerCondition,
            SignatureInvalid,
            LibraryLoadFailed,
            UnsupportedAbi,
            Runtime32BitMissing,
            CpuOrKernelNo32Bit,
            GatewayAuthExpired,
            TicketExpired,
            Procedure,
            ProcedureError,
            JobRefused,
            LinkNotOpened,
            ExchangeFailed,
            Internal,
            InstructionRejected,
            InstructionKeyRetired,
            OperatorNotAllowed,
            Other,
            InstructionNoLongerVerifies,
            NotHeldByAgent,
            InterruptedOutputsReturned,
        ];
        // A new variant fails to compile here until it is in the list above.
        for code in &codes {
            match code {
                DeviceLocked
                | VehicleLocked
                | VinMismatch
                | VariantMismatch
                | PowerCondition
                | SignatureInvalid
                | LibraryLoadFailed
                | UnsupportedAbi
                | Runtime32BitMissing
                | CpuOrKernelNo32Bit
                | GatewayAuthExpired
                | TicketExpired
                | Procedure
                | ProcedureError
                | JobRefused
                | LinkNotOpened
                | ExchangeFailed
                | Internal
                | InstructionRejected
                | InstructionKeyRetired
                | OperatorNotAllowed
                | Other
                | InstructionNoLongerVerifies
                | NotHeldByAgent
                | InterruptedOutputsReturned => {}
            }
            assert_eq!(
                FailureCode::from_wire_name(code.wire_name()).as_ref(),
                Some(code)
            );
        }
        // O12: the operator refusal's wire name.
        assert_eq!(
            FailureCode::OperatorNotAllowed.wire_name(),
            "operatorNotAllowed"
        );
        assert_eq!(
            FailureCode::InstructionNoLongerVerifies.wire_name(),
            "instructionNoLongerVerifies"
        );
        assert_eq!(FailureCode::NotHeldByAgent.wire_name(), "notHeldByAgent");
        assert_eq!(
            FailureCode::InterruptedOutputsReturned.wire_name(),
            "interruptedOutputsReturned"
        );
        assert!(FailureCode::from_wire_name("Procedure").is_none());
        assert!(FailureCode::from_wire_name("").is_none());
    }

    /// The agent's outcome record keeps a `JobState` in postcard, which encodes a variant by its
    /// position: an old record must read back as the state it was written as.
    #[test]
    fn the_encoded_variant_positions_of_the_job_state_and_its_codes_are_fixed() {
        use FailureCode::*;
        // In the order of the declaration; a new code is appended, never inserted.
        let codes = [
            DeviceLocked,
            VehicleLocked,
            VinMismatch,
            VariantMismatch,
            PowerCondition,
            SignatureInvalid,
            LibraryLoadFailed,
            UnsupportedAbi,
            Runtime32BitMissing,
            CpuOrKernelNo32Bit,
            GatewayAuthExpired,
            TicketExpired,
            Procedure,
            ProcedureError,
            JobRefused,
            LinkNotOpened,
            ExchangeFailed,
            Internal,
            InstructionRejected,
            InstructionKeyRetired,
            OperatorNotAllowed,
            Other,
            InstructionNoLongerVerifies,
            NotHeldByAgent,
            InterruptedOutputsReturned,
        ];
        for (index, code) in codes.iter().enumerate() {
            let bytes = postcard::to_allocvec(code).expect("encode");
            assert_eq!(
                bytes,
                [u8::try_from(index).expect("fewer than 256 failure codes")],
                "{}",
                code.wire_name()
            );
            assert_eq!(&postcard::from_bytes::<FailureCode>(&bytes).unwrap(), code);
        }
        let failed = |code| JobState::Failed {
            code,
            detail: String::new(),
            procedure_code: None,
        };
        let states = [
            (JobState::Received, 0),
            (JobState::Precheck, 1),
            (JobState::Ready, 2),
            (JobState::Running, 3),
            (JobState::Verifying, 4),
            (JobState::AwaitingHmi, 5),
            (JobState::CancelRequested, 6),
            (JobState::Completed, 7),
            (failed(Other), 8),
            (JobState::Cancelled, 9),
            (JobState::Expired, 10),
            (
                JobState::PreconditionFailed {
                    code: Other,
                    detail: String::new(),
                },
                11,
            ),
            (
                JobState::NeedsOnSiteRecovery {
                    detail: String::new(),
                },
                12,
            ),
        ];
        for (state, index) in states {
            let bytes = postcard::to_allocvec(&state).expect("encode");
            assert_eq!(bytes[0], index, "{}", state.wire_name());
        }
        // The failed state with the newest code: the state's index, the code's index, no detail.
        let bytes = postcard::to_allocvec(&failed(InstructionNoLongerVerifies)).unwrap();
        assert_eq!(bytes[..2], [8, 22]);
    }
}
