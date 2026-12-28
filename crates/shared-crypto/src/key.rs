//! Key, signature and signer types over ECDSA P-256 with SHA-256 (ADR-459).

use std::fmt;

use p256::ecdsa::signature::{Signer as _, Verifier as _};
use p256::ecdsa::{self, VerifyingKey};
use p256::elliptic_curve::Generate as _;
use p256::elliptic_curve::zeroize::Zeroizing;
use p256::pkcs8::Document;
use p256::pkcs8::{
    DecodePrivateKey, DecodePublicKey, EncodePrivateKey, EncodePublicKey, LineEnding,
};
use sha2::{Digest, Sha256};

/// Length in bytes of a [`Signature`]: the fixed-size r followed by s.
pub const SIGNATURE_LEN: usize = 64;

/// A key could not be decoded.
#[derive(Debug, thiserror::Error)]
pub enum KeyError {
    /// The bytes are not a PKCS#8 private key for P-256; the source is the decoder's error.
    #[error("not a PKCS#8 P-256 private key")]
    InvalidPrivateKey(#[source] p256::pkcs8::Error),
    /// The text is not one `PUBLIC KEY` PEM block, or the bytes or text are not an SPKI public
    /// key for a P-256 point for a reason the decoders do not report.
    #[error("not an SPKI P-256 public key")]
    InvalidPublicKey,
    /// The DER does not decode as an SPKI public key for a P-256 point; the source is the
    /// decoder's error.
    #[error("not an SPKI P-256 public key")]
    InvalidPublicKeyDer(#[source] p256::pkcs8::spki::Error),
    /// The PEM block does not decode; the source is the decoder's error.
    #[error("not an SPKI P-256 public key")]
    InvalidPublicKeyPem(#[source] p256::pkcs8::der::Error),
    /// The SPKI is valid but not in canonical form (uncompressed point, minimal DER).
    #[error("SPKI public key is not in canonical form")]
    NonCanonicalPublicKey,
}

/// Bytes are not a well-formed signature.
#[derive(Debug, thiserror::Error)]
pub enum SignatureError {
    /// A signature is exactly [`SIGNATURE_LEN`] bytes.
    #[error("signature must be {SIGNATURE_LEN} bytes, got {0}")]
    WrongLength(usize),
    /// r or s is zero or not below the group order; the source is the parser's error.
    #[error("signature scalar out of range")]
    OutOfRange(#[source] ecdsa::signature::Error),
}

/// A signature did not verify.
#[derive(Debug, thiserror::Error)]
pub enum VerifyError {
    /// The signature is in the high-S form, which this crate never produces and never accepts.
    #[error("signature is not in low-S form")]
    HighS,
    /// The signature does not match the key and message. The source is the verifier's error
    /// when the check ran the primitive, and `None` when it failed an earlier check.
    #[error("signature does not match the key and message")]
    Mismatch {
        /// The verifier's error.
        #[source]
        source: Option<ecdsa::signature::Error>,
    },
}

/// Why a signer failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignErrorKind {
    /// The key's store cannot be reached right now (locked, absent service); a retry may work.
    Unavailable,
    /// The store was reached and the signature could not be made.
    Failed,
}

/// A signer failed to sign (an operating-system or hardware store can fail). Its text names
/// only the [`SignErrorKind`]; the optional source is for logs and diagnosis.
///
/// Implementers of [`Signer`] must not put secret material (key bytes, PINs, passphrases) in
/// the source, since callers may log it.
#[derive(Debug)]
pub struct SignError {
    kind: SignErrorKind,
    source: Option<Box<dyn std::error::Error + Send + Sync>>,
}

impl SignError {
    /// An error of `kind` with no source.
    pub fn new(kind: SignErrorKind) -> Self {
        Self { kind, source: None }
    }

    /// An error of `kind` caused by `source`.
    pub fn with_source(
        kind: SignErrorKind,
        source: impl Into<Box<dyn std::error::Error + Send + Sync>>,
    ) -> Self {
        Self {
            kind,
            source: Some(source.into()),
        }
    }

    /// What went wrong, without detail.
    pub fn kind(&self) -> SignErrorKind {
        self.kind
    }
}

impl fmt::Display for SignError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            SignErrorKind::Unavailable => f.write_str("signing key store unavailable"),
            SignErrorKind::Failed => f.write_str("signing failed"),
        }
    }
}

