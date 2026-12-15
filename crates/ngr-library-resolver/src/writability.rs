//! The writability check of 7.2 (ADR-270): before a vendor library is loaded, neither it nor
//! anything that decides which file is loaded may be changeable by a regular user.
//!
//! Checked are the library, its directory, every ancestor directory up to the root, each naming
//! file (the definition file that named the library) and the ancestors of each. Every entry on
//! the way, including symbolic links, must be owned by a trusted owner ([`Policy`]); entries
//! must not grant write access to anyone else. The per-entry rules are pure functions over
//! plain data (`unix.rs`, `windows.rs`); a walker feeds them what the operating system reports.
//! The caller decides what a finding means: device mode refuses the library, user mode warns.
//!
//! A shared directory ([`check_shared_directory_with`]), such as the agent's installed lock
//! directory, is checked the same way, with the directory itself judged by the container rule:
//! every account may add entries to it, but none may remove or replace what is in it.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    ffi::OsString,
    fmt, io,
    path::{Component, MAIN_SEPARATOR_STR, Path, PathBuf},
};

mod unix;
mod windows;

use crate::signer::SignatureFailure;

/// Maximum number of symbolic links followed while resolving one path.
const MAX_LINK_HOPS: usize = 40;

/// What a checked path is for. It selects the rule applied to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Role {
    /// The vendor library itself.
    Library,
    /// The directory that directly contains the library: nobody else may add entries to it
    /// (an add-only directory is not enough).
    LibraryDirectory,
    /// A further ancestor directory, a container: others may add entries but not remove or
    /// replace what is in it (a sticky directory on Unix, add-only rights on Windows).
    Directory,
    /// A file that names the library (a definition file).
    NamingFile,
    /// A symbolic link or other reparse point met while resolving a path.
    Link,
    /// A directory every account may add entries to, such as a lock directory several agent
    /// accounts share: it must be a directory, and is judged by the container rule.
    SharedDirectory,
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Role::Library => "library",
            Role::LibraryDirectory => "library directory",
            Role::Directory => "directory",
            Role::NamingFile => "naming file",
            Role::Link => "link",
            Role::SharedDirectory => "shared directory",
        })
    }
}

/// Why a path failed the check.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Reason {
    /// The owner is not in the [`Policy`] (the detail is the uid or SID).
    #[error("owned by {0}, who is not trusted")]
    UnprivilegedOwner(String),
    /// Someone outside the policy can write (the detail is the mode bits or the ACE).
    #[error("writable by regular users ({0})")]
    WritableByRegularUsers(String),
    /// The Windows DACL is absent, which grants everyone full access.
    #[error("no DACL, so everyone has full access")]
    NullDacl,
    /// The path is relative, so what it names depends on the working directory.
    #[error("the path is not absolute")]
    NotAbsolute,
    /// The path, or on Windows a link target met while resolving it, contains a `..`
    /// component. Windows removes those by text before following links, so the walk could check
    /// a different file than the one loaded.
    #[error("contains a `..` component")]
    ParentComponent,
    /// The path does not end at a regular file.
    #[error("not a regular file")]
    NotARegularFile,
    /// The path of a shared directory does not end at a directory.
    #[error("not a directory")]
    NotADirectory,
    /// Resolving the path followed more links than the limit.
    #[error("too many symbolic links")]
    TooManyLinks,
    /// The entry could not be inspected.
    #[error("cannot be inspected: {0}")]
    Io(String),
    /// The library carries an embedded signature that was not accepted (the signer check,
    /// ADR-278); the HRESULT is the trust provider's raw result.
    #[error("invalid signature: {failure} (HRESULT {hresult:#010X})")]
    InvalidSignature {
        /// The class of the failure.
        failure: SignatureFailure,
        /// The raw result of the trust provider.
        hresult: i32,
    },
}

/// One failed path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    /// The path that failed.
    pub path: PathBuf,
    /// Its role in the check.
    pub role: Role,
    /// Why it failed.
    pub reason: Reason,
}

impl fmt::Display for Finding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} ({}): {}",
            self.path.display(),
            self.role,
            self.reason
        )
    }
}

/// The library is not safe to load: every path that failed, not only the first.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{}", list(findings))]
pub struct WritabilityError {
    /// The failed paths, never empty.
    pub findings: Vec<Finding>,
}

