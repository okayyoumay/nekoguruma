//! The shell a job runs its VCI in (design 5.3, 8.2.6, 8.8.1, ADR-397, ADR-511 item 9): finding
//! the VCI's API by its name, taking its locks, launching its worker, running the job on it and
//! stopping the worker.
//!
//! [`run_on_vci`] is the one function `ngr-agent run`, `ngr-agent identify` and the intake call.
//! The wait for the locks takes a cancel flag, so a caller that must stop waiting (a start
//! deadline, a stop of the agent) ends it with [`VciShellError::Cancelled`]. [`VciLookup`] maps
//! the VCI name an instruction carries to what the shell needs; [`RegisteredVcis`] reads it from
//! the registration definitions the workers resolve names with, and tests give a lookup of
//! their own.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use worker_host::service::{LaunchOptions, OperatingMode, ServiceError, Stopped, WorkerLayout};

use crate::client::WorkerSource;
use crate::comm_log::{CommLogStatus, VciFacts, VciMargins};
use crate::guards::{DirPolicy, GuardError, GuardSetup, JobGuards, LockOwners};
use crate::launch::{
    Api, LaunchError, Registered, RegisteredError, RelaunchingWorker, WorkerSlot, launch_worker,
    registered_api,
};
use crate::runner::JobError;

/// How often a job waiting for its guards tries again.
const GUARD_POLL: Duration = Duration::from_millis(10);

/// How long a stopping worker may take to close its link before it is killed.
pub(crate) const STOP_GRACE: Duration = Duration::from_secs(5);

/// Why the shell could not run a job, or find the VCI to run it on.
#[derive(Debug, thiserror::Error)]
pub enum VciShellError {
    /// No registration definition names the VCI, so the job has no link to open.
    #[error("no registration definition names the VCI {vci:?}")]
    UnknownVci { vci: String },
    /// Both a J2534 registration definition and a D-PDU API root file name the VCI, so its API
    /// is not decided by its name.
    #[error("the VCI {vci:?} is named by both a J2534 and a D-PDU API registration definition")]
    AmbiguousVci { vci: String },
    /// The registration definitions could not be read, so whether they name the VCI is unknown.
    /// The intake answers it as for [`VciShellError::UnknownVci`]: `preconditionFailed` with
    /// `linkNotOpened`.
    #[error("cannot look the VCI {vci:?} up: {source}")]
    Lookup {
        vci: String,
        #[source]
        source: RegisteredError,
    },
    /// The cancel flag was set while the shell waited for the job's locks.
    #[error("the wait for the job's locks was cancelled")]
    Cancelled,
    #[error("cannot take the job's guards: {0}")]
    Guards(#[source] GuardError),
    #[error("taking the job's guards failed: {0}")]
    GuardsTask(#[source] tokio::task::JoinError),
    /// The worker did not launch, or its client did not connect.
    #[error(transparent)]
    Launch(#[from] LaunchError),
}

/// What the shell needs to reach a VCI that its name does not give.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VciRoute {
    /// The API the VCI's library implements, which decides the worker.
    pub api: Api,
    /// The directory of worker builds (design 7.3).
    pub workers: PathBuf,
    /// The device's lock directory. The lock files are created in it under the VCI's name.
    pub locks: LockDir,
}

/// Where a job's worker comes from once its locks are held (ADR-514 item 4). The shell takes
/// the locks, asks the supply for a worker and runs the job on what it gives.
///
/// The agent's own supply is [`LaunchedWorkers`], which launches the worker build for the VCI's
/// API and owns its process. A hardware check gives a supply of its own, whose worker client
/// passes every call through its guard (design 13.5 "Guarded VCI access"); it is built with
/// [`Supplied::not_owned`], which exists only with the `harness-worker` feature, so an agent
/// built without it can be handed no other worker.
pub trait WorkerSupply: Send + Sync + 'static {
    /// The worker source the job runs on.
    type Source: WorkerSource;

    /// The worker for a job on the VCI `vci`, whose route the lookup gave.
    fn supply(
        &self,
        vci: &str,
        route: &VciRoute,
        mode: OperatingMode,
    ) -> impl Future<Output = Result<Supplied<Self::Source>, VciShellError>> + Send;
}

/// A worker a [`WorkerSupply`] gives: its source, the VCI's facts, and the worker's process when
/// the shell owns it.
#[derive(Debug)]
pub struct Supplied<S> {
    source: S,
    facts: VciFacts,
    /// The VCI's timing tolerances a hardware profile gives, which the job takes (design 8.11,
    /// 13.5, ADR-357); none for the agent's own workers.
    margins: VciMargins,
    /// The process the shell stops once the job ends; `None` when the supply owns the worker.
    process: Option<WorkerSlot>,
}

impl<S> Supplied<S> {
    /// A worker whose process the supply owns: the shell stops nothing when the job ends, and the
    /// supply ends the worker. When the job leaves its link unconfirmed, the job's locks stay
    /// held until this process exits, as for a worker that may still hold the VCI.
    #[cfg(any(feature = "harness-worker", test))]
    pub fn not_owned(source: S, facts: VciFacts) -> Self {
        Self {
            source,
            facts,
            margins: VciMargins::default(),
            process: None,
        }
    }

    /// The same worker, whose jobs take `margins`, the VCI's timing tolerances a hardware
    /// profile gives (design 13.5: a job the harness runs takes them from the profile).
    #[cfg(any(feature = "harness-worker", test))]
    pub fn with_margins(mut self, margins: VciMargins) -> Self {
        self.margins = margins;
        self
    }
}

/// The agent's [`WorkerSupply`]: launches the worker build for the VCI's API from the route's
/// worker directory and owns its process, which starts again when it exits (ADR-394).
#[derive(Debug, Clone, Copy, Default)]
pub struct LaunchedWorkers;

impl WorkerSupply for LaunchedWorkers {
    type Source = RelaunchingWorker;

