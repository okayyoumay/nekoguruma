//! The body of an offline token (ADR-612).
//!
//! Design document sections: 5.7.1 offline UI path / 5.7.2 offline kit / 11.1 signatures
//!
//! The server signs the exact bytes of [`OfflineToken::encode`] (the envelope and the signature
//! are in `shared_crypto::offline_token`) and delivers the blob with an offline kit. It names
//! that kit, and expires with it. The layout is the postcard encoding of the struct, fields in
//! declaration order, with [`OFFLINE_TOKEN_VERSION`] first; a new field is a new version.

use crate::instruction::{LayoutError, decode_versioned};
use crate::{AgentId, MAX_STRING_LEN, OfflineKit, is_canonical_uuid};
use serde::{Deserialize, Serialize};

/// The layout version this crate writes and the only one it reads.
pub const OFFLINE_TOKEN_VERSION: u32 = 1;

/// Longest token payload, in bytes.
pub const MAX_OFFLINE_TOKEN_LEN: usize = 4 * 1024;

/// That the holder may ask one agent, offline, as the operator of one kit, until the kit expires.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfflineToken {
    /// [`OFFLINE_TOKEN_VERSION`].
    pub version: u32,
    /// The kit the token comes with, as a canonical UUID text.
    pub kit_id: String,
    /// The agent the kit is for.
    pub agent_id: AgentId,
    /// The operator the kit was issued to.
    pub operator_id: String,
    /// The kit's expiry, Unix seconds.
    pub expires_at: u64,
}

/// Why a token payload was refused.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum OfflineTokenError {
    /// Longer than [`MAX_OFFLINE_TOKEN_LEN`].
    #[error("offline token is {0} bytes, over the {MAX_OFFLINE_TOKEN_LEN}-byte limit")]
    TooLong(usize),
    /// The layout version is not [`OFFLINE_TOKEN_VERSION`].
    #[error("unsupported offline token version {found}, expected {OFFLINE_TOKEN_VERSION}")]
    UnsupportedVersion { found: u32 },
    /// The bytes are not the encoding of a token.
    #[error("offline token does not decode")]
    Format(#[source] postcard::Error),
    /// Bytes remain after the token.
    #[error("{0} bytes follow the offline token")]
    TrailingBytes(usize),
    /// A field is outside what the layout allows.
    #[error("offline token field {0} is out of bounds")]
    Invalid(&'static str),
}

impl From<LayoutError> for OfflineTokenError {
    fn from(error: LayoutError) -> Self {
        match error {
            LayoutError::TooLong(len) => OfflineTokenError::TooLong(len),
            LayoutError::UnsupportedVersion { found } => {
                OfflineTokenError::UnsupportedVersion { found }
            }
            LayoutError::Format(source) => OfflineTokenError::Format(source),
            LayoutError::TrailingBytes(len) => OfflineTokenError::TrailingBytes(len),
        }
    }
}

impl OfflineToken {
    /// The token that goes with `kit`.
    pub fn for_kit(kit: &OfflineKit) -> Self {
        Self {
            version: OFFLINE_TOKEN_VERSION,
            kit_id: kit.kit_id.clone(),
            agent_id: kit.agent_id.clone(),
            operator_id: kit.operator_id.clone(),
            expires_at: kit.expires_at,
        }
    }

    /// Whether the token names this kit, its agent, its operator and its expiry.
    pub fn belongs_to(&self, kit: &OfflineKit) -> bool {
        self.kit_id == kit.kit_id
            && self.agent_id == kit.agent_id
            && self.operator_id == kit.operator_id
            && self.expires_at == kit.expires_at
    }

    /// The bytes to sign. Refuses a token that [`decode`](Self::decode) would refuse.
    pub fn encode(&self) -> Result<Vec<u8>, OfflineTokenError> {
        self.validate()?;
        let bytes = postcard::to_allocvec(self).map_err(OfflineTokenError::Format)?;
        if bytes.len() > MAX_OFFLINE_TOKEN_LEN {
            return Err(OfflineTokenError::TooLong(bytes.len()));
        }
        Ok(bytes)
    }

    /// Reads the payload of a verified envelope.
    pub fn decode(bytes: &[u8]) -> Result<Self, OfflineTokenError> {
        let token: Self = decode_versioned(bytes, MAX_OFFLINE_TOKEN_LEN, OFFLINE_TOKEN_VERSION)?;
        token.validate()?;
        Ok(token)
    }

    fn validate(&self) -> Result<(), OfflineTokenError> {
        if self.version != OFFLINE_TOKEN_VERSION {
            return Err(OfflineTokenError::UnsupportedVersion {
                found: self.version,
            });
        }
        if !is_canonical_uuid(&self.kit_id) {
            return Err(OfflineTokenError::Invalid("kit_id"));
        }
        for (field, value) in [
            ("agent_id", &self.agent_id.0),
            ("operator_id", &self.operator_id),
        ] {
            if value.is_empty() || value.len() > MAX_STRING_LEN {
                return Err(OfflineTokenError::Invalid(field));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token() -> OfflineToken {
        OfflineToken {
            version: OFFLINE_TOKEN_VERSION,
            kit_id: "0193c8a0-7b1e-7c2d-9a4f-3e5d6c7b8a90".to_owned(),
            agent_id: AgentId("agent".to_owned()),
            operator_id: "operator".to_owned(),
            expires_at: 1_300,
        }
    }

    #[test]
    fn a_token_round_trips_and_a_bad_one_is_refused() {
        let bytes = token().encode().unwrap();
        assert_eq!(OfflineToken::decode(&bytes), Ok(token()));
        let mut longer = bytes.clone();
        longer.push(0);
        assert_eq!(
            OfflineToken::decode(&longer),
            Err(OfflineTokenError::TrailingBytes(1))
        );
        let mut newer = bytes;
        newer[0] = 2;
        assert_eq!(
            OfflineToken::decode(&newer),
            Err(OfflineTokenError::UnsupportedVersion { found: 2 })
        );
        for (field, change) in [
            ("kit_id", (|t| t.kit_id.clear()) as fn(&mut OfflineToken)),
            ("agent_id", |t| t.agent_id.0.clear()),
            ("operator_id", |t| t.operator_id = "o".repeat(1025)),
        ] {
            let mut bad = token();
            change(&mut bad);
            let bytes = postcard::to_allocvec(&bad).unwrap();
            let refused = Err(OfflineTokenError::Invalid(field));
            assert_eq!(OfflineToken::decode(&bytes), refused);
        }
    }
}
