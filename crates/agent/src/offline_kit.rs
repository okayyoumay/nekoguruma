//! The agent's gate and judgement for signed offline kits (design 5.7.2, 11.1; ADR-523, ADR-593).
//!
//! [`open`] is the only way to a [`VerifiedKit`]. It refuses an envelope in the order of the job
//! instruction's gate ([`crate::instruction`]), with the same coarse reasons, under the kit's own
//! signature tag. [`judge`] then decides whether this agent may hold the kit: the preset and the
//! operator first, then every document and the identification plan. It refuses the kit whole and
//! keeps no state, so it judges neither the expiry nor the run limit, and it opens no link.
//! [`store`] keeps the held kit and judges those two. [`receive`] takes a delivered kit through
//! all of it.

use std::io;

use diag_ir::plan::IdentificationPlan;
use sha2::Digest;
use shared_crypto::registration::Preset;
use shared_crypto::{PublicKey, offline_kit as envelope};
use shared_proto::{InstructionRejectReason, OfflineKit, OfflineKitError};

use crate::document::{DocumentError, JobDocument};
use crate::host::HostError;
use crate::identification::{PlanRefused, PlanSource, PlanSourceError, check_plan, load_plan};
use crate::instruction::{Refusal, envelope_refusal, hex};
use crate::oplog::{ExternalField, LogSafe, external};
use crate::runner::{JobError, refused};
use diag_ir::policy::{KitProcedureRefusal, check_kit_procedure};

pub mod receive;
pub mod store;

/// A kit whose envelope passed [`open`]. It has no public constructor, so holding one means the
/// gate verified it for this agent.
pub struct VerifiedKit {
    kit: OfflineKit,
    envelope: Vec<u8>,
}

/// Prints the kit ID and the envelope's length only: the operator and the agent ID stay out of
/// anything that formats the value.
impl std::fmt::Debug for VerifiedKit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VerifiedKit")
            .field("kit_id", &self.kit.kit_id)
            .field("envelope_len", &self.envelope.len())
            .finish_non_exhaustive()
    }
}

impl VerifiedKit {
    /// The decoded kit.
    pub fn kit(&self) -> &OfflineKit {
        &self.kit
    }

    /// The envelope this kit came from, byte for byte, so that it can be verified again.
    pub fn envelope(&self) -> &[u8] {
        &self.envelope
    }
}

/// Verifies `envelope` against `trusted_key` and decodes its body for the agent `own_agent_id`.
/// A refusal is logged and returned as its coarse reason.
pub fn open(
    envelope: &[u8],
    trusted_key: &PublicKey,
    own_agent_id: &str,
) -> Result<VerifiedKit, InstructionRejectReason> {
    verify(envelope, trusted_key, own_agent_id).map_err(|refusal| {
        log_open_refusal(&refusal, envelope.len());
        refusal.reason
    })
}

/// [`open`] without the entry of a refusal, for a caller that reports it itself.
fn verify(
    envelope: &[u8],
    trusted_key: &PublicKey,
    own_agent_id: &str,
) -> Result<VerifiedKit, Refusal> {
    let kit = check_envelope(envelope, trusted_key, own_agent_id)?;
    Ok(VerifiedKit {
        kit,
        envelope: envelope.to_vec(),
    })
}

fn check_envelope(
    bytes: &[u8],
    trusted_key: &PublicKey,
    own_agent_id: &str,
) -> Result<OfflineKit, Refusal> {
    use InstructionRejectReason as Reason;
    let payload = envelope::open(trusted_key, bytes).map_err(envelope_refusal)?;
    let kit = OfflineKit::decode(payload).map_err(|error| {
        let reason = match error {
            OfflineKitError::UnsupportedVersion { .. } => Reason::UnsupportedVersion,
            OfflineKitError::TooLong(_)
            | OfflineKitError::Format(_)
            | OfflineKitError::TrailingBytes(_)
            | OfflineKitError::Invalid { .. } => Reason::Malformed,
        };
        Refusal::caused_by(reason, error)
    })?;
    if kit.agent_id.0 != own_agent_id {
        return Err(Reason::NotForThisAgent.into());
    }
    Ok(kit)
}