    async fn supply(
        &self,
        vci: &str,
        route: &VciRoute,
        mode: OperatingMode,
    ) -> Result<Supplied<RelaunchingWorker>, VciShellError> {
        let worker = launch_worker(
            route.api,
            vci,
            mode,
            &WorkerLayout {
                root: route.workers.clone(),
            },
            &LaunchOptions::default(),
            None,
        )
        .await?;
        let facts = VciFacts {
            api: route.api,
            long_size: worker.long_size,
        };
        let source = RelaunchingWorker::new(worker.recipe, worker.process, worker.client);
        let process = Some(source.slot());
        Ok(Supplied {
            source,
            facts,
            margins: VciMargins::default(),
            process,
        })
    }
}

/// Finds the [`VciRoute`] of the VCI an instruction names. Tests replace it.
pub trait VciLookup {
    /// The route of the VCI called `vci`, or [`VciShellError::UnknownVci`] when the definitions
    /// the lookup reads do not name it.
    fn find(&self, vci: &str) -> Result<VciRoute, VciShellError>;
}

/// The lookup of the agent: a VCI is named by a J2534 registration definition or a D-PDU API
/// root file entry (design 7.1.1), the same names the worker resolves, and its API is the one
/// whose definitions name it. The worker builds and the lock directory are the device's.
#[derive(Debug, Clone)]
pub struct RegisteredVcis {
    pub workers: PathBuf,
    pub locks: LockDir,
}

impl RegisteredVcis {
    /// The route of a VCI whose API is `api`: this lookup's worker and lock directories.
    pub(crate) fn route(&self, api: Api) -> VciRoute {
        VciRoute {
            api,
            workers: self.workers.clone(),
            locks: self.locks.clone(),
        }
    }

