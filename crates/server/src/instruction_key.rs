//! The server's job instruction key (design 11.1, 16.3; ADR-462): the private key that signs
//! every job instruction and every on-site approval token, one per deployment.
//!
//! The private key is a PKCS#8 file at the absolute path of `[instruction_key]` in the
//! configuration; the database records the public half in `instruction_keys`, and that row is
//! what makes the key one per deployment (two servers, or a restart with another file, cannot
//! end up signing under two identities). [`InstructionKey::open`] runs at start, after the
//! migrations and before the listener binds.
//!
//! The outcomes of `open`:
//!
//! | File | Active row | Result |
//! |---|---|---|
//! | absent | none | the file is created, the key is recorded |
//! | valid | same key | start |
//! | valid | none | the key is recorded |
//! | absent | present | refused |
//! | unreadable, not a P-256 PKCS#8 key, or too open | any | refused, the file is never touched |
//! | valid | another key | refused |
//!
//! Errors are fixed text and, for a failed file operation, the [`std::io::ErrorKind`]. A key that
//! does not parse and a failed random source keep the library's error as their source. None of
//! them holds key bytes or the file's contents.

use std::io::{self, Read};
use std::path::Path;
use std::sync::Arc;

use shared_crypto::registration::{Preset, RegistrationCode, ResponseTranscript};
use shared_crypto::{PublicKey, Signature, Signer, SigningKey, Zeroizing};
use shared_proto::{ApprovalToken, ApprovalTokenError, InstructionError, JobInstruction};
use sqlx::PgPool;

use crate::config::InstructionKeyConfig;
use crate::fs_guard::{self, DirectoryFault, FileFault, check_directory, sync_directory};

/// The most bytes read from the key file; a P-256 PKCS#8 document is about a hundred.
const MAX_KEY_FILE_LEN: u64 = 4096;

/// Why the instruction key could not be made ready.
#[derive(Debug, thiserror::Error)]
pub enum KeyError {
    #[error("instruction_key.path must be an absolute path naming a file in an existing directory")]
    Path,
    #[error("cannot {op} the instruction key file: {kind}")]
    Io {
        op: &'static str,
        kind: io::ErrorKind,
    },
    #[error("the instruction key path is not a regular file (a symbolic link is refused)")]
    NotRegularFile,
    #[error("the instruction key file is not owned by the account the server runs as")]
    FileNotOwned,
    #[error(
        "the instruction key file's directory is owned by neither the account the server runs \
         as nor root"
    )]
    DirectoryNotOwned,
    #[error(
        "the instruction key file is accessible to group or others; it must be readable and \
         writable by the server's account only (mode 0600)"
    )]
    FileTooOpen,
    #[error(
        "the instruction key file's directory is writable by group or others; it must be \
         writable by the server's account only"
    )]
    DirectoryWritable,
    /// `source` is the decoder's error when the decoder refused the bytes, and `None` for a file
    /// over the length bound.
    #[error("the instruction key file is not a PKCS#8 P-256 private key")]
    NotAKey {
        #[source]
        source: Option<shared_crypto::KeyError>,
    },
    /// The source is the generator's error.
    #[error("operating-system randomness is unavailable")]
    Random(#[source] shared_crypto::RandomError),
    #[error(
        "the database records an active instruction key but its file is absent; restore the \
         file, or retire the record (ADR-462) to start a new deployment key"
    )]
    FileMissing,
    #[error("the instruction key file holds a different key from the one the database records")]
    Differs,
    #[error(
        "the database holds only a retired record of this instruction key; the file is \
         not used again (remove it to create a new key)"
    )]
    Retired,
    #[error("cannot record or read the instruction key in the database: {0}")]
    Database(#[from] sqlx::Error),
}

