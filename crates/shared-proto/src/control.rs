//! The messages of the control channel between the agent and the server.
//!
//! Design document sections: 5.2 communication channels / 5.3 handling disconnections /
//! 14.1 keeping WebSockets alive. ADR-466 fixes the channel; `api/asyncapi.yaml` (`agentControl`)
//! describes it message by message, and the tests here parse its examples.
//!
//! Every message is one JSON object in one text frame. Its `type` is the asyncapi message name
//! and the other properties are camelCase. No message carries an agent ID: the server takes it
//! from the session that opened the connection (ADR-466). These types are the wire form only;
//! [`AgentEvent`](crate::AgentEvent) stays the in-process event type.

use serde::{Deserialize, Serialize};

use crate::{InstructionRejectReason, JobId};

/// The WebSocket subprotocol of this version of the channel. An upgrade that does not offer it
/// is refused (ADR-466).
pub const CONTROL_SUBPROTOCOL: &str = "ngr-control.v1";

/// The longest message, in bytes of its JSON text, in either direction (ADR-466). A full job
/// command (a 64 KiB envelope in base64) is about 87.6 KiB.
pub const MAX_CONTROL_MESSAGE_LEN: usize = 128 * 1024;

/// The heartbeat interval the server names in `hello` unless configured otherwise (14.1).
pub const DEFAULT_HEARTBEAT_SECS: u32 = 20;

/// The shortest and the longest heartbeat interval `hello` may name. The longest is the idle
/// timeout commonly met at a load balancer or proxy (60 seconds): a longer interval could not
/// keep such a connection open (14.1).
pub const MIN_HEARTBEAT_SECS: u32 = 1;
pub const MAX_HEARTBEAT_SECS: u32 = 60;

/// The most jobs one `reconcile` names (ADR-520 item 2): as many job IDs, each a UUID, stay far
/// below [`MAX_CONTROL_MESSAGE_LEN`].
pub const MAX_RECONCILE_HELD_JOBS: usize = 1024;

/// The control channel's version, which `capabilities` reports as `protocolVersion`: 1 for
/// [`CONTROL_SUBPROTOCOL`] (ADR-521 item 2).
pub const CONTROL_PROTOCOL_VERSION: u32 = 1;

/// The bounds of a `capabilities` report (ADR-521 item 4): the most VCIs, workers and IR schema
/// versions it lists, and the longest string it holds, in bytes.
pub const MAX_CAPABILITY_VCIS: usize = 64;
pub const MAX_CAPABILITY_WORKERS: usize = 16;
pub const MAX_CAPABILITY_SCHEMA_VERSIONS: usize = 16;
pub const MAX_CAPABILITY_TEXT_LEN: usize = 256;

/// The largest value of `progressPermille`.
pub const MAX_PROGRESS_PERMILLE: u16 = 1000;

/// How many intervals without any frame a side waits before it closes the connection (14.1).
pub const HEARTBEAT_MISSED_LIMIT: u32 = 3;

/// The standard close codes the two sides send (RFC 6455 section 7.4.1): the sender is stopping,
/// a protocol violation, a frame of a kind the channel does not take, and a message over the
/// limit (ADR-466, ADR-471).
pub const CLOSE_CODE_GOING_AWAY: u16 = 1001;
pub const CLOSE_CODE_PROTOCOL: u16 = 1002;
pub const CLOSE_CODE_BINARY: u16 = 1003;
pub const CLOSE_CODE_TOO_BIG: u16 = 1009;

/// The application close code with which the server ends a connection that a newer connection
/// of the same agent replaced (ADR-466).
pub const CLOSE_CODE_REPLACED: u16 = 4001;

/// The application close code with which the server ends a connection of an agent whose key was
/// revoked, or whose session ended (ADR-466 item 5, ADR-468).
pub const CLOSE_CODE_REVOKED: u16 = 4002;

/// The application close code with which either side ends a connection that has seen no frame of
/// any kind for [`HEARTBEAT_MISSED_LIMIT`] heartbeat intervals (14.1).
pub const CLOSE_CODE_IDLE: u16 = 4003;

/// Every close code the server itself sends, each with its own reason word in [`close_reason`].
pub const CLOSE_CODES: [u16; 7] = [
    CLOSE_CODE_GOING_AWAY,
    CLOSE_CODE_PROTOCOL,
    CLOSE_CODE_BINARY,
    CLOSE_CODE_TOO_BIG,
    CLOSE_CODE_REPLACED,
    CLOSE_CODE_REVOKED,
    CLOSE_CODE_IDLE,
];

/// The reason text a Close frame carries for `code`: one fixed word per code, never anything the
/// peer sent. Both sides use this table, so a reason says the same thing in either direction. A
/// code the table does not know gets `closed`.
pub fn close_reason(code: u16) -> &'static str {
    match code {
        CLOSE_CODE_GOING_AWAY => "stopping",
        CLOSE_CODE_PROTOCOL => "protocol",
        CLOSE_CODE_BINARY => "binary",
        CLOSE_CODE_TOO_BIG => "too big",
        CLOSE_CODE_REPLACED => "replaced",
        CLOSE_CODE_REVOKED => "revoked",
        CLOSE_CODE_IDLE => "idle",
        _ => "closed",
    }
}