    /// The lookup of the agent: the worker builds are the `workers` directory next to the running
    /// executable (only read), and the lock directory is `locks`, which
    /// [`resolve_lock_dir`] gave.
    pub fn with_locks(locks: LockDir) -> std::io::Result<Self> {
        Ok(Self {
            workers: beside_executable("workers")?,
            locks,
        })
    }
}

/// Why the directory of the VCI locks cannot be used (ADR-532).
#[derive(Debug, thiserror::Error)]
pub enum LockDirError {
    /// The installation file's `lock_dir` is not an existing directory. The agent never makes it.
    #[error(
        "the installation file's lock_dir is not an existing directory; the installer creates it"
    )]
    InstalledMissing,
    /// The installation file's `lock_dir` could not be examined.
    #[error("cannot examine the installation file's lock_dir: {0}")]
    InstalledUnreadable(#[source] std::io::Error),
    /// The installation file's `lock_dir`, or a directory or link above it, belongs to an
    /// account the installation does not trust or can be changed by a regular user (ADR-535).
    /// The text is fixed, since the findings name paths from the installation file (design 6.7);
    /// [`resolve_lock_dir`] logs them in the operational log's `external` field.
    #[error(
        "the installation file's lock_dir is not owned by the system, or it or a directory above \
         it can be changed by a regular user"
    )]
    InstalledUntrusted(#[source] ngr_library_resolver::WritabilityError),
    /// The accounts that may own a lock file could not be determined (the process's own account
    /// could not be read).
    #[error("cannot determine the accounts that may own a lock file: {0}")]
    Owners(#[source] std::io::Error),
    /// The default directory could not be made.
    #[error("cannot make the lock directory: {0}")]
    Default(#[source] crate::state::StateDirError),
}

/// The directory of the VCI locks and the reprogramming slot, with whether the agent may make it.
/// [`resolve_lock_dir`] gives the installation file's directory as one that must exist, so a job
/// that finds it gone fails instead of making it (ADR-532); a path converted with [`From`] is one
/// the guards make when missing (the default directory, a debug `--locks`, tests).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockDir {
    path: PathBuf,
    /// The directory is the installer's: it must exist, and the guards never make it.
    must_exist: bool,
    /// Who may own the lock files in it; `None` is the system's accounts and the process's own.
    owners: Option<LockOwners>,
}

impl LockDir {
    /// The directory itself.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The guards' setup for the VCI `vci` in this directory.
    pub(crate) fn setup(&self, vci: &str) -> GuardSetup {
        GuardSetup {
            dir: self.path.clone(),
            vci: vci.to_owned(),
        }
    }

    /// Who may own the lock files in the directory: with the installation's `lock_owners` as
    /// [`resolve_lock_dir`] was given them, else the system's accounts and the process's own.
    pub(crate) fn owners(&self) -> Result<LockOwners, GuardError> {
        match &self.owners {
            Some(owners) => Ok(owners.clone()),
            None => LockOwners::process_default(),
        }
    }

    /// The directory with the installation's `lock_owners` trusted besides the system's accounts
    /// and the process's own, as [`resolve_lock_dir`] gives them, for a directory named another
    /// way (a debug build's `--locks`). An empty list keeps the default.
    ///
    /// # Errors
    ///
    /// When the process's account cannot be read (Windows).
    pub fn trusting(
        mut self,
        lock_owners: &[ngr_library_resolver::TrustedOwner],
    ) -> Result<Self, LockDirError> {
        if !lock_owners.is_empty() {
            self.owners = Some(LockOwners::with_listed(lock_owners).map_err(LockDirError::Owners)?);
        }
        Ok(self)
    }

    /// What the guards may do about a missing directory.
    pub(crate) fn policy(&self) -> DirPolicy {
        if self.must_exist {
            DirPolicy::MustExist
        } else {
            DirPolicy::Make
        }
    }
}

/// A directory the guards make when it is missing.
impl From<PathBuf> for LockDir {
    fn from(path: PathBuf) -> Self {
        Self {
            path,
            must_exist: false,
            owners: None,
        }
    }
}

/// The directory of the VCI locks and the reprogramming slot, for `run`, `identify` and
/// `connect` alike so that their jobs on one PC exclude each other (design 8.8, ADR-532): the
/// installation file's `lock_dir` when `installed` has one, otherwise the default directory of
/// `mode`. The installed directory must already be a directory (nothing is made, now or when a
/// job takes its locks), owned by one of `owners` (the installation's,
/// [`crate::installation::trusted_owners`]), and neither it nor a directory or link above it may
/// let another account remove or replace what is in it (design 7.2's container rule, ADR-535).
/// A refusal is logged with its findings. The guards refuse a lock file in the directory, either
/// one, that belongs to an account other than the system's, the process's own and the
/// installation's `lock_owners` (`lock_owners`, design 8.8).
pub fn resolve_lock_dir(
    mode: OperatingMode,
    installed: Option<&Path>,
    owners: &ngr_library_resolver::Policy,
    lock_owners: &[ngr_library_resolver::TrustedOwner],
) -> Result<LockDir, LockDirError> {
    resolve_lock_dir_from(mode, installed, owners, lock_owners, &|name| {
        std::env::var_os(name)
    })
}

/// [`resolve_lock_dir`] for the environment `var` reads.
fn resolve_lock_dir_from(
    mode: OperatingMode,
    installed: Option<&Path>,
    owners: &ngr_library_resolver::Policy,
    lock_owners: &[ngr_library_resolver::TrustedOwner],
    var: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> Result<LockDir, LockDirError> {
    // No listed account is the default, which `LockDir::owners` builds when a job takes its locks.
    let lock_owners = (!lock_owners.is_empty())
        .then(|| LockOwners::with_listed(lock_owners))
        .transpose()
        .map_err(LockDirError::Owners)?;
    let Some(dir) = installed else {
        return lock_dir_from(mode, var)
            .map(|path| LockDir {
                owners: lock_owners,
                ..LockDir::from(path)
            })
            .map_err(LockDirError::Default);
    };
    match std::fs::metadata(dir) {
        Ok(found) if found.is_dir() => {}
        Ok(_) => return Err(LockDirError::InstalledMissing),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(LockDirError::InstalledMissing);
        }
        Err(error) => return Err(LockDirError::InstalledUnreadable(error)),
    }
    if let Err(findings) = ngr_library_resolver::check_shared_directory_with(dir, owners) {
        tracing::error!(
            external = crate::oplog::external(&findings),
            "the installation file's lock_dir is refused: it is not owned by the system, or it or a \
             directory above it can be changed by a regular user"
        );
        return Err(LockDirError::InstalledUntrusted(findings));
    }
    Ok(LockDir {
        path: dir.to_owned(),
        must_exist: true,
        owners: lock_owners,
    })
}

/// The name of the lock directory in the state root of a mode.
const LOCK_DIR_NAME: &str = "locks";

/// The default lock directory of `mode`, for the environment `var` reads: `locks` in the mode's
/// state root, which also holds its journal directory (ADR-511), made when missing and private to the agent's account like the
/// directories of the journal. Agents of one mode therefore share their locks; an agent of
/// another mode, or another account, has its own. Where the installation runs the agent as an
/// unprivileged account, the directory is that account's, not a directory beside the executable.
fn lock_dir_from(
    mode: OperatingMode,
    var: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> Result<PathBuf, crate::state::StateDirError> {
    crate::state::private_subdir_from(mode, var, LOCK_DIR_NAME)
}

/// The directory `name` next to the running executable.
pub fn beside_executable(name: &str) -> std::io::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let dir = exe.parent().ok_or_else(|| {
        std::io::Error::other("the running executable has no directory to look beside")
    })?;
    Ok(dir.join(name))
}

impl VciLookup for RegisteredVcis {
    fn find(&self, vci: &str) -> Result<VciRoute, VciShellError> {
        let registered = registered_api(vci).map_err(|source| VciShellError::Lookup {
            vci: vci.to_owned(),
            source,
        })?;
        let api = match registered {
            Registered::Only(api) => api,
            Registered::Neither => {
                return Err(VciShellError::UnknownVci {
                    vci: vci.to_owned(),
                });
            }
            Registered::Both => {
                return Err(VciShellError::AmbiguousVci {
                    vci: vci.to_owned(),
                });
            }
        };
        Ok(self.route(api))
    }
}

/// What a job needs to reach its VCI.
#[derive(Debug, Clone)]
pub struct VciShell {
    /// The VCI's name, as the device's definitions and its locks name it.
    pub vci: String,
    pub mode: OperatingMode,
    pub route: VciRoute,
}

/// What a job gives back to the shell: its result, the guards it was given and how its
/// communication log ended.
pub type JobOutcome<T> = (Result<T, JobError>, JobGuards, CommLogStatus);

/// How the shell ended the job's worker.
#[derive(Debug)]
pub enum WorkerEnd {
    /// The worker exited when it was asked to stop.
    Exited,
    /// The worker did not exit in time and was killed.
    Killed,
    /// The stop failed after the job had confirmed its link closed, so the VCI is free.
    NotClean(ServiceError),
    /// The stop failed with the job's link unconfirmed: the worker may still hold the VCI, and
    /// the guards stay locked until this process exits.
    MayStillHold(ServiceError),
    /// The worker's supply owns it, so the shell stopped nothing (ADR-514 item 4). With
    /// `link_unconfirmed` the job did not confirm its link closed: the worker may still hold the
    /// VCI, and the guards stay locked until this process exits.
    NotOwned { link_unconfirmed: bool },
}

/// A job that ran in the shell.
#[derive(Debug)]
pub struct ShellRun<T> {
    /// The job's result.
    pub result: Result<T, JobError>,
    /// How the job's communication log ended.
    pub comm_log: CommLogStatus,
    pub worker_end: WorkerEnd,
}

/// Sets a cancel flag when dropped while armed.
struct CancelOnDrop {
    flag: Arc<AtomicBool>,
    armed: bool,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if self.armed {
            self.flag.store(true, Ordering::Relaxed);
        }
    }
}

