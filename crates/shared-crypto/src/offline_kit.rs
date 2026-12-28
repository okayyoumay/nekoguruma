//! The offline kit's signature (ADR-593, design 5.7.2, 11.1).
//!
//! The server signs the exact bytes of a kit's payload into the envelope of
//! [`crate::instruction`] (format byte, key fingerprint, low-S signature, payload), under
//! [`DOMAIN_TAG`], so neither a job instruction nor an approval token verifies as a kit, or the
//! reverse. A verifier opens the blob with [`open`], which compares the fingerprint with the key
//! it trusts and verifies the signature, and only then parses the payload, whose layout
//! (`OfflineKit`) lives in `shared-proto`.

use crate::instruction::{OpenError, SealError, open_under, seal_under};
use crate::{PublicKey, Signer};

/// The tag that names offline kits in every signature made for them.
pub const DOMAIN_TAG: &[u8] = b"nekoguruma offline kit";

/// Signs `payload` and joins the envelope: the blob the server delivers.
pub fn seal<S: Signer + ?Sized>(signer: &S, payload: &[u8]) -> Result<Vec<u8>, SealError> {
    seal_under(signer, DOMAIN_TAG, payload)
}

/// Opens an offline kit's envelope against the trusted key and returns the payload bytes,
/// exactly as delivered.
pub fn open<'a>(trusted_key: &PublicKey, bytes: &'a [u8]) -> Result<&'a [u8], OpenError> {
    open_under(trusted_key, DOMAIN_TAG, bytes)
}