/// A message could not be read or written.
#[derive(Debug, thiserror::Error)]
pub enum ControlError {
    /// The text is longer than [`MAX_CONTROL_MESSAGE_LEN`].
    #[error("a control message is at most {MAX_CONTROL_MESSAGE_LEN} bytes")]
    TooLarge,
    /// The text is not a message of this version: not JSON, no known `type` for the direction,
    /// a property of the wrong form, a missing required property or a property the message
    /// does not have. The connection is closed.
    #[error("not a control message of this version")]
    Malformed(#[source] serde_json::Error),
    /// The text is not a message of this version, for a reason that has no parser error: an
    /// unknown property or an unknown `type`. The connection is closed.
    #[error("not a control message of this version: {0}")]
    Refused(&'static str),
    /// A number is outside the range its property allows.
    #[error("{0} is out of range")]
    OutOfRange(&'static str),
}

impl ControlError {
    /// The close code with which a side ends a connection whose text did not decode: 1009 for a
    /// message over the limit, 1002 for anything else (ADR-466, ADR-471).
    pub fn close_code(&self) -> u16 {
        match self {
            ControlError::TooLarge => CLOSE_CODE_TOO_BIG,
            ControlError::Malformed(_) | ControlError::Refused(_) | ControlError::OutOfRange(_) => {
                CLOSE_CODE_PROTOCOL
            }
        }
    }
}

/// A message the server sends to the agent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ServerMessage {
    /// First frame of every connection: the interval at which the agent sends `heartbeat`.
    Hello {
        heartbeat_secs: u32,
    },
    /// A signed job instruction (5.3, ADR-461). `signed_job` is the base64 of one envelope.
    JobCommand {
        command_id: String,
        /// `None` when the property is missing or is not a string. The agent's gate then
        /// answers `commandRejected` with the reason `malformed`, so the command is settled
        /// (ADR-466); a message without `commandId` cannot be, and closes the connection.
        #[serde(
            default,
            deserialize_with = "lenient_string",
            skip_serializing_if = "Option::is_none"
        )]
        signed_job: Option<String>,
    },
    CancelCommand {
        job_id: JobId,
    },
    HmiResponse {
        job_id: JobId,
        request_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        values: Option<serde_json::Map<String, serde_json::Value>>,
    },
    SeedKeyResponse {
        job_id: JobId,
        request_id: String,
        /// base64.
        key: String,
    },
    /// Every event up to and including `seq` is stored (5.3, ADR-478).
    EventAck {
        seq: u64,
    },
    /// An operator asked for the log of one job and generation; the agent sends it over the data
    /// channel if it holds the job (8.11, ADR-508). The job and generation are the whole identity
    /// of the request: there is no command ID, and the answer is the same each time.
    LogUploadCommand {
        job_id: JobId,
        generation: u64,
    },
    /// An offline kit to hold (5.7.2, ADR-593), with the offline token that comes with it
    /// (ADR-612). The agent answers `offlineKitAnswer`.
    OfflineKit {
        /// The kit's ID, a canonical UUID, by which the answer names it.
        kit_id: String,
        /// base64 of the kit's signed envelope. `None` when the property is missing or is not a
        /// string, which the agent answers as `malformed`.
        #[serde(
            default,
            deserialize_with = "lenient_string",
            skip_serializing_if = "Option::is_none"
        )]
        kit: Option<String>,
        /// base64 of the token's signed envelope. `None` as for `kit`, answered `tokenRefused`.
        #[serde(
            default,
            deserialize_with = "lenient_string",
            skip_serializing_if = "Option::is_none"
        )]
        offline_token: Option<String>,
    },
    /// The echo of the agent's heartbeat.
    Heartbeat,
}

fn lenient_string<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Ok(match serde_json::Value::deserialize(d)? {
        serde_json::Value::String(s) => Some(s),
        _ => None,
    })
}

/// A message the agent sends to the server.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum AgentMessage {
    /// The job command was accepted; settles its delivery.
    CommandAck {
        command_id: String,
    },
    /// The job command was refused; settles its delivery (5.3, ADR-461, ADR-466).
    CommandRejected {
        command_id: String,
        reason: InstructionRejectReason,
    },
    AgentEvent(AgentEventMessage),
    Heartbeat,
    /// The jobs the agent holds, sent once the server has acknowledged the outbox up to the
    /// highest number appended when the list was taken (5.3, ADR-520). A job's state never
    /// travels here: only the outbox's `jobState` events carry it.
    Reconcile {
        held_jobs: Vec<JobId>,
    },
    /// What the agent can run (9.5, ADR-521): sent right after `hello` on every connection and
    /// again on that connection whenever it changes. Only the latest one means anything.
    Capabilities(CapabilitiesReport),
    /// What the agent did with a `logUploadCommand` (8.11, ADR-508).
    LogUploadAnswer {
        job_id: JobId,
        generation: u64,
        outcome: LogUploadOutcome,
    },
    /// Whether the agent holds an `offlineKit` (5.7.2, ADR-612).
    OfflineKitAnswer {
        kit_id: String,
        outcome: OfflineKitOutcome,
    },
}

/// What an agent answers to an `offlineKit`: it holds the kit, or why it refused it. A refused
/// kit changes nothing the agent held before.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OfflineKitOutcome {
    /// Every document was fetched and the kit is held.
    Accepted,
    /// The kit's envelope or body cannot be read, or is not the kit the message names.
    Malformed,
    UnsupportedVersion,
    UnknownKey,
    BadSignature,
    NotForThisAgent,
    /// The offline token does not verify, or is not the one of this kit.
    TokenRefused,
    /// The kit had expired when it arrived.
    Expired,
    /// The kit is not issued later than the held one (ADR-594).
    Stale,
    PresetTakesNoKit,
    OperatorNotAllowed,
    /// A document or the plan of the kit could not be fetched, or does not hash to its name.
    DocumentUnavailable,
    NotReadOnly,
    NeedsServer,
    ActuatorTest,
    /// The agent's kit store or issue-time mark cannot be read or written.
    StoreFailed,
}

/// What an agent answers to a `logUploadCommand` (ADR-508 item 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LogUploadOutcome {
    /// The log's bytes up to its last complete line are in the agent's upload ledger, durably.
    Queued,
    /// The agent's received-jobs ledger holds no such job at that generation.
    UnknownJob,
    /// There is no log file for the job, or the file has no complete line.
    NoLog,
    /// A run holds the log's writer lock now.
    Busy,
    /// The log is over the largest object the data channel takes.
    TooLarge,
}

/// An event, with its place in the agent's outbox when it is one that must be delivered (5.3,
/// ADR-478). The properties of the [`AgentEventKind`] sit beside `seq` in the same object.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentEventMessage {
    /// The event's number in the agent's outbox: at least 1 and contiguous per agent ID. Present
    /// on every kind but `progress`, which is never stored or resent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    /// Device time, for reference only (16.3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occurred_at_agent: Option<String>,
    #[serde(flatten)]
    pub event: AgentEventKind,
}