/// The shell every job runs in (ADR-397): the per-VCI lock (and the reprogramming slot for a job
/// that `writes`, design 8.8.1), the worker launch, the worker's source with its slot, the
/// worker's stop and the guards' release. `job` runs on what the shell sets up: the worker's
/// source, the VCI's facts and the guards; the communication log's setup is the caller's, which
/// hands it to the job. Returns the job's result and how it ended.
///
/// `cancel` ends the wait for the locks: a flag set while the shell waits gives
/// [`VciShellError::Cancelled`], with no worker launched. A flag set while the worker launches
/// stops that worker and gives the same error, without running the job. Dropping the returned
/// future during the wait sets the flag, so the wait ends. Once the job has started the flag does
/// not concern the shell, whose job takes its own cancel.
pub async fn run_on_vci<T, Fut>(
    shell: VciShell,
    writes: bool,
    cancel: Arc<AtomicBool>,
    job: impl FnOnce(RelaunchingWorker, VciFacts, JobGuards) -> Fut,
) -> Result<ShellRun<T>, VciShellError>
where
    Fut: Future<Output = JobOutcome<T>>,
{
    run_on_vci_with(
        &LaunchedWorkers,
        shell,
        writes,
        cancel,
        |source, facts, _margins, guards| job(source, facts, guards),
    )
    .await
}

/// [`run_on_vci`] with the worker from `supply` (ADR-514 item 4); `job` also takes the margins
/// the supply gives for the VCI.
pub(crate) async fn run_on_vci_with<W, T, Fut>(
    supply: &W,
    shell: VciShell,
    writes: bool,
    cancel: Arc<AtomicBool>,
    job: impl FnOnce(W::Source, VciFacts, VciMargins, JobGuards) -> Fut,
) -> Result<ShellRun<T>, VciShellError>
where
    W: WorkerSupply,
    Fut: Future<Output = JobOutcome<T>>,
{
    let VciShell { vci, mode, route } = shell;
    // The per-VCI lock, and the reprogramming slot for a program that writes (design 8.8.1). The
    // wait polls a file lock, so it runs off the runtime's threads.
    let guard_setup = route.locks.setup(&vci);
    let policy = route.locks.policy();
    let lock_owners = route.locks.owners().map_err(VciShellError::Guards)?;
    // A future dropped mid-wait (a `select!`, a timeout, a stop) leaves the blocking task
    // polling; the guard sets the flag so the task ends instead of taking locks nobody holds.
    let mut cancel_on_drop = CancelOnDrop {
        flag: Arc::clone(&cancel),
        armed: true,
    };
    let wait_cancel = Arc::clone(&cancel);
    let waited = tokio::task::spawn_blocking(move || {
        if writes {
            JobGuards::take_in(&guard_setup, policy, &lock_owners, GUARD_POLL, &wait_cancel)
        } else {
            JobGuards::take_vci_only_in(
                &guard_setup,
                policy,
                &lock_owners,
                GUARD_POLL,
                &wait_cancel,
            )
        }
    })
    .await;
    cancel_on_drop.armed = false;
    let guards = waited
        .map_err(VciShellError::GuardsTask)?
        .map_err(|error| match error {
            GuardError::Cancelled => VciShellError::Cancelled,
            error => VciShellError::Guards(error),
        })?;
    let Supplied {
        source,
        facts,
        margins,
        process,
    } = supply.supply(&vci, &route, mode).await?;
    // A cancel set while the worker launched: stop it and give the locks back without a job.
    if cancel.load(Ordering::Relaxed) {
        // The job never ran, so no link was opened: the guards are not marked, and a failed
        // stop leaves nothing for them to keep. A worker the supply owns is its to end.
        drop(source);
        if let Some(process) = process.as_ref().and_then(take_process)
            && let Err(error) = process.stop(STOP_GRACE).await
        {
            tracing::warn!(
                error = &error as &dyn std::error::Error,
                "the worker of a cancelled launch did not stop cleanly"
            );
        }
        drop(guards);
        return Err(VciShellError::Cancelled);
    }
    // The run owns the worker's process through its source, which starts a new worker if the
    // current one exits (ADR-394); the process in the slot is the one to stop at the end.
    let (result, mut guards, comm_log) = job(source, facts, margins, guards).await;
    // The job has closed its link whatever the result, unless its guards say otherwise
    // (ADR-258). A stop that reaped the worker means the worker no longer holds the link; a
    // vendor device server may still hold the device a while, which the next open detects.
    let worker_end = match process {
        Some(slot) => {
            let process =
                take_process(&slot).expect("the run leaves its worker's process in the slot");
            match process.stop(STOP_GRACE).await {
                Ok(Stopped::Exited) => {
                    guards.worker_gone();
                    WorkerEnd::Exited
                }
                Ok(Stopped::Killed) => {
                    guards.worker_gone();
                    WorkerEnd::Killed
                }
                // The worker's state is unknown: with an unconfirmed link, the guards stay locked
                // when dropped, until this process exits.
                Err(error) if guards.link_unconfirmed() => WorkerEnd::MayStillHold(error),
                Err(error) => WorkerEnd::NotClean(error),
            }
        }
        // The supply ends its worker. With an unconfirmed link the guards stay locked when
        // dropped, as for a worker that may still hold the VCI.
        None => WorkerEnd::NotOwned {
            link_unconfirmed: guards.link_unconfirmed(),
        },
    };
    // Released only now: either the worker was reaped, or its stop failed after a confirmed
    // close, so its link is closed either way.
    drop(guards);
    Ok(ShellRun {
        result,
        comm_log,
        worker_end,
    })
}

