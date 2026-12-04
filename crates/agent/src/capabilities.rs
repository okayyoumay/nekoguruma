//! The agent's capabilities report (design 9.5, ADR-521): what the agent can run, built from
//! files and sent on the control channel.
//!
//! [`build`] judges each worker service for each ABI the agent build can run from its files,
//! without launching it, and each VCI the registration sources name by the pre-load check the
//! worker runs (7.2), from the library its source names. [`Reporter`] rebuilds the report on a
//! blocking task when it starts, at each job end and every 5 minutes, and keeps the latest one
//! for the control channel, which sends it after `hello` and whenever it changes (ADR-521 item 3).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ngr_library_resolver::{Policy, PreloadError, Reason, Signer, iso22900, j2534_0404};
use shared_proto::{
    AbiInterpretation, CONTROL_PROTOCOL_VERSION, CapabilitiesReport, MAX_CAPABILITY_TEXT_LEN,
    MAX_CAPABILITY_VCIS, ReportedMode, ReportedOs, ReportedPlatform, ReportedSigner, ReportedVci,
    ReportedWorker, VciApi, VciReason, WorkerReason,
};
use tokio::sync::watch;
use worker_host::abi::{self, Abi, AbiError, Interpretation};
use worker_host::service::{OperatingMode, ServiceKind, WorkerLayout};

use crate::launch::{self, Api};
use crate::vci_shell::beside_executable;

/// How often the report is rebuilt when nothing else asks for it (ADR-521 item 3).
pub const REBUILD_PERIOD: Duration = Duration::from_secs(5 * 60);

/// What one worker build's registration source says about a name, in the order the agent's
/// builds are preferred (design 7.3). The launch tries each build in turn and loads the first
/// library built for it, skipping a build whose lookup fails (`launch::resolve`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub entry: Entry,
    /// The ABI the build that reads this source runs; `None` for a build that runs whichever ABI
    /// the header names (one build per host, design 7.3).
    pub build_abi: Option<Abi>,
}

/// One build's lookup of a name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    /// The source names one library.
    Library {
        library: PathBuf,
        /// The files that named the library, which the writability check covers too (7.2).
        naming: Vec<PathBuf>,
    },
    /// The source names it more than once.
    Ambiguous,
    /// The source names it in an entry that cannot be used.
    Invalid,
}

/// What the registration sources say about one name in one API.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Named {
    pub candidates: Vec<Candidate>,
}

/// The VCIs the registration sources name, by name and API, and the APIs one of whose sources
/// could not be read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Registrations {
    pub names: BTreeMap<(String, Api), Named>,
    /// The agent's lookup cannot rule out that such a source names any VCI, so it refuses every
    /// name it does not find in that API (`launch::registered_api`).
    pub unreadable: Vec<Api>,
}

impl Registrations {
    fn named(&mut self, name: &str, api: Api) -> &mut Named {
        self.names.entry((name.to_owned(), api)).or_default()
    }

    fn push(&mut self, name: &str, api: Api, entry: Entry, build_abi: Option<Abi>) {
        self.named(name, api)
            .candidates
            .push(Candidate { entry, build_abi });
    }

    fn unreadable(&mut self, api: Api) {
        if !self.unreadable.contains(&api) {
            self.unreadable.push(api);
        }
    }
}

/// What [`build`] judges with.
#[derive(Debug)]
pub struct Inputs {
    pub mode: OperatingMode,
    /// The worker builds; `None` when their directory cannot be located, which makes every
    /// worker missing.
    pub workers: Option<WorkerLayout>,
    /// The owners the writability check trusts: [`Policy::system`] in the agent.
    pub policy: Policy,
    /// The ABIs the agent build can run (design 7.3).
    pub abis: Vec<Abi>,
    /// Whether a 32-bit ABI's program loader is on this host; only Linux needs one.
    pub runtime: fn(Abi) -> bool,
}

