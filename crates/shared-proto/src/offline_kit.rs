//! The body of an offline kit (ADR-523, ADR-593).
//!
//! Design document sections: 5.7.2 offline kit / 11.1 signatures
//!
//! The server signs the exact bytes of [`OfflineKit::encode`] (the envelope and the signature
//! are in `shared_crypto::offline_kit`). The agent verifies those bytes before it calls
//! [`OfflineKit::decode`]. The layout is the postcard encoding of the struct, fields in
//! declaration order, with [`OFFLINE_KIT_VERSION`] first; a new field is a new version. A kit
//! over one of its bounds is refused, never cut down to it.

use crate::instruction::{LayoutError, decode_versioned};
use crate::{AgentId, MAX_STRING_LEN, is_canonical_uuid};
use serde::{Deserialize, Serialize};

/// The layout version this crate writes and the only one it reads.
pub const OFFLINE_KIT_VERSION: u32 = 1;

/// Longest kit payload, in bytes (64 KiB), the same bound as the envelope's.
pub const MAX_OFFLINE_KIT_LEN: usize = 64 * 1024;

/// Longest time from a kit's issue to its expiry, in seconds (24 hours).
pub const MAX_KIT_VALIDITY_SECS: u64 = 24 * 60 * 60;

/// Most runs a kit may allow.
pub const MAX_KIT_RUNS: u32 = 100;

/// The read-only procedures the server lets one agent's owner run offline, and for how long and
/// how often. Times are Unix seconds. The hashes are SHA-256.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfflineKit {
    /// [`OFFLINE_KIT_VERSION`].
    pub version: u32,
    /// The kit, as a canonical UUID text.
    pub kit_id: String,
    /// The agent the kit is for.
    pub agent_id: AgentId,
    /// The operator the kit was issued to.
    pub operator_id: String,
    /// When the server issued the kit.
    pub issued_at: u64,
    /// The kit starts nothing from this time on.
    pub expires_at: u64,
    /// How many runs the kit allows, 1 to [`MAX_KIT_RUNS`].
    pub run_limit: u32,
    /// The identification plan that selects the definitions for a vehicle (design 8.8.2).
    pub plan_hash: Option<[u8; 32]>,
    /// The procedures' IR documents, strictly ascending, so a set has one encoding (ADR-454).
    pub document_hashes: Vec<[u8; 32]>,
}

/// Why a kit payload was refused.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum OfflineKitError {
    /// Longer than [`MAX_OFFLINE_KIT_LEN`].
    #[error("offline kit is {0} bytes, over the {MAX_OFFLINE_KIT_LEN}-byte limit")]
    TooLong(usize),
    /// The layout version is not [`OFFLINE_KIT_VERSION`].
    #[error("unsupported offline kit version {found}, expected {OFFLINE_KIT_VERSION}")]
    UnsupportedVersion { found: u32 },
    /// The bytes are not the encoding of a kit.
    #[error("offline kit does not decode: {0}")]
    Format(postcard::Error),
    /// Bytes remain after the kit.
    #[error("{0} bytes follow the offline kit")]
    TrailingBytes(usize),
    /// A field is outside what the layout allows.
    #[error("offline kit field {field}: {why}")]
    Invalid {
        field: &'static str,
        why: &'static str,
    },
}

impl From<LayoutError> for OfflineKitError {
    fn from(error: LayoutError) -> Self {
        match error {
            LayoutError::TooLong(len) => OfflineKitError::TooLong(len),
            LayoutError::UnsupportedVersion { found } => {
                OfflineKitError::UnsupportedVersion { found }
            }
            LayoutError::Format(source) => OfflineKitError::Format(source),
            LayoutError::TrailingBytes(len) => OfflineKitError::TrailingBytes(len),
        }
    }
}

impl OfflineKit {
    /// The bytes to sign. Refuses a kit that [`decode`](Self::decode) would refuse.
    pub fn encode(&self) -> Result<Vec<u8>, OfflineKitError> {
        self.validate()?;
        let bytes = postcard::to_allocvec(self).map_err(OfflineKitError::Format)?;
        if bytes.len() > MAX_OFFLINE_KIT_LEN {
            return Err(OfflineKitError::TooLong(bytes.len()));
        }
        Ok(bytes)
    }