/// The process in `slot`, taken out of it.
fn take_process(slot: &WorkerSlot) -> Option<worker_host::service::WorkerProcess> {
    slot.lock().unwrap_or_else(|e| e.into_inner()).take()
}

#[cfg(test)]
mod tests {

    use super::*;
    use ngr_library_resolver::Policy;

    fn route(locks: PathBuf) -> VciRoute {
        VciRoute {
            api: Api::J2534,
            workers: PathBuf::from("no-workers"),
            locks: locks.into(),
        }
    }

    /// The default lock directory is `locks` in the state root of the mode, made when missing and
    /// shared by every call for that mode; a mode with another root has another directory.
    #[cfg(debug_assertions)]
    #[test]
    fn the_default_lock_directory_is_in_the_state_root_of_the_mode() {
        let temp = tempfile::tempdir().unwrap();
        let var_of = |root: PathBuf| {
            let value = root.into_os_string();
            move |name: &str| (name == crate::state::STATE_DIR_VAR).then(|| value.clone())
        };
        let (device_root, user_root) = (temp.path().join("device"), temp.path().join("user"));
        let device = lock_dir_from(OperatingMode::Device, &var_of(device_root.clone())).unwrap();
        let user = lock_dir_from(OperatingMode::User, &var_of(user_root.clone())).unwrap();
        assert_eq!(device, device_root.join("locks"));
        assert_eq!(user, user_root.join("locks"));
        assert!(device.is_dir() && user.is_dir());
        assert_eq!(
            lock_dir_from(OperatingMode::Device, &var_of(device_root)).unwrap(),
            device,
            "a second call finds the directory the first made"
        );
        // The guards accept the directory it made.
        let guards = crate::guards::JobGuards::take_vci_only(
            &crate::guards::GuardSetup {
                dir: device,
                vci: "ngr-test-lock-dir".to_owned(),
            },
            Duration::from_millis(10),
            &AtomicBool::new(false),
        );
        assert!(guards.is_ok(), "{:?}", guards.err());
    }

    /// The owners a debug build's installation trusts with the location override: the system's
    /// and the user the tests run as, who owns the tests' directories.
    #[cfg(debug_assertions)]
    fn trusting() -> Policy {
        Policy::system().trusting_current_user()
    }

    fn no_var(_: &str) -> Option<std::ffi::OsString> {
        None
    }

    /// An existing directory made as the installer makes it: only its owner may write it, whatever
    /// the umask of the test run.
    #[cfg(debug_assertions)]
    fn installer_dir(path: &Path) {
        std::fs::create_dir(path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    fn take_in(locks: &LockDir, vci: &str) -> Result<JobGuards, GuardError> {
        JobGuards::take_vci_only_in(
            &locks.setup(vci),
            locks.policy(),
            &locks.owners().unwrap(),
            Duration::from_millis(10),
            &AtomicBool::new(false),
        )
    }

    /// The installation's `lock_owners` reach the guards of the default directory, of an
    /// installed `lock_dir` and of a debug `--locks` directory alike, and none listed leaves the
    /// default (the system and the process user) (ADR-540). The default directory is found
    /// through the state-root override, which only a debug build reads.
    #[cfg(all(unix, debug_assertions))]
    #[test]
    fn the_listed_lock_owners_reach_the_directory_the_guards_take() {
        let temp = tempfile::tempdir().unwrap();
        let listed = [ngr_library_resolver::TrustedOwner::parse("4242").unwrap()];
        let root = temp.path().join("root").into_os_string();
        let var = move |name: &str| (name == crate::state::STATE_DIR_VAR).then(|| root.clone());
        let default = LockDir::from(temp.path().join("locks"));
        assert_eq!(
            default.owners().unwrap(),
            LockOwners::process_default().unwrap()
        );
        let resolved =
            resolve_lock_dir_from(OperatingMode::User, None, &Policy::system(), &listed, &var)
                .unwrap();
        assert_eq!(
            resolved.owners().unwrap(),
            LockOwners::with_listed(&listed).unwrap()
        );
        assert_ne!(resolved.owners().unwrap(), default.owners().unwrap());
        let named = LockDir::from(temp.path().join("named"))
            .trusting(&listed)
            .unwrap();
        assert_eq!(
            named.owners().unwrap(),
            LockOwners::with_listed(&listed).unwrap()
        );
        let unlisted = LockDir::from(temp.path().join("named"))
            .trusting(&[])
            .unwrap();
        assert_eq!(unlisted.owners().unwrap(), default.owners().unwrap());
    }

    /// The installation's `lock_owners` also reach the guards of an installed `lock_dir`
    /// (ADR-540).
    #[cfg(all(unix, debug_assertions))]
    #[test]
    fn the_listed_lock_owners_reach_an_installed_lock_directory() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("installed-locks");
        installer_dir(&dir);
        let listed = [ngr_library_resolver::TrustedOwner::parse("4242").unwrap()];
        let resolved = resolve_lock_dir_from(
            OperatingMode::Device,
            Some(&dir),
            &trusting(),
            &listed,
            &no_var,
        )
        .unwrap();
        assert_eq!(
            resolved.owners().unwrap(),
            LockOwners::with_listed(&listed).unwrap()
        );
    }

    /// The installation file's `lock_dir` is used as it is, and a job's lock files are made in
    /// it (ADR-532).
    #[cfg(debug_assertions)]
    #[test]
    fn an_installed_lock_directory_that_exists_is_used_for_the_locks() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("installed-locks");
        installer_dir(&dir);
        let before = std::fs::read_dir(&dir).unwrap().count();
        let resolved =
            resolve_lock_dir_from(OperatingMode::Device, Some(&dir), &trusting(), &[], &no_var)
                .unwrap();
        assert_eq!(resolved.path(), dir);
        let guards = take_in(&resolved, "ngr-test-installed-lock-dir");
        assert!(guards.is_ok(), "{:?}", guards.err());
        assert!(
            std::fs::read_dir(&dir).unwrap().count() > before,
            "the lock file is in the installed directory"
        );
    }