impl Inputs {
    /// The agent's own: the `workers` directory beside its executable, the system's trusted
    /// owners, the ABIs this build runs and the host's program loaders.
    pub fn for_agent(mode: OperatingMode) -> Inputs {
        let workers = match beside_executable("workers") {
            Ok(root) => Some(WorkerLayout { root }),
            Err(error) => {
                tracing::warn!(
                    error = &error as &dyn std::error::Error,
                    "the workers directory could not be located for the capabilities report"
                );
                None
            }
        };
        Inputs {
            mode,
            workers,
            policy: Policy::system(),
            abis: launch::runnable_abis(),
            runtime: runtime_present,
        }
    }
}

/// The agent's report maker for [`Reporter::spawn`]: [`build`] with [`Inputs::for_agent`] and
/// the [`registrations`] read at each build.
pub fn for_agent(mode: OperatingMode) -> Arc<dyn Fn() -> CapabilitiesReport + Send + Sync> {
    Arc::new(move || build(&Inputs::for_agent(mode), &registrations()))
}

/// The report of a session whose workers a supply gives ([`crate::connect::run_with`], design
/// 13.5): the platform and the IR schema versions as the agent reports them, no worker of its
/// own, and each of `vcis` loadable through its API, since the supply hands every job on it its
/// worker. Built only with the `harness-worker` feature.
#[cfg(feature = "harness-worker")]
pub fn supplied(mode: OperatingMode, vcis: &[(String, Api)]) -> CapabilitiesReport {
    CapabilitiesReport {
        agent_version: env!("CARGO_PKG_VERSION").to_owned(),
        protocol_version: CONTROL_PROTOCOL_VERSION,
        platform: platform(mode),
        workers: Vec::new(),
        vcis: vcis
            .iter()
            .map(|(name, api)| ReportedVci {
                vci_id: name.clone(),
                standard: wire_api(*api),
                abi: None,
                abi_interpretation: None,
                loadable: true,
                reason: None,
                signer: None,
            })
            .collect(),
        ir_schema_versions: vec![diag_ir::IR_SCHEMA_VERSION],
    }
}

/// Builds the report from `inputs` and the VCIs `registrations` names (ADR-521 item 2). Blocking:
/// it reads files and runs the pre-load check for each VCI.
pub fn build(inputs: &Inputs, registrations: &Registrations) -> CapabilitiesReport {
    let workers = workers(inputs);
    let available = |api: Api, abi: Abi| {
        workers
            .iter()
            .any(|w| w.service == wire_api(api) && w.abi == abi.name() && w.available)
    };
    let mut by_name: BTreeMap<&str, Vec<(Api, &Named)>> = BTreeMap::new();
    for ((name, api), named) in &registrations.names {
        by_name.entry(name).or_default().push((*api, named));
    }
    let named_total = by_name.len();
    let vcis: Vec<ReportedVci> = by_name
        .into_iter()
        .filter(|(name, _)| name.len() <= MAX_CAPABILITY_TEXT_LEN)
        .take(MAX_CAPABILITY_VCIS)
        .map(|(name, apis)| judge(inputs, registrations, name, &apis, &available))
        .collect();
    if named_total > vcis.len() {
        tracing::warn!(
            named = named_total,
            reported = vcis.len(),
            "the registration sources name more VCIs than a capabilities report holds, or names \
             longer than it takes; the report lists the first by name"
        );
    }
    CapabilitiesReport {
        agent_version: env!("CARGO_PKG_VERSION").to_owned(),
        protocol_version: CONTROL_PROTOCOL_VERSION,
        platform: platform(inputs.mode),
        workers,
        vcis,
        ir_schema_versions: vec![diag_ir::IR_SCHEMA_VERSION],
    }
}

fn wire_api(api: Api) -> VciApi {
    match api {
        Api::J2534 => VciApi::J2534V0404,
        Api::Dpdu => VciApi::Iso22900,
    }
}

fn service_kind(api: Api) -> ServiceKind {
    match api {
        Api::J2534 => ServiceKind::J2534V0404,
        Api::Dpdu => ServiceKind::Iso22900,
    }
}

