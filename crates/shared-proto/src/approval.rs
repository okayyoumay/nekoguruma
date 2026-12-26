//! The body of an on-site approval token (ADR-559, ADR-562, ADR-580).
//!
//! Design document sections: 6.3 confirmation levels / 6.8 authorization / 11.1 signatures
//!
//! The server signs the exact bytes of [`ApprovalToken::encode`] (the envelope and the signature
//! are in `shared_crypto::approval`). A verifier checks those bytes, then calls `decode` and
//! `check` ([`ApprovalToken::decode`], [`ApprovalToken::check`]). The layout is the postcard
//! encoding of the struct, fields in declaration order, with [`APPROVAL_TOKEN_VERSION`] first.

use crate::instruction::{LayoutError, decode_versioned};
use crate::{AgentId, JobId, MAX_STRING_LEN, is_canonical_uuid};
use serde::{Deserialize, Serialize};

/// The layout version this crate writes and the only one it reads.
pub const APPROVAL_TOKEN_VERSION: u32 = 2;

/// Longest token payload, in bytes.
pub const MAX_APPROVAL_TOKEN_LEN: usize = 4 * 1024;

/// The port of the agent's loopback listener when the installation file does not set one (design
/// 5.2, 6.7), which the server also takes for an agent that registered none (ADR-578).
pub const DEFAULT_LOCAL_PORT: u16 = 8099;

/// What a person at the vehicle decides of a job (design 6.3).
///
/// The token carries the decision in its postcard encoding, which numbers the variants in
/// declaration order: a new variant is a new token version, added at the end, and the order never
/// changes (ADR-580).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OnSiteDecision {
    Approve,
    Refuse,
}

/// Which operator approves or refuses which job on which agent, and until when. Times are Unix
/// seconds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalToken {
    /// [`APPROVAL_TOKEN_VERSION`].
    pub version: u32,
    /// The tenant of the job.
    pub tenant_id: String,
    /// The operator the token was issued to.
    pub operator_id: String,
    /// The agent the job is for.
    pub agent_id: AgentId,
    /// The job, as a canonical UUID text.
    pub job_id: JobId,
    /// Whether the operator approves the job or refuses it. It is part of the signed bytes, so
    /// the holder of a token cannot turn one into the other.
    pub decision: OnSiteDecision,
    /// When the server issued the token.
    pub issued_at: u64,
    /// The token is not accepted from this time on.
    pub expires_at: u64,
}

/// Why a token payload was refused.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum ApprovalTokenError {
    /// Longer than [`MAX_APPROVAL_TOKEN_LEN`].
    #[error("approval token is {0} bytes, over the {MAX_APPROVAL_TOKEN_LEN}-byte limit")]
    TooLong(usize),
    /// The layout version is not [`APPROVAL_TOKEN_VERSION`].
    #[error("unsupported approval token version {found}, expected {APPROVAL_TOKEN_VERSION}")]
    UnsupportedVersion { found: u32 },
    /// The bytes are not the encoding of a token.
    #[error("approval token does not decode: {0}")]
    Format(postcard::Error),
    /// Bytes remain after the token.
    #[error("{0} bytes follow the approval token")]
    TrailingBytes(usize),
    /// A field is outside what the layout allows.
    #[error("approval token field {field}: {why}")]
    Invalid {
        field: &'static str,
        why: &'static str,
    },
}

impl From<LayoutError> for ApprovalTokenError {
    fn from(error: LayoutError) -> Self {
        match error {
            LayoutError::TooLong(len) => ApprovalTokenError::TooLong(len),
            LayoutError::UnsupportedVersion { found } => {
                ApprovalTokenError::UnsupportedVersion { found }
            }
            LayoutError::Format(source) => ApprovalTokenError::Format(source),
            LayoutError::TrailingBytes(len) => ApprovalTokenError::TrailingBytes(len),
        }
    }
}

/// Why a well-formed token does not allow its decision to be taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ApprovalRefusal {
    /// The token's `expires_at` has been reached.
    #[error("the approval token has expired")]
    Expired,
    #[error("the approval token names another agent")]
    OtherAgent,
    #[error("the approval token names another job")]
    OtherJob,
    #[error("the approval token names another operator than the agent's owner")]
    OtherOperator,
}