impl std::error::Error for SignError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source
            .as_deref()
            .map(|e| e as &(dyn std::error::Error + 'static))
    }
}

/// Operating-system randomness could not be read. The source is the generator's error.
#[derive(Debug, thiserror::Error)]
#[error("operating-system randomness is unavailable")]
pub struct RandomError(#[source] Box<dyn std::error::Error + Send + Sync>);

impl RandomError {
    /// An error caused by `source`.
    pub fn new(source: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> Self {
        Self(source.into())
    }
}

/// Fills 32 bytes from operating-system randomness: a challenge or a nonce.
pub fn random_32() -> Result<[u8; 32], RandomError> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(RandomError::new)?;
    Ok(bytes)
}

/// A public key: P-256, carried as SPKI DER (ADR-459).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct PublicKey(VerifyingKey);

impl PublicKey {
    /// Decodes a DER SPKI. Anything but the canonical encoding is refused, so the stored bytes
    /// and the [`fingerprint`](Self::fingerprint) always describe the same key.
    pub fn from_spki_der(der: &[u8]) -> Result<Self, KeyError> {
        let key = VerifyingKey::from_public_key_der(der).map_err(KeyError::InvalidPublicKeyDer)?;
        let key = Self(key);
        if key.to_spki_der() != der {
            return Err(KeyError::NonCanonicalPublicKey);
        }
        Ok(key)
    }

    /// Decodes a PEM SPKI: one `PUBLIC KEY` block, nothing before it or after it, and the same
    /// canonical-form rule as [`from_spki_der`](Self::from_spki_der).
    pub fn from_spki_pem(pem: &str) -> Result<Self, KeyError> {
        // The decoder takes the first PEM block; the label is checked here, and the DER goes
        // through the canonical-form check.
        // Exactly one block and nothing else: no text before BEGIN, none after END.
        const BEGIN: &str = "-----BEGIN PUBLIC KEY-----";
        const END: &str = "-----END PUBLIC KEY-----";
        let end = pem.find(END).ok_or(KeyError::InvalidPublicKey)?;
        if !pem.starts_with(BEGIN) || !pem[end + END.len()..].trim().is_empty() {
            return Err(KeyError::InvalidPublicKey);
        }
        let (label, doc) = Document::from_pem(pem).map_err(KeyError::InvalidPublicKeyPem)?;
        if label != "PUBLIC KEY" {
            return Err(KeyError::InvalidPublicKey);
        }
        Self::from_spki_der(doc.as_bytes())
    }

    /// The canonical DER SPKI.
    pub fn to_spki_der(&self) -> Vec<u8> {
        self.0
            .to_public_key_der()
            .expect("encoding a valid P-256 public key cannot fail")
            .as_bytes()
            .to_vec()
    }

    /// The PEM SPKI (label `PUBLIC KEY`, LF line endings).
    pub fn to_spki_pem(&self) -> String {
        self.0
            .to_public_key_pem(LineEnding::LF)
            .expect("encoding a valid P-256 public key cannot fail")
    }

    /// SHA-256 of the canonical DER SPKI.
    pub fn fingerprint(&self) -> [u8; 32] {
        Sha256::digest(self.to_spki_der()).into()
    }

    /// The fingerprint as 64 lowercase hex digits.
    pub fn fingerprint_hex(&self) -> String {
        self.fingerprint()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }
}

impl fmt::Debug for PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PublicKey({})", self.fingerprint_hex())
    }
}

/// A 64-byte signature (r then s). It can hold the high-S form so that [`verify`] can refuse it
/// by name; [`Signer`]s only produce the low-S form.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Signature(ecdsa::Signature);