/// Each worker service for each ABI the build runs, judged from its files.
fn workers(inputs: &Inputs) -> Vec<ReportedWorker> {
    let mut out = Vec::new();
    for api in [Api::J2534, Api::Dpdu] {
        for &abi in &inputs.abis {
            let present = inputs
                .workers
                .as_ref()
                .is_some_and(|layout| layout.binary_path(service_kind(api), abi).is_file());
            let reason = if !present {
                Some(WorkerReason::WorkerMissing)
            } else if !(inputs.runtime)(abi) {
                Some(WorkerReason::RuntimeMissing)
            } else {
                None
            };
            out.push(ReportedWorker {
                service: wire_api(api),
                abi: abi.name().to_owned(),
                available: reason.is_none(),
                reason,
            });
        }
    }
    out
}

/// One VCI's entry: the first library a worker build would load, as the launch picks it (design
/// 7.3), then the worker for its ABI and the pre-load check.
fn judge(
    inputs: &Inputs,
    registrations: &Registrations,
    name: &str,
    apis: &[(Api, &Named)],
    available: &dyn Fn(Api, Abi) -> bool,
) -> ReportedVci {
    let refused = |standard, reason| ReportedVci {
        vci_id: name.to_owned(),
        standard,
        abi: None,
        abi_interpretation: None,
        loadable: false,
        reason: Some(reason),
        signer: None,
    };
    let (api, named) = match apis {
        [(api, named)] => (*api, *named),
        // Both APIs name it: the lookup refuses it (`VciShellError::AmbiguousVci`).
        _ => return refused(wire_api(apis[0].0), VciReason::Ambiguous),
    };
    let standard = wire_api(api);
    // The other API's source could not be read, so the lookup cannot tell that it does not name
    // this VCI too, and refuses it.
    if registrations.unreadable.iter().any(|&other| other != api) {
        return refused(standard, VciReason::Unresolved);
    }
    // Why no build had a library for it, the most telling reason first.
    let mut ambiguous = false;
    let mut unknown_abi = false;
    let mut chosen = None;
    for candidate in &named.candidates {
        let (library, naming) = match &candidate.entry {
            Entry::Library { library, naming } => (library, naming),
            Entry::Ambiguous => {
                ambiguous = true;
                continue;
            }
            Entry::Invalid => continue,
        };
        match abi::detect_file(library) {
            // A build without an ABI of its own serves only the host's ABIs (`launch::restrict`).
            Ok(abi)
                if candidate
                    .build_abi
                    .map_or(inputs.abis.contains(&abi), |built| built == abi) =>
            {
                chosen = Some((library, naming, abi));
                break;
            }
            // Built for another of the agent's builds, or for none it knows.
            Ok(_) | Err(AbiError::UnknownFormat | AbiError::Unsupported(_)) => unknown_abi = true,
            Err(AbiError::Io(_)) => {}
        }
    }
    let reason = if ambiguous {
        VciReason::Ambiguous
    } else if unknown_abi {
        VciReason::UnknownAbi
    } else {
        VciReason::Unresolved
    };
    let Some((library, naming, abi)) = chosen else {
        return refused(standard, reason);
    };
    let mut entry = ReportedVci {
        vci_id: name.to_owned(),
        standard,
        abi: Some(abi.name().to_owned()),
        abi_interpretation: Some(match abi.interpretation() {
            Interpretation::Standard => AbiInterpretation::Standard,
            Interpretation::ProductDefined => AbiInterpretation::ProductDefined,
            Interpretation::Inferred => AbiInterpretation::Inferred,
        }),
        loadable: false,
        reason: None,
        signer: None,
    };
    if !available(api, abi) {
        entry.reason = Some(VciReason::WorkerUnavailable);
        return entry;
    }
    match ngr_library_resolver::check_library(library, naming, &inputs.policy) {
        Ok(signer) => {
            entry.loadable = true;
            entry.signer = reported_signer(&signer);
        }
        Err(PreloadError {
            findings,
            io,
            signer,
            ..
        }) => {
            entry.signer = signer.as_ref().and_then(reported_signer);
            if io.is_some() {
                entry.reason = Some(VciReason::Unreadable);
            } else {
                let invalid = findings
                    .iter()
                    .any(|f| matches!(f.reason, Reason::InvalidSignature { .. }));
                entry.reason = Some(if invalid {
                    VciReason::InvalidSignature
                } else {
                    VciReason::Writable
                });
                // User mode warns about a finding and loads (7.2).
                entry.loadable = inputs.mode == OperatingMode::User;
            }
        }
    }
    entry
}