impl ApprovalToken {
    /// The bytes to sign. Refuses a token that [`decode`](Self::decode) would refuse.
    pub fn encode(&self) -> Result<Vec<u8>, ApprovalTokenError> {
        self.validate()?;
        let bytes = postcard::to_allocvec(self).map_err(ApprovalTokenError::Format)?;
        if bytes.len() > MAX_APPROVAL_TOKEN_LEN {
            return Err(ApprovalTokenError::TooLong(bytes.len()));
        }
        Ok(bytes)
    }

    /// Reads the payload of a verified envelope.
    pub fn decode(bytes: &[u8]) -> Result<Self, ApprovalTokenError> {
        let token: Self = decode_versioned(bytes, MAX_APPROVAL_TOKEN_LEN, APPROVAL_TOKEN_VERSION)?;
        token.validate()?;
        Ok(token)
    }

    /// The checks the layout cannot express: the version, the canonical job ID, the string bounds
    /// and that the token expires after it was issued.
    pub fn validate(&self) -> Result<(), ApprovalTokenError> {
        let invalid = |field, why| ApprovalTokenError::Invalid { field, why };
        if self.version != APPROVAL_TOKEN_VERSION {
            return Err(ApprovalTokenError::UnsupportedVersion {
                found: self.version,
            });
        }
        if !is_canonical_uuid(&self.job_id.0) {
            return Err(invalid(
                "job_id",
                "not a lowercase hyphenated UUID of 36 characters",
            ));
        }
        for (field, value) in [
            ("tenant_id", &self.tenant_id),
            ("operator_id", &self.operator_id),
            ("agent_id", &self.agent_id.0),
        ] {
            if value.is_empty() || value.len() > MAX_STRING_LEN {
                return Err(invalid(field, "must be 1 to 1024 bytes"));
            }
        }
        if self.expires_at <= self.issued_at {
            return Err(invalid("expires_at", "must be after issued_at"));
        }
        Ok(())
    }