pub(crate) fn list(findings: &[Finding]) -> String {
    findings
        .iter()
        .map(Finding::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

/// An account an installation lists as trusted, parsed from its text form: a decimal user id on
/// Unix, a SID in text form (`S-1-...`) on Windows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustedOwner(OwnerId);

/// The two forms of an account id. Both parse on every platform; a policy keeps the one its
/// platform uses.
#[derive(Debug, Clone, PartialEq, Eq)]
enum OwnerId {
    Uid(u32),
    /// Upper-case text form, such as `S-1-5-18`.
    Sid(String),
}

/// The text is not an account id of this platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("not an account id: expected {expected}")]
pub struct OwnerParseError {
    expected: &'static str,
}

impl TrustedOwner {
    /// Parses `text`: on Unix a user id in decimal digits only (no sign, no spaces); on Windows a
    /// SID in text form, `S-1-` (any case) followed by one or more decimal parts separated by
    /// `-`, which is kept in upper case.
    pub fn parse(text: &str) -> Result<TrustedOwner, OwnerParseError> {
        if cfg!(windows) {
            parse_sid(text)
        } else {
            parse_uid(text)
        }
    }
}

fn parse_uid(text: &str) -> Result<TrustedOwner, OwnerParseError> {
    let error = OwnerParseError {
        expected: "a decimal user id",
    };
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(error);
    }
    text.parse()
        .ok()
        .map(|uid| TrustedOwner(OwnerId::Uid(uid)))
        .ok_or(error)
}

fn parse_sid(text: &str) -> Result<TrustedOwner, OwnerParseError> {
    let error = OwnerParseError {
        expected: "a SID in text form: S-1-, then up to 16 decimal parts without leading zeros",
    };
    let rest = text
        .get(..4)
        .filter(|prefix| prefix.eq_ignore_ascii_case("S-1-"))
        .map(|_| &text[4..])
        .ok_or(error)?;
    // The form Windows prints (`ConvertSidToStringSidW`), which the owner check compares as text:
    // an identifier authority below 2^32 and at most 15 sub-authorities, every part a u32 in
    // decimal without leading zeros. Any other spelling could never match a file's owner.
    let parts: Vec<&str> = rest.split('-').collect();
    let canonical = |part: &&str| {
        !part.is_empty()
            && part.bytes().all(|b| b.is_ascii_digit())
            && (*part == "0" || !part.starts_with('0'))
            && part.parse::<u32>().is_ok()
    };
    let well_formed = (1..=16).contains(&parts.len()) && parts.iter().all(canonical);
    if well_formed {
        Ok(TrustedOwner(OwnerId::Sid(format!("S-1-{rest}"))))
    } else {
        Err(error)
    }
}

/// The file's owner is not one the policy trusts, or could not be read.
#[derive(Debug, thiserror::Error)]
pub enum OwnerError {
    /// The owner is not in the [`Policy`] (the detail is the uid or SID).
    #[error("owned by {owner}, who is not trusted")]
    Untrusted { owner: String },
    /// The owner could not be read.
    #[error("cannot read the file's owner: {0}")]
    Io(#[source] io::Error),
}

/// The owners trusted to hold write access (7.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policy {
    /// Trusted owner uids.
    #[cfg(unix)]
    uids: Vec<u32>,
    /// Trusted owner SIDs in text form.
    #[cfg(windows)]
    sids: Vec<String>,
}

impl Policy {
    /// The system owners: uid 0 on Unix; SYSTEM, BUILTIN\Administrators and TrustedInstaller on
    /// Windows.
    pub fn system() -> Policy {
        Policy {
            #[cfg(unix)]
            uids: vec![0],
            #[cfg(windows)]
            sids: windows::SYSTEM_SIDS
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
        }
    }

    /// Also trusts the user the process runs as (the effective uid, or the user of the process
    /// token). For tests and debug builds, where fixtures are owned by that user.
    ///
    /// # Panics
    ///
    /// On Windows, if the process token cannot be read.
    #[cfg(any(test, debug_assertions))]
    pub fn trusting_current_user(mut self) -> Policy {
        #[cfg(unix)]
        {
            self.uids.push(unix::current_uid());
        }
        #[cfg(windows)]
        {
            self.sids
                .push(windows::current_user_sid().expect("read the process token user"));
        }
        self
    }

    /// Exactly the `listed` owners: no system owner and not the current user.
    pub fn trusting(listed: &[TrustedOwner]) -> Policy {
        let mut policy = Policy {
            #[cfg(unix)]
            uids: Vec::new(),
            #[cfg(windows)]
            sids: Vec::new(),
        };
        for owner in listed {
            policy.add(owner);
        }
        policy
    }

    /// The owners of the files an agent locks (design 8.8): the system owners, the account the
    /// process runs as, in release builds too, and the `listed` accounts.
    ///
    /// # Errors
    ///
    /// On Windows, if the process token cannot be read; on a platform with no owner check.
    pub fn for_lock_files(listed: &[TrustedOwner]) -> io::Result<Policy> {
        let mut policy = Policy::system();
        policy.add_process_user()?;
        for owner in listed {
            policy.add(owner);
        }
        Ok(policy)
    }

    /// Whether `owner` is one of the policy's owners.
    pub fn trusts(&self, owner: &TrustedOwner) -> bool {
        match &owner.0 {
            #[cfg(unix)]
            OwnerId::Uid(uid) => self.uids.contains(uid),
            #[cfg(windows)]
            OwnerId::Sid(sid) => self.sids.contains(sid),
            // An id of the other platform's form.
            _ => false,
        }
    }

    /// Adds the account the process runs as (and on Windows its token's default owner).
    fn add_process_user(&mut self) -> io::Result<()> {
        #[cfg(unix)]
        {
            self.uids.push(unix::current_uid());
            Ok(())
        }
        #[cfg(windows)]
        {
            // A file the process creates is owned by its token's default owner, which is the
            // user, or BUILTIN\Administrators for an elevated administrator.
            self.sids.push(windows::current_user_sid()?);
            let owner = windows::current_owner_sid()?;
            if !self.sids.contains(&owner) {
                self.sids.push(owner);
            }
            Ok(())
        }
        #[cfg(not(any(unix, windows)))]
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "no owner check on this platform",
        ))
    }

    fn add(&mut self, owner: &TrustedOwner) {
        match &owner.0 {
            #[cfg(unix)]
            OwnerId::Uid(uid) => self.uids.push(*uid),
            #[cfg(windows)]
            OwnerId::Sid(sid) => self.sids.push(sid.clone()),
            _ => {}
        }
    }
}