fn reported_signer(signer: &Signer) -> Option<ReportedSigner> {
    match signer {
        Signer::Trusted {
            subject,
            thumbprint_sha256,
            ..
        } if subject.len() <= MAX_CAPABILITY_TEXT_LEN => Some(ReportedSigner {
            subject: subject.clone(),
            sha256: thumbprint_sha256.clone(),
        }),
        _ => None,
    }
}

fn platform(mode: OperatingMode) -> ReportedPlatform {
    let native = native_arch();
    ReportedPlatform {
        os: if cfg!(windows) {
            ReportedOs::Windows
        } else {
            ReportedOs::Linux
        },
        emulated: native != std::env::consts::ARCH,
        native_arch: native,
        mode: match mode {
            OperatingMode::User => ReportedMode::User,
            OperatingMode::Device => ReportedMode::Device,
        },
    }
}

/// The host's architecture as Rust names it, which a 32-bit or emulated build does not see in
/// its own target. Falls back to the build's when the system does not say.
fn native_arch() -> String {
    let arch = host_machine()
        .map(|machine| normalize_machine(&machine))
        .unwrap_or_else(|| std::env::consts::ARCH.to_owned());
    if arch.len() > MAX_CAPABILITY_TEXT_LEN {
        std::env::consts::ARCH.to_owned()
    } else {
        arch
    }
}

/// The kernel's and Windows' names of a machine, in Rust's names.
fn normalize_machine(machine: &str) -> String {
    match machine {
        "x86_64" | "amd64" => "x86_64",
        "i386" | "i486" | "i586" | "i686" | "x86" => "x86",
        "aarch64" | "arm64" | "aarch64_be" => "aarch64",
        other if other.starts_with("arm") => "arm",
        other => other,
    }
    .to_owned()
}

/// `uname`'s machine field.
#[cfg(unix)]
#[expect(
    unsafe_code,
    reason = "`uname` fills a struct the call owns; the kernel has no safe interface for it (ADR-502)"
)]
fn host_machine() -> Option<String> {
    let mut name = std::mem::MaybeUninit::<libc::utsname>::zeroed();
    // SAFETY: `uname` writes only into the struct it is given, which lives until the read below.
    if unsafe { libc::uname(name.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: `uname` returned 0, so it filled the struct.
    let name = unsafe { name.assume_init() };
    // SAFETY: the kernel NUL-terminates each field within its array, which `name` owns.
    let machine = unsafe { std::ffi::CStr::from_ptr(name.machine.as_ptr()) };
    machine.to_str().ok().map(str::to_owned)
}

/// The native machine `IsWow64Process2` names.
#[cfg(windows)]
#[expect(
    unsafe_code,
    reason = "`IsWow64Process2` writes two machine codes the call owns (ADR-502)"
)]
fn host_machine() -> Option<String> {
    use windows_sys::Win32::System::SystemInformation::{
        IMAGE_FILE_MACHINE, IMAGE_FILE_MACHINE_AMD64, IMAGE_FILE_MACHINE_ARM64,
        IMAGE_FILE_MACHINE_I386,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, IsWow64Process2};
    let mut process: IMAGE_FILE_MACHINE = 0;
    let mut native: IMAGE_FILE_MACHINE = 0;
    // SAFETY: the pseudo-handle of the current process needs no closing, and both pointers are
    // to locals that outlive the call.
    if unsafe { IsWow64Process2(GetCurrentProcess(), &mut process, &mut native) } == 0 {
        return None;
    }
    Some(
        match native {
            IMAGE_FILE_MACHINE_AMD64 => "x86_64",
            IMAGE_FILE_MACHINE_I386 => "x86",
            IMAGE_FILE_MACHINE_ARM64 => "aarch64",
            _ => return None,
        }
        .to_owned(),
    )
}

#[cfg(not(any(unix, windows)))]
fn host_machine() -> Option<String> {
    None
}