/// Why [`InstructionKey::seal`] or [`InstructionKey::seal_approval`] failed.
#[derive(Debug, thiserror::Error)]
pub enum SealError {
    #[error(transparent)]
    Instruction(#[from] InstructionError),
    #[error(transparent)]
    Approval(#[from] ApprovalTokenError),
    #[error(transparent)]
    Seal(#[from] shared_crypto::instruction::SealError),
}

/// Why [`InstructionKey::sign_registration_response`] failed.
#[derive(Debug, thiserror::Error)]
pub enum RegistrationSignError {
    #[error(transparent)]
    Transcript(#[from] shared_crypto::registration::TranscriptError),
    #[error(transparent)]
    Sign(#[from] shared_crypto::SignError),
}

/// The key that signs job instructions. Cheap to clone behind an [`Arc`].
///
/// It holds a [`Signer`], not key bytes, so that a signing service or a hardware module can
/// stand in for the file later. `seal` is `async` for the same reason: a signing service is
/// network I/O, and the callers (the job queue) then never change.
pub struct InstructionKey {
    signer: Arc<dyn Signer + Send + Sync>,
}

impl std::fmt::Debug for InstructionKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "InstructionKey({})", self.key_id())
    }
}

impl InstructionKey {
    /// Wraps a signer. Tests, and the signing service later.
    ///
    /// [`Signer`] is synchronous and `seal` calls it on the runtime's thread, so a signer that
    /// reaches a network or a hardware module must not block there (wrap its call in
    /// `spawn_blocking`). `shared_crypto::instruction::seal` also asks the signer for its public
    /// key on every call, so such a signer must cache it.
    pub fn from_signer(signer: Arc<dyn Signer + Send + Sync>) -> InstructionKey {
        InstructionKey { signer }
    }

    /// The public key that verifies what this key signs: what registration hands to an agent.
    pub fn public_key(&self) -> PublicKey {
        self.signer.public_key()
    }

    /// The key's ID: 64 lowercase hex digits, the SHA-256 of its SPKI document. The value of
    /// `jobs.signing_key_id` and of `instruction_keys.key_id`.
    pub fn key_id(&self) -> String {
        self.public_key().fingerprint_hex()
    }

    /// Encodes `instruction` and signs it into the envelope the server delivers (ADR-461).
    pub async fn seal(&self, instruction: &JobInstruction) -> Result<Vec<u8>, SealError> {
        let payload = instruction.encode()?;
        Ok(shared_crypto::instruction::seal(
            self.signer.as_ref(),
            &payload,
        )?)
    }

    /// Encodes `token` and signs it into the envelope an operator's browser hands the agent
    /// (ADR-559, ADR-562). `async` for the same reason as `seal`.
    pub async fn seal_approval(&self, token: &ApprovalToken) -> Result<Vec<u8>, SealError> {
        let payload = token.encode()?;
        Ok(shared_crypto::approval::seal(
            self.signer.as_ref(),
            &payload,
        )?)
    }

    /// Signs the registration response (ADR-463 item 21): the code's hash, the agent key's
    /// fingerprint, the agent ID, the owner, the preset and whether remote use is allowed, under
    /// the response's own domain tag. `async` for the same reason as `seal`.
    pub async fn sign_registration_response(
        &self,
        code: &RegistrationCode,
        agent_key: &PublicKey,
        agent_id: &str,
        owner_id: &str,
        preset: Preset,
        allow_remote: bool,
    ) -> Result<Signature, RegistrationSignError> {
        let transcript =
            ResponseTranscript::new(code, agent_key, agent_id, owner_id, preset, allow_remote)?;
        Ok(shared_crypto::registration::sign_response(
            self.signer.as_ref(),
            &transcript,
        )?)
    }

    /// Signs an answer proof (ADR-504): the transcript binds the answer to the request it
    /// answers, under the answer proof's own domain tag. `async` for the same reason as `seal`.
    pub async fn prove_answer(
        &self,
        transcript: &shared_crypto::answer::AnswerTranscript,
    ) -> Result<Signature, shared_crypto::SignError> {
        shared_crypto::answer::sign(self.signer.as_ref(), transcript)
    }

    /// Makes the key ready at start: reads or creates the file and checks it against the
    /// database (the table in the module's documentation). The pool must be migrated.
    pub async fn open(
        config: &InstructionKeyConfig,
        pool: &PgPool,
    ) -> Result<InstructionKey, KeyError> {
        let path = config.path.as_path();
        let first = read_key(path)?;
        let key = if first.is_some() {
            first
        } else {
            // Absent. A recorded key whose file is gone is never replaced silently. A creator
            // links the file before it records the key, so a row that appeared since the
            // first read means the file exists now: read it again before refusing.
            let row = active(pool).await?.is_some();
            let second = if row { read_key(path)? } else { None };
            match decide(false, row, second.is_some()) {
                Decision::UseSecond => second,
                Decision::Create => {
                    let (key, created) = create_or_load(path)?;
                    if created {
                        tracing::info!("instruction key file created");
                    }
                    Some(key)
                }
                Decision::FileMissing => return Err(KeyError::FileMissing),
                Decision::UseFirst => unreachable!("the file was absent"),
            }
        }
        .expect("a branch above yields a key or returns");
        // The file's directory entry is durable before the database records its key, on every
        // path: a key found by a start that did not create it may still be in a creator's cache.
        sync_directory(directory(path)?).map_err(io_error("sync the directory of"))?;
        pin(pool, &key.public_key()).await?;
        let key = InstructionKey::from_signer(Arc::new(key));
        tracing::info!(key_id = %key.key_id(), "instruction key ready");
        Ok(key)
    }
}

/// What `open` does with what it read.
#[derive(Debug, PartialEq, Eq)]
enum Decision {
    UseFirst,
    UseSecond,
    Create,
    FileMissing,
}

/// The outcome of the two reads of the key file around the database's active-row query: `first`
/// is whether the first read found the file, `row` whether the database has an active key, and
/// `second` whether a second read (made only when the file was absent and a row exists) found it.
fn decide(first: bool, row: bool, second: bool) -> Decision {
    match (first, row, second) {
        (true, _, _) => Decision::UseFirst,
        (false, false, _) => Decision::Create,
        (false, true, true) => Decision::UseSecond,
        (false, true, false) => Decision::FileMissing,
    }
}

/// The active row: its key ID and SPKI.
async fn active(pool: &PgPool) -> Result<Option<(String, Vec<u8>)>, KeyError> {
    Ok(sqlx::query_as::<_, (String, Vec<u8>)>(
        "SELECT key_id, public_key FROM instruction_keys WHERE retired_at IS NULL",
    )
    .fetch_optional(pool)
    .await?)
}

/// Records `public` as the active key unless the database already has one, then reads the active
/// row back and requires it to be this key. The partial unique index on the active row decides a
/// race, so the loser finds the winner's key here and is refused.
async fn pin(pool: &PgPool, public: &PublicKey) -> Result<(), KeyError> {
    let id = public.fingerprint_hex();
    let der = public.to_spki_der();
    sqlx::query(
        "INSERT INTO instruction_keys (key_id, public_key) VALUES ($1, $2) ON CONFLICT DO NOTHING",
    )
    .bind(&id)
    .bind(&der)
    .execute(pool)
    .await?;
    match active(pool).await? {
        Some((key_id, stored)) if key_id == id && stored == der => Ok(()),
        Some(_) => Err(KeyError::Differs),
        None => Err(KeyError::Retired),
    }
}

/// The key file's directory, after checking that the path can name a file.
fn directory(path: &Path) -> Result<&Path, KeyError> {
    if !path.is_absolute() || path.file_name().is_none() {
        return Err(KeyError::Path);
    }
    path.parent().ok_or(KeyError::Path)
}

fn io_error(op: &'static str) -> impl FnOnce(io::Error) -> KeyError {
    move |error| KeyError::Io {
        op,
        kind: error.kind(),
    }
}

/// The instruction key's error for a directory the shared check refused.
fn directory_error(fault: DirectoryFault) -> KeyError {
    match fault {
        DirectoryFault::Io(kind) => KeyError::Io {
            op: "inspect the directory of",
            kind,
        },
        DirectoryFault::NotADirectory => KeyError::Path,
        DirectoryFault::NotOwned => KeyError::DirectoryNotOwned,
        DirectoryFault::Writable => KeyError::DirectoryWritable,
    }
}

/// The instruction key's error for a file the shared check refused.
fn file_error(fault: FileFault) -> KeyError {
    match fault {
        FileFault::Io { op, kind } => KeyError::Io { op, kind },
        FileFault::NotRegular => KeyError::NotRegularFile,
        FileFault::NotOwned => KeyError::FileNotOwned,
        FileFault::TooOpen => KeyError::FileTooOpen,
    }
}

/// Reads the key file: `None` when it is absent. Anything else that stops a read is an error;
/// a file is never overwritten here.
pub(crate) fn read_key(path: &Path) -> Result<Option<SigningKey>, KeyError> {
    check_directory(directory(path)?).map_err(directory_error)?;
    let Some(file) = fs_guard::open_private(path).map_err(file_error)? else {
        return Ok(None);
    };
    let mut bytes = Zeroizing::new(Vec::new());
    file.take(MAX_KEY_FILE_LEN + 1)
        .read_to_end(&mut bytes)
        .map_err(io_error("read"))?;
    if bytes.len() as u64 > MAX_KEY_FILE_LEN {
        return Err(KeyError::NotAKey { source: None });
    }
    SigningKey::from_pkcs8_der(&bytes)
        .map(Some)
        .map_err(|e| KeyError::NotAKey { source: Some(e) })
}

/// Creates the key file if it is still absent and returns the key that ends up in it, and whether
/// this call created it ([`fs_guard::create_by_link`]: of any number of creators one wins and the
/// others load its key).
pub(crate) fn create_or_load(path: &Path) -> Result<(SigningKey, bool), KeyError> {
    let dir = directory(path)?;
    check_directory(dir).map_err(directory_error)?;
    let key = SigningKey::generate().map_err(KeyError::Random)?;
    let bytes = key.to_pkcs8_der();
    let created = match fs_guard::create_by_link(dir, path, ".instruction-key-", &bytes) {
        Ok(created) => created,
        Err(fs_guard::LinkFault::Random(source)) => return Err(KeyError::Random(source)),
        Err(fs_guard::LinkFault::Io { op, error }) => return Err(io_error(op)(error)),
    };
    // What the file holds is what was just written, or what the winner wrote; read it back as
    // every start does.
    match read_key(path)? {
        Some(read) => Ok((read, created)),
        None => Err(KeyError::Io {
            op: if created { "read back" } else { "read" },
            kind: io::ErrorKind::NotFound,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::fs_guard::euid;
    use shared_crypto::instruction::{Envelope, verify};
    use shared_crypto::random_32;
    use shared_proto::{AgentId, INSTRUCTION_VERSION, JobId, JobKind, VciId};

    fn instruction() -> JobInstruction {
        JobInstruction {
            version: INSTRUCTION_VERSION,
            job_id: JobId("0190f5a0-1b2c-7d3e-8f40-516273849a0b".to_owned()),
            ownership_generation: 3,
            agent_id: AgentId("agent-1".to_owned()),
            operator_id: "operator-1".to_owned(),
            kind: JobKind::Acquire,
            confirmation_level: shared_proto::ConfirmationLevel::GracePeriod,
            vci: VciId("vci-a".to_owned()),
            vin: None,
            document_hashes: vec![random_32().unwrap()],
            artifact_hash: None,
            intended_software_version: None,
            plan_hash: None,
            issued_at: 1_000,
            start_deadline: 2_000,
        }
    }

    fn key_path(dir: &tempfile::TempDir) -> std::path::PathBuf {
        dir.path().join("instruction.key")
    }

    #[test]
    fn a_created_key_is_read_back_as_the_same_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = key_path(&dir);
        assert!(read_key(&path).unwrap().is_none());
        let (key, created) = create_or_load(&path).unwrap();
        assert!(created);
        let again = read_key(&path).unwrap().unwrap();
        assert_eq!(again.public_key(), key.public_key());
        // A second creator finds the file and takes its key.
        let (other, created) = create_or_load(&path).unwrap();
        assert!(!created);
        assert_eq!(other.public_key(), key.public_key());
        // No temporary file is left beside the key.
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("instruction.key")]);
    }

    #[cfg(unix)]
    #[test]
    fn the_created_file_is_readable_by_its_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = key_path(&dir);
        create_or_load(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[tokio::test]
    async fn a_sealed_instruction_splits_verifies_and_decodes() {
        let key = InstructionKey::from_signer(Arc::new(SigningKey::generate().unwrap()));
        let body = instruction();
        let blob = key.seal(&body).await.unwrap();
        let envelope = Envelope::split(&blob).unwrap();
        assert_eq!(
            hex(envelope.fingerprint()),
            key.key_id(),
            "the envelope names the key by its ID"
        );
        verify(
            &key.public_key(),
            envelope.payload(),
            &envelope.signature().unwrap(),
        )
        .unwrap();
        assert_eq!(JobInstruction::decode(envelope.payload()).unwrap(), body);
    }

    #[tokio::test]
    async fn another_key_does_not_verify_what_was_sealed() {
        let key = InstructionKey::from_signer(Arc::new(SigningKey::generate().unwrap()));
        let other = SigningKey::generate().unwrap().public_key();
        let blob = key.seal(&instruction()).await.unwrap();
        let envelope = Envelope::split(&blob).unwrap();
        assert!(verify(&other, envelope.payload(), &envelope.signature().unwrap()).is_err());
    }

    #[tokio::test]
    async fn an_instruction_the_layout_refuses_is_not_sealed() {
        let key = InstructionKey::from_signer(Arc::new(SigningKey::generate().unwrap()));
        let mut body = instruction();
        body.version += 1;
        assert!(matches!(
            key.seal(&body).await,
            Err(SealError::Instruction(_))
        ));
    }

    #[tokio::test]
    async fn the_registration_response_verifies_against_the_key_and_covers_its_values() {
        use shared_crypto::registration::{ResponseTranscript, verify_response};
        let key = InstructionKey::from_signer(Arc::new(SigningKey::generate().unwrap()));
        let agent = SigningKey::generate().unwrap().public_key();
        let code = RegistrationCode::generate().unwrap();
        let (agent_id, owner_id) = ("agent-id", "owner-id");
        let signature = key
            .sign_registration_response(&code, &agent, agent_id, owner_id, Preset::Personal, false)
            .await
            .unwrap();
        let transcript = |preset, remote| {
            ResponseTranscript::new(&code, &agent, agent_id, owner_id, preset, remote).unwrap()
        };
        verify_response(
            &key.public_key(),
            &transcript(Preset::Personal, false),
            &signature,
        )
        .unwrap();
        assert!(
            verify_response(
                &key.public_key(),
                &transcript(Preset::Personal, true),
                &signature
            )
            .is_err()
        );
        let other = SigningKey::generate().unwrap().public_key();
        assert!(verify_response(&other, &transcript(Preset::Personal, false), &signature).is_err());
    }

    #[tokio::test]
    async fn an_answer_proof_verifies_under_the_public_key_and_under_no_other_tag() {
        use shared_crypto::answer::{AnswerTranscript, verify};
        let key = InstructionKey::from_signer(Arc::new(SigningKey::generate().unwrap()));
        let audience =
            shared_crypto::proof::Audience::canonicalise("http://127.0.0.1:8080").unwrap();
        let nonce = shared_crypto::random_32().unwrap();
        let transcript = |status| {
            AnswerTranscript::new(
                &audience,
                "agent-id",
                nonce,
                "POST",
                "/api/v1/agent/session",
                [2; 32],
                status,
                [3; 32],
            )
            .unwrap()
        };
        let signature = key.prove_answer(&transcript(200)).await.unwrap();
        verify(&key.public_key(), &transcript(200), &signature).unwrap();
        assert!(verify(&key.public_key(), &transcript(201), &signature).is_err());
        let other = SigningKey::generate().unwrap().public_key();
        assert!(verify(&other, &transcript(200), &signature).is_err());
    }

    #[tokio::test]
    async fn an_empty_agent_id_is_not_signed() {
        let key = InstructionKey::from_signer(Arc::new(SigningKey::generate().unwrap()));
        let agent = SigningKey::generate().unwrap().public_key();
        let code = RegistrationCode::generate().unwrap();
        let result = key
            .sign_registration_response(&code, &agent, "", "owner", Preset::Personal, false)
            .await;
        assert!(matches!(result, Err(RegistrationSignError::Transcript(_))));
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn garbage_and_an_oversize_file_are_refused_and_left_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let path = key_path(&dir);
        for content in [
            random_32().unwrap().to_vec(),
            Vec::new(),
            vec![0x30; 10_000],
        ] {
            write_private(&path, &content);
            assert!(matches!(read_key(&path), Err(KeyError::NotAKey { .. })));
            assert_eq!(std::fs::read(&path).unwrap(), content);
            // Creating never replaces what is there: the creator loads it, and it is refused.
            assert!(matches!(
                create_or_load(&path),
                Err(KeyError::NotAKey { .. })
            ));
            assert_eq!(std::fs::read(&path).unwrap(), content);
            std::fs::remove_file(&path).unwrap();
        }
    }

    #[test]
    fn a_public_key_document_is_not_a_private_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = key_path(&dir);
        let public = SigningKey::generate().unwrap().public_key().to_spki_der();
        write_private(&path, &public);
        assert!(matches!(read_key(&path), Err(KeyError::NotAKey { .. })));
    }

    #[test]
    fn a_directory_at_the_path_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = key_path(&dir);
        std::fs::create_dir(&path).unwrap();
        read_key(&path).unwrap_err();
        create_or_load(&path).unwrap_err();
        assert!(path.is_dir());
    }

    #[test]
    fn a_relative_path_or_a_missing_directory_is_refused() {
        assert!(matches!(
            read_key(Path::new("instruction.key")),
            Err(KeyError::Path)
        ));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing").join("instruction.key");
        assert!(matches!(
            read_key(&path),
            Err(KeyError::Io {
                kind: io::ErrorKind::NotFound,
                ..
            })
        ));
        create_or_load(&path).unwrap_err();
    }

    #[cfg(unix)]
    #[test]
    fn a_file_with_a_group_or_other_bit_is_refused_and_left_unchanged() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = key_path(&dir);
        let (key, _) = create_or_load(&path).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        for mode in [0o640, 0o604, 0o660, 0o666, 0o644, 0o601] {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            assert!(
                matches!(read_key(&path), Err(KeyError::FileTooOpen)),
                "{mode:o}"
            );
            assert!(matches!(create_or_load(&path), Err(KeyError::FileTooOpen)));
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
        }
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();
        assert_eq!(
            read_key(&path).unwrap().unwrap().public_key(),
            key.public_key()
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_directory_others_can_write_to_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = key_path(&dir);
        for mode in [0o770, 0o707, 0o777] {
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(mode)).unwrap();
            assert!(matches!(read_key(&path), Err(KeyError::DirectoryWritable)));
            assert!(matches!(
                create_or_load(&path),
                Err(KeyError::DirectoryWritable)
            ));
            assert!(!path.exists());
        }
        // Readable by others is fine; only writability matters.
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        create_or_load(&path).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_symbolic_link_is_refused_whatever_it_points_to() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.key");
        create_or_load(&target).unwrap();
        let link = key_path(&dir);
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(matches!(read_key(&link), Err(KeyError::NotRegularFile)));
        assert!(matches!(
            create_or_load(&link),
            Err(KeyError::NotRegularFile)
        ));
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(dir.path(), &link).unwrap();
        assert!(matches!(read_key(&link), Err(KeyError::NotRegularFile)));
        std::fs::remove_file(&link).unwrap();
        // A dangling link is refused too, not treated as absent.
        std::os::unix::fs::symlink(dir.path().join("nowhere"), &link).unwrap();
        assert!(matches!(read_key(&link), Err(KeyError::NotRegularFile)));
    }