/// Checks the owner of the open `file` against `policy`, on the handle itself, so the answer is
/// about the file that will be locked and not about a name that may be replaced.
pub fn check_file_owner(file: &std::fs::File, policy: &Policy) -> Result<(), OwnerError> {
    #[cfg(unix)]
    {
        let uid = unix::file_owner(file).map_err(OwnerError::Io)?;
        if policy.uids.contains(&uid) {
            Ok(())
        } else {
            Err(OwnerError::Untrusted {
                owner: format!("uid {uid}"),
            })
        }
    }
    #[cfg(windows)]
    {
        let sid = windows::file_owner(file).map_err(OwnerError::Io)?;
        if policy.sids.contains(&sid) {
            Ok(())
        } else {
            Err(OwnerError::Untrusted { owner: sid })
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (file, policy);
        Err(OwnerError::Io(io::Error::new(
            io::ErrorKind::Unsupported,
            "no owner check on this platform",
        )))
    }
}

/// Checks `library` and `naming_files` against [`Policy::system`].
pub fn check_writability(library: &Path, naming_files: &[PathBuf]) -> Result<(), WritabilityError> {
    check_writability_with(library, naming_files, &Policy::system())
}

/// Checks the library, its directory, all ancestors, and each naming file with its ancestors.
/// All findings are collected.
pub fn check_writability_with(
    library: &Path,
    naming_files: &[PathBuf],
    policy: &Policy,
) -> Result<(), WritabilityError> {
    check_with_probe(&*probe(policy), Some(library), naming_files)
}

/// Checks `files` and their ancestors by the naming-file rule, with no library: for a file whose
/// settings a worker acts on before it resolves a library, such as its configuration file
/// (ADR-270 Decision item 5). All findings are collected.
pub fn check_files_with(files: &[PathBuf], policy: &Policy) -> Result<(), WritabilityError> {
    check_with_probe(&*probe(policy), None, files)
}

/// Checks the shared directory `dir` and its ancestors: `dir` must be a directory, and it, each
/// ancestor and each link on the way follow the rule for a container (a sticky directory on Unix,
/// add-only rights on Windows). All findings are collected.
pub fn check_shared_directory_with(dir: &Path, policy: &Policy) -> Result<(), WritabilityError> {
    let mut walker = Walker {
        probe: &*probe(policy),
        cache: HashMap::new(),
        findings: Vec::new(),
    };
    walker.walk(dir, Role::SharedDirectory, Role::Directory);
    if walker.findings.is_empty() {
        Ok(())
    } else {
        Err(WritabilityError {
            findings: walker.findings,
        })
    }
}

/// The operating system's probe for `policy`.
fn probe(policy: &Policy) -> Box<dyn Probe> {
    #[cfg(unix)]
    let probe = unix::UnixProbe {
        uids: policy.uids.clone(),
    };
    #[cfg(windows)]
    let probe = windows::WindowsProbe {
        sids: policy.sids.clone(),
    };
    #[cfg(not(any(unix, windows)))]
    let probe = {
        let _ = policy;
        NoProbe
    };
    Box::new(probe)
}

/// What an entry is, without following a link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Link,
    Dir,
    File,
    Other,
}