    /// Whether the token allows deciding `job` on `agent` at `now`. `owner` is the agent's
    /// registered owner where only the owner may approve (the `personal` preset), and `None`
    /// where the server's choice of operator stands (design 6.8, ADR-559).
    pub fn check(
        &self,
        agent: &AgentId,
        job: &JobId,
        owner: Option<&str>,
        now: u64,
    ) -> Result<(), ApprovalRefusal> {
        if now >= self.expires_at {
            Err(ApprovalRefusal::Expired)
        } else if self.agent_id != *agent {
            Err(ApprovalRefusal::OtherAgent)
        } else if self.job_id != *job {
            Err(ApprovalRefusal::OtherJob)
        } else if owner.is_some_and(|owner| owner != self.operator_id) {
            Err(ApprovalRefusal::OtherOperator)
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared_crypto::instruction::Envelope;
    use shared_crypto::{Signer, SigningKey, approval as envelope};

    const JOB: &str = "0193c8a0-7b1e-7c2d-9a4f-3e5d6c7b8a90";

    fn token() -> ApprovalToken {
        ApprovalToken {
            version: APPROVAL_TOKEN_VERSION,
            tenant_id: "tenant".to_owned(),
            operator_id: "operator".to_owned(),
            agent_id: AgentId("agent".to_owned()),
            job_id: JobId(JOB.to_owned()),
            decision: OnSiteDecision::Approve,
            issued_at: 1_000,
            expires_at: 1_300,
        }
    }

    fn agent() -> AgentId {
        AgentId("agent".to_owned())
    }

    fn job() -> JobId {
        JobId(JOB.to_owned())
    }

    #[test]
    fn the_payload_has_the_documented_layout() {
        for (decision, byte) in [(OnSiteDecision::Approve, 0), (OnSiteDecision::Refuse, 1)] {
            let token = ApprovalToken {
                decision,
                ..token()
            };
            let mut want = vec![2];
            want.push(6);
            want.extend(b"tenant");
            want.push(8);
            want.extend(b"operator");
            want.push(5);
            want.extend(b"agent");
            want.push(36);
            want.extend(JOB.as_bytes());
            want.push(byte);
            want.extend([0xe8, 0x07, 0x94, 0x0a]); // 1000 and 1300 as varints
            assert_eq!(token.encode().unwrap(), want);
            assert_eq!(ApprovalToken::decode(&want), Ok(token));
        }
    }

    #[test]
    fn a_sealed_token_reads_back_after_its_signature_is_verified() {
        let key = SigningKey::generate().unwrap();
        for decision in [OnSiteDecision::Approve, OnSiteDecision::Refuse] {
            let sealed = ApprovalToken {
                decision,
                ..token()
            };
            let blob = envelope::seal(&key, &sealed.encode().unwrap()).unwrap();
            let env = Envelope::split(&blob).unwrap();
            envelope::verify(&key.public_key(), env.payload(), &env.signature().unwrap()).unwrap();
            let read = ApprovalToken::decode(env.payload()).unwrap();
            assert_eq!(read, sealed);
            read.check(&agent(), &job(), Some("operator"), 1_000)
                .unwrap();
            read.check(&agent(), &job(), None, 1_299).unwrap();
        }
    }

    /// A holder of a refusal cannot make an approval of it: the decision is signed.
    #[test]
    fn a_changed_decision_does_not_verify() {
        let key = SigningKey::generate().unwrap();
        let refusal = ApprovalToken {
            decision: OnSiteDecision::Refuse,
            ..token()
        };
        let mut blob = envelope::seal(&key, &refusal.encode().unwrap()).unwrap();
        let approval = token().encode().unwrap();
        let start = blob.len() - approval.len();
        assert_ne!(&blob[start..], &approval[..]);
        blob[start..].copy_from_slice(&approval);
        let env = Envelope::split(&blob).unwrap();
        assert_eq!(ApprovalToken::decode(env.payload()), Ok(token()));
        envelope::verify(&key.public_key(), env.payload(), &env.signature().unwrap()).unwrap_err();
        envelope::open(&key.public_key(), &blob).unwrap_err();
    }

    /// Version 1 named no decision.
    #[test]
    fn a_token_of_version_1_is_refused() {
        let first_layout = (
            1_u32, "tenant", "operator", "agent", JOB, 1_000_u64, 1_300_u64,
        );
        assert_eq!(
            ApprovalToken::decode(&postcard::to_allocvec(&first_layout).unwrap()),
            Err(ApprovalTokenError::UnsupportedVersion { found: 1 })
        );
    }

    #[test]
    fn an_expired_token_or_one_for_another_agent_job_or_owner_is_refused() {
        let token = token();
        let other_job = JobId("0193c8a0-7b1e-7c2d-9a4f-3e5d6c7b8a91".to_owned());
        for (refused, expected) in [
            (
                token.check(&agent(), &job(), None, 1_300),
                ApprovalRefusal::Expired,
            ),
            (
                token.check(&AgentId("other".to_owned()), &job(), None, 1_000),
                ApprovalRefusal::OtherAgent,
            ),
            (
                token.check(&agent(), &other_job, None, 1_000),
                ApprovalRefusal::OtherJob,
            ),
            (
                token.check(&agent(), &job(), Some("owner"), 1_000),
                ApprovalRefusal::OtherOperator,
            ),
        ] {
            assert_eq!(refused, Err(expected));
        }
    }

    #[test]
    fn a_token_that_does_not_outlive_its_issue_or_names_no_canonical_job_is_refused() {
        let never_valid = [1_000, 999].map(|expires_at| ApprovalToken {
            expires_at,
            ..token()
        });
        let other_job = ApprovalToken {
            job_id: JobId(JOB.to_uppercase()),
            ..token()
        };
        for (bad, field) in never_valid
            .into_iter()
            .map(|token| (token, "expires_at"))
            .chain([(other_job, "job_id")])
        {
            let bytes = postcard::to_allocvec(&bad).unwrap();
            for refused in [
                ApprovalToken::decode(&bytes).map(|_| ()),
                bad.encode().map(|_| ()),
            ] {
                assert!(
                    matches!(
                        refused,
                        Err(ApprovalTokenError::Invalid { field: named, .. }) if named == field
                    ),
                    "{field}: {refused:?}"
                );
            }
        }
    }

    #[test]
    fn a_payload_that_is_not_a_token_of_this_version_is_refused() {
        let mut bytes = token().encode().unwrap();
        bytes.push(0);
        assert_eq!(
            ApprovalToken::decode(&bytes),
            Err(ApprovalTokenError::TrailingBytes(1))
        );
        bytes[0] = 3;
        assert_eq!(
            ApprovalToken::decode(&bytes),
            Err(ApprovalTokenError::UnsupportedVersion { found: 3 })
        );
        let unbounded = ApprovalToken {
            operator_id: String::new(),
            ..token()
        };
        assert!(matches!(
            ApprovalToken::decode(&postcard::to_allocvec(&unbounded).unwrap()),
            Err(ApprovalTokenError::Invalid {
                field: "operator_id",
                ..
            })
        ));
        unbounded.encode().unwrap_err();
    }
}