/// Whether `abi`'s program loader is present: only a 32-bit Linux ABI on a 64-bit Linux host needs
/// one of its own.
fn runtime_present(abi: Abi) -> bool {
    let loader = match (abi, std::env::consts::ARCH) {
        (Abi::LinuxX86, "x86_64") => "/lib/ld-linux.so.2",
        (Abi::LinuxArmhf, "aarch64") => "/lib/ld-linux-armhf.so.3",
        _ => return true,
    };
    Path::new(loader).exists()
}

/// The VCIs the agent's registration sources name, read as each worker build would read them
/// (design 7.1.1, as [`launch`] resolves a name). A source that cannot be read is logged and
/// recorded in [`Registrations::unreadable`].
pub fn registrations() -> Registrations {
    let mut out = Registrations::default();
    for (build_abi, view, registry_view) in launch::resolution_views() {
        j2534_registrations(&mut out, build_abi, view);
        match iso22900::root_file_path(registry_view) {
            Ok(Some(root)) => dpdu_registrations(&mut out, build_abi, &root),
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(
                    error = &error as &dyn std::error::Error,
                    "the D-PDU API root file could not be located for the capabilities report"
                );
                out.unreadable(Api::Dpdu);
            }
        }
    }
    out
}

#[cfg(not(windows))]
fn j2534_registrations(
    out: &mut Registrations,
    build_abi: Option<Abi>,
    _view: j2534_0404_registry::RegistryViewMode,
) {
    j2534_dir_registrations(out, build_abi, &vci_service_config::j2534_definition_dir());
}

#[cfg(windows)]
fn j2534_registrations(
    out: &mut Registrations,
    build_abi: Option<Abi>,
    view: j2534_0404_registry::RegistryViewMode,
) {
    if let Some(dir) = vci_service_config::j2534_definition_dir_override() {
        j2534_dir_registrations(out, build_abi, &dir);
        return;
    }
    let devices = match j2534_0404_registry::enumerate_j2534_devices(view) {
        Ok(devices) => devices,
        Err(j2534_0404_registry::RegistryError::NotFound(_)) => return,
        Err(error) => {
            tracing::warn!(
                error = %error,
                "the J2534 registry could not be read for the capabilities report"
            );
            out.unreadable(Api::J2534);
            return;
        }
    };
    // A view's key names are unique, so each names one library.
    for device in devices {
        let entry = Entry::Library {
            library: device.library_path,
            naming: Vec::new(),
        };
        out.push(&device.device_name, Api::J2534, entry, build_abi);
    }
}

/// The J2534 registration definitions in `dir` (7.1.1), read as one worker build reads them.
pub fn j2534_dir_registrations(out: &mut Registrations, build_abi: Option<Abi>, dir: &Path) {
    let definitions = match j2534_0404::read_definitions(dir) {
        Ok(definitions) => definitions,
        Err(error) => {
            tracing::warn!(
                error = &error as &dyn std::error::Error,
                "the J2534 registration definitions could not be read for the capabilities report"
            );
            out.unreadable(Api::J2534);
            return;
        }
    };
    let mut by_name = BTreeMap::<String, Vec<(PathBuf, PathBuf)>>::new();
    for (path, definition) in definitions.valid {
        by_name
            .entry(definition.name)
            .or_default()
            .push((definition.library, path));
    }
    for (name, mut found) in by_name {
        let entry = match found.len() {
            1 => {
                let (library, path) = found.remove(0);
                Entry::Library {
                    library,
                    naming: vec![path],
                }
            }
            _ => Entry::Ambiguous,
        };
        out.push(&name, Api::J2534, entry, build_abi);
    }
}