impl Signature {
    /// Parses exactly [`SIGNATURE_LEN`] bytes. Zero or out-of-range scalars are refused.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, SignatureError> {
        if bytes.len() != SIGNATURE_LEN {
            return Err(SignatureError::WrongLength(bytes.len()));
        }
        ecdsa::Signature::from_slice(bytes)
            .map(Self)
            .map_err(SignatureError::OutOfRange)
    }

    /// The fixed-size encoding.
    pub fn to_bytes(&self) -> [u8; SIGNATURE_LEN] {
        let mut out = [0u8; SIGNATURE_LEN];
        out.copy_from_slice(&self.0.to_bytes());
        out
    }

    fn is_low_s(&self) -> bool {
        self.0.normalize_s() == self.0
    }
}

impl fmt::Debug for Signature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Signature(")?;
        for b in self.to_bytes() {
            write!(f, "{b:02x}")?;
        }
        f.write_str(")")
    }
}

/// Checks `signature` over `message` against `key`: ECDSA P-256 with SHA-256, low-S only. The
/// primitive under [`verify_tagged`]; callers outside the crate use the tagged pair.
pub(crate) fn verify(
    key: &PublicKey,
    message: &[u8],
    signature: &Signature,
) -> Result<(), VerifyError> {
    if !signature.is_low_s() {
        return Err(VerifyError::HighS);
    }
    key.0
        .verify(message, &signature.0)
        .map_err(|source| VerifyError::Mismatch {
            source: Some(source),
        })
}

/// The bytes a tagged signature covers: the purpose tag with a 4-byte big-endian length, then
/// the body.
fn tagged_message(tag: &[u8], body: &[u8]) -> Vec<u8> {
    let len = u32::try_from(tag.len()).expect("tags are short constants");
    let mut out = Vec::with_capacity(4 + tag.len() + body.len());
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(tag);
    out.extend_from_slice(body);
    out
}

/// Signs `body` for the purpose named by `tag`. Every signed purpose goes through this pair
/// with a tag of its own, so a signature made for one purpose does not verify for another. The
/// callers are the connection proof, the job instruction (design 11.1), the registration
/// request and the registration response (ADR-463), the server's answer proof (ADR-504), the
/// on-site approval token (ADR-559) and the offline kit (ADR-593).
pub fn sign_tagged<S: Signer + ?Sized>(
    signer: &S,
    tag: &[u8],
    body: &[u8],
) -> Result<Signature, SignError> {
    signer.sign(&tagged_message(tag, body))
}

/// Verifies a signature made by [`sign_tagged`] with the same `tag`.
pub fn verify_tagged(
    key: &PublicKey,
    tag: &[u8],
    body: &[u8],
    signature: &Signature,
) -> Result<(), VerifyError> {
    verify(key, &tagged_message(tag, body), signature)
}

/// Something that holds a private key and signs with it: a [`SigningKey`] in memory, or a key
/// behind an operating-system store or a TPM, where signing can fail.
pub trait Signer {
    /// The public key that verifies this signer's signatures.
    fn public_key(&self) -> PublicKey;

    /// Signs `message` (SHA-256 is applied here) and returns the low-S form.
    fn sign(&self, message: &[u8]) -> Result<Signature, SignError>;
}

/// A private key held in memory. Its [`Debug`](fmt::Debug) output shows only the fingerprint,
/// and the secret is wiped when it is dropped.
pub struct SigningKey(ecdsa::SigningKey);

impl SigningKey {
    /// Generates a key from operating-system randomness.
    pub fn generate() -> Result<Self, RandomError> {
        Ok(Self(
            ecdsa::SigningKey::try_generate().map_err(RandomError::new)?,
        ))
    }

    /// Decodes a PKCS#8 DER private key, as written by [`to_pkcs8_der`](Self::to_pkcs8_der).
    pub fn from_pkcs8_der(der: &[u8]) -> Result<Self, KeyError> {
        ecdsa::SigningKey::from_pkcs8_der(der)
            .map(Self)
            .map_err(KeyError::InvalidPrivateKey)
    }

    /// The PKCS#8 DER private key, in a buffer that is wiped when dropped. For the key stores.
    pub fn to_pkcs8_der(&self) -> Zeroizing<Vec<u8>> {
        let doc = self
            .0
            .to_pkcs8_der()
            .expect("encoding a valid P-256 private key cannot fail");
        Zeroizing::new(doc.as_bytes().to_vec())
    }
}