/// The entry of a kit [`open`] refused. It holds no field of the kit other than, in its cause,
/// the version and length.
fn log_open_refusal(refusal: &Refusal, envelope_len: usize) {
    tracing::warn!(
        reason = reason_code(refusal.reason),
        envelope_len,
        offered_key = refusal
            .offered
            .map(|fingerprint| tracing::field::display(hex(&fingerprint))),
        error = refusal
            .source
            .as_deref()
            .map(|source| source as &(dyn std::error::Error + 'static)),
        "offline kit refused"
    );
}

/// The reason's name as the control channel writes it, the form of a judged refusal's code.
fn reason_code(reason: InstructionRejectReason) -> &'static str {
    match reason {
        InstructionRejectReason::Malformed => "malformed",
        InstructionRejectReason::UnknownKey => "unknownKey",
        InstructionRejectReason::BadSignature => "badSignature",
        InstructionRejectReason::UnsupportedVersion => "unsupportedVersion",
        InstructionRejectReason::NotForThisAgent => "notForThisAgent",
    }
}

/// Where the documents a kit names come from. The bytes are checked against the digest they were
/// asked by, so a source is not trusted.
pub trait KitDocuments {
    /// The bytes of the document whose SHA-256 is `digest`.
    fn document(&self, digest: &[u8; 32]) -> io::Result<Vec<u8>>;
}

/// Why [`judge`] refused a kit.
#[derive(Debug, thiserror::Error)]
pub enum KitRefusal {
    #[error("the agent's connection preset takes no offline kit")]
    PresetTakesNoKit,
    #[error("the kit's operator is not the agent's owner")]
    OperatorNotAllowed,
    #[error("a document or the plan of the kit is not available")]
    DocumentUnavailable(#[source] Unavailable),
    #[error("a document or the plan of the kit is not read-only, or cannot be run")]
    NotReadOnly(#[source] Unrunnable),
    #[error("a procedure of the kit needs the server")]
    NeedsServer,
    #[error("a procedure of the kit is an actuator test")]
    ActuatorTest,
}

/// Why a document or plan of a kit is not available.
#[derive(Debug, thiserror::Error)]
pub enum Unavailable {
    #[error("the document cannot be read")]
    Document(#[source] io::Error),
    #[error("the plan cannot be read")]
    Plan(#[source] PlanSourceError),
    #[error("the bytes do not hash to the name they were asked by")]
    HashMismatch,
}

/// Why a document or plan of a kit cannot be run.
#[derive(Debug, thiserror::Error)]
pub enum Unrunnable {
    #[error("the document does not load")]
    Document(#[source] DocumentError),
    #[error("the procedure is refused")]
    Job(#[source] JobError),
    #[error("the document declares no usable link")]
    Link(#[source] HostError),
    #[error("the identification plan is refused")]
    Plan(#[source] PlanRefused),
    #[error("a document of the plan carries a procedure that the kit does not list")]
    UnlistedProcedure,
}

impl KitRefusal {
    /// The refusal's name, as the log carries it.
    pub fn code(&self) -> &'static str {
        match self {
            KitRefusal::PresetTakesNoKit => "presetTakesNoKit",
            KitRefusal::OperatorNotAllowed => "operatorNotAllowed",
            KitRefusal::DocumentUnavailable(_) => "documentUnavailable",
            KitRefusal::NotReadOnly(_) => "notReadOnly",
            KitRefusal::NeedsServer => "needsServer",
            KitRefusal::ActuatorTest => "actuatorTest",
        }
    }

    /// The cause as the log carries it: NGR's own words, and foreign text apart. Neither holds
    /// a digest, which the texts of a read, a plan source and a plan refusal can.
    fn log_cause(&self) -> (Option<String>, Option<ExternalField>) {
        match self {
            KitRefusal::PresetTakesNoKit
            | KitRefusal::OperatorNotAllowed
            | KitRefusal::NeedsServer
            | KitRefusal::ActuatorTest => (None, None),
            KitRefusal::DocumentUnavailable(cause) => {
                let text = match cause {
                    Unavailable::Document(error) => format!("{cause}: {:?}", error.kind()),
                    Unavailable::Plan(PlanSourceError::NoSource) => {
                        format!("{cause}: no plan source")
                    }
                    Unavailable::Plan(PlanSourceError::NotFound(_)) => {
                        format!("{cause}: not found")
                    }
                    Unavailable::Plan(PlanSourceError::Unreadable { source, .. }) => {
                        format!("{cause}: {:?}", source.kind())
                    }
                    Unavailable::HashMismatch => cause.to_string(),
                };
                (Some(text), None)
            }
            KitRefusal::NotReadOnly(cause) => match cause {
                Unrunnable::Document(error) => (Some(cause.to_string()), Some(external(error))),
                Unrunnable::Job(error) => (Some(error.log_text()), error.log_external()),
                Unrunnable::Link(error) => (
                    Some(format!("{cause}: {}", error.log_text())),
                    error.log_external(),
                ),
                Unrunnable::Plan(error) => (Some(format!("{cause}: {}", error.log_text())), None),
                Unrunnable::UnlistedProcedure => (Some(cause.to_string()), None),
            },
        }
    }
}

/// Judges a verified kit for an agent registered with `preset` and `owner_id`. The kit is refused
/// whole at the first check that fails, and a refusal is logged. A kit that passes may be held;
/// its expiry and its run limit are not judged here.
pub fn judge(
    kit: &VerifiedKit,
    preset: &str,
    owner_id: &str,
    documents: &dyn KitDocuments,
    plans: &dyn PlanSource,
) -> Result<(), KitRefusal> {
    let kit = kit.kit();
    check_holder(kit, preset, owner_id)
        .and_then(|()| {
            kit.document_hashes
                .iter()
                .try_for_each(|digest| check_procedure(documents, digest))
        })
        .and_then(|()| match &kit.plan_hash {
            Some(digest) => check_identification(documents, plans, digest, &kit.document_hashes),
            None => Ok(()),
        })
        .inspect_err(|refusal| log_judged_refusal(&kit.kit_id, refusal))
}

/// [`judge`]'s first two checks alone, which need no document: a caller can refuse a kit before
/// it fetches one. A refusal is logged as [`judge`] logs it.
fn judge_holder(kit: &VerifiedKit, preset: &str, owner_id: &str) -> Result<(), KitRefusal> {
    let kit = kit.kit();
    check_holder(kit, preset, owner_id)
        .inspect_err(|refusal| log_judged_refusal(&kit.kit_id, refusal))
}

fn log_judged_refusal(kit_id: &str, refusal: &KitRefusal) {
    let (error, external) = refusal.log_cause();
    tracing::warn!(
        kit_id = %kit_id,
        reason = refusal.code(),
        error,
        external,
        "offline kit refused"
    );
}

/// The preset takes a kit, and the kit's operator is the owner, byte for byte (ADR-483). A name
/// that is not a preset takes none.
fn check_holder(kit: &OfflineKit, preset: &str, owner_id: &str) -> Result<(), KitRefusal> {
    match Preset::parse(preset) {
        Some(Preset::Personal | Preset::PersonalRemote) => {
            if kit.operator_id == owner_id {
                Ok(())
            } else {
                Err(KitRefusal::OperatorNotAllowed)
            }
        }
        Some(Preset::Shared) | None => Err(KitRefusal::PresetTakesNoKit),
    }
}

fn hashes_to(bytes: &[u8], digest: &[u8; 32]) -> Result<(), KitRefusal> {
    let actual: [u8; 32] = sha2::Sha256::digest(bytes).into();
    if actual == *digest {
        Ok(())
    } else {
        Err(KitRefusal::DocumentUnavailable(Unavailable::HashMismatch))
    }
}

fn read(documents: &dyn KitDocuments, digest: &[u8; 32]) -> Result<Vec<u8>, KitRefusal> {
    let bytes = documents
        .document(digest)
        .map_err(|error| KitRefusal::DocumentUnavailable(Unavailable::Document(error)))?;
    hashes_to(&bytes, digest)?;
    Ok(bytes)
}

/// One procedure: it loads and passes [`check_kit_procedure`], the check the server applies
/// before it marks a document for the kit.
fn check_procedure(documents: &dyn KitDocuments, digest: &[u8; 32]) -> Result<(), KitRefusal> {
    let bytes = read(documents, digest)?;
    let unloaded = |error| KitRefusal::NotReadOnly(Unrunnable::Document(error));
    let document = JobDocument::new(bytes).map_err(unloaded)?;
    let program = document.program().map_err(unloaded)?;
    check_kit_procedure(&program, &document.variant()).map_err(KitRefusal::from)
}

impl From<KitProcedureRefusal> for KitRefusal {
    fn from(refusal: KitProcedureRefusal) -> Self {
        let job = |error| KitRefusal::NotReadOnly(Unrunnable::Job(error));
        match refusal {
            KitProcedureRefusal::Run(source) => job(source.into()),
            KitProcedureRefusal::Undeclared { pc, source } => {
                job(JobError::Undeclared { pc, source })
            }
            KitProcedureRefusal::Sources(source) => job(JobError::Sources(source)),
            KitProcedureRefusal::NoArtifact => job(JobError::NoArtifact),
            KitProcedureRefusal::Request { pc, source } => job(refused((pc, source))),
            KitProcedureRefusal::Link(refusal) => KitRefusal::NotReadOnly(Unrunnable::Link(
                HostError::DeclaredLink(refusal.to_string()),
            )),
            KitProcedureRefusal::NeedsServer => KitRefusal::NeedsServer,
            KitProcedureRefusal::ActuatorTest => KitRefusal::ActuatorTest,
        }
    }
}

/// The identification plan and the documents it names load and pass [`check_plan`], and a
/// document of the plan that carries a procedure is one of `procedures`, the kit's document
/// hashes: only those run from a kit, and only they are judged as procedures.
fn check_identification(
    documents: &dyn KitDocuments,
    plans: &dyn PlanSource,
    digest: &[u8; 32],
    procedures: &[[u8; 32]],
) -> Result<(), KitRefusal> {
    let refused = |error| KitRefusal::NotReadOnly(Unrunnable::Plan(error));
    let bytes = plans
        .plan(digest)
        .map_err(|error| KitRefusal::DocumentUnavailable(Unavailable::Plan(error)))?;
    hashes_to(&bytes, digest)?;
    let supplied = IdentificationPlan::decode(&bytes)
        .map_err(|error| refused(PlanRefused::from(error)))?
        .document_hashes()
        .into_iter()
        .map(|named| Ok((named, read(documents, &named)?)))
        .collect::<Result<Vec<_>, KitRefusal>>()?;
    let loaded = load_plan(&bytes, &supplied, None).map_err(refused)?;
    // A procedure that does not decode still counts as one.
    let unlisted = loaded.documents().any(|(named, document)| {
        !procedures.contains(named)
            && !matches!(document.program(), Err(DocumentError::NoProcedure))
    });
    if unlisted {
        return Err(KitRefusal::NotReadOnly(Unrunnable::UnlistedProcedure));
    }
    check_plan(&loaded).map_err(refused)?;
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::HashMap;

    use diag_ir::{IR_SCHEMA_VERSION, Op, Program};
    use shared_crypto::{Signer, SigningKey, approval, instruction};
    use shared_proto::{AgentId, OFFLINE_KIT_VERSION};

    use super::*;
    use crate::identification::NoPlans;
    use crate::identification::tests as plans;
    #[cfg(debug_assertions)]
    use crate::policy;
    #[cfg(debug_assertions)]
    use crate::runner::{Job, check_job};

    const AGENT: &str = "agent-under-test";
    const OWNER: &str = "owner-7c1d";
    const KIT: &str = "0193c8a0-7b1e-7c2d-9a4f-3e5d6c7b8a90";

    /// Documents and plans by the digest they are asked by.
    #[derive(Clone, Default)]
    pub(super) struct Held(HashMap<[u8; 32], Vec<u8>>);

    impl Held {
        /// Holds `bytes` under its own digest, which it returns.
        pub(super) fn put(&mut self, bytes: Vec<u8>) -> [u8; 32] {
            let digest = sha2::Sha256::digest(&bytes).into();
            self.0.insert(digest, bytes);
            digest
        }
    }

    impl KitDocuments for Held {
        fn document(&self, digest: &[u8; 32]) -> io::Result<Vec<u8>> {
            self.0
                .get(digest)
                .cloned()
                .ok_or_else(|| io::ErrorKind::NotFound.into())
        }
    }

    impl PlanSource for Held {
        fn plan(&self, plan_hash: &[u8; 32]) -> Result<Vec<u8>, PlanSourceError> {
            self.0
                .get(plan_hash)
                .cloned()
                .ok_or_else(|| PlanSourceError::NotFound(hex(plan_hash)))
        }
    }

    fn program(code: Vec<Op>) -> Program {
        Program {
            schema_version: IR_SCHEMA_VERSION,
            code,
            constants: vec![vec![0x22, 0xF1, 0x90]],
            sections: Vec::new(),
            source_map: Vec::new(),
            identity: Default::default(),
            preconditions: Default::default(),
            flash: Vec::new(),
            targets: Vec::new(),
            actuator_test: false,
        }
    }

    /// The bytes of a document on UDS whose procedure is `procedure`.
    pub(crate) fn document(procedure: Option<&Program>) -> Vec<u8> {
        let mut protocol = crate::document::tests::uds_on_can();
        protocol.negative_shape = Some(Box::new(crate::send_receive::tests::uds_shape()));
        crate::send_receive::tests::document_bytes(vec![protocol], procedure)
    }

    pub(crate) fn read_program() -> Program {
        program(vec![Op::PushBytes(0), Op::ServiceRequest { service: 0x22 }])
    }

    pub(crate) fn kit(document_hashes: Vec<[u8; 32]>) -> OfflineKit {
        let mut document_hashes = document_hashes;
        document_hashes.sort_unstable();
        OfflineKit {
            version: OFFLINE_KIT_VERSION,
            kit_id: KIT.to_owned(),
            agent_id: AgentId(AGENT.to_owned()),
            operator_id: OWNER.to_owned(),
            issued_at: 1_000,
            expires_at: 2_000,
            run_limit: 5,
            plan_hash: None,
            document_hashes,
        }
    }

    pub(crate) fn sealed(key: &SigningKey, kit: &OfflineKit) -> Vec<u8> {
        envelope::seal(key, &kit.encode().unwrap()).unwrap()
    }

    fn verified(kit: &OfflineKit) -> VerifiedKit {
        let key = SigningKey::generate().unwrap();
        open(&sealed(&key, kit), &key.public_key(), AGENT).unwrap()
    }

    fn judged(kit: &OfflineKit, preset: &str, held: &Held) -> Result<(), KitRefusal> {
        judge(&verified(kit), preset, OWNER, held, held)
    }

    /// The refusal of a kit that carries only `procedure`, on a personal agent.
    fn judged_procedure(procedure: &Program) -> Result<(), KitRefusal> {
        let mut held = Held::default();
        let digest = held.put(document(Some(procedure)));
        judged(&kit(vec![digest]), "personal", &held)
    }

    #[test]
    fn a_good_kit_opens_and_passes_on_both_personal_presets() {
        let mut held = Held::default();
        let digest = held.put(document(Some(&read_program())));
        let want = kit(vec![digest]);
        let key = SigningKey::generate().unwrap();
        let blob = sealed(&key, &want);
        let opened = open(&blob, &key.public_key(), AGENT).unwrap();
        assert_eq!(opened.kit(), &want);
        assert_eq!(opened.envelope(), blob.as_slice());
        let printed = format!("{opened:?}");
        assert!(printed.contains(KIT), "{printed}");
        assert!(
            !printed.contains(AGENT) && !printed.contains(OWNER),
            "{printed}"
        );
        for preset in ["personal", "personalRemote"] {
            judge(&opened, preset, OWNER, &held, &NoPlans).unwrap();
        }
    }

    #[test]
    fn the_gate_refuses_with_the_instruction_gate_s_reasons() {
        use InstructionRejectReason as Reason;
        let key = SigningKey::generate().unwrap();
        let trusted = key.public_key();
        let good = sealed(&key, &kit(vec![[1; 32]]));
        let reason = |blob: &[u8], agent: &str| open(blob, &trusted, agent).unwrap_err();

        assert_eq!(reason(&good[..20], AGENT), Reason::Malformed);
        let mut unknown_format = good.clone();
        unknown_format[0] = 2;
        assert_eq!(reason(&unknown_format, AGENT), Reason::UnsupportedVersion);
        let other = SigningKey::generate().unwrap();
        assert_eq!(
            reason(&sealed(&other, &kit(vec![[1; 32]])), AGENT),
            Reason::UnknownKey
        );
        let mut tampered = good.clone();
        *tampered.last_mut().unwrap() ^= 1;
        assert_eq!(reason(&tampered, AGENT), Reason::BadSignature);
        assert_eq!(reason(&good, "another-agent"), Reason::NotForThisAgent);

        // Signed bodies that are not a kit this agent reads.
        let signed = |payload: &[u8]| envelope::seal(&key, payload).unwrap();
        let mut payload = kit(vec![[1; 32]]).encode().unwrap();
        payload[0] = 2;
        assert_eq!(reason(&signed(&payload), AGENT), Reason::UnsupportedVersion);
        let mut over_runs = kit(vec![[1; 32]]);
        over_runs.run_limit = 101;
        let payload = postcard::to_allocvec(&over_runs).unwrap();
        assert_eq!(reason(&signed(&payload), AGENT), Reason::Malformed);
    }

    /// The payload is a good kit each time: only the tag it was signed under differs.
    #[test]
    fn another_kind_of_envelope_is_not_a_kit_and_a_kit_is_no_instruction() {
        let key = SigningKey::generate().unwrap();
        let trusted = key.public_key();
        let payload = kit(vec![[1; 32]]).encode().unwrap();
        for blob in [
            instruction::seal(&key, &payload).unwrap(),
            approval::seal(&key, &payload).unwrap(),
        ] {
            assert_eq!(
                open(&blob, &trusted, AGENT).unwrap_err(),
                InstructionRejectReason::BadSignature
            );
        }
        let blob = envelope::seal(&key, &payload).unwrap();
        assert_eq!(
            crate::instruction::open(&blob, &trusted, AGENT).unwrap_err(),
            InstructionRejectReason::BadSignature
        );
    }

    #[test]
    fn a_shared_or_unknown_preset_takes_no_kit() {
        let mut held = Held::default();
        let digest = held.put(document(Some(&read_program())));
        for preset in ["shared", "Personal", ""] {
            assert!(
                matches!(
                    judged(&kit(vec![digest]), preset, &held),
                    Err(KitRefusal::PresetTakesNoKit)
                ),
                "{preset:?}"
            );
        }
    }

    #[test]
    fn another_operator_than_the_owner_is_refused_byte_for_byte() {
        let mut held = Held::default();
        let digest = held.put(document(Some(&read_program())));
        for operator in ["someone-else", "Owner-7c1d", "owner-7c1d "] {
            let mut other = kit(vec![digest]);
            other.operator_id = operator.to_owned();
            assert!(
                matches!(
                    judged(&other, "personal", &held),
                    Err(KitRefusal::OperatorNotAllowed)
                ),
                "{operator:?}"
            );
        }
    }

    #[test]
    fn a_missing_document_or_one_with_other_bytes_refuses_the_whole_kit() {
        let mut held = Held::default();
        let good = held.put(document(Some(&read_program())));
        let missing = [0xAB; 32];
        assert!(matches!(
            judged(&kit(vec![good, missing]), "personal", &held),
            Err(KitRefusal::DocumentUnavailable(Unavailable::Document(_)))
        ));
        held.0.insert(missing, document(Some(&read_program())));
        assert!(matches!(
            judged(&kit(vec![missing]), "personal", &held),
            Err(KitRefusal::DocumentUnavailable(Unavailable::HashMismatch))
        ));
    }

    #[test]
    fn a_document_that_does_not_load_or_has_no_procedure_is_refused() {
        for bytes in [b"not a document".to_vec(), document(None)] {
            let mut held = Held::default();
            let digest = held.put(bytes);
            assert!(matches!(
                judged(&kit(vec![digest]), "personal", &held),
                Err(KitRefusal::NotReadOnly(Unrunnable::Document(_)))
            ));
        }
    }

    /// Also in a debug build, whose ceiling for a delivered job would let these run on a
    /// simulator.
    #[test]
    fn a_write_a_routine_or_security_access_is_refused_in_every_build() {
        for op in [
            Op::ServiceRequest { service: 0x2E },
            Op::ServiceRequest { service: 0x14 },
            Op::RoutineControl {
                routine: 0xFF00,
                sub: 1,
            },
            Op::SecurityAccess { level: 1 },
        ] {
            let procedure = program(vec![Op::PushBytes(0), op.clone()]);
            let refused = judged_procedure(&procedure);
            assert!(
                matches!(
                    refused,
                    Err(KitRefusal::NotReadOnly(Unrunnable::Job(
                        JobError::Refused { pc: 1, .. }
                    )))
                ),
                "{op:?}: {refused:?}"
            );
        }
        // The same write passes the check of a delivered job under a debug build's ceiling.
        #[cfg(debug_assertions)]
        {
            let write = program(vec![Op::ServiceRequest { service: 0x2E }]);
            let job = JobDocument::new(document(Some(&write)))
                .and_then(Job::from_document)
                .unwrap();
            check_job(&job, policy::build_ceiling()).unwrap();
        }
        // One refused procedure refuses the kit, whatever else it carries.
        let mut held = Held::default();
        let good = held.put(document(Some(&read_program())));
        let write = held.put(document(Some(&program(vec![Op::ServiceRequest {
            service: 0x2E,
        }]))));
        assert!(matches!(
            judged(&kit(vec![good, write]), "personal", &held),
            Err(KitRefusal::NotReadOnly(_))
        ));
    }

    #[test]
    fn an_hmi_or_record_instruction_needs_the_server() {
        for op in [
            Op::HmiRequest { form: 0 },
            Op::HmiRequestFromStack { form: 0 },
            Op::RecordInput { template: 0 },
        ] {
            let mut procedure = program(vec![op.clone()]);
            // A form template with no parameters, which each of the three takes.
            procedure.constants = vec![
                diag_ir::hmi::encode_template(&diag_ir::hmi::HmiTemplate {
                    id: "confirm".to_owned(),
                    params: Vec::new(),
                })
                .unwrap(),
            ];
            let refused = judged_procedure(&procedure);
            assert!(
                matches!(refused, Err(KitRefusal::NeedsServer)),
                "{op:?}: {refused:?}"
            );
        }
    }

    /// Each protocol is usable alone; a job on the document would not know which link to open.
    #[test]
    fn a_procedure_whose_document_declares_no_one_link_is_refused() {
        let protocols = vec![
            crate::document::tests::uds_on_can(),
            crate::document::tests::uds_on_can(),
        ];
        let mut held = Held::default();
        let digest = held.put(crate::send_receive::tests::document_bytes(
            protocols,
            Some(&read_program()),
        ));
        assert!(matches!(
            judged(&kit(vec![digest]), "personal", &held),
            Err(KitRefusal::NotReadOnly(Unrunnable::Link(_)))
        ));
    }

    #[test]
    fn a_read_only_procedure_marked_an_actuator_test_is_refused() {
        let mut procedure = read_program();
        procedure.actuator_test = true;
        assert!(matches!(
            judged_procedure(&procedure),
            Err(KitRefusal::ActuatorTest)
        ));
    }

    /// A kit with only an identification plan over one definition document, edited by `edit`.
    fn planned(edit: impl FnOnce(&mut Held, &mut [u8; 32], [u8; 32])) -> Result<(), KitRefusal> {
        let mut held = Held::default();
        let definition = held.put(plans::document(0x90, 0x7E0, 0x7E8, |_| {}));
        let mut plan_hash = held.put(plans::plan(&[definition]).encode().unwrap());
        edit(&mut held, &mut plan_hash, definition);
        let mut with_plan = kit(Vec::new());
        with_plan.plan_hash = Some(plan_hash);
        judged(&with_plan, "personal", &held)
    }

    #[test]
    fn a_kit_s_identification_plan_is_judged_with_its_documents() {
        planned(|_, _, _| {}).unwrap();
        assert!(matches!(
            planned(|held, plan_hash, _| {
                held.0.remove(plan_hash);
            }),
            Err(KitRefusal::DocumentUnavailable(Unavailable::Plan(_)))
        ));
        assert!(matches!(
            planned(|held, plan_hash, definition| {
                let other = held.0[&definition].clone();
                held.0.insert(*plan_hash, other);
            }),
            Err(KitRefusal::DocumentUnavailable(Unavailable::HashMismatch))
        ));
        assert!(matches!(
            planned(|held, _, definition| {
                held.0.remove(&definition);
            }),
            Err(KitRefusal::DocumentUnavailable(Unavailable::Document(_)))
        ));
        assert!(matches!(
            planned(|held, _, definition| {
                held.0.insert(definition, b"other bytes".to_vec());
            }),
            Err(KitRefusal::DocumentUnavailable(Unavailable::HashMismatch))
        ));
        assert!(matches!(
            planned(|held, plan_hash, _| *plan_hash = held.put(b"not a plan".to_vec())),
            Err(KitRefusal::NotReadOnly(Unrunnable::Plan(
                PlanRefused::Plan(_)
            )))
        ));
    }

    /// A plan document as [`plans::document`] builds it, with `procedure` as its procedure.
    fn definition_with(procedure: &Program) -> Vec<u8> {
        let bytes = plans::document(0x90, 0x7E0, 0x7E8, |_| {});
        let mut document = diag_ir::declaration::load_ecu_document(&bytes)
            .unwrap()
            .unpack();
        document.procedure = Some(postcard::to_allocvec(procedure).unwrap());
        diag_ir::declaration::encode_ecu_document(&document)
    }

    /// A kit over a plan whose definition is `definition`, which also lists `documents`.
    fn planned_kit(held: &mut Held, definition: Vec<u8>, documents: Vec<[u8; 32]>) -> OfflineKit {
        let definition = held.put(definition);
        let mut with_plan = kit(documents);
        with_plan.plan_hash = Some(held.put(plans::plan(&[definition]).encode().unwrap()));
        with_plan
    }

    #[test]
    fn a_plan_document_s_procedure_runs_only_when_the_kit_lists_it() {
        let write = program(vec![Op::ServiceRequest { service: 0x2E }]);
        let mut held = Held::default();
        let unlisted = planned_kit(&mut held, definition_with(&write), Vec::new());
        assert!(matches!(
            judged(&unlisted, "personal", &held),
            Err(KitRefusal::NotReadOnly(Unrunnable::UnlistedProcedure))
        ));
        // Listed, it is judged as any procedure.
        let definition = definition_with(&write);
        let digest = sha2::Sha256::digest(&definition).into();
        let listed = planned_kit(&mut held, definition, vec![digest]);
        assert!(matches!(
            judged(&listed, "personal", &held),
            Err(KitRefusal::NotReadOnly(Unrunnable::Job(_)))
        ));
        let definition = definition_with(&read_program());
        let digest = sha2::Sha256::digest(&definition).into();
        let listed = planned_kit(&mut held, definition, vec![digest]);
        judged(&listed, "personal", &held).unwrap();
    }

    #[test]
    fn a_kit_with_a_plan_and_a_procedure_passes() {
        let mut held = Held::default();
        let procedure = held.put(document(Some(&read_program())));
        let definition = plans::document(0x90, 0x7E0, 0x7E8, |_| {});
        let with_both = planned_kit(&mut held, definition, vec![procedure]);
        judged(&with_both, "personal", &held).unwrap();
    }

    /// The plan's pattern names a service that writes.
    #[test]
    fn a_plan_that_would_send_a_write_is_refused() {
        let mut held = Held::default();
        let writing = plans::document(0x90, 0x7E0, 0x7E8, |_| {});
        let mut variant = diag_ir::declaration::load_ecu_document(&writing)
            .unwrap()
            .variant()
            .unwrap()
            .unpack();
        variant.services.as_mut().unwrap()[0]
            .request
            .as_mut()
            .unwrap()
            .sid = 0x2E;
        let mut edited = diag_ir::declaration::load_ecu_document(&writing)
            .unwrap()
            .unpack();
        edited.variant = Some(Box::new(variant));
        let definition = held.put(diag_ir::declaration::encode_ecu_document(&edited));
        let plan_hash = held.put(plans::plan(&[definition]).encode().unwrap());
        let mut with_plan = kit(Vec::new());
        with_plan.plan_hash = Some(plan_hash);
        assert!(matches!(
            judged(&with_plan, "personal", &held),
            Err(KitRefusal::NotReadOnly(Unrunnable::Plan(
                PlanRefused::NotReadOnly { .. }
            )))
        ));
    }

    #[test]
    fn a_refused_envelope_is_logged_without_the_payload_s_fields() {
        let key = SigningKey::generate().unwrap();
        let other = SigningKey::generate().unwrap();
        let foreign = sealed(&other, &kit(vec![[1; 32]]));
        let for_another = sealed(&key, &kit(vec![[1; 32]]));
        let capture = crate::test_log::capture(tracing::Level::INFO);
        open(&foreign, &key.public_key(), AGENT).unwrap_err();
        open(&for_another, &key.public_key(), "another-agent").unwrap_err();
        let text = capture.text();
        assert_eq!(text.matches("offline kit refused").count(), 2, "{text}");
        assert!(text.contains("reason=\"unknownKey\""), "{text}");
        assert!(text.contains("reason=\"notForThisAgent\""), "{text}");
        assert!(
            text.contains(&hex(&other.public_key().fingerprint())),
            "{text}"
        );
        for forbidden in [KIT, AGENT, OWNER, "another-agent"] {
            assert!(!text.contains(forbidden), "{forbidden} in {text}");
        }
    }

    /// The entry of a judged refusal names the kit, the code and the cause's kind, and no
    /// operator, agent, time or digest.
    #[test]
    fn a_judged_refusal_is_logged_with_the_kit_and_no_identity_or_digest() {
        let mut held = Held::default();
        let digest = held.put(document(Some(&read_program())));
        let missing = [0xAB; 32];
        let no_plan = {
            let mut kit = kit(Vec::new());
            kit.plan_hash = Some(missing);
            kit
        };
        // A plan that lists a document it does not read: the refusal's own text holds its digest.
        let unused = held.put(plans::document(0x91, 0x7E1, 0x7E9, |_| {}));
        let writing = held.put(document(Some(&program(vec![Op::ServiceRequest {
            service: 0x2E,
        }]))));
        let mut shared_document = plans::plan(&[unused]);
        shared_document
            .definitions
            .push(diag_ir::plan::PlanDefinition {
                id: "again".to_owned(),
                documents: vec![unused],
            });
        let shared_plan = held.put(shared_document.encode().unwrap());
        let mut twice = kit(Vec::new());
        twice.plan_hash = Some(shared_plan);
        let twice = verified(&twice);
        let writes = verified(&kit(vec![writing]));
        let owned = verified(&kit(vec![digest]));
        let unread = verified(&kit(vec![missing]));
        let unplanned = verified(&no_plan);
        let capture = crate::test_log::capture(tracing::Level::INFO);
        judge(&owned, "personal", OWNER, &held, &held).unwrap();
        assert!(capture.text().is_empty(), "{}", capture.text());
        judge(&owned, "shared", OWNER, &held, &held).unwrap_err();
        judge(&unread, "personal", OWNER, &held, &held).unwrap_err();
        judge(&unplanned, "personal", OWNER, &held, &held).unwrap_err();
        let refused = judge(&twice, "personal", OWNER, &held, &held).unwrap_err();
        assert!(
            matches!(
                &refused,
                KitRefusal::NotReadOnly(Unrunnable::Plan(PlanRefused::Plan(error)))
                    if error.to_string().contains(&hex(&unused))
            ),
            "{refused:?}"
        );
        judge(&writes, "personal", OWNER, &held, &held).unwrap_err();
        let text = capture.text();
        assert_eq!(text.matches("offline kit refused").count(), 5, "{text}");
        assert_eq!(text.matches(KIT).count(), 5, "{text}");
        assert!(text.contains("reason=\"notReadOnly\""), "{text}");
        assert!(
            text.contains("the identification plan is refused: Plan"),
            "{text}"
        );
        assert!(text.contains("instruction 0 is refused"), "{text}");
        assert!(text.contains("reason=\"presetTakesNoKit\""), "{text}");
        assert!(text.contains("reason=\"documentUnavailable\""), "{text}");
        assert!(text.contains("NotFound"), "{text}");
        let digests = [digest, unused, writing, shared_plan].map(|digest| hex(&digest));
        for forbidden in [AGENT, OWNER, "1000", "2000", "abab"]
            .into_iter()
            .chain(digests.iter().map(String::as_str))
        {
            assert!(!text.contains(forbidden), "{forbidden} in {text}");
        }
    }

    #[test]
    fn a_plan_the_cache_cannot_read_is_logged_apart_from_a_missing_one() {
        let hash = "ab".repeat(32);
        let missing = KitRefusal::DocumentUnavailable(Unavailable::Plan(
            PlanSourceError::NotFound(hash.clone()),
        ));
        let unreadable =
            KitRefusal::DocumentUnavailable(Unavailable::Plan(PlanSourceError::Unreadable {
                hash,
                source: io::Error::from(io::ErrorKind::PermissionDenied),
            }));
        assert_eq!(missing.code(), unreadable.code());
        let (missing, _) = missing.log_cause();
        let (unreadable, _) = unreadable.log_cause();
        let unreadable = unreadable.expect("an unreadable plan logs its cause");
        assert!(unreadable.contains("PermissionDenied"), "{unreadable}");
        assert_ne!(missing.as_deref(), Some(unreadable.as_str()));
    }
}