/// The entries of the D-PDU API root file `root` (7.1.1), read as one worker build reads it.
pub fn dpdu_registrations(out: &mut Registrations, build_abi: Option<Abi>, root: &Path) {
    let parsed = match iso22900::read_root_file(root) {
        Ok(parsed) => parsed,
        Err(iso22900::ResolveError::Io { source, .. })
            if source.kind() == std::io::ErrorKind::NotFound =>
        {
            return;
        }
        Err(error) => {
            tracing::warn!(
                error = &error as &dyn std::error::Error,
                "the D-PDU API root file could not be read for the capabilities report"
            );
            out.unreadable(Api::Dpdu);
            return;
        }
    };
    // Every entry by name, the unusable ones as `None`.
    let mut by_name = BTreeMap::<String, Vec<Option<iso22900::Implementation>>>::new();
    for entry in parsed.invalid {
        if let Some(name) = entry.short_name {
            by_name.entry(name).or_default().push(None);
        }
    }
    for implementation in parsed.implementations {
        by_name
            .entry(implementation.short_name.clone())
            .or_default()
            .push(Some(implementation));
    }
    for (name, mut found) in by_name {
        let entry = match found.len() {
            1 => match found.remove(0) {
                Some(implementation) => {
                    let resolved = iso22900::Resolved {
                        implementation,
                        root_file: root.to_owned(),
                    };
                    Entry::Library {
                        naming: resolved.naming_files(),
                        library: resolved.implementation.library_file,
                    }
                }
                None => Entry::Invalid,
            },
            _ => Entry::Ambiguous,
        };
        out.push(&name, Api::Dpdu, entry, build_abi);
    }
}

/// The latest report, rebuilt on a blocking task when started, whenever `ends` changes (each job
/// end) and every [`REBUILD_PERIOD`]. `None` until the first build is done.
#[derive(Clone)]
pub struct Reporter {
    latest: watch::Receiver<Option<Arc<CapabilitiesReport>>>,
}

impl std::fmt::Debug for Reporter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reporter").finish_non_exhaustive()
    }
}

impl Reporter {
    /// Starts the rebuilding task with `make`, which builds one report (blocking). The task ends
    /// when every [`Reporter`] is dropped. Needs a running tokio runtime.
    pub fn spawn(
        make: Arc<dyn Fn() -> CapabilitiesReport + Send + Sync>,
        mut ends: watch::Receiver<u64>,
        period: Duration,
    ) -> Reporter {
        let (latest_tx, latest) = watch::channel(None);
        tokio::spawn(async move {
            loop {
                let make = Arc::clone(&make);
                match tokio::task::spawn_blocking(move || make()).await {
                    Ok(report) => {
                        let report = Arc::new(report);
                        latest_tx.send_if_modified(|latest| {
                            let changed = latest.as_deref() != Some(&*report);
                            if changed {
                                *latest = Some(report);
                            }
                            changed
                        });
                    }
                    Err(error) => tracing::warn!(
                        error = &error as &dyn std::error::Error,
                        "the capabilities report could not be built; it is tried again later"
                    ),
                }
                tokio::select! {
                    () = latest_tx.closed() => return,
                    changed = ends.changed() => {
                        if changed.is_err() {
                            // No job ends any more: the period alone rebuilds it.
                            ends = watch::channel(0).1;
                            tokio::select! {
                                () = latest_tx.closed() => return,
                                () = tokio::time::sleep(period) => {}
                            }
                        }
                    }
                    () = tokio::time::sleep(period) => {}
                }
            }
        });
        Reporter { latest }
    }

    /// A reporter that holds `report` and never changes it: a session whose workers a supply
    /// gives, and tests.
    pub fn fixed(report: Option<CapabilitiesReport>) -> Reporter {
        let (tx, latest) = watch::channel(report.map(Arc::new));
        // The value stays readable after the sender is gone.
        drop(tx);
        Reporter { latest }
    }

    /// A reporter whose report the test sets through the returned sender.
    #[cfg(test)]
    pub(crate) fn manual(
        report: Option<CapabilitiesReport>,
    ) -> (watch::Sender<Option<Arc<CapabilitiesReport>>>, Reporter) {
        let (tx, latest) = watch::channel(report.map(Arc::new));
        (tx, Reporter { latest })
    }

    /// The latest report, and a receiver that tells when it changes.
    pub fn subscribe(&self) -> watch::Receiver<Option<Arc<CapabilitiesReport>>> {
        self.latest.clone()
    }
}

#[cfg(test)]
mod tests;
