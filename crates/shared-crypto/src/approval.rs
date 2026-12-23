//! The on-site approval token's signature (ADR-559, design 6.3, 11.1).
//!
//! The server signs the exact bytes of a token's payload into the envelope of
//! [`crate::instruction`] (format byte, key fingerprint, low-S signature, payload), under
//! [`DOMAIN_TAG`], so a job instruction never verifies as an approval token or the reverse. A
//! verifier opens the blob with [`open`], which compares the fingerprint with the key it trusts
//! and verifies the signature, and only then parses the payload, whose layout (`ApprovalToken`)
//! lives in `shared-proto`.

use crate::instruction::{OpenError, SealError, open_under, seal_under};
use crate::{PublicKey, Signature, Signer, VerifyError, verify_tagged};

/// The tag that names on-site approval tokens in every signature made for them.
pub const DOMAIN_TAG: &[u8] = b"nekoguruma on-site approval token";

/// Signs `payload` and joins the envelope: the blob the server answers.
pub fn seal<S: Signer + ?Sized>(signer: &S, payload: &[u8]) -> Result<Vec<u8>, SealError> {
    seal_under(signer, DOMAIN_TAG, payload)
}

/// Opens an approval token's envelope against the trusted key and returns the payload bytes,
/// exactly as delivered.
pub fn open<'a>(trusted_key: &PublicKey, bytes: &'a [u8]) -> Result<&'a [u8], OpenError> {
    open_under(trusted_key, DOMAIN_TAG, bytes)
}

/// Verifies an approval token's signature over `payload` against `key`.
pub fn verify(key: &PublicKey, payload: &[u8], signature: &Signature) -> Result<(), VerifyError> {
    verify_tagged(key, DOMAIN_TAG, payload, signature)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instruction::Envelope;
    use crate::{SigningKey, random_32};

    #[test]
    fn a_sealed_token_opens_and_carries_its_payload() {
        let key = SigningKey::generate().unwrap();
        let payload = random_32().unwrap();
        let blob = seal(&key, &payload).unwrap();
        let env = Envelope::split(&blob).unwrap();
        assert_eq!(env.fingerprint(), &key.public_key().fingerprint());
        assert_eq!(env.payload(), &payload[..]);
        assert_eq!(open(&key.public_key(), &blob).unwrap(), &payload[..]);
    }

    #[test]
    fn another_key_or_a_changed_byte_does_not_open() {
        let key = SigningKey::generate().unwrap();
        let public = key.public_key();
        let blob = seal(&key, &random_32().unwrap()).unwrap();
        let other = SigningKey::generate().unwrap().public_key();
        open(&other, &blob).unwrap_err();
        for at in 0..blob.len() {
            let mut changed = blob.clone();
            changed[at] ^= 0x01;
            assert!(open(&public, &changed).is_err(), "byte {at}");
        }
    }
}