impl Signer for SigningKey {
    fn public_key(&self) -> PublicKey {
        PublicKey(*self.0.verifying_key())
    }

    fn sign(&self, message: &[u8]) -> Result<Signature, SignError> {
        let sig: ecdsa::Signature = self
            .0
            .try_sign(message)
            .map_err(|e| SignError::with_source(SignErrorKind::Failed, e.to_string()))?;
        Ok(Signature(sig.normalize_s()))
    }
}

impl fmt::Debug for SigningKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "SigningKey({}, secret redacted)",
            self.public_key().fingerprint_hex()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The group order n of P-256.
    const ORDER: &str = "ffffffff00000000ffffffffffffffffbce6faada7179e84f3b9cac2fc632551";

    pub(crate) fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    /// `n - s` for a 32-byte big-endian s: flips low-S and high-S.
    fn negate_s(s: &[u8]) -> Vec<u8> {
        let n = hex(ORDER);
        let mut out = vec![0u8; 32];
        let mut borrow = 0i16;
        for i in (0..32).rev() {
            let mut d = i16::from(n[i]) - i16::from(s[i]) - borrow;
            borrow = i16::from(d < 0);
            if d < 0 {
                d += 256;
            }
            out[i] = u8::try_from(d).expect("a byte difference with its borrow is in 0..=255");
        }
        out
    }

    fn with_s(sig: &Signature, s: &[u8]) -> Signature {
        let mut bytes = sig.to_bytes();
        bytes[32..].copy_from_slice(s);
        Signature::from_bytes(&bytes).unwrap()
    }

    // Known-answer data: RFC 6979 appendix A.2.5 (P-256, SHA-256).
    const KAT_SECRET: &str = "c9afa9d845ba75166b5c215767b1d6934e50c3db36e89b127b8a622b120f6721";
    const KAT_X: &str = "60fed4ba255a9d31c961eb74c6356d68c049b8923b61fa6ce669622e60f29fb6";
    const KAT_Y: &str = "7903fe1008b8bc99a41ae9e95628bc64f2f1b20c2d7e9f5177a3c294d4462299";
    // (message, r, s) as the RFC lists them; "sample"'s s is the high-S form.
    const KAT: [(&str, &str, &str); 2] = [
        (
            "sample",
            "efd48b2aacb6a8fd1140dd9cd45e81d69d2c877b56aaf991c34d0ea84eaf3716",
            "f7cb1c942d657c41d436c7a1b6e29f65f3e900dbb9aff4064dc4ab2f843acda8",
        ),
        (
            "test",
            "f1abb023518351cd71d881567b1ea663ed3efcf6c5132b354f28d3b0b7d38367",
            "019f4113742a2b14bd25926b49c649155f267e60d3814b4c0cc84250e46f0083",
        ),
    ];

    fn kat_public() -> PublicKey {
        let mut der = hex("3059301306072a8648ce3d020106082a8648ce3d030107034200");
        der.push(4);
        der.extend(hex(KAT_X));
        der.extend(hex(KAT_Y));
        PublicKey::from_spki_der(&der).unwrap()
    }

    fn kat_signing() -> SigningKey {
        // PKCS#8 wrapper around the bare scalar (no embedded public key).
        let mut der = hex("3041020100301306072a8648ce3d020106082a8648ce3d030107042730250201010420");
        der.extend(hex(KAT_SECRET));
        SigningKey::from_pkcs8_der(&der).unwrap()
    }

    fn sig_of(r: &str, s: &[u8]) -> Signature {
        let mut b = hex(r);
        b.extend_from_slice(s);
        Signature::from_bytes(&b).unwrap()
    }

    #[test]
    fn known_answer_verifies_in_low_s_form() {
        let key = kat_public();
        for (msg, r, s) in KAT {
            let s = hex(s);
            // Present each vector in its low-S form, which is the only one accepted.
            let low = if sig_of(r, &s).is_low_s() {
                s
            } else {
                negate_s(&s)
            };
            verify(&key, msg.as_bytes(), &sig_of(r, &low)).unwrap();
        }
    }

    #[test]
    fn known_answer_high_s_form_is_refused() {
        let key = kat_public();
        let (msg, r, s) = KAT[0];
        let high = sig_of(r, &hex(s));
        assert!(!high.is_low_s());
        assert!(matches!(
            verify(&key, msg.as_bytes(), &high),
            Err(VerifyError::HighS)
        ));
    }

    #[test]
    fn known_answer_wrong_message_is_refused() {
        let (_, r, s) = KAT[1];
        let sig = sig_of(r, &hex(s));
        assert!(matches!(
            verify(&kat_public(), b"sample", &sig),
            Err(VerifyError::Mismatch { .. })
        ));
    }

    #[test]
    fn signing_reproduces_the_known_answers() {
        // RFC 6979 signing is deterministic; the signer returns the low-S form of each answer.
        let key = kat_signing();
        assert_eq!(key.public_key(), kat_public());
        for (msg, r, s) in KAT {
            let s = hex(s);
            let sig = sig_of(r, &s);
            let low = if sig.is_low_s() { s } else { negate_s(&s) };
            assert_eq!(key.sign(msg.as_bytes()).unwrap(), sig_of(r, &low));
        }
    }

    #[test]
    fn round_trip_and_refusals() {
        let key = SigningKey::generate().unwrap();
        let other = SigningKey::generate().unwrap();
        let sig = key.sign(b"message").unwrap();
        verify(&key.public_key(), b"message", &sig).unwrap();
        assert!(matches!(
            verify(&other.public_key(), b"message", &sig),
            Err(VerifyError::Mismatch { .. })
        ));
        assert!(matches!(
            verify(&key.public_key(), b"messagf", &sig),
            Err(VerifyError::Mismatch { .. })
        ));
        assert!(matches!(
            verify(&key.public_key(), b"", &sig),
            Err(VerifyError::Mismatch { .. })
        ));
    }

    #[test]
    fn a_signature_is_low_s_and_its_high_s_twin_is_refused() {
        let key = SigningKey::generate().unwrap();
        for i in 0..16u8 {
            let sig = key.sign(&[i]).unwrap();
            assert!(sig.is_low_s());
            let twin = with_s(&sig, &negate_s(&sig.to_bytes()[32..]));
            assert!(!twin.is_low_s());
            assert!(matches!(
                verify(&key.public_key(), &[i], &twin),
                Err(VerifyError::HighS)
            ));
        }
    }

    #[test]
    fn signature_bytes_must_be_exactly_64() {
        let sig = SigningKey::generate().unwrap().sign(b"m").unwrap();
        let bytes = sig.to_bytes();
        assert_eq!(Signature::from_bytes(&bytes).unwrap(), sig);
        assert!(matches!(
            Signature::from_bytes(&bytes[..63]),
            Err(SignatureError::WrongLength(63))
        ));
        let mut long = bytes.to_vec();
        long.push(0);
        assert!(matches!(
            Signature::from_bytes(&long),
            Err(SignatureError::WrongLength(65))
        ));
        assert!(matches!(
            Signature::from_bytes(&[]),
            Err(SignatureError::WrongLength(0))
        ));
        assert!(matches!(
            Signature::from_bytes(&[0u8; 64]),
            Err(SignatureError::OutOfRange(_))
        ));
        assert!(matches!(
            Signature::from_bytes(&[0xff; 64]),
            Err(SignatureError::OutOfRange(_))
        ));
    }

    #[test]
    fn a_flipped_signature_bit_does_not_verify() {
        let key = SigningKey::generate().unwrap();
        let sig = key.sign(b"m").unwrap();
        for bit in [0usize, 100, 255] {
            let mut bytes = sig.to_bytes();
            bytes[bit / 8] ^= 1 << (bit % 8);
            if let Ok(bad) = Signature::from_bytes(&bytes) {
                assert!(verify(&key.public_key(), b"m", &bad).is_err());
            }
        }
    }

    #[test]
    fn public_key_encodings_round_trip() {
        let key = SigningKey::generate().unwrap().public_key();
        let der = key.to_spki_der();
        assert_eq!(PublicKey::from_spki_der(&der).unwrap(), key);
        let pem = key.to_spki_pem();
        assert!(pem.starts_with("-----BEGIN PUBLIC KEY-----\n"));
        assert_eq!(PublicKey::from_spki_pem(&pem).unwrap(), key);
        assert_eq!(key.fingerprint(), <[u8; 32]>::from(Sha256::digest(&der)));
        assert_eq!(key.fingerprint_hex().len(), 64);
    }

    #[test]
    fn malformed_public_keys_are_refused() {
        let key = kat_public();
        let der = key.to_spki_der();
        PublicKey::from_spki_der(&[]).unwrap_err();
        PublicKey::from_spki_der(&der[..der.len() - 1]).unwrap_err();
        let mut long = der.clone();
        long.push(0);
        PublicKey::from_spki_der(&long).unwrap_err();
        // Last byte of the point changed: the point is no longer on the curve.
        let mut off_curve = der.clone();
        *off_curve.last_mut().unwrap() ^= 1;
        assert!(matches!(
            PublicKey::from_spki_der(&off_curve),
            Err(KeyError::InvalidPublicKeyDer(_))
        ));
        // The identity point, as an all-zero uncompressed point and as the one-byte form.
        let mut identity = hex("3059301306072a8648ce3d020106082a8648ce3d030107034200");
        identity.push(4);
        identity.extend([0u8; 64]);
        assert!(matches!(
            PublicKey::from_spki_der(&identity),
            Err(KeyError::InvalidPublicKeyDer(_))
        ));
        let one_byte = hex("3019301306072a8648ce3d020106082a8648ce3d03010703020000");
        assert!(matches!(
            PublicKey::from_spki_der(&one_byte),
            Err(KeyError::InvalidPublicKeyDer(_))
        ));
        // A P-384 key's algorithm identifiers (curve OID 1.3.132.0.34) are not accepted.
        let mut p384 = hex("3076301006072a8648ce3d020106052b81040022036200");
        p384.push(4);
        p384.extend(der[der.len() - 64..].iter().cycle().take(96));
        assert!(matches!(
            PublicKey::from_spki_der(&p384),
            Err(KeyError::InvalidPublicKeyDer(_))
        ));
    }

    /// The compressed form of the KAT public key as SPKI DER.
    fn compressed_kat_der() -> Vec<u8> {
        let y = hex(KAT_Y);
        let mut der = hex("3039301306072a8648ce3d020106082a8648ce3d030107032200");
        der.push(if y[31] & 1 == 0 { 2 } else { 3 });
        der.extend(hex(KAT_X));
        der
    }

    #[test]
    fn compressed_point_is_not_canonical_in_der_or_pem() {
        let der = compressed_kat_der();
        assert!(matches!(
            PublicKey::from_spki_der(&der),
            Err(KeyError::NonCanonicalPublicKey)
        ));
        let pem = Document::try_from(der.as_slice())
            .unwrap()
            .to_pem("PUBLIC KEY", LineEnding::LF)
            .unwrap();
        assert!(matches!(
            PublicKey::from_spki_pem(&pem),
            Err(KeyError::NonCanonicalPublicKey)
        ));
    }

    #[test]
    fn pem_with_wrong_label_or_extra_text_is_refused() {
        let key = SigningKey::generate().unwrap().public_key();
        let good = key.to_spki_pem();
        PublicKey::from_spki_pem(&good).unwrap();
        for label in ["PRIVATE KEY", "CERTIFICATE"] {
            let pem = good.replace("PUBLIC KEY", label);
            assert!(PublicKey::from_spki_pem(&pem).is_err(), "{label}");
        }
        PublicKey::from_spki_pem("").unwrap_err();
        PublicKey::from_spki_pem("not pem").unwrap_err();
        PublicKey::from_spki_pem(&format!("junk\n{good}")).unwrap_err();
        PublicKey::from_spki_pem(&format!("{good}junk\n")).unwrap_err();
    }

    #[test]
    fn scalars_at_and_beyond_the_group_order_are_refused() {
        let ok = hex("0000000000000000000000000000000000000000000000000000000000000001");
        let cat = |r: &str, s: &[u8]| {
            let mut b = hex(r);
            b.extend_from_slice(s);
            Signature::from_bytes(&b)
        };
        let n = hex(ORDER);
        assert!(matches!(
            cat(ORDER, &ok),
            Err(SignatureError::OutOfRange(_))
        ));
        assert!(matches!(
            cat(
                "0000000000000000000000000000000000000000000000000000000000000001",
                &n
            ),
            Err(SignatureError::OutOfRange(_))
        ));
        let zero = [0u8; 32];
        assert!(matches!(cat(ORDER, &n), Err(SignatureError::OutOfRange(_))));
        assert!(matches!(
            cat(
                "0000000000000000000000000000000000000000000000000000000000000001",
                &zero
            ),
            Err(SignatureError::OutOfRange(_))
        ));
    }

    #[test]
    fn the_low_s_boundary_is_half_the_order() {
        let one = "0000000000000000000000000000000000000000000000000000000000000001";
        let half_low = hex("7fffffff800000007fffffffffffffffde737d56d38bcf4279dce5617e3192a8");
        let half_high = hex("7fffffff800000007fffffffffffffffde737d56d38bcf4279dce5617e3192a9");
        let low = sig_of(one, &half_low);
        let high = sig_of(one, &half_high);
        assert!(low.is_low_s());
        assert!(!high.is_low_s());
        let key = kat_public();
        assert!(matches!(
            verify(&key, b"m", &low),
            Err(VerifyError::Mismatch { .. })
        ));
        assert!(matches!(verify(&key, b"m", &high), Err(VerifyError::HighS)));
    }

    #[test]
    fn pkcs8_with_a_public_key_that_does_not_match_its_secret_is_refused() {
        // ECPrivateKey with the KAT secret and the public point of another key.
        let other = SigningKey::generate().unwrap().public_key().to_spki_der();
        let point = &other[other.len() - 65..];
        let mut der = hex("3081870201003013");
        der.extend(hex("06072a8648ce3d020106082a8648ce3d030107"));
        der.extend(hex("046d306b0201010420"));
        der.extend(hex(KAT_SECRET));
        der.extend(hex("a144034200"));
        der.extend_from_slice(point);
        SigningKey::from_pkcs8_der(&der).unwrap_err();
        // The same document with the matching point is accepted.
        let mut matching = der[..der.len() - 65].to_vec();
        matching.push(4);
        matching.extend(hex(KAT_X));
        matching.extend(hex(KAT_Y));
        assert_eq!(
            SigningKey::from_pkcs8_der(&matching).unwrap().public_key(),
            kat_public()
        );
    }

    #[test]
    fn private_key_round_trips_through_pkcs8() {
        let key = SigningKey::generate().unwrap();
        let der = key.to_pkcs8_der();
        let back = SigningKey::from_pkcs8_der(&der).unwrap();
        assert_eq!(back.public_key(), key.public_key());
        // Signing is deterministic, so equal keys give equal signatures.
        assert_eq!(back.sign(b"m").unwrap(), key.sign(b"m").unwrap());
        SigningKey::from_pkcs8_der(&der[..der.len() - 1]).unwrap_err();
        SigningKey::from_pkcs8_der(&[]).unwrap_err();
        // A public key is not a private key.
        SigningKey::from_pkcs8_der(&key.public_key().to_spki_der()).unwrap_err();
    }

    #[test]
    fn debug_output_hides_the_secret() {
        let key = kat_signing();
        let shown = format!("{key:?} {:#?}", key);
        assert!(shown.contains("redacted"));
        assert!(!shown.to_lowercase().contains(KAT_SECRET));
        assert!(!shown.to_lowercase().contains(&KAT_SECRET[..16]));
    }

    #[test]
    fn random_values_differ() {
        assert_ne!(random_32().unwrap(), random_32().unwrap());
    }

    #[test]
    fn signer_trait_object_signs() {
        let key = SigningKey::generate().unwrap();
        let dynamic: &dyn Signer = &key;
        let sig = dynamic.sign(b"m").unwrap();
        verify(&dynamic.public_key(), b"m", &sig).unwrap();
    }
}