    /// An installed directory that goes missing after it was resolved is not made by a job: the
    /// take fails and the directory stays gone (ADR-532).
    #[cfg(debug_assertions)]
    #[test]
    fn an_installed_lock_directory_removed_after_resolving_is_not_made_again() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("installed-locks");
        installer_dir(&dir);
        let resolved =
            resolve_lock_dir_from(OperatingMode::Device, Some(&dir), &trusting(), &[], &no_var)
                .unwrap();
        std::fs::remove_dir(&dir).unwrap();
        for _ in 0..2 {
            let taken = take_in(&resolved, "ngr-test-removed-lock-dir");
            assert!(
                matches!(taken, Err(GuardError::MissingDir(ref path)) if path == &dir),
                "{taken:?}"
            );
            assert!(!dir.exists(), "the guards made the installer's directory");
        }
        // The same through the shell: the job ends with the guards' error, with no worker.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let ended = runtime.block_on(run_on_vci(
            VciShell {
                vci: "vci-a".to_owned(),
                mode: OperatingMode::Device,
                route: VciRoute {
                    api: Api::J2534,
                    workers: PathBuf::from("no-workers"),
                    locks: resolved,
                },
            },
            true,
            Arc::new(AtomicBool::new(false)),
            |_source, _facts, _guards| never(),
        ));
        assert!(
            matches!(ended, Err(VciShellError::Guards(GuardError::MissingDir(_)))),
            "{:?}",
            ended.map(|run| run.worker_end)
        );
        assert!(!dir.exists(), "the shell made the installer's directory");
    }

    /// A directory the agent may make is made on the take, as before.
    #[test]
    fn a_default_lock_directory_is_made_by_the_take() {
        let temp = tempfile::tempdir().unwrap();
        let dir = LockDir::from(temp.path().join("made-locks"));
        let guards = take_in(&dir, "ngr-test-made-lock-dir");
        assert!(guards.is_ok(), "{:?}", guards.err());
        assert!(dir.path().is_dir());
    }

    /// A `lock_dir` that is missing, or is a file, is refused, and the agent does not make it.
    #[test]
    fn an_installed_lock_directory_that_is_missing_is_refused_and_not_made() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("not-there");
        let refused = resolve_lock_dir_from(
            OperatingMode::Device,
            Some(&missing),
            &Policy::system(),
            &[],
            &no_var,
        );
        assert!(
            matches!(refused, Err(LockDirError::InstalledMissing)),
            "{refused:?}"
        );
        assert!(!missing.exists(), "the agent must not create the directory");

        let file = temp.path().join("a-file");
        std::fs::write(&file, b"").unwrap();
        let refused = resolve_lock_dir_from(
            OperatingMode::Device,
            Some(&file),
            &Policy::system(),
            &[],
            &no_var,
        );
        assert!(
            matches!(refused, Err(LockDirError::InstalledMissing)),
            "{refused:?}"
        );
        let text = refused.unwrap_err().to_string();
        assert!(
            text.contains("lock_dir") && text.contains("installer"),
            "{text}"
        );
    }

    /// A `lock_dir` inside a directory the agent cannot search cannot be examined, which is not
    /// "missing". Root searches any directory, so the test ends there without checking.
    #[cfg(unix)]
    #[test]
    fn an_installed_lock_directory_that_cannot_be_examined_is_unreadable() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let outer = temp.path().join("outer");
        let dir = outer.join("locks");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&outer, std::fs::Permissions::from_mode(0o000)).unwrap();
        let refused = resolve_lock_dir_from(
            OperatingMode::Device,
            Some(&dir),
            &Policy::system(),
            &[],
            &no_var,
        );
        let searchable = std::fs::metadata(&dir).is_ok();
        std::fs::set_permissions(&outer, std::fs::Permissions::from_mode(0o755)).unwrap();
        if searchable {
            return; // root: the permission is not enforced
        }
        assert!(
            matches!(refused, Err(LockDirError::InstalledUnreadable(_))),
            "{refused:?}"
        );
    }

    /// A `lock_dir` that belongs to an account the installation does not trust is refused
    /// (ADR-535): as a test user under the system's owners, or as root once the directory is
    /// given to `nobody`. Its sticky, world-writable mode is no reason, since a shared lock
    /// directory has it.
    #[cfg(unix)]
    #[test]
    #[expect(
        unsafe_code,
        reason = "libc FFI with no safe std equivalent: `geteuid` reads the effective user id and `chown` gives the directory away (ADR-502)"
    )]
    fn an_installed_lock_directory_of_an_untrusted_owner_is_refused() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("installed-locks");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o1777)).unwrap();
        // SAFETY: geteuid has no preconditions and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            let path = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes()).unwrap();
            // SAFETY: `path` is a NUL-terminated string that lives across the call.
            assert_eq!(unsafe { libc::chown(path.as_ptr(), 65534, 65534) }, 0);
        }
        let refused = resolve_lock_dir_from(
            OperatingMode::Device,
            Some(&dir),
            &Policy::system(),
            &[],
            &no_var,
        );
        let Err(LockDirError::InstalledUntrusted(findings)) = &refused else {
            panic!("{refused:?}");
        };
        assert!(
            findings.findings.iter().any(|f| f.path == dir
                && matches!(f.reason, ngr_library_resolver::Reason::UnprivilegedOwner(_))),
            "{findings}"
        );
        let text = refused.unwrap_err().to_string();
        assert!(
            text.contains("lock_dir") && text.contains("not owned by the system"),
            "{text}"
        );
    }

    /// A `lock_dir` owned by a trusted account under a directory a regular user can change is
    /// refused: that user could replace it (ADR-535).
    #[cfg(all(unix, debug_assertions))]
    #[test]
    fn an_installed_lock_directory_under_a_writable_directory_is_refused() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let outer = temp.path().join("outer");
        let dir = outer.join("locks");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&outer, std::fs::Permissions::from_mode(0o777)).unwrap();
        let refused =
            resolve_lock_dir_from(OperatingMode::Device, Some(&dir), &trusting(), &[], &no_var);
        let Err(LockDirError::InstalledUntrusted(findings)) = &refused else {
            panic!("{refused:?}");
        };
        assert!(
            findings.findings.iter().any(|f| f.path == outer
                && matches!(
                    f.reason,
                    ngr_library_resolver::Reason::WritableByRegularUsers(_)
                )),
            "{findings}"
        );
    }

    /// Without an installed `lock_dir` the default directory is used, made when missing.
    #[cfg(debug_assertions)]
    #[test]
    fn without_an_installed_lock_directory_the_default_is_used() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root").into_os_string();
        let var = move |name: &str| (name == crate::state::STATE_DIR_VAR).then(|| root.clone());
        let resolved =
            resolve_lock_dir_from(OperatingMode::User, None, &Policy::system(), &[], &var).unwrap();
        assert_eq!(
            resolved,
            LockDir::from(temp.path().join("root").join("locks"))
        );
        assert!(resolved.path().is_dir());
    }

    /// A VCI that no definition on a test machine names is unknown, not a launch failure.
    #[test]
    fn the_agents_lookup_refuses_a_vci_no_definition_names() {
        let lookup = RegisteredVcis {
            workers: PathBuf::from("workers"),
            locks: PathBuf::from("locks").into(),
        };
        let refused = lookup.find("ngr-test-no-such-vci-4f1c9a");
        assert!(
            matches!(&refused, Err(VciShellError::UnknownVci { vci }) if vci == "ngr-test-no-such-vci-4f1c9a"),
            "{refused:?}"
        );
    }

    /// The job of a test whose shell must not reach it.
    async fn never() -> JobOutcome<()> {
        unreachable!("the shell ended before the job started")
    }

    fn shell(locks: PathBuf) -> VciShell {
        VciShell {
            vci: "vci-a".to_owned(),
            mode: OperatingMode::Device,
            route: route(locks),
        }
    }

    /// A supply that owns its worker (a hardware check's, ADR-514 item 4): it hands out a client
    /// for a port nothing listens on, which the jobs below never call, and counts its calls.
    #[derive(Default)]
    struct OwnSupply {
        calls: std::sync::atomic::AtomicUsize,
    }

    impl WorkerSupply for OwnSupply {
        type Source = worker_host::client::WorkerClient;

        async fn supply(
            &self,
            _vci: &str,
            route: &VciRoute,
            _mode: OperatingMode,
        ) -> Result<Supplied<Self::Source>, VciShellError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let channel =
                tonic::transport::Endpoint::from_static("http://127.0.0.1:1").connect_lazy();
            let client =
                vci_service_interface::vci_service_client::VciServiceClient::with_interceptor(
                    channel,
                    worker_host::client::BearerAuth::new([0; 32], "test"),
                );
            Ok(Supplied::not_owned(
                client,
                VciFacts {
                    api: route.api,
                    long_size: 8,
                },
            ))
        }
    }

    /// Whether another job could take the VCI's locks now: one attempt, released again here.
    fn lock_is_free(locks: &Path) -> bool {
        JobGuards::try_take(&GuardSetup {
            dir: locks.to_path_buf(),
            vci: "vci-a".to_owned(),
        })
        .expect("the probe prepares the lock directory")
        .is_some()
    }

    /// The margins a supply gives with its worker are the ones the job takes.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_margins_a_supply_gives_reach_the_job() {
        struct WithMargins(OwnSupply, VciMargins);
        impl WorkerSupply for WithMargins {
            type Source = worker_host::client::WorkerClient;

            async fn supply(
                &self,
                vci: &str,
                route: &VciRoute,
                mode: OperatingMode,
            ) -> Result<Supplied<Self::Source>, VciShellError> {
                Ok(self.0.supply(vci, route, mode).await?.with_margins(self.1))
            }
        }
        let margins = VciMargins {
            timing_margin_us: Some(1_500),
            ..VciMargins::default()
        };
        let dir = tempfile::tempdir().unwrap();
        let run = run_on_vci_with(
            &WithMargins(OwnSupply::default(), margins),
            shell(dir.path().join("locks")),
            false,
            Arc::new(AtomicBool::new(false)),
            move |_source, _facts, given, guards| async move {
                assert_eq!(given, margins);
                (Ok(()), guards, CommLogStatus::Complete)
            },
        )
        .await
        .expect("the shell runs the job");
        assert!(run.result.is_ok());
    }

    /// A cancel set while the supply gives its worker ends the run before the job, with the
    /// locks given back and nothing stopped: the worker is the supply's.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_cancel_during_the_supply_gives_the_locks_back_and_runs_no_job() {
        struct CancellingSupply {
            inner: OwnSupply,
            cancel: Arc<AtomicBool>,
        }
        impl WorkerSupply for CancellingSupply {
            type Source = worker_host::client::WorkerClient;

            async fn supply(
                &self,
                vci: &str,
                route: &VciRoute,
                mode: OperatingMode,
            ) -> Result<Supplied<Self::Source>, VciShellError> {
                self.cancel.store(true, Ordering::Relaxed);
                self.inner.supply(vci, route, mode).await
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let locks = dir.path().join("locks");
        let cancel = Arc::new(AtomicBool::new(false));
        let supply = CancellingSupply {
            inner: OwnSupply::default(),
            cancel: Arc::clone(&cancel),
        };
        let ended = run_on_vci_with(
            &supply,
            shell(locks.clone()),
            false,
            cancel,
            |_source, _facts, _margins, _guards| never(),
        )
        .await;
        assert!(
            matches!(ended, Err(VciShellError::Cancelled)),
            "{:?}",
            ended.map(|run| run.worker_end)
        );
        assert_eq!(supply.inner.calls.load(Ordering::SeqCst), 1);
        assert!(lock_is_free(&locks), "the locks were given back");
    }

    /// A worker the supply owns runs the job under the VCI's lock and is not stopped by the
    /// shell. A job that confirmed its link closed releases the lock; one that did not leaves it
    /// held, as a worker that may still hold the VCI does.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_worker_the_supply_owns_is_not_stopped_and_an_unconfirmed_link_keeps_the_lock() {
        for unconfirmed in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let locks = dir.path().join("locks");
            let supply = OwnSupply::default();
            let held_during = Arc::new(AtomicBool::new(false));
            let seen = Arc::clone(&held_during);
            let probe = locks.clone();
            let run = run_on_vci_with(
                &supply,
                shell(locks.clone()),
                false,
                Arc::new(AtomicBool::new(false)),
                move |_source, facts, margins, mut guards| async move {
                    assert_eq!(margins, VciMargins::default());
                    assert_eq!(facts.api, Api::J2534);
                    seen.store(!lock_is_free(&probe), Ordering::SeqCst);
                    if unconfirmed {
                        guards.mark_link_unconfirmed();
                    }
                    (Ok(()), guards, CommLogStatus::Complete)
                },
            )
            .await
            .expect("the shell runs the job on the supplied worker");
            assert_eq!(supply.calls.load(Ordering::SeqCst), 1);
            assert!(
                held_during.load(Ordering::SeqCst),
                "the job ran under the lock"
            );
            assert!(
                matches!(run.worker_end, WorkerEnd::NotOwned { link_unconfirmed } if link_unconfirmed == unconfirmed),
                "{:?}",
                run.worker_end
            );
            assert_eq!(
                lock_is_free(&locks),
                !unconfirmed,
                "unconfirmed: {unconfirmed}"
            );
        }
    }

    /// Another job holds the VCI's lock; setting the cancel flag ends the wait with its own
    /// error, and no job runs and no worker is launched (the workers directory does not exist).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_cancel_ends_the_wait_for_the_locks() {
        let dir = tempfile::tempdir().unwrap();
        let locks = dir.path().join("locks");
        let holder = JobGuards::take_vci_only(
            &GuardSetup {
                dir: locks.clone(),
                vci: "vci-a".to_owned(),
            },
            Duration::from_millis(1),
            &AtomicBool::new(false),
        )
        .unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let waiting = tokio::spawn(run_on_vci(
            shell(locks.clone()),
            false,
            Arc::clone(&cancel),
            |_source, _facts, _guards| never(),
        ));
        // The wait is still going while the holder holds the lock and nothing cancels it.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!waiting.is_finished());
        cancel.store(true, Ordering::Relaxed);
        let ended = tokio::time::timeout(Duration::from_secs(10), waiting)
            .await
            .expect("the wait ends when it is cancelled")
            .unwrap();
        assert!(
            matches!(ended, Err(VciShellError::Cancelled)),
            "{:?}",
            ended.map(|run| run.worker_end)
        );
        drop(holder);
    }

    /// A future dropped while it waits (a timeout, a `select!`, a stop) sets the flag, so the
    /// blocking wait ends while the lock is still held, and takes nothing once it is released.
    #[test]
    fn a_dropped_wait_ends_its_thread_and_takes_no_lock() {
        let dir = tempfile::tempdir().unwrap();
        let locks = dir.path().join("locks");
        let setup = GuardSetup {
            dir: locks.clone(),
            vci: "vci-a".to_owned(),
        };
        let holder =
            JobGuards::take_vci_only(&setup, Duration::from_millis(1), &AtomicBool::new(false))
                .unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let timed_out = runtime.block_on(async {
            tokio::time::timeout(
                Duration::from_millis(100),
                run_on_vci(
                    shell(locks),
                    false,
                    Arc::clone(&cancel),
                    |_source, _facts, _guards| never(),
                ),
            )
            .await
        });
        // Shutting the runtime down waits for blocking threads, up to the limit: a wait that
        // kept polling the held lock would use all of it. (Asserting first would panic into a
        // runtime drop that waits for that thread forever.)
        let started = std::time::Instant::now();
        runtime.shutdown_timeout(Duration::from_secs(10));
        let shutdown = started.elapsed();
        assert!(timed_out.is_err(), "the wait outlasts the timeout");
        assert!(cancel.load(Ordering::Relaxed), "dropping sets the flag");
        assert!(
            shutdown < Duration::from_secs(5),
            "the blocking wait kept polling: {shutdown:?}"
        );
        drop(holder);
        // Nothing holds the lock: no phantom taker kept it.
        let again = JobGuards::try_take(&setup).unwrap();
        assert!(again.is_some(), "the lock is free");
    }

    /// A worker that cannot launch is its own error, after the locks were taken and released.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_worker_that_does_not_launch_is_a_launch_error() {
        let dir = tempfile::tempdir().unwrap();
        let locks = dir.path().join("locks");
        let ended = run_on_vci(
            shell(locks.clone()),
            false,
            Arc::new(AtomicBool::new(false)),
            |_source, _facts, _guards| never(),
        )
        .await;
        assert!(
            matches!(ended, Err(VciShellError::Launch(_))),
            "{:?}",
            ended.map(|run| run.worker_end)
        );
        // The lock is free again.
        JobGuards::take_vci_only(
            &GuardSetup {
                dir: locks,
                vci: "vci-a".to_owned(),
            },
            Duration::from_millis(1),
            &AtomicBool::new(false),
        )
        .expect("the failed launch released the lock");
    }
}