struct Inspected {
    kind: Kind,
    /// Reasons the entry fails the rule for the role (the role is `Link` for a link).
    reasons: Vec<Reason>,
}

/// Reads an entry's kind, owner and permissions and applies the rule.
trait Probe {
    fn inspect(&self, path: &Path, role: Role) -> io::Result<Inspected>;
}

#[cfg(not(any(unix, windows)))]
struct NoProbe;

#[cfg(not(any(unix, windows)))]
impl Probe for NoProbe {
    fn inspect(&self, _path: &Path, _role: Role) -> io::Result<Inspected> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "no writability check on this platform",
        ))
    }
}

fn check_with_probe(
    probe: &dyn Probe,
    library: Option<&Path>,
    naming_files: &[PathBuf],
) -> Result<(), WritabilityError> {
    let mut walker = Walker {
        probe,
        cache: HashMap::new(),
        findings: Vec::new(),
    };
    if let Some(library) = library {
        walker.walk(library, Role::Library, Role::LibraryDirectory);
    }
    for file in naming_files {
        walker.walk(file, Role::NamingFile, Role::Directory);
    }
    let mut findings = walker.findings;
    // A directory checked both as a library directory and as a plain container keeps the
    // stricter role's findings.
    let strict: HashSet<PathBuf> = findings
        .iter()
        .filter(|f| f.role == Role::LibraryDirectory)
        .map(|f| f.path.clone())
        .collect();
    findings.retain(|f| f.role != Role::Directory || !strict.contains(&f.path));
    if findings.is_empty() {
        Ok(())
    } else {
        Err(WritabilityError { findings })
    }
}

/// One element of a path still to be walked.
enum Item {
    Prefix(OsString),
    Root,
    Parent,
    Name(OsString),
}

fn items(path: &Path) -> VecDeque<Item> {
    path.components()
        .filter_map(|c| match c {
            Component::Prefix(p) => Some(Item::Prefix(p.as_os_str().to_owned())),
            Component::RootDir => Some(Item::Root),
            Component::CurDir => None,
            Component::ParentDir => Some(Item::Parent),
            Component::Normal(n) => Some(Item::Name(n.to_owned())),
        })
        .collect()
}

struct Walker<'a> {
    probe: &'a dyn Probe,
    cache: HashMap<(PathBuf, Role), io::Result<Inspected>>,
    findings: Vec<Finding>,
}