    #[cfg(unix)]
    #[test]
    #[expect(
        unsafe_code,
        reason = "libc FFI with no safe std equivalent: `mkfifo` creates a FIFO (ADR-502)"
    )]
    fn a_fifo_is_refused_without_blocking() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        let path = key_path(&dir);
        let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: `name` is a valid NUL-terminated path for the duration of the call.
        if unsafe { libc::mkfifo(name.as_ptr(), 0o600) } != 0 {
            return; // no FIFOs on this file system
        }
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(matches!(read_key(&path), Err(KeyError::NotRegularFile)));
        });
        assert_eq!(
            rx.recv_timeout(std::time::Duration::from_secs(10)),
            Ok(true)
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_file_or_directory_of_another_account_is_refused_as_root() {
        if std::env::var_os("NGR_TEST_AS_ROOT").is_none() {
            return; // run as root by a CI step of its own (CLAUDE.md)
        }
        assert_eq!(
            euid(),
            0,
            "this test gives files to another account, which needs root"
        );
        let other = 4_242_424;
        let dir = tempfile::tempdir().unwrap();
        let path = key_path(&dir);
        create_or_load(&path).unwrap();
        std::os::unix::fs::chown(&path, Some(other), None).unwrap();
        assert!(matches!(read_key(&path), Err(KeyError::FileNotOwned)));
        assert!(matches!(create_or_load(&path), Err(KeyError::FileNotOwned)));
        std::os::unix::fs::chown(&path, Some(0), None).unwrap();
        assert!(read_key(&path).unwrap().is_some());

        std::os::unix::fs::chown(dir.path(), Some(other), None).unwrap();
        assert!(matches!(read_key(&path), Err(KeyError::DirectoryNotOwned)));
        assert!(matches!(
            create_or_load(&path),
            Err(KeyError::DirectoryNotOwned)
        ));
    }

    #[test]
    fn every_combination_of_the_two_reads_and_the_row_has_one_outcome() {
        use Decision::*;
        for (first, row, second, want) in [
            (true, false, false, UseFirst),
            (true, false, true, UseFirst),
            (true, true, false, UseFirst),
            (true, true, true, UseFirst),
            (false, false, false, Create),
            (false, false, true, Create),
            (false, true, false, FileMissing),
            (false, true, true, UseSecond),
        ] {
            assert_eq!(decide(first, row, second), want, "{first} {row} {second}");
        }
    }

    #[test]
    fn sixteen_creators_at_one_path_get_one_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = key_path(&dir);
        let start = Arc::new(std::sync::Barrier::new(16));
        let handles: Vec<_> = (0..16)
            .map(|_| {
                let (path, start) = (path.clone(), Arc::clone(&start));
                std::thread::spawn(move || {
                    start.wait();
                    let (key, created) = create_or_load(&path).unwrap();
                    (key.public_key(), created)
                })
            })
            .collect();
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let first = results[0].0;
        assert!(results.iter().all(|(key, _)| *key == first));
        assert_eq!(results.iter().filter(|(_, created)| *created).count(), 1);
        assert_eq!(read_key(&path).unwrap().unwrap().public_key(), first);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn debug_output_shows_the_key_id_and_no_secret() {
        let signing = SigningKey::generate().unwrap();
        let secret = hex(&signing.to_pkcs8_der());
        let key = InstructionKey::from_signer(Arc::new(signing));
        let shown = format!("{key:?} {key:#?}");
        assert!(shown.contains(&key.key_id()));
        assert!(!shown.contains(&secret[secret.len() - 64..]), "{shown}");
        assert_eq!(key.key_id().len(), 64);
        let error = KeyError::NotAKey { source: None }.to_string();
        assert!(!error.contains(&secret[..16]));
    }

    /// Writes `content` to `path` readable by the owner only.
    fn write_private(path: &Path, content: &[u8]) {
        std::fs::write(path, content).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
    }
}