/// What happened, selected by the object's `kind`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum AgentEventKind {
    JobState {
        job_id: JobId,
        /// The state's name from 5.6 in camelCase.
        state: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        failure_code: Option<String>,
        /// The procedure's own code, with failure code `procedure` (5.6, ADR-475).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        procedure_code: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    Progress {
        job_id: JobId,
        progress_permille: u16,
        phase: String,
    },
    HmiRequest {
        job_id: JobId,
        hmi_request: HmiRequestBody,
    },
    /// A person at the vehicle approved or refused a job that waited for it (6.3, ADR-559).
    OnSiteDecision {
        job_id: JobId,
        /// The operator the approval token named.
        operator_id: String,
        /// False for a refusal.
        approved: bool,
        /// When the agent took the decision: its device time, a date-time (16.3).
        decided_at: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HmiRequestBody {
    pub request_id: String,
    /// Record template or HMI form.
    pub template_id: String,
}

/// The agent's capabilities (9.5, ADR-521 item 2). Extension schema versions, direct monitoring,
/// offline execution and held state are not reported yet; the server reads them as none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapabilitiesReport {
    /// The agent's package version.
    pub agent_version: String,
    /// [`CONTROL_PROTOCOL_VERSION`].
    pub protocol_version: u32,
    pub platform: ReportedPlatform,
    pub workers: Vec<ReportedWorker>,
    pub vcis: Vec<ReportedVci>,
    pub ir_schema_versions: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReportedPlatform {
    pub os: ReportedOs,
    /// The host's architecture, not the agent build's (7.1.2), as Rust names it (`x86_64`,
    /// `aarch64`, `x86`, `arm`).
    pub native_arch: String,
    /// The agent build runs under emulation (7.1.2).
    pub emulated: bool,
    pub mode: ReportedMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReportedOs {
    Windows,
    Linux,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReportedMode {
    User,
    Device,
}

/// The API a worker service implements, or a VCI's library: J2534 v04.04 or the D-PDU API.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VciApi {
    #[serde(rename = "j2534_0404")]
    J2534V0404,
    #[serde(rename = "iso22900")]
    Iso22900,
}

/// One worker service for one ABI, judged from its files (ADR-521 item 2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReportedWorker {
    pub service: VciApi,
    /// The ABI's name (`win-x64`, `linux-armhf`, ...; design 7.3).
    pub abi: String,
    pub available: bool,
    /// Present exactly when `available` is false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<WorkerReason>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WorkerReason {
    /// The worker binary is not in the `workers` directory.
    WorkerMissing,
    /// The ABI's program loader is missing (a 32-bit ABI on a 64-bit Linux host).
    RuntimeMissing,
}

/// One VCI the registration sources name, judged by the pre-load check (ADR-521 item 2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReportedVci {
    /// The VCI's name, as a job's `vciId` names it.
    pub vci_id: String,
    pub standard: VciApi,
    /// The ABI the library's header names; absent when it names none the agent knows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abi: Option<String>,
    /// Absent with `abi`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abi_interpretation: Option<AbiInterpretation>,
    pub loadable: bool,
    /// Why the VCI is not loadable, or what user mode loads it despite.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<VciReason>,
    /// The signer of a library whose signature the system trusts (7.2, ADR-278 item 3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signer: Option<ReportedSigner>,
}

/// The ABI interpretation category of 7.1.2.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AbiInterpretation {
    /// Defined by the standard (J2534 on Windows).
    Standard,
    /// Defined by this software (J2534 on Linux; 7.1.1).
    ProductDefined,
    /// Not specified by the standard; inferred (ARM; 7.1.2).
    Inferred,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VciReason {
    /// The name does not resolve to a library.
    Unresolved,
    /// Both APIs' registration sources name it.
    Ambiguous,
    /// The library's header names no ABI the agent knows.
    UnknownAbi,
    /// The worker for the library's ABI is not available.
    WorkerUnavailable,
    /// The writability check found a path others can write (7.2).
    Writable,
    /// The library carries a signature the system does not accept (7.2).
    InvalidSignature,
    /// The library could not be read.
    Unreadable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReportedSigner {
    /// The signer certificate's simple display name.
    pub subject: String,
    /// SHA-256 of the signer certificate, 64 upper-case hex digits.
    pub sha256: String,
}

impl CapabilitiesReport {
    /// Refuses a report outside the bounds of ADR-521 item 4, or one whose `reason`s do not
    /// match its `available` flags.
    fn check(&self) -> Result<(), ControlError> {
        let text_ok = |text: &str| text.len() <= MAX_CAPABILITY_TEXT_LEN;
        if !text_ok(&self.agent_version) || !text_ok(&self.platform.native_arch) {
            return Err(ControlError::OutOfRange("capabilities text"));
        }
        if self.workers.len() > MAX_CAPABILITY_WORKERS {
            return Err(ControlError::OutOfRange("workers"));
        }
        if self.vcis.len() > MAX_CAPABILITY_VCIS {
            return Err(ControlError::OutOfRange("vcis"));
        }
        if self.ir_schema_versions.len() > MAX_CAPABILITY_SCHEMA_VERSIONS {
            return Err(ControlError::OutOfRange("irSchemaVersions"));
        }
        for worker in &self.workers {
            if !text_ok(&worker.abi) {
                return Err(ControlError::OutOfRange("capabilities text"));
            }
            if worker.available == worker.reason.is_some() {
                return Err(ControlError::Refused("worker reason"));
            }
        }
        for vci in &self.vcis {
            let texts = [Some(vci.vci_id.as_str()), vci.abi.as_deref()]
                .into_iter()
                .flatten()
                .chain(
                    vci.signer
                        .iter()
                        .flat_map(|signer| [signer.subject.as_str(), signer.sha256.as_str()]),
                );
            if texts.into_iter().any(|text| !text_ok(text)) {
                return Err(ControlError::OutOfRange("capabilities text"));
            }
            if vci.abi.is_some() != vci.abi_interpretation.is_some() {
                return Err(ControlError::Refused("abi without interpretation"));
            }
            if !vci.loadable && vci.reason.is_none() {
                return Err(ControlError::Refused("vci reason"));
            }
        }
        Ok(())
    }
}

/// The properties each message of each direction may have, besides `type`. Serde cannot refuse
/// unknown properties on an internally tagged enum or a flattened one, so the check is made on
/// the parsed object before the typed read (ADR-466 item 8).
fn allowed(direction: Direction, ty: &str) -> Option<&'static [&'static str]> {
    use Direction::{ToAgent, ToServer};
    Some(match (direction, ty) {
        (ToAgent, "hello") => &["heartbeatSecs"],
        (ToAgent, "jobCommand") => &["commandId", "signedJob"],
        (ToAgent, "cancelCommand") => &["jobId"],
        (ToAgent, "hmiResponse") => &["jobId", "requestId", "values"],
        (ToAgent, "seedKeyResponse") => &["jobId", "requestId", "key"],
        (ToAgent, "eventAck") => &["seq"],
        (ToAgent, "logUploadCommand") => &["jobId", "generation"],
        (ToServer, "commandAck") => &["commandId"],
        (ToServer, "commandRejected") => &["commandId", "reason"],
        (ToServer, "reconcile") => &["heldJobs"],
        (ToServer, "logUploadAnswer") => &["jobId", "generation", "outcome"],
        (ToAgent, "offlineKit") => &["kitId", "kit", "offlineToken"],
        (ToServer, "offlineKitAnswer") => &["kitId", "outcome"],
        (ToServer, "capabilities") => &[
            "agentVersion",
            "protocolVersion",
            "platform",
            "workers",
            "vcis",
            "irSchemaVersions",
        ],
        (_, "heartbeat") => &[],
        // The properties of `agentEvent` depend on its `kind`; see `check_keys`.
        (ToServer, "agentEvent") => &["seq", "occurredAtAgent", "kind"],
        _ => return None,
    })
}