impl Walker<'_> {
    fn report(&mut self, path: &Path, role: Role, reason: Reason) {
        let finding = Finding {
            path: path.to_owned(),
            role,
            reason,
        };
        // The same entry reached by two walks is reported once.
        if !self.findings.contains(&finding) {
            self.findings.push(finding);
        }
    }

    /// Inspects an entry once per (path, role) and reports its reasons the first time.
    /// Returns its kind, or `None` if it could not be inspected.
    fn inspect(&mut self, path: &Path, role: Role) -> Option<Kind> {
        let key = (path.to_owned(), role);
        if !self.cache.contains_key(&key) {
            let result = self.probe.inspect(path, role);
            let fresh: Vec<(Role, Reason)> = match &result {
                Ok(i) => {
                    let r = if i.kind == Kind::Link {
                        Role::Link
                    } else {
                        role
                    };
                    i.reasons.iter().map(|x| (r, x.clone())).collect()
                }
                Err(e) => vec![(role, Reason::Io(e.to_string()))],
            };
            for (r, reason) in fresh {
                self.report(path, r, reason);
            }
            self.cache.insert(key.clone(), result);
        }
        self.cache[&key].as_ref().ok().map(|i| i.kind)
    }

    fn walk(&mut self, path: &Path, leaf_role: Role, dir_role: Role) {
        if !path.is_absolute() {
            self.report(path, leaf_role, Reason::NotAbsolute);
            return;
        }
        if path.components().any(|c| c == Component::ParentDir) {
            self.report(path, leaf_role, Reason::ParentComponent);
            return;
        }
        let container = Role::Directory;
        let mut pending = items(path);
        let mut current = PathBuf::new();
        let mut hops = 0usize;
        while let Some(item) = pending.pop_front() {
            match item {
                Item::Prefix(p) => current = PathBuf::from(p),
                Item::Root => {
                    let prefix = match current.components().next() {
                        Some(Component::Prefix(p)) => Some(p.as_os_str().to_owned()),
                        _ => None,
                    };
                    current = prefix.map(PathBuf::from).unwrap_or_default();
                    current.push(MAIN_SEPARATOR_STR);
                    if self.inspect(&current, container).is_none() {
                        return;
                    }
                }
                Item::Parent => {
                    // `current` holds no links, so its parent is the lexical one, already checked.
                    current.pop();
                }
                Item::Name(name) => {
                    let candidate = current.join(name);
                    let last = pending.is_empty();
                    // The directory that holds the final name, however the walk reached it
                    // (through `..` in a link target, say), is the leaf's own directory.
                    if last && self.inspect(&current, dir_role).is_none() {
                        return;
                    }
                    let Some(kind) =
                        self.inspect(&candidate, if last { leaf_role } else { container })
                    else {
                        return;
                    };
                    match kind {
                        Kind::Link => {
                            hops += 1;
                            if hops > MAX_LINK_HOPS {
                                self.report(&candidate, Role::Link, Reason::TooManyLinks);
                                return;
                            }
                            let target = match std::fs::read_link(&candidate) {
                                Ok(t) => t,
                                Err(e) => {
                                    self.report(&candidate, Role::Link, Reason::Io(e.to_string()));
                                    return;
                                }
                            };
                            if cfg!(windows)
                                && target.components().any(|c| c == Component::ParentDir)
                            {
                                self.report(&candidate, Role::Link, Reason::ParentComponent);
                                return;
                            }
                            // A relative target starts in the link's directory (`current`).
                            let mut expanded = items(&target);
                            expanded.append(&mut pending);
                            pending = expanded;
                        }
                        Kind::Dir if !last => current = candidate,
                        Kind::File | Kind::Other | Kind::Dir if last => {
                            if kind != leaf_kind(leaf_role) {
                                self.report(&candidate, leaf_role, wrong_kind(leaf_role));
                            }
                            return;
                        }
                        _ => {
                            self.report(
                                &candidate,
                                container,
                                Reason::Io("not a directory".to_owned()),
                            );
                            return;
                        }
                    }
                }
            }
        }
        // The walk ended on a root or a `.` or `..` of a link target, not on a name: a directory,
        // already judged as a container. A shared directory is judged by that same rule, so it
        // passes as it stands; anything else had to end at a file.
        if leaf_role != Role::SharedDirectory {
            self.report(path, leaf_role, wrong_kind(leaf_role));
        }
    }
}

/// What the path of `role` must end at: a directory for a shared directory, else a file.
fn leaf_kind(role: Role) -> Kind {
    if role == Role::SharedDirectory {
        Kind::Dir
    } else {
        Kind::File
    }
}

/// The finding for a path of `role` that ends at something else than [`leaf_kind`].
fn wrong_kind(role: Role) -> Reason {
    if role == Role::SharedDirectory {
        Reason::NotADirectory
    } else {
        Reason::NotARegularFile
    }
}

#[cfg(test)]
mod tests;
