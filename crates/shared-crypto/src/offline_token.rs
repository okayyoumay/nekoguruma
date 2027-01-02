//! The offline token's signature (ADR-612, design 5.7.2, 11.1).
//!
//! The server signs the exact bytes of a token's payload into the envelope of
//! [`crate::instruction`] under [`DOMAIN_TAG`], so no other signed blob, the offline kit it
//! comes with included, verifies as an offline token, or the reverse. A verifier opens the blob
//! with [`open`] before it parses the payload, whose layout (`OfflineToken`) lives in
//! `shared-proto`.

use crate::instruction::{OpenError, SealError, open_under, seal_under};
use crate::{PublicKey, Signer};

/// The tag that names offline tokens in every signature made for them.
pub const DOMAIN_TAG: &[u8] = b"nekoguruma offline token";

/// Signs `payload` and joins the envelope: the blob the server delivers with a kit.
pub fn seal<S: Signer + ?Sized>(signer: &S, payload: &[u8]) -> Result<Vec<u8>, SealError> {
    seal_under(signer, DOMAIN_TAG, payload)
}

/// Opens an offline token's envelope against the trusted key and returns the payload bytes,
/// exactly as delivered.
pub fn open<'a>(trusted_key: &PublicKey, bytes: &'a [u8]) -> Result<&'a [u8], OpenError> {
    open_under(trusted_key, DOMAIN_TAG, bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SigningKey;

    #[test]
    fn a_token_opens_only_as_a_token_and_only_under_its_key() {
        let key = SigningKey::generate().unwrap();
        let public = key.public_key();
        let blob = seal(&key, b"payload").unwrap();
        assert_eq!(open(&public, &blob).unwrap(), b"payload");
        crate::offline_kit::open(&public, &blob).unwrap_err();
        open(
            &public,
            &crate::offline_kit::seal(&key, b"payload").unwrap(),
        )
        .unwrap_err();
        open(&SigningKey::generate().unwrap().public_key(), &blob).unwrap_err();
        crate::instruction::open(&public, &blob).unwrap_err();
        let instruction = crate::instruction::seal(&key, b"payload").unwrap();
        open(&public, &instruction).unwrap_err();
    }
}