const EVENT_KIND_KEYS: [(&str, &[&str]); 4] = [
    (
        "jobState",
        &["jobId", "state", "failureCode", "procedureCode", "detail"],
    ),
    ("progress", &["jobId", "progressPermille", "phase"]),
    ("hmiRequest", &["jobId", "hmiRequest"]),
    (
        "onSiteDecision",
        &["jobId", "operatorId", "approved", "decidedAt"],
    ),
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Direction {
    ToAgent,
    ToServer,
}

fn check_keys(direction: Direction, text: &str) -> Result<serde_json::Value, ControlError> {
    let value: serde_json::Value = serde_json::from_str(text).map_err(ControlError::Malformed)?;
    let object = value
        .as_object()
        .ok_or(ControlError::Refused("not an object"))?;
    let ty = object
        .get("type")
        .and_then(|t| t.as_str())
        .ok_or(ControlError::Refused("no type"))?;
    let keys = allowed(direction, ty).ok_or(ControlError::Refused("unknown type"))?;
    let extra: &[&str] = if ty == "agentEvent" {
        match object.get("kind").and_then(|k| k.as_str()) {
            Some(kind) => EVENT_KIND_KEYS
                .iter()
                .find(|(name, _)| *name == kind)
                .map(|(_, keys)| *keys)
                .ok_or(ControlError::Refused("unknown kind"))?,
            None => &[],
        }
    } else {
        &[]
    };
    for key in object.keys() {
        if key != "type" && !keys.contains(&key.as_str()) && !extra.contains(&key.as_str()) {
            return Err(ControlError::Refused("unknown property"));
        }
    }
    // An absent number is the only way to say "none"; a null would read as absent.
    if object.get("seq").is_some_and(|seq| seq.is_null()) {
        return Err(ControlError::Refused("seq is null"));
    }
    Ok(value)
}

fn decode<T: serde::de::DeserializeOwned>(
    direction: Direction,
    text: &str,
) -> Result<T, ControlError> {
    if text.len() > MAX_CONTROL_MESSAGE_LEN {
        return Err(ControlError::TooLarge);
    }
    let value = check_keys(direction, text)?;
    serde_json::from_value(value).map_err(ControlError::Malformed)
}

fn encode<T: Serialize>(message: &T) -> Result<String, ControlError> {
    let text = serde_json::to_string(message).map_err(ControlError::Malformed)?;
    if text.len() > MAX_CONTROL_MESSAGE_LEN {
        return Err(ControlError::TooLarge);
    }
    Ok(text)
}

fn check_secs(secs: u32) -> Result<(), ControlError> {
    if (MIN_HEARTBEAT_SECS..=MAX_HEARTBEAT_SECS).contains(&secs) {
        Ok(())
    } else {
        Err(ControlError::OutOfRange("heartbeatSecs"))
    }
}

fn check_kit_id(kit_id: &str) -> Result<(), ControlError> {
    if crate::is_canonical_uuid(kit_id) {
        Ok(())
    } else {
        Err(ControlError::Refused("kitId is not a canonical UUID"))
    }
}

fn check_permille(permille: u16) -> Result<(), ControlError> {
    if permille <= MAX_PROGRESS_PERMILLE {
        Ok(())
    } else {
        Err(ControlError::OutOfRange("progressPermille"))
    }
}

impl ServerMessage {
    /// Reads one text frame. Any error closes the connection.
    pub fn decode(text: &str) -> Result<Self, ControlError> {
        let message: Self = decode(Direction::ToAgent, text)?;
        message.check()?;
        Ok(message)
    }

    /// Writes one text frame, refusing one over the limit or out of range.
    pub fn encode(&self) -> Result<String, ControlError> {
        self.check()?;
        encode(self)
    }

    fn check(&self) -> Result<(), ControlError> {
        match self {
            Self::Hello { heartbeat_secs } => check_secs(*heartbeat_secs),
            Self::OfflineKit { kit_id, .. } => check_kit_id(kit_id),
            _ => Ok(()),
        }
    }
}

impl AgentMessage {
    /// Reads one text frame. Any error closes the connection.
    pub fn decode(text: &str) -> Result<Self, ControlError> {
        let message: Self = decode(Direction::ToServer, text)?;
        message.check()?;
        Ok(message)
    }

    /// Writes one text frame, refusing one over the limit or out of range.
    pub fn encode(&self) -> Result<String, ControlError> {
        self.check()?;
        encode(self)
    }

    fn check(&self) -> Result<(), ControlError> {
        match self {
            Self::AgentEvent(AgentEventMessage {
                seq,
                event:
                    AgentEventKind::Progress {
                        progress_permille, ..
                    },
                ..
            }) => {
                // A progress event is never stored, so it has no place in the outbox.
                if seq.is_some() {
                    return Err(ControlError::Refused("progress has no seq"));
                }
                check_permille(*progress_permille)
            }
            Self::AgentEvent(AgentEventMessage { seq, .. }) => match seq {
                Some(0) => Err(ControlError::OutOfRange("seq")),
                Some(_) => Ok(()),
                None => Err(ControlError::Refused("no seq")),
            },
            Self::Reconcile { held_jobs } if held_jobs.len() > MAX_RECONCILE_HELD_JOBS => {
                Err(ControlError::OutOfRange("heldJobs"))
            }
            Self::Capabilities(report) => report.check(),
            Self::OfflineKitAnswer { kit_id, .. } => check_kit_id(kit_id),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    /// The examples of `api/asyncapi.yaml`, as JSON. The examples there are written as one-line
    /// flow mappings with quoted keys, which are both YAML and JSON, so a line that starts with
    /// `- payload: ` is one example and the rest of it is parsed as JSON. (The workspace has no
    /// YAML parser, and a test is not worth a dependency.)
    fn asyncapi_examples() -> Vec<Value> {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../api/asyncapi.yaml");
        let text = std::fs::read_to_string(path).unwrap();
        let examples: Vec<Value> = text
            .lines()
            .filter_map(|line| line.trim_start().strip_prefix("- payload: "))
            .map(|json| serde_json::from_str(json).unwrap_or_else(|e| panic!("{json}: {e}")))
            .collect();
        // An example written in another form would be skipped above and drift unnoticed.
        assert_eq!(
            text.matches("- payload").count(),
            examples.len(),
            "every example must be one line, `- payload: {{...}}`, in JSON"
        );
        examples
    }

    fn type_of(v: &Value) -> &str {
        v["type"].as_str().unwrap()
    }

    const SERVER_TYPES: [&str; 9] = [
        "hello",
        "jobCommand",
        "cancelCommand",
        "hmiResponse",
        "seedKeyResponse",
        "eventAck",
        "logUploadCommand",
        "offlineKit",
        "heartbeat",
    ];
    const AGENT_TYPES: [&str; 8] = [
        "commandAck",
        "commandRejected",
        "agentEvent",
        "heartbeat",
        "reconcile",
        "logUploadAnswer",
        "capabilities",
        "offlineKitAnswer",
    ];

    #[test]
    fn every_asyncapi_example_round_trips() {
        let examples = asyncapi_examples();
        for example in &examples {
            let text = example.to_string();
            let t = type_of(example);
            let mut known = false;
            if SERVER_TYPES.contains(&t) {
                known = true;
                let m = ServerMessage::decode(&text).unwrap_or_else(|e| panic!("{text}: {e}"));
                let back: Value = serde_json::from_str(&m.encode().unwrap()).unwrap();
                assert_eq!(&back, example);
            }
            if AGENT_TYPES.contains(&t) {
                known = true;
                let m = AgentMessage::decode(&text).unwrap_or_else(|e| panic!("{text}: {e}"));
                let back: Value = serde_json::from_str(&m.encode().unwrap()).unwrap();
                assert_eq!(&back, example);
            }
            assert!(known, "{t} is in no direction");
        }
    }

    #[test]
    fn the_examples_cover_every_message_name() {
        let examples = asyncapi_examples();
        let types: Vec<&str> = examples.iter().map(type_of).collect();
        for name in SERVER_TYPES.iter().chain(AGENT_TYPES.iter()) {
            assert!(types.contains(name), "no example for {name}");
        }
        // The three kinds of agent event that have no free-form part.
        let kinds: Vec<&str> = examples.iter().filter_map(|e| e["kind"].as_str()).collect();
        for kind in ["jobState", "progress", "hmiRequest"] {
            assert!(kinds.contains(&kind), "no example for kind {kind}");
        }
    }

    #[test]
    fn the_asyncapi_file_states_the_constants() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../api/asyncapi.yaml");
        let text = std::fs::read_to_string(path).unwrap();
        assert!(text.contains("address: /api/v1/agent/control"));
        assert!(text.contains(CONTROL_SUBPROTOCOL));
        assert!(text.contains("128 KiB"));
        assert_eq!(MAX_CONTROL_MESSAGE_LEN, 128 * 1024);
        for code in [CLOSE_CODE_REPLACED, CLOSE_CODE_REVOKED, CLOSE_CODE_IDLE] {
            assert!(text.contains(&format!("| {code} |")), "{code}");
        }
        assert!(text.contains(&format!("{DEFAULT_HEARTBEAT_SECS} by default")));
    }

    #[test]
    fn the_servers_own_failure_codes_have_their_wire_names() {
        use crate::FailureCode;
        assert_eq!(
            FailureCode::InstructionRejected.wire_name(),
            "instructionRejected"
        );
        assert_eq!(
            FailureCode::InstructionKeyRetired.wire_name(),
            "instructionKeyRetired"
        );
    }

    #[test]
    fn a_failed_job_state_carries_the_procedures_code_apart_from_the_agents() {
        use crate::{FailureCode, JobId, JobState};
        let state = JobState::Failed {
            code: FailureCode::Procedure,
            detail: "why".to_owned(),
            procedure_code: Some("flash.verify".to_owned()),
        };
        let event = AgentMessage::AgentEvent(AgentEventMessage {
            seq: Some(3),
            occurred_at_agent: None,
            event: state.to_event_kind(JobId("j-1".to_owned())),
        });
        let text = event.encode().unwrap();
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["state"], "failed");
        assert_eq!(value["failureCode"], "procedure");
        assert_eq!(value["procedureCode"], "flash.verify");
        assert_eq!(value["detail"], "why");
        AgentMessage::decode(&text).unwrap();
        // A refusal carries its detail, and no procedure code.
        let kind = JobState::PreconditionFailed {
            code: FailureCode::JobRefused,
            detail: "d".to_owned(),
        }
        .to_event_kind(JobId("j".to_owned()));
        let AgentEventKind::JobState {
            state,
            failure_code,
            procedure_code,
            detail,
            ..
        } = kind
        else {
            panic!("not a job state");
        };
        assert_eq!(state, "preconditionFailed");
        assert_eq!(failure_code.as_deref(), Some("jobRefused"));
        assert_eq!(procedure_code, None);
        assert_eq!(detail.as_deref(), Some("d"));
        // An empty detail is left out of the event.
        let kind = JobState::NeedsOnSiteRecovery {
            detail: String::new(),
        }
        .to_event_kind(JobId("j".to_owned()));
        let AgentEventKind::JobState { detail, .. } = kind else {
            panic!("not a job state");
        };
        assert_eq!(detail, None);
    }

    #[test]
    fn a_log_upload_command_and_its_answer_name_the_job_and_generation_and_each_outcome() {
        let command = ServerMessage::LogUploadCommand {
            job_id: JobId("j-1".to_owned()),
            generation: 3,
        };
        assert_eq!(
            command.encode().unwrap(),
            r#"{"type":"logUploadCommand","jobId":"j-1","generation":3}"#
        );
        assert_eq!(
            ServerMessage::decode(&command.encode().unwrap()).unwrap(),
            command
        );
        for (outcome, word) in [
            (LogUploadOutcome::Queued, "queued"),
            (LogUploadOutcome::UnknownJob, "unknownJob"),
            (LogUploadOutcome::NoLog, "noLog"),
            (LogUploadOutcome::Busy, "busy"),
            (LogUploadOutcome::TooLarge, "tooLarge"),
        ] {
            let text = format!(
                r#"{{"type":"logUploadAnswer","jobId":"j-1","generation":3,"outcome":"{word}"}}"#
            );
            let answer = AgentMessage::LogUploadAnswer {
                job_id: JobId("j-1".to_owned()),
                generation: 3,
                outcome,
            };
            assert_eq!(answer.encode().unwrap(), text);
            let Ok(AgentMessage::LogUploadAnswer { outcome: read, .. }) =
                AgentMessage::decode(&text)
            else {
                panic!("{text} did not decode as an answer");
            };
            assert_eq!(read, outcome);
        }
    }

    #[test]
    fn a_log_upload_message_with_another_outcome_property_or_generation_is_refused() {
        for text in [
            r#"{"type":"logUploadAnswer","jobId":"j","generation":1,"outcome":"stored"}"#,
            r#"{"type":"logUploadAnswer","jobId":"j","generation":-1,"outcome":"queued"}"#,
            r#"{"type":"logUploadAnswer","jobId":"j","outcome":"queued"}"#,
            r#"{"type":"logUploadAnswer","jobId":"j","generation":1,"outcome":"queued","commandId":"c"}"#,
        ] {
            assert!(AgentMessage::decode(text).is_err(), "{text}");
        }
        for text in [
            r#"{"type":"logUploadCommand","jobId":"j"}"#,
            r#"{"type":"logUploadCommand","jobId":"j","generation":"1"}"#,
            r#"{"type":"logUploadCommand","jobId":"j","generation":1,"path":"/etc/passwd"}"#,
        ] {
            assert!(ServerMessage::decode(text).is_err(), "{text}");
        }
        // A command is not an agent message, nor an answer a server message.
        AgentMessage::decode(r#"{"type":"logUploadCommand","jobId":"j","generation":1}"#)
            .unwrap_err();
    }

    #[test]
    fn an_offline_kit_and_its_answer_name_the_kit_by_a_canonical_uuid() {
        const KIT: &str = "0193c8a0-7b1e-7c2d-9a4f-3e5d6c7b8a90";
        // A kit or a token that is missing or no string is still a message to answer.
        let text = format!(r#"{{"type":"offlineKit","kitId":"{KIT}","kit":7}}"#);
        assert!(matches!(
            ServerMessage::decode(&text).unwrap(),
            ServerMessage::OfflineKit {
                kit: None,
                offline_token: None,
                ..
            }
        ));
        for text in [
            r#"{"type":"offlineKit","kit":"AA==","offlineToken":"AA=="}"#,
            r#"{"type":"offlineKit","kitId":"k","kit":"AA==","offlineToken":"AA=="}"#,
        ] {
            ServerMessage::decode(text).unwrap_err();
        }
        for outcome in [r#""accepted""#, r#""tokenRefused""#, r#""stale""#] {
            let text =
                format!(r#"{{"type":"offlineKitAnswer","kitId":"{KIT}","outcome":{outcome}}}"#);
            let back = AgentMessage::decode(&text).unwrap().encode().unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(&back).unwrap(),
                serde_json::from_str::<Value>(&text).unwrap()
            );
        }
        for text in [
            r#"{"type":"offlineKitAnswer","kitId":"k","outcome":"accepted"}"#.to_owned(),
            format!(r#"{{"type":"offlineKitAnswer","kitId":"{KIT}","outcome":"refused"}}"#),
            format!(r#"{{"type":"offlineKitAnswer","kitId":"{KIT}"}}"#),
        ] {
            AgentMessage::decode(&text).unwrap_err();
        }
    }

    #[test]
    fn the_heartbeat_has_no_payload() {
        assert_eq!(
            ServerMessage::Heartbeat.encode().unwrap(),
            r#"{"type":"heartbeat"}"#
        );
        assert_eq!(
            AgentMessage::Heartbeat.encode().unwrap(),
            r#"{"type":"heartbeat"}"#
        );
        assert!(matches!(
            AgentMessage::decode(r#"{"type":"heartbeat"}"#),
            Ok(AgentMessage::Heartbeat)
        ));
    }

    #[test]
    fn an_unknown_type_or_shape_is_refused() {
        for text in [
            r#"{"type":"nope"}"#,
            r#"{"heartbeatSecs":20}"#,
            r#"{"type":"hello"}"#,
            r#"{"type":"hello","heartbeatSecs":"20"}"#,
            r#"["hello"]"#,
            "not json",
            "",
        ] {
            assert!(ServerMessage::decode(text).is_err(), "{text}");
        }
        // A server message is not an agent message, and the reverse.
        AgentMessage::decode(r#"{"type":"hello","heartbeatSecs":20}"#).unwrap_err();
        ServerMessage::decode(r#"{"type":"commandAck","commandId":"c"}"#).unwrap_err();
        // An agent event of an unknown kind.
        AgentMessage::decode(r#"{"type":"agentEvent","seq":1,"kind":"capture"}"#).unwrap_err();
    }

    #[test]
    fn unknown_properties_are_refused() {
        // Top level, for messages of both directions, and an agentId that no payload has.
        for text in [
            r#"{"type":"heartbeat","agentId":"other"}"#,
            r#"{"type":"heartbeat","sentAt":"2026-01-01T00:00:00Z"}"#,
            r#"{"type":"hello","heartbeatSecs":20,"extra":1}"#,
            r#"{"type":"jobCommand","commandId":"c","signedJob":"AA==","extra":true}"#,
            r#"{"type":"eventAck","seq":1,"agentId":"a"}"#,
        ] {
            assert!(
                matches!(ServerMessage::decode(text), Err(ControlError::Refused(_))),
                "{text}"
            );
        }
        for text in [
            r#"{"type":"commandAck","commandId":"c","extra":1}"#,
            r#"{"type":"commandRejected","commandId":"c","reason":"malformed","detail":"x"}"#,
            r#"{"type":"reconcile","heldJobs":[],"agentId":"a"}"#,
            // The properties a reconciliation had before ADR-520.
            r#"{"type":"reconcile","openJobs":[]}"#,
            // A property of another kind of event.
            r#"{"type":"agentEvent","seq":1,"kind":"jobState","jobId":"j","state":"running","progressPermille":5}"#,
            r#"{"type":"agentEvent","kind":"progress","jobId":"j","progressPermille":5,"phase":"p","state":"x"}"#,
            r#"{"type":"agentEvent","seq":1,"kind":"jobState","jobId":"j","state":"running","agentId":"a"}"#,
        ] {
            assert!(
                matches!(AgentMessage::decode(text), Err(ControlError::Refused(_))),
                "{text}"
            );
        }
        // A reconciliation names at most MAX_RECONCILE_HELD_JOBS jobs.
        let ids = |n: usize| -> Vec<JobId> {
            (0..n)
                .map(|i| JobId(format!("00000000-0000-7000-8000-{i:012}")))
                .collect()
        };
        let full = AgentMessage::Reconcile {
            held_jobs: ids(MAX_RECONCILE_HELD_JOBS),
        };
        let text = full.encode().unwrap();
        assert!(matches!(
            AgentMessage::decode(&text).unwrap(),
            AgentMessage::Reconcile { held_jobs } if held_jobs.len() == MAX_RECONCILE_HELD_JOBS
        ));
        let over = AgentMessage::Reconcile {
            held_jobs: ids(MAX_RECONCILE_HELD_JOBS + 1),
        };
        assert!(matches!(
            over.encode(),
            Err(ControlError::OutOfRange("heldJobs"))
        ));
        let text = format!(
            r#"{{"type":"reconcile","heldJobs":[{}]}}"#,
            ids(MAX_RECONCILE_HELD_JOBS + 1)
                .iter()
                .map(|id| format!("{:?}", id.0))
                .collect::<Vec<_>>()
                .join(",")
        );
        assert!(matches!(
            AgentMessage::decode(&text),
            Err(ControlError::OutOfRange("heldJobs"))
        ));
        // Nested payloads.
        for text in [
            // A held job is its ID, not an object.
            r#"{"type":"reconcile","heldJobs":[{"jobId":"j"}]}"#,
            r#"{"type":"agentEvent","seq":1,"kind":"hmiRequest","jobId":"j","hmiRequest":{"requestId":"r","templateId":"t","extra":1}}"#,
        ] {
            assert!(
                matches!(AgentMessage::decode(text), Err(ControlError::Malformed(_))),
                "{text}"
            );
        }
    }

    /// A report with one worker and one VCI, as `api/asyncapi.yaml`'s example writes them.
    fn report() -> CapabilitiesReport {
        CapabilitiesReport {
            agent_version: "0.1.0".to_owned(),
            protocol_version: CONTROL_PROTOCOL_VERSION,
            platform: ReportedPlatform {
                os: ReportedOs::Linux,
                native_arch: "x86_64".to_owned(),
                emulated: false,
                mode: ReportedMode::User,
            },
            workers: vec![ReportedWorker {
                service: VciApi::J2534V0404,
                abi: "linux-x86_64".to_owned(),
                available: true,
                reason: None,
            }],
            vcis: vec![ReportedVci {
                vci_id: "sim-vci".to_owned(),
                standard: VciApi::J2534V0404,
                abi: Some("linux-x86_64".to_owned()),
                abi_interpretation: Some(AbiInterpretation::ProductDefined),
                loadable: true,
                reason: None,
                signer: Some(ReportedSigner {
                    subject: "Vendor".to_owned(),
                    sha256: "AB".repeat(32),
                }),
            }],
            ir_schema_versions: vec![22],
        }
    }

    fn round_trip(report: CapabilitiesReport) -> Result<AgentMessage, ControlError> {
        // Encoded without the write side's check, so the read side's check is what is tested.
        let text = serde_json::to_string(&AgentMessage::Capabilities(report)).unwrap();
        AgentMessage::decode(&text)
    }

    #[test]
    fn a_capabilities_report_is_refused_outside_its_bounds_and_with_reasons_that_contradict_it() {
        round_trip(report()).unwrap();
        // Each bound, at it and past it.
        let mut at = report();
        at.vcis = vec![at.vcis[0].clone(); MAX_CAPABILITY_VCIS];
        at.workers = vec![at.workers[0].clone(); MAX_CAPABILITY_WORKERS];
        at.ir_schema_versions = vec![22; MAX_CAPABILITY_SCHEMA_VERSIONS];
        at.agent_version = "v".repeat(MAX_CAPABILITY_TEXT_LEN);
        round_trip(at.clone()).unwrap();
        let mut over = at.clone();
        over.vcis.push(over.vcis[0].clone());
        assert!(matches!(
            round_trip(over),
            Err(ControlError::OutOfRange("vcis"))
        ));
        let mut over = at.clone();
        over.workers.push(over.workers[0].clone());
        assert!(matches!(
            round_trip(over),
            Err(ControlError::OutOfRange("workers"))
        ));
        let mut over = at;
        over.ir_schema_versions.push(22);
        assert!(matches!(
            round_trip(over),
            Err(ControlError::OutOfRange("irSchemaVersions"))
        ));
        let long = "x".repeat(MAX_CAPABILITY_TEXT_LEN + 1);
        let texts: [fn(&mut CapabilitiesReport, String); 6] = [
            |r, t| r.agent_version = t,
            |r, t| r.platform.native_arch = t,
            |r, t| r.workers[0].abi = t,
            |r, t| r.vcis[0].vci_id = t,
            |r, t| r.vcis[0].abi = Some(t),
            |r, t| r.vcis[0].signer.as_mut().unwrap().subject = t,
        ];
        for set in texts {
            let mut over = report();
            set(&mut over, long.clone());
            assert!(matches!(
                round_trip(over),
                Err(ControlError::OutOfRange("capabilities text"))
            ));
        }
        // A reason that contradicts the flags.
        let mut worker = report();
        worker.workers[0].reason = Some(WorkerReason::WorkerMissing);
        assert!(matches!(round_trip(worker), Err(ControlError::Refused(_))));
        let mut worker = report();
        worker.workers[0].available = false;
        assert!(matches!(round_trip(worker), Err(ControlError::Refused(_))));
        let mut vci = report();
        vci.vcis[0].loadable = false;
        assert!(matches!(round_trip(vci), Err(ControlError::Refused(_))));
        let mut vci = report();
        vci.vcis[0].abi_interpretation = None;
        assert!(matches!(round_trip(vci), Err(ControlError::Refused(_))));
        // User mode loads a library despite a finding, and says which.
        let mut warned = report();
        warned.vcis[0].reason = Some(VciReason::Writable);
        round_trip(warned).unwrap();
        // The write side holds the same rules.
        let mut worker = report();
        worker.workers[0].available = false;
        AgentMessage::Capabilities(worker).encode().unwrap_err();
        // A property a report does not have, at the top and nested.
        for text in [
            r#"{"type":"capabilities","agentVersion":"0","protocolVersion":1,"platform":{"os":"linux","nativeArch":"x86_64","emulated":false,"mode":"user"},"workers":[],"vcis":[],"irSchemaVersions":[],"monitorDirect":true}"#,
            r#"{"type":"capabilities","agentVersion":"0","protocolVersion":1,"platform":{"os":"linux","nativeArch":"x86_64","emulated":false,"mode":"user","extra":1},"workers":[],"vcis":[],"irSchemaVersions":[]}"#,
        ] {
            let error = AgentMessage::decode(text).unwrap_err();
            assert_eq!(error.close_code(), CLOSE_CODE_PROTOCOL, "{text}");
        }
    }

    #[test]
    fn a_guaranteed_event_has_a_seq_of_at_least_one_and_a_progress_event_has_none() {
        let state = |seq: &str| {
            format!(
                r#"{{"type":"agentEvent"{seq},"kind":"jobState","jobId":"j","state":"running"}}"#
            )
        };
        let hmi = r#"{"type":"agentEvent","seq":2,"kind":"hmiRequest","jobId":"j","hmiRequest":{"requestId":"r","templateId":"t"}}"#;
        let progress = |seq: &str| {
            format!(
                r#"{{"type":"agentEvent"{seq},"kind":"progress","jobId":"j","progressPermille":5,"phase":"x"}}"#
            )
        };
        AgentMessage::decode(&state(r#","seq":1"#)).unwrap();
        AgentMessage::decode(hmi).unwrap();
        AgentMessage::decode(&progress("")).unwrap();
        // A guaranteed event without a number, or with 0, and a progress event with one.
        assert!(matches!(
            AgentMessage::decode(&state("")),
            Err(ControlError::Refused(_))
        ));
        assert!(matches!(
            AgentMessage::decode(&state(r#","seq":0"#)),
            Err(ControlError::OutOfRange("seq"))
        ));
        assert!(matches!(
            AgentMessage::decode(&progress(r#","seq":1"#)),
            Err(ControlError::Refused(_))
        ));
        AgentMessage::decode(&state(r#","seq":-1"#)).unwrap_err();
        // A null number is refused on both kinds: the key is absent or it is a number.
        assert!(matches!(
            AgentMessage::decode(&progress(r#","seq":null"#)),
            Err(ControlError::Refused("seq is null"))
        ));
        assert!(matches!(
            AgentMessage::decode(&state(r#","seq":null"#)),
            Err(ControlError::Refused("seq is null"))
        ));
        // The old delivery property is gone.
        assert!(matches!(
            AgentMessage::decode(&state(r#","seq":1,"delivery":"guaranteed""#)),
            Err(ControlError::Refused(_))
        ));
        // The write side holds the same rule.
        let AgentMessage::AgentEvent(mut event) =
            AgentMessage::decode(&state(r#","seq":1"#)).unwrap()
        else {
            panic!("not an event");
        };
        event.seq = None;
        AgentMessage::AgentEvent(event).encode().unwrap_err();
    }

    #[test]
    fn an_on_site_decision_takes_exactly_its_own_properties() {
        let full = json!({
            "type": "agentEvent", "seq": 1, "kind": "onSiteDecision", "jobId": "j",
            "operatorId": "o", "approved": false, "decidedAt": "2026-11-14T10:20:30Z",
        });
        AgentMessage::decode(&full.to_string()).unwrap();
        let mut extra = full.clone();
        extra["state"] = json!("running");
        assert!(matches!(
            AgentMessage::decode(&extra.to_string()),
            Err(ControlError::Refused("unknown property"))
        ));
        for key in ["jobId", "operatorId", "approved", "decidedAt", "seq"] {
            let mut missing = full.clone();
            missing.as_object_mut().unwrap().remove(key);
            assert!(AgentMessage::decode(&missing.to_string()).is_err(), "{key}");
        }
    }

    #[test]
    fn capture_log_and_capabilities_are_not_event_kinds() {
        for kind in ["capture", "log", "capabilities"] {
            let text = format!(r#"{{"type":"agentEvent","seq":1,"kind":"{kind}"}}"#);
            assert!(AgentMessage::decode(&text).is_err(), "{kind}");
        }
    }

    #[test]
    fn a_job_command_without_an_envelope_is_still_a_message() {
        // It reaches the gate, which answers commandRejected with the reason malformed.
        for text in [
            r#"{"type":"jobCommand","commandId":"c"}"#,
            r#"{"type":"jobCommand","commandId":"c","signedJob":7}"#,
            r#"{"type":"jobCommand","commandId":"c","signedJob":null}"#,
        ] {
            match ServerMessage::decode(text).unwrap() {
                ServerMessage::JobCommand {
                    command_id,
                    signed_job,
                } => {
                    assert_eq!(command_id, "c");
                    assert!(signed_job.is_none());
                }
                other => panic!("{other:?}"),
            }
        }
        // Without a command ID there is nothing to settle: the connection closes.
        for text in [
            r#"{"type":"jobCommand","signedJob":"AA=="}"#,
            r#"{"type":"jobCommand","commandId":5,"signedJob":"AA=="}"#,
            r#"{"type":"jobCommand"}"#,
        ] {
            assert!(
                matches!(ServerMessage::decode(text), Err(ControlError::Malformed(_))),
                "{text}"
            );
        }
        // An unknown property still closes, even with a missing envelope.
        ServerMessage::decode(r#"{"type":"jobCommand","commandId":"c","x":1}"#).unwrap_err();
    }

    #[test]
    fn the_heartbeat_interval_is_bounded() {
        let hello = |secs: u32| format!(r#"{{"type":"hello","heartbeatSecs":{secs}}}"#);
        for ok in [
            MIN_HEARTBEAT_SECS,
            DEFAULT_HEARTBEAT_SECS,
            MAX_HEARTBEAT_SECS,
        ] {
            assert!(ServerMessage::decode(&hello(ok)).is_ok(), "{ok}");
            ServerMessage::Hello { heartbeat_secs: ok }
                .encode()
                .unwrap();
        }
        for bad in [0, MAX_HEARTBEAT_SECS + 1, u32::MAX] {
            assert!(
                matches!(
                    ServerMessage::decode(&hello(bad)),
                    Err(ControlError::OutOfRange(_))
                ),
                "{bad}"
            );
            ServerMessage::Hello {
                heartbeat_secs: bad,
            }
            .encode()
            .unwrap_err();
        }
        ServerMessage::decode(r#"{"type":"hello","heartbeatSecs":-1}"#).unwrap_err();
    }

    #[test]
    fn progress_is_at_most_a_thousand_permille() {
        let progress = |p: u32| {
            format!(
                r#"{{"type":"agentEvent","kind":"progress","jobId":"j","progressPermille":{p},"phase":"x"}}"#
            )
        };
        for ok in [0, 1, 1000] {
            let m = AgentMessage::decode(&progress(ok)).unwrap();
            m.encode().unwrap();
        }
        for bad in [1001, 65_535] {
            assert!(
                matches!(
                    AgentMessage::decode(&progress(bad)),
                    Err(ControlError::OutOfRange(_))
                ),
                "{bad}"
            );
        }
        AgentMessage::decode(&progress(65_536)).unwrap_err();
        AgentMessage::decode(&progress(0).replace(":0,", ":-1,")).unwrap_err();
    }

    #[test]
    fn the_size_limit_holds_both_ways() {
        let big = "x".repeat(MAX_CONTROL_MESSAGE_LEN);
        let text = json!({"type": "jobCommand", "commandId": "c", "signedJob": big}).to_string();
        assert!(text.len() > MAX_CONTROL_MESSAGE_LEN);
        assert!(matches!(
            ServerMessage::decode(&text),
            Err(ControlError::TooLarge)
        ));
        let m = ServerMessage::JobCommand {
            command_id: "c".into(),
            signed_job: Some(big),
        };
        assert!(matches!(m.encode(), Err(ControlError::TooLarge)));
        // A full envelope in base64 fits: 65,633 bytes are 87,512 characters (85.5 KiB).
        let full = ServerMessage::JobCommand {
            command_id: "c".into(),
            signed_job: Some("A".repeat(87_512)),
        };
        full.encode().unwrap();
    }

    #[test]
    fn every_close_code_has_its_own_reason_word() {
        let codes = CLOSE_CODES;
        let words: Vec<&str> = codes.iter().map(|code| close_reason(*code)).collect();
        let mut unique = words.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), codes.len(), "{words:?}");
        assert!(!words.contains(&"closed"));
        assert_eq!(close_reason(1000), "closed");
    }

    #[test]
    fn a_message_that_does_not_decode_closes_with_1002_or_1009() {
        for text in [
            "not json",
            "[]",
            "{}",
            r#"{"type":"nope"}"#,
            r#"{"type":"hello"}"#,
            r#"{"type":"hello","heartbeatSecs":0}"#,
            r#"{"type":"hello","heartbeatSecs":20,"x":1}"#,
            r#"{"type":"jobCommand"}"#,
        ] {
            let error = ServerMessage::decode(text).unwrap_err();
            assert_eq!(error.close_code(), CLOSE_CODE_PROTOCOL, "{text}");
        }
        for text in [
            r#"{"type":"hello","heartbeatSecs":20}"#,
            r#"{"type":"commandAck"}"#,
        ] {
            let error = AgentMessage::decode(text).unwrap_err();
            assert_eq!(error.close_code(), CLOSE_CODE_PROTOCOL, "{text}");
        }
        let long = format!(
            r#"{{"type":"commandAck","commandId":"{}"}}"#,
            "x".repeat(MAX_CONTROL_MESSAGE_LEN)
        );
        let error = AgentMessage::decode(&long).unwrap_err();
        assert_eq!(error.close_code(), CLOSE_CODE_TOO_BIG);
    }
}
