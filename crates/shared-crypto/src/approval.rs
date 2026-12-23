//! The on-site approval token's signature (ADR-559, design 6.3, 11.1).
//!
//! The server signs the exact bytes of a token's payload into the envelope of
//! [`crate::instruction`] (format byte, key fingerprint, low-S signature, payload), under
//! [`DOMAIN_TAG`], so a job instruction never verifies as an approval token or the reverse. A
//! verifier splits the blob with [`crate::instruction::Envelope::split`], compares the
//! fingerprint with the key it trusts, verifies with [`verify`] and only then parses the
//! payload, whose layout (`ApprovalToken`) lives in `shared-proto`.

use crate::instruction::{SealError, seal_under};
use crate::{PublicKey, Signature, Signer, VerifyError, verify_tagged};

/// The tag that names on-site approval tokens in every signature made for them.
pub const DOMAIN_TAG: &[u8] = b"nekoguruma on-site approval token";

/// Signs `payload` and joins the envelope: the blob the server answers.
pub fn seal<S: Signer + ?Sized>(signer: &S, payload: &[u8]) -> Result<Vec<u8>, SealError> {
    seal_under(signer, DOMAIN_TAG, payload)
}

/// Verifies an approval token's signature over `payload` against `key`.
pub fn verify(key: &PublicKey, payload: &[u8], signature: &Signature) -> Result<(), VerifyError> {
    verify_tagged(key, DOMAIN_TAG, payload, signature)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instruction::{self, Envelope};
    use crate::{SigningKey, random_32};

    /// Whether `blob` splits, carries a parsable signature and verifies as an approval token.
    fn verifies(key: &PublicKey, blob: &[u8]) -> bool {
        Envelope::split(blob).is_ok_and(|env| {
            env.signature()
                .is_ok_and(|signature| verify(key, env.payload(), &signature).is_ok())
        })
    }

    #[test]
    fn a_sealed_token_verifies_and_carries_its_payload() {
        let key = SigningKey::generate().unwrap();
        let payload = random_32().unwrap();
        let blob = seal(&key, &payload).unwrap();
        let env = Envelope::split(&blob).unwrap();
        assert_eq!(env.fingerprint(), &key.public_key().fingerprint());
        assert_eq!(env.payload(), &payload[..]);
        assert!(verifies(&key.public_key(), &blob));
    }

    #[test]
    fn another_key_or_a_changed_byte_does_not_verify() {
        let key = SigningKey::generate().unwrap();
        let public = key.public_key();
        let blob = seal(&key, &random_32().unwrap()).unwrap();
        let other = SigningKey::generate().unwrap().public_key();
        assert!(!verifies(&other, &blob));
        // The fingerprint (bytes 1 to 32) only selects a key and is not signed.
        for at in (0..blob.len()).filter(|at| !(1..=32).contains(at)) {
            let mut changed = blob.clone();
            changed[at] ^= 0x01;
            assert!(!verifies(&public, &changed), "byte {at}");
        }
    }

    #[test]
    fn a_token_and_a_job_instruction_never_verify_as_each_other() {
        let key = SigningKey::generate().unwrap();
        let public = key.public_key();
        let payload = random_32().unwrap();
        let as_instruction = instruction::seal(&key, &payload).unwrap();
        assert!(!verifies(&public, &as_instruction));
        let token = seal(&key, &payload).unwrap();
        let env = Envelope::split(&token).unwrap();
        assert!(instruction::verify(&public, env.payload(), &env.signature().unwrap()).is_err());
    }
}