    /// Reads the payload of a verified envelope.
    pub fn decode(bytes: &[u8]) -> Result<Self, OfflineKitError> {
        let kit: Self = decode_versioned(bytes, MAX_OFFLINE_KIT_LEN, OFFLINE_KIT_VERSION)?;
        kit.validate()?;
        Ok(kit)
    }

    /// The checks the layout cannot express: the version, the canonical kit ID, the string
    /// bounds, the validity period, the run limit, the order of the document hashes and that the
    /// kit carries something.
    pub fn validate(&self) -> Result<(), OfflineKitError> {
        let invalid = |field, why| OfflineKitError::Invalid { field, why };
        if self.version != OFFLINE_KIT_VERSION {
            return Err(OfflineKitError::UnsupportedVersion {
                found: self.version,
            });
        }
        if !is_canonical_uuid(&self.kit_id) {
            return Err(invalid(
                "kit_id",
                "not a lowercase hyphenated UUID of 36 characters",
            ));
        }
        for (field, value) in [
            ("agent_id", &self.agent_id.0),
            ("operator_id", &self.operator_id),
        ] {
            if value.is_empty() || value.len() > MAX_STRING_LEN {
                return Err(invalid(field, "must be 1 to 1024 bytes"));
            }
        }
        match self.expires_at.checked_sub(self.issued_at) {
            Some(1..=MAX_KIT_VALIDITY_SECS) => {}
            _ => {
                return Err(invalid(
                    "expires_at",
                    "must be after issued_at and at most 24 hours after it",
                ));
            }
        }
        if !(1..=MAX_KIT_RUNS).contains(&self.run_limit) {
            return Err(invalid("run_limit", "must be 1 to 100"));
        }
        if !self.document_hashes.windows(2).all(|w| w[0] < w[1]) {
            return Err(invalid(
                "document_hashes",
                "must be strictly ascending, with no duplicate",
            ));
        }
        if self.plan_hash.is_none() && self.document_hashes.is_empty() {
            return Err(invalid(
                "document_hashes",
                "a kit without a plan must name a document",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KIT: &str = "0193c8a0-7b1e-7c2d-9a4f-3e5d6c7b8a90";

    fn kit() -> OfflineKit {
        OfflineKit {
            version: OFFLINE_KIT_VERSION,
            kit_id: KIT.to_owned(),
            agent_id: AgentId("agent".to_owned()),
            operator_id: "operator".to_owned(),
            issued_at: 1_000,
            expires_at: 1_000 + 24 * 60 * 60,
            run_limit: 100,
            plan_hash: None,
            document_hashes: vec![[1; 32], [2; 32]],
        }
    }

    /// The refusal of `bad`, by the encoder and by the decoder of its unchecked bytes.
    fn refused_field(bad: &OfflineKit) -> &'static str {
        let bytes = postcard::to_allocvec(bad).unwrap();
        let decoded = OfflineKit::decode(&bytes).unwrap_err();
        assert_eq!(bad.encode().unwrap_err(), decoded);
        match decoded {
            OfflineKitError::Invalid { field, .. } => field,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_payload_has_the_documented_layout() {
        let kit = OfflineKit {
            issued_at: 1_000,
            expires_at: 1_300,
            run_limit: 2,
            plan_hash: Some([9; 32]),
            document_hashes: vec![[7; 32]],
            ..kit()
        };
        let mut want = vec![1, 36];
        want.extend(KIT.as_bytes());
        want.push(5);
        want.extend(b"agent");
        want.push(8);
        want.extend(b"operator");
        want.extend([0xe8, 0x07, 0x94, 0x0a, 2, 1]); // 1000 and 1300 as varints, 2 runs, a plan
        want.extend([9; 32]);
        want.push(1);
        want.extend([7; 32]);
        assert_eq!(kit.encode().unwrap(), want);
        assert_eq!(OfflineKit::decode(&want), Ok(kit));
    }

    #[test]
    fn a_kit_at_its_limits_is_accepted() {
        let smallest = OfflineKit {
            expires_at: 1_001,
            run_limit: 1,
            operator_id: "o".to_owned(),
            agent_id: AgentId("a".to_owned()),
            ..kit()
        };
        let largest = OfflineKit {
            operator_id: "o".repeat(1024),
            agent_id: AgentId("a".repeat(1024)),
            ..kit()
        };
        let plan_only = OfflineKit {
            plan_hash: Some([3; 32]),
            document_hashes: Vec::new(),
            ..kit()
        };
        for good in [smallest, largest, plan_only] {
            assert_eq!(OfflineKit::decode(&good.encode().unwrap()), Ok(good));
        }
    }

    /// A field and a change that takes it over its bound.
    type OverBound = (&'static str, fn(&mut OfflineKit));

    #[test]
    fn a_kit_over_a_bound_is_refused() {
        let cases: [OverBound; 13] = [
            ("kit_id", |k| k.kit_id = KIT.to_uppercase()),
            ("agent_id", |k| k.agent_id.0.clear()),
            ("agent_id", |k| k.agent_id.0 = "a".repeat(1025)),
            ("operator_id", |k| k.operator_id.clear()),
            ("operator_id", |k| k.operator_id = "o".repeat(1025)),
            ("expires_at", |k| k.expires_at = k.issued_at),
            ("expires_at", |k| k.expires_at = k.issued_at - 1),
            ("expires_at", |k| k.expires_at += 1),
            ("run_limit", |k| k.run_limit = 0),
            ("run_limit", |k| k.run_limit = 101),
            ("document_hashes", |k| k.document_hashes.reverse()),
            ("document_hashes", |k| k.document_hashes = vec![[1; 32]; 2]),
            ("document_hashes", |k| k.document_hashes.clear()),
        ];
        for (field, change) in cases {
            let mut bad = kit();
            change(&mut bad);
            assert_eq!(refused_field(&bad), field, "{bad:?}");
        }
    }

    #[test]
    fn a_payload_that_is_not_a_kit_of_this_version_is_refused() {
        let mut bytes = kit().encode().unwrap();
        bytes.push(0);
        assert_eq!(
            OfflineKit::decode(&bytes),
            Err(OfflineKitError::TrailingBytes(1))
        );
        bytes[0] = 2;
        assert_eq!(
            OfflineKit::decode(&bytes),
            Err(OfflineKitError::UnsupportedVersion { found: 2 })
        );
        assert!(matches!(
            OfflineKit::decode(&[1]),
            Err(OfflineKitError::Format(_))
        ));
    }

    /// `count` distinct hashes, ascending.
    fn hashes(count: u32) -> Vec<[u8; 32]> {
        (0..count)
            .map(|n| {
                let mut hash = [0; 32];
                hash[..4].copy_from_slice(&n.to_be_bytes());
                hash
            })
            .collect()
    }

    /// A payload of exactly the bound, which the envelope takes too, and one byte more.
    #[test]
    fn a_payload_at_the_length_bound_is_accepted() {
        let mut full = OfflineKit {
            document_hashes: hashes(2046),
            ..kit()
        };
        let spare = MAX_OFFLINE_KIT_LEN - full.encode().unwrap().len();
        // The operator ID takes the rest, and its length stays one byte.
        assert!(spare < 100, "{spare}");
        full.operator_id.push_str(&"o".repeat(spare));
        let bytes = full.encode().unwrap();
        assert_eq!(bytes.len(), 64 * 1024);
        assert_eq!(OfflineKit::decode(&bytes).as_ref(), Ok(&full));
        let key = shared_crypto::SigningKey::generate().unwrap();
        shared_crypto::offline_kit::seal(&key, &bytes).unwrap();

        full.operator_id.push('o');
        assert_eq!(full.encode(), Err(OfflineKitError::TooLong(64 * 1024 + 1)));
    }

    /// Enough distinct hashes push an otherwise good kit over the payload bound.
    #[test]
    fn a_payload_over_the_length_bound_is_refused() {
        let big = OfflineKit {
            document_hashes: hashes(2100),
            ..kit()
        };
        let bytes = postcard::to_allocvec(&big).unwrap();
        let over = Err(OfflineKitError::TooLong(bytes.len()));
        assert_eq!(OfflineKit::decode(&bytes), over);
        assert_eq!(big.encode().map(|_| ()), over.map(|_| ()));
    }
}
