//! `ngr-agent`: the device-side agent (design 3.3). The job runner lives in the `agent` library.
//! The binary's commands: `ngr-agent run` runs the procedure of a variant's document on a VCI and
//! prints the final VM state as JSON, `ngr-agent identify` runs an identification plan's
//! functional presence requests, VIN reads and ECU reads and prints the report as JSON, and
//! `ngr-agent identity` creates the agent's key if needed and prints its public key as JSON, and
//! `ngr-agent register` registers the agent with the server and stores the registration record
//! (ADR-470), and `ngr-agent connect` keeps the agent's control channel session until it is
//! stopped (ADR-471; `crates/agent/docs/ngr-agent.md`).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use agent::artifact::{Artifact, SHA256_LEN, parse_sha256};
use agent::guards::JobGuards;
use agent::identification::{check_plan, load_plan, run_identification};
use agent::journal::JobKey;
use agent::launch::{Api, RelaunchingWorker};
use agent::policy::build_ceiling;
use agent::service::StopFuture;
use agent::vci_shell::{JobOutcome, VciRoute, VciShell, WorkerEnd, run_on_vci};
use agent::{
    CommLogSetup, CommLogStatus, Job, JobDocument, JobLimits, JobRun, VciFacts, VciMargins,
    check_job, run_key, run_program,
};
use diag_ir::plan::Sha256;
use sha2::Digest;
use tracing::Instrument;
use worker_host::service::OperatingMode;

const USAGE: &str = "\
usage: ngr-agent run --vci <name> --mode <device|user> --document <file> [options]
       ngr-agent identify --vci <name> --mode <device|user> --plan <file> [--document <file>]...
                          [options]
       ngr-agent identity --mode <device|user> [--service --output <file>]
       ngr-agent provision-key --mode device [--with-key <auto|host|tpm2|host+tpm2>]
       ngr-agent register --mode <device|user> [--server <origin>] --server-key <hex>
                          [--code-file <file>] [--replace] [--service --output <file>]
       ngr-agent connect --mode <device|user> [--service]

run: runs the procedure of a variant's document on a J2534 v04.04 or D-PDU API VCI and prints the
final VM state as JSON on stdout. The job takes its link from the protocol the variant
declares.

identify: runs an identification plan's functional presence requests on the VCI, then reads the
VIN its VIN rules name, then reads the ECU definitions the plan names that a remaining candidate
lists, evaluates the fields its matching rules read, and prints the report, with the remaining
candidates, why the others were dropped and the component values the rules gave, as JSON on stdout. The plan names the documents it reads by hash; give each as --document (a
document the plan does not name is ignored with a warning). It sends only the presence request
and read-only requests, and takes the VCI lock, then the lock of the vehicle whose VIN it
established.

identity: loads the agent's key from its key store, creating it once when the store has none
(on Linux in the user mode the store is the user's Secret Service, which must be running with
its default collection unlocked; the agent never unlocks it), and prints public_key_pem, fingerprint and created as JSON on stdout. It takes no option
but --mode, and --service with --output (below). Exit status: 0 the key is there; 1 the --output file of --service cannot be created or written, the installation file is absent, refused, not
valid, not readable by the agent's account or for the other mode, this build or mode has no key store, the store cannot create the
key, or the debug variables are wrong; 2 a usage error; 3 the installation file cannot be read
(other than for lack of access), the store, its lock or the state directory is unavailable
(nothing changed, try again); 4 the stored key cannot be used (nothing changed; register again
after an explicit reset).

provision-key: Linux device mode only, as root. Creates the device agent key once: generates it in
memory, seals it with `systemd-creds encrypt` (--with-key says to what: auto, the default, host,
tpm2 or host+tpm2; no PCR binding), checks that `systemd-creds decrypt` gives it back, and links
the result into /etc/credstore.encrypted/nekoguruma-agent-key.device.v1, which the unit's
LoadCredentialEncrypted= provides to the agent. It never replaces a key. It prints public_key_pem,
fingerprint and created as JSON on stdout; a running unit must be restarted to see the key. It
logs to stderr only. Exit status: 0 created; 1 it cannot (not root in a release build, --mode
user, no installation file or not for the device mode, not Linux, a refused directory, no
systemd-creds on PATH (it needs systemd 250 or later), the tool refused); 2 a usage error; 3 an
I/O or tool failure, a timeout, an installation file that cannot be read (other than for lack
of access) or a key that did not verify (the message says whether the credential is in place);
5 the credential already exists.

Every command first reads the installation file (agent.toml, beside the configuration file in
the system directory; crates/agent/docs/ngr-agent.md): the device's mode, the server's origin
and the distribution root key come from it, and --mode must equal its mode. run and identify use
the mode; with a lock_dir, run, identify and connect take their VCI locks in it, and
exit 1 before any lock when it is not an existing directory (the installer creates it; the agent
does not), and without one they use 'locks' in the state directory of --mode. A command reads it
after the log starts and before the key, a lock, a worker or a connection; when it is absent,
refused, not valid or for the other mode, run and identify exit 1, and when it cannot be read for
another reason, 3.

register: registers the agent with the server the installation file names and stores the
registration record in the agent's state directory. --server (http://127.0.0.1[:port]) is
optional and must name that same server. The registration code is read from
standard input (a pipe or a redirect; a terminal is refused) or from --code-file, never from an
argument. --server-key is the server key ID that `ngr-server registration-code` printed: 64
hexadecimal digits. A key the agent has to create first stops the command (exit 1) with the
fingerprint to issue a code for. --replace lets a registration replace an existing record.
It prints agent_id, owner_id, preset, allow_remote, server_origin, instruction_key_id,
agent_key_fingerprint and replaced as one JSON line on stdout. Exit status: 0 registered and
stored; 1 it cannot register as asked (the installation file is absent, refused, not valid,
not readable by the agent's account or for the other mode, --server is not the installed server, no key store, an unusable code, a key
just created, a refusal by the server, an answer that is not a registration answer); 2 a usage
error; 3 the installation file cannot be read (other than for lack of access), the server, the
state directory or a lock is unavailable, or the outcome is unknown (the local record
is unchanged; if the same code is then refused, issue a new one); 4 the stored key cannot be
used; 5 a record exists and --replace was not given; 6 the answer is not authentic (its key is
not the --server-key one, or its signature does not verify).

connect: keeps the agent's control channel session to the server its registration record names
(which must be the installation file's server), and uploads what the agent's upload ledger holds
over a channel of its own, until SIGINT or SIGTERM (Ctrl-C, Ctrl-Break, the console closing or
the end of the user's session on Windows) stops it. It takes no option but --mode and --service, and prints nothing on stdout. --service, Windows device mode only, runs the
command as the service the Windows service control manager started: its stop and pre-shutdown
requests stop it as a signal does, and the status it ends with is the service's, as below.
Exit status: 0 stopped by a signal; 1 the agent is not
registered, or must register again (the key was just created, is not the registered one, or the
record is not valid, or names another server than the installation file), the installation file
is absent, refused, not valid, not readable by the agent's account or for the other mode, its
lock_dir is not an existing directory, there is no key store, the stop handlers (or the
Windows session-end window) cannot be made, or the session ended without a stop; 2 a usage error; 3 the installation
file cannot be read (other than for lack of access), another session or a registration is
running, a lock, the state or identity directory is unusable, the upload ledger is open in another process, or the record cannot be read; 4 the
stored key cannot be used. A key store that is unavailable, or a creation lock held too long, is retried until the
signal. Under --service, the manager sees the service stopped with no error for every status but
3, and with the service-specific code 3 for a 3 that no stop request of the manager preceded
(the installer's recovery actions restart the service on it); a status other than 0 is also
written to the Application event log, with the status as the event ID and no text from the
error, and to the operational log. A usage error and --service in mode user or off Windows are
exit 2; --service on a process that the manager did not start is exit 2 for a usage error and
otherwise 1.

identity --service and register --service, Windows device mode only, run the command once as
the service the Windows service control manager started, under the service's own account: the
installer points the service's command line at them (crates/agent/docs/ngr-agent.md). The line
the command prints on stdout in a console goes to the --output file instead, which the command
creates after reading the installation file and before the key, only when nothing is at the path
(exit 1 otherwise, as when it cannot be created or written), and removes again when the command
fails; only a run that ends with 0 vouches for the file, and a killed run can leave it empty. A
register that stored its registration but could not write the file ends with 0 and no file.
register --service reads the code from --code-file, which it then needs. Both paths must be
absolute, since a service starts in the system directory. The run accepts no stop request. The
manager sees the service stopped with no error for status 0 and with the status as its
service-specific code otherwise, which is also written to the Application event log and, except
for a usage error, with its reason to the operational log. --output without --service, and
--service in mode user or off Windows, are exit 2; --service on a process that the manager did
not start is exit 2 for a usage error and otherwise 1.

options:
  --vci <name>         library name the worker service resolves: a J2534 library, or the
                       SHORT_NAME of a D-PDU API implementation
  --api <j2534|dpdu>   the API the VCI's library implements (default j2534)
  --mode <device|user> the device's operating mode, passed to the worker: device mode
                       refuses a library that fails the pre-load checks, user mode
                       reports the findings and loads it
  --document <file>    run: a variant's document (.dir): runs its procedure, which decodes
                       response fields through the variant's declarations (required)
                       identify: a document the plan names; may be repeated
  --plan <file>        identify only: the identification plan (required)
  --artifact <file>    run only: the flash artifact the procedure reads its blocks from, read once
                       before any worker starts; needs --artifact-sha256
  --artifact-sha256 <hex>
                       the SHA-256 the job names for the artifact, 64 hexadecimal digits;
                       the job is refused when the file hashes to something else
  --workers <dir>      worker binaries, laid out as <dir>/<ABI name>/<binary>
                       (default: the 'workers' directory next to ngr-agent)
  --locks <dir>        debug build only: the lock directory for the VCI lock and the
                       reprogramming slot, instead of the installation file's lock_dir (a
                       release build refuses the option)
  --comm-log <dir>     writes the run's communication log (design 8.11) to this directory,
                       created if missing, and prints the log's path on stderr; without it
                       the run writes none, unless its procedure logs messages (diag.log):
                       then it writes one to the 'commlog' directory next to ngr-agent";

#[derive(Debug, PartialEq, Eq)]
struct RunArgs {
    api: Api,
    vci: String,
    mode: OperatingMode,
    /// The variant's document, whose procedure is the program (design 8.2.6). The job takes
    /// the link its variant declares (ADR-324).
    document: PathBuf,
    /// The flash artifact file and the SHA-256 the job names for it: both or neither
    /// (design 8.2.5, ADR-336 item 1).
    artifact: Option<(PathBuf, [u8; SHA256_LEN])>,
    workers: Option<PathBuf>,
    locks: Option<PathBuf>,
    /// The directory of the run's communication log (design 8.11, ADR-347); none without it.
    comm_log: Option<PathBuf>,
}

/// What `ngr-agent identify` takes.
#[derive(Debug, PartialEq, Eq)]
struct IdentifyArgs {
    api: Api,
    vci: String,
    mode: OperatingMode,
    /// The identification plan (design 8.8.2, ADR-395).
    plan: PathBuf,
    /// The documents the plan names, each by its hash; any number.
    documents: Vec<PathBuf>,
    workers: Option<PathBuf>,
    locks: Option<PathBuf>,
    comm_log: Option<PathBuf>,
}

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Run(RunArgs),
    Identify(IdentifyArgs),
    /// `ngr-agent identity --mode <mode> [--service --output <file>]`.
    Identity(IdentityArgs),
    /// `ngr-agent register ...` (ADR-470).
    Register(RegisterArgs),
    /// `ngr-agent provision-key --mode <mode> [--with-key <k>]` (ADR-498).
    ProvisionKey(ProvisionArgs),
    /// `ngr-agent connect --mode <mode> [--service]` (ADR-471).
    Connect(ConnectArgs),
    /// `ngr-agent debug fetch ...`: a debug build only (ADR-497).
    #[cfg(debug_assertions)]
    DebugFetch(agent::fetch::command::Args),
    /// `ngr-agent debug enqueue ...`: a debug build only (ADR-493 item 10).
    #[cfg(debug_assertions)]
    DebugEnqueue(agent::upload_ledger::command::Args),
}

/// What `ngr-agent identity` takes.
#[derive(Debug, PartialEq, Eq)]
struct IdentityArgs {
    mode: OperatingMode,
    /// `--output`, given exactly with `--service`: the command runs as the Windows service the
    /// service control manager started and writes its line to this file (design 6.7).
    service_output: Option<PathBuf>,
}

/// What `ngr-agent connect` takes.
#[derive(Debug, PartialEq, Eq)]
struct ConnectArgs {
    mode: OperatingMode,
    /// `--service`: the command runs as the Windows service the service control manager started
    /// (design 6.5). Only Windows and the device mode take it.
    service: bool,
}

/// What `ngr-agent register` takes, checked before any file or socket is touched.
#[derive(Debug, PartialEq, Eq)]
struct RegisterArgs {
    mode: OperatingMode,
    /// `--server`: when given it must be the installation file's server, which the request
    /// takes.
    server: Option<agent::registration::origin::ServerOrigin>,
    /// `--server-key`, as bytes.
    server_key: [u8; 32],
    replace: bool,
    /// The file that holds the code; the code is read from standard input without it.
    code_file: Option<PathBuf>,
    /// `--output`, given exactly with `--service` (which needs `code_file`): as
    /// [`IdentityArgs::service_output`].
    service_output: Option<PathBuf>,
}

/// What `ngr-agent provision-key` takes.
#[derive(Debug, PartialEq, Eq)]
struct ProvisionArgs {
    mode: OperatingMode,
    with_key: agent::identity::WithKey,
}

impl Command {
    fn mode(&self) -> OperatingMode {
        match self {
            Command::Run(args) => args.mode,
            Command::Identify(args) => args.mode,
            Command::Identity(args) => args.mode,
            Command::Register(args) => args.mode,
            Command::Connect(args) => args.mode,
            Command::ProvisionKey(args) => args.mode,
            #[cfg(debug_assertions)]
            Command::DebugFetch(args) => args.mode,
            #[cfg(debug_assertions)]
            Command::DebugEnqueue(args) => args.mode,
        }
    }

    /// The command this line runs as the Windows service, if it asks for the service.
    fn service(&self) -> Option<agent::service::ServiceCommand> {
        use agent::service::ServiceCommand;
        match self {
            Command::Connect(args) if args.service => Some(ServiceCommand::Connect),
            Command::Identity(args) if args.service_output.is_some() => {
                Some(ServiceCommand::Identity)
            }
            Command::Register(args) if args.service_output.is_some() => {
                Some(ServiceCommand::Register)
            }
            _ => None,
        }
    }
}

fn main() -> ExitCode {
    // Under the service control manager nothing that can fail runs before the dispatcher has the
    // process (design 6.5).
    #[cfg(windows)]
    if let Some(command) = agent::service::asks_for_service(std::env::args_os().skip(1)) {
        return ExitCode::from(serve(command));
    }
    ExitCode::from(run_command(std::env::args_os().skip(1), None))
}

/// `ngr-agent connect --service`, `identity --service` or `register --service` (`command`) as
/// the service control manager's: the command runs in the service's thread (`agent::service`).
/// The status is the command's, or the one of a process the manager did not start or could not
/// dispatch.
#[cfg(windows)]
fn serve(command: agent::service::ServiceCommand) -> u8 {
    use agent::service::{DispatchError, dispatch};
    let name = command.name();
    let ended = dispatch(command, |stop| {
        run_command(std::env::args_os().skip(1), Some(stop))
    });
    match ended {
        Ok(status) => status,
        Err(DispatchError::OutsideManager) => {
            // A line that is not valid is a usage error as anywhere else; a valid one asks for
            // the manager, which did not start this process.
            if let Err(message) = parse_args(std::env::args_os().skip(1)) {
                eprintln!("ngr-agent: {message}\n\n{USAGE}");
                return 2;
            }
            eprintln!("ngr-agent: {name}: --service needs the Windows service control manager");
            1
        }
        Err(error @ DispatchError::Failed(_)) => {
            use std::error::Error;
            let cause = error
                .source()
                .map(|cause| format!(": {cause}"))
                .unwrap_or_default();
            eprintln!("ngr-agent: {name}: {error}{cause}");
            1
        }
    }
}

/// Runs the command `args` (without the program name) and returns its exit status. `stop` is the
/// service's stop under the service control manager; `connect` waits for a signal when there is
/// none, and a one-shot service run never waits for it.
fn run_command(args: impl IntoIterator<Item = OsString>, stop: Option<StopFuture>) -> u8 {
    let command = match parse_args(args) {
        Ok(args) => args,
        Err(message) => {
            eprintln!("ngr-agent: {message}\n\n{USAGE}");
            return 2;
        }
    };
    let service = command.service().is_some();
    // provision-key runs before the operational log starts: it logs to stderr only (ADR-498).
    if let Command::ProvisionKey(args) = command {
        return provision_key(&args);
    }
    // The operational log (design 12.2), kept for the process's lifetime: stderr and the
    // rotated file, with the settings of the configuration file checked for the device's mode
    // (`crates/agent/docs/ngr-agent.md`).
    let _logging = agent::logging::install(command.mode());
    // The code source of `register` is checked before the installation file is read: a
    // terminal on standard input is a usage error (exit 2), which comes before every other check.
    let code_source = match &command {
        Command::Register(args) => match code_source(args) {
            Ok(source) => Some(source),
            Err(code) => return code,
        },
        _ => None,
    };
    // The installation file (design 6.7, ADR-494): read once, after the log starts and before
    // the key, a lock or a connection, by every command (`run` and `identify` use its mode; they and `connect` its `lock_dir`).
    let installation = match &command {
        Command::Identity(args) => Some(installed("identity", args.mode, service)),
        Command::Register(args) => Some(installed("register", args.mode, service)),
        Command::Connect(args) => Some(installed("connect", args.mode, service)),
        Command::Run(args) => Some(installed("run", args.mode, false)),
        Command::Identify(args) => Some(installed("identify", args.mode, false)),
        #[cfg(debug_assertions)]
        Command::DebugFetch(args) => Some(installed("debug fetch", args.mode, false)),
        #[cfg(debug_assertions)]
        Command::DebugEnqueue(args) => Some(installed("debug enqueue", args.mode, false)),
        Command::ProvisionKey(_) => unreachable!("handled before the log starts"),
    };
    let installation = match installation.transpose() {
        Ok(installation) => installation,
        Err(code) => return code,
    };
    // A one-shot service run creates its result file before the key, a lock or a connection.
    let output = match &command {
        Command::Identity(IdentityArgs {
            service_output: Some(path),
            ..
        }) => Some(("identity", path)),
        Command::Register(RegisterArgs {
            service_output: Some(path),
            ..
        }) => Some(("register", path)),
        _ => None,
    };
    let output = match output {
        Some((name, path)) => match agent::service::output::OutputFile::create(path) {
            Ok(output) => Some(output),
            Err(error) => {
                return failed(
                    service,
                    1,
                    &format!("ngr-agent: {name}: cannot create the --output file: {error}"),
                );
            }
        },
        None => None,
    };
    // The identity command needs no runtime and no worker.
    if let Command::Identity(args) = command {
        return identity(args.mode, output, service);
    }
    // The ledger's calls block, so the debug enqueue needs no runtime either.
    #[cfg(debug_assertions)]
    if let Command::DebugEnqueue(args) = command {
        let Some(installation) = installation else {
            unreachable!("read before the command runs")
        };
        return debug_enqueue(args, installation.server());
    }
    if let Command::Register(args) = command {
        let (Some(source), Some(installation)) = (code_source, installation) else {
            unreachable!("read before the command runs")
        };
        return register(&args, &source, &installation, output, service);
    }
    // The job's VM runs on a blocking thread that blocks on the runtime for every primitive,
    // so the runtime must be multi-threaded (ADR-235).
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            return failed(
                service,
                1,
                &format!("ngr-agent: cannot start the runtime: {error}"),
            );
        }
    };
    let outcome = match command {
        Command::Run(args) => {
            let Some(installation) = &installation else {
                unreachable!("read before the command runs")
            };
            runtime.block_on(run(
                args,
                installation.lock_dir(),
                installation.lock_owners(),
            ))
        }
        Command::Identify(args) => {
            let Some(installation) = &installation else {
                unreachable!("read before the command runs")
            };
            runtime.block_on(identify(
                args,
                installation.lock_dir(),
                installation.lock_owners(),
            ))
        }
        Command::Connect(args) => {
            let Some(installation) = installation else {
                unreachable!("read before the command runs")
            };
            let code = runtime.block_on(connect(
                args.mode,
                installation.server(),
                installation.lock_dir(),
                installation.lock_owners(),
                installation.local_port(),
                stop,
            ));
            // A key load that a stop interrupted is a blocking task, which dropping the runtime
            // would wait for; give it a moment and let the process end.
            runtime.shutdown_timeout(agent::connect::RUNTIME_SHUTDOWN_BOUND);
            return code;
        }
        #[cfg(debug_assertions)]
        Command::DebugFetch(args) => {
            let Some(installation) = installation else {
                unreachable!("read before the command runs")
            };
            let code = runtime.block_on(debug_fetch(args, installation.server()));
            runtime.shutdown_timeout(std::time::Duration::from_secs(2));
            return code;
        }
        #[cfg(debug_assertions)]
        Command::DebugEnqueue(_) => unreachable!("handled before the runtime starts"),
        Command::Identity(_) | Command::Register(_) | Command::ProvisionKey(_) => {
            unreachable!("handled before the runtime starts")
        }
    };
    match outcome {
        Ok(state) => {
            println!("{state}");
            0
        }
        Err(message) => {
            eprintln!("ngr-agent: {message}");
            1
        }
    }
}

/// Prints `message` as `ngr-agent` does for a failed command and gives `status` back. Under the
/// service (`service`) the reason also goes to the operational log at `error`, since a service has
/// no standard error to read; the text may name a path, so it goes in the `external` field
/// (ADR-348 item 6).
fn failed(service: bool, status: u8, message: &str) -> u8 {
    use std::io::Write;
    // A closed standard error keeps the documented exit status.
    let _ = writeln!(std::io::stderr(), "{message}");
    if service {
        tracing::error!(
            status,
            external = tracing::field::display(vci_service_config::External(message)),
            "ngr-agent ended under the service control manager"
        );
    }
    status
}

/// Reads the installation file for `command` and checks that `mode`, the command line's, is the
/// installed one. The message is fixed wording; the exit status is 1, or 3 for a read error that
/// a retry may clear ([`agent::installation::InstallationError::exit_code`]). `service` is
/// [`failed`]'s.
fn installed(
    command: &str,
    mode: OperatingMode,
    service: bool,
) -> Result<agent::installation::Installation, u8> {
    let installation = agent::installation::read_installed().map_err(|error| {
        failed(
            service,
            error.exit_code(),
            &format!("ngr-agent: {command}: {error}"),
        )
    })?;
    if installation.mode() != mode {
        return Err(failed(
            service,
            1,
            &format!(
                "ngr-agent: {command}: --mode {mode} is not the installed mode ({})",
                installation.mode()
            ),
        ));
    }
    Ok(installation)
}

/// `ngr-agent identity`: prints the key as one JSON line, or writes it to `output` under the
/// service. The exit status says why there is none (the usage text lists them): 3 asks for a
/// retry, 4 for registering again. `service` is [`failed`]'s.
fn identity(
    mode: OperatingMode,
    output: Option<agent::service::output::OutputFile>,
    service: bool,
) -> u8 {
    use agent::identity::{IdentityError, agent_key};
    match agent_key(mode) {
        Ok(key) => {
            let public_key = key.public_key();
            let line = serde_json::json!({
                "public_key_pem": public_key.to_spki_pem(),
                "fingerprint": public_key.fingerprint_hex(),
                "created": key.created(),
            })
            .to_string();
            match output {
                // The key stays: running the command again reads the same one.
                Some(output) => match output.finish(&line) {
                    Ok(()) => 0,
                    Err(error) => failed(
                        service,
                        1,
                        &format!("ngr-agent: identity: cannot write the --output file: {error}"),
                    ),
                },
                None => {
                    println!("{line}");
                    0
                }
            }
        }
        Err(error) => {
            let status = match error {
                IdentityError::Unavailable(_)
                | IdentityError::CreationLockBusy
                | IdentityError::LocalFault(_) => 3,
                IdentityError::KeyUnusable(..) => 4,
                IdentityError::NoStore(_)
                | IdentityError::NotProvisioned
                | IdentityError::Random(_) => 1,
            };
            failed(service, status, &format!("ngr-agent: identity: {error}"))
        }
    }
}

/// `ngr-agent provision-key` off Linux: there is no device key store to provision.
#[cfg(not(target_os = "linux"))]
fn provision_key(args: &ProvisionArgs) -> u8 {
    let ProvisionArgs { mode, with_key } = args;
    let _ = (mode, with_key);
    eprintln!("ngr-agent: provision-key: only Linux has a device key store to provision");
    1
}

/// `ngr-agent provision-key` (ADR-498): the checks that come before any directory or tool, then
/// [`agent::identity::provision`]. Prints the public key as one JSON line; the exit status is the
/// error's ([`agent::identity::provision::ProvisionError::exit_code`]).
#[cfg(target_os = "linux")]
fn provision_key(args: &ProvisionArgs) -> u8 {
    use agent::identity::provision::{provision, require_root};
    let fail = |text: &dyn std::fmt::Display, code: u8| {
        eprintln!("ngr-agent: provision-key: {text}");
        code
    };
    if let Err(error) = require_root() {
        return fail(&error, error.exit_code());
    }
    if args.mode != OperatingMode::Device {
        return fail(
            &"the user mode has no key to provision; use --mode device",
            1,
        );
    }
    // The installation must be the device mode's (design 6.7): a missing or other file stops here.
    if let Err(code) = installed("provision-key", args.mode, false) {
        return code;
    }
    match provision(args.with_key) {
        Ok(public_key) => {
            println!(
                "{}",
                serde_json::json!({
                    "public_key_pem": public_key.to_spki_pem(),
                    "fingerprint": public_key.fingerprint_hex(),
                    "created": true,
                })
            );
            eprintln!(
                "ngr-agent: provision-key: created; a running ngr-agent unit must be restarted to use the key"
            );
            0
        }
        Err(error) => fail(&error, error.exit_code()),
    }
}

/// Where `register` reads the code from: the file, or standard input when that is not a
/// terminal (exit 2).
fn code_source(args: &RegisterArgs) -> Result<agent::registration::code_input::CodeSource, u8> {
    use std::io::{IsTerminal, Write};
    match &args.code_file {
        Some(path) => Ok(agent::registration::code_input::CodeSource::File(
            path.clone(),
        )),
        None => {
            // A terminal would show the code as it is typed and keep it in the shell's history
            // of the session; the code comes from a pipe, a redirect or a file.
            if std::io::stdin().is_terminal() {
                let _ = writeln!(
                    std::io::stderr(),
                    "ngr-agent: register: standard input is a terminal; pipe or redirect the \
                     code to it, or use --code-file\n\n{USAGE}"
                );
                return Err(2);
            }
            Ok(agent::registration::code_input::CodeSource::Stdin)
        }
    }
}

/// `ngr-agent register`: prints the registration as one JSON line, or writes it to `output`
/// under the service. The server is the installation file's; `--server`, when given, must name
/// it. Nothing it prints or logs holds the code, an argument or text from the server
/// (`agent::registration`). `service` is [`failed`]'s.
fn register(
    args: &RegisterArgs,
    source: &agent::registration::code_input::CodeSource,
    installation: &agent::installation::Installation,
    output: Option<agent::service::output::OutputFile>,
    service: bool,
) -> u8 {
    use std::io::Write;
    if args
        .server
        .as_ref()
        .is_some_and(|server| server != installation.server())
    {
        return failed(
            service,
            1,
            "ngr-agent: register: --server is not the server the installation file names",
        );
    }
    let request = agent::registration::Request {
        mode: args.mode,
        server: installation.server().clone(),
        server_key: args.server_key,
        replace: args.replace,
        local_port: installation.local_port(),
    };
    match agent::registration::register(&request, source) {
        Ok(done) => {
            tracing::info!(agent_id = %done.record.agent_id, "agent registered");
            if done.durability == agent::registration::record::Durability::DirectoryNotSynced {
                let _ = writeln!(
                    std::io::stderr(),
                    "ngr-agent: register: warning: the registration is stored, but syncing its \
                     directory failed"
                );
                if service {
                    tracing::warn!("the registration is stored, but syncing its directory failed");
                }
            }
            // Neither a closed standard output nor a result file that cannot be written undoes
            // a registration that is stored: the status stays 0, and the file is not there.
            match output {
                Some(output) => {
                    if let Err(error) = output.finish(&done.output().to_string()) {
                        let _ = writeln!(
                            std::io::stderr(),
                            "ngr-agent: register: registered and stored, but the --output file \
                             cannot be written: {error}"
                        );
                        tracing::error!(
                            %error,
                            "the registration is stored, but the --output file cannot be written"
                        );
                    }
                }
                None => {
                    let _ = writeln!(std::io::stdout(), "{}", done.output());
                }
            }
            0
        }
        Err(error) => failed(
            service,
            error.exit_code(),
            &format!("ngr-agent: register: {error}"),
        ),
    }
}

/// `ngr-agent connect`: runs the control channel session until a stop signal, or until `stop`,
/// the service's (ADR-471), to the registration record's server, which must be the installation
/// file's `server`. Nothing the server sent and no token is printed or logged; the status lines
/// are the errors below.
async fn connect(
    mode: OperatingMode,
    server: &agent::registration::origin::ServerOrigin,
    lock_dir: Option<&Path>,
    lock_owners: &[ngr_library_resolver::TrustedOwner],
    local_port: u16,
    stop: Option<StopFuture>,
) -> u8 {
    use std::io::Write;
    let service = stop.is_some();
    let stop: StopFuture = match stop {
        Some(stop) => stop,
        // The handlers come first, so a signal while the session starts is a stop, not a kill.
        None => match agent::connect::stop_signal() {
            Ok(stop) => Box::pin(stop),
            Err(error) => {
                let _ = writeln!(
                    std::io::stderr(),
                    "ngr-agent: connect: cannot listen for the stop signal: {error}"
                );
                return 1;
            }
        },
    };
    match agent::connect::run(mode, server, lock_dir, lock_owners, local_port, stop).await {
        Ok(()) => 0,
        Err(error) => failed(
            service,
            error.exit_code(),
            &format!("ngr-agent: connect: {error}"),
        ),
    }
}

/// `ngr-agent debug fetch`: one fetch, printing the cached file's path and length as one JSON line.
#[cfg(debug_assertions)]
async fn debug_fetch(
    args: agent::fetch::command::Args,
    server: &agent::registration::origin::ServerOrigin,
) -> u8 {
    use std::io::Write;
    match agent::fetch::command::run(args, server).await {
        Ok(fetched) => {
            let line = serde_json::json!({
                "path": fetched.path.to_string_lossy(),
                "length": fetched.length,
            });
            let _ = writeln!(std::io::stdout(), "{line}");
            0
        }
        Err(error) => {
            let _ = writeln!(
                std::io::stderr(),
                "ngr-agent: debug fetch: {}",
                error.message
            );
            error.exit
        }
    }
}

/// `ngr-agent debug enqueue`: one entry into the upload ledger, printing its number as one JSON
/// line.
#[cfg(debug_assertions)]
fn debug_enqueue(
    args: agent::upload_ledger::command::Args,
    server: &agent::registration::origin::ServerOrigin,
) -> u8 {
    use std::io::Write;
    match agent::upload_ledger::command::run(args, server) {
        Ok(seq) => {
            let _ = writeln!(std::io::stdout(), "{}", serde_json::json!({ "seq": seq }));
            0
        }
        Err(error) => {
            let _ = writeln!(
                std::io::stderr(),
                "ngr-agent: debug enqueue: {}",
                error.message
            );
            error.exit
        }
    }
}

/// The options of `ngr-agent debug enqueue`: `--mode`, `--job`, `--generation`, `--kind`
/// (`result` or `commLog`) and `--file`, each once.
#[cfg(debug_assertions)]
fn parse_debug_enqueue(mut args: impl Iterator<Item = OsString>) -> Result<Command, String> {
    use agent::upload_ledger::Kind;
    let (mut mode, mut job, mut generation, mut kind, mut file) = (None, None, None, None, None);
    while let Some(flag) = args.next() {
        let name = flag.to_str().unwrap_or("");
        if !["--mode", "--job", "--generation", "--kind", "--file"].contains(&name) {
            return Err(format!("unknown option {flag:?}"));
        }
        let value = args.next().ok_or("an option needs a value")?;
        // `--file` is a path and may be any bytes the platform allows; the others are text.
        let text = value.to_str();
        let text = || text.ok_or_else(|| format!("{name} is not valid UTF-8"));
        let once = |taken: bool| {
            if taken {
                Err(format!("give {name} once"))
            } else {
                Ok(())
            }
        };
        match name {
            "--mode" => {
                once(mode.is_some())?;
                mode = Some(
                    text()?
                        .parse::<OperatingMode>()
                        .map_err(|error| format!("--mode: {error}"))?,
                );
            }
            "--job" => {
                once(job.is_some())?;
                job = Some(text()?.to_owned());
            }
            "--generation" => {
                once(generation.is_some())?;
                generation = Some(
                    text()?
                        .parse::<u64>()
                        .map_err(|error| format!("--generation is a number: {error}"))?,
                );
            }
            "--kind" => {
                once(kind.is_some())?;
                kind = Some(match text()? {
                    "result" => Kind::Result,
                    "commLog" => Kind::CommLog,
                    _ => return Err("--kind is result or commLog".to_owned()),
                });
            }
            "--file" => {
                once(file.is_some())?;
                file = Some(PathBuf::from(&value));
            }
            _ => return Err(format!("unknown option {flag:?}")),
        }
    }
    Ok(Command::DebugEnqueue(agent::upload_ledger::command::Args {
        mode: mode.ok_or("--mode is required")?,
        job_id: job.ok_or("--job is required")?,
        generation: generation.ok_or("--generation is required")?,
        kind: kind.ok_or("--kind is required")?,
        file: file.ok_or("--file is required")?,
    }))
}

/// The options of `ngr-agent debug fetch`: `--mode`, `--instruction`, `--kind`, `--sha256`, each
/// once, and `--attempts` (default 4).
#[cfg(debug_assertions)]
fn parse_debug(mut args: impl Iterator<Item = OsString>) -> Result<Command, String> {
    use agent::fetch::Kind;
    match args.next() {
        Some(word) if word == "fetch" => {}
        Some(word) if word == "enqueue" => return parse_debug_enqueue(args),
        _ => return Err("debug takes the command fetch or enqueue".to_owned()),
    }
    let (mut mode, mut instruction, mut kind, mut sha256, mut attempts) =
        (None, None, None, None, None);
    while let Some(flag) = args.next() {
        let value = args.next().ok_or("an option needs a value")?;
        let text = value
            .to_str()
            .ok_or_else(|| "an option value is not valid UTF-8".to_owned())?;
        let name = flag.to_str().unwrap_or("");
        let once = |taken: bool| {
            if taken {
                Err(format!("give {name} once"))
            } else {
                Ok(())
            }
        };
        match name {
            "--mode" => {
                once(mode.is_some())?;
                mode = Some(
                    text.parse::<OperatingMode>()
                        .map_err(|error| format!("--mode: {error}"))?,
                );
            }
            "--instruction" => {
                once(instruction.is_some())?;
                instruction = Some(PathBuf::from(&value));
            }
            "--kind" => {
                once(kind.is_some())?;
                kind = Some(match text {
                    "document" => Kind::Document,
                    "artifact" => Kind::Artifact,
                    _ => return Err("--kind is document or artifact".to_owned()),
                });
            }
            "--sha256" => {
                once(sha256.is_some())?;
                sha256 = Some(parse_sha256(text).map_err(|error| format!("--sha256: {error}"))?);
            }
            "--attempts" => {
                once(attempts.is_some())?;
                attempts = Some(
                    text.parse::<u32>()
                        .ok()
                        .filter(|n| *n >= 1)
                        .ok_or("--attempts is a number from 1")?,
                );
            }
            _ => return Err(format!("unknown option {flag:?}")),
        }
    }
    Ok(Command::DebugFetch(agent::fetch::command::Args {
        mode: mode.ok_or("--mode is required")?,
        instruction: instruction.ok_or("--instruction is required")?,
        kind: kind.ok_or("--kind is required")?,
        sha256: sha256.ok_or("--sha256 is required")?,
        attempts: attempts.unwrap_or(4),
    }))
}

fn parse_args(args: impl IntoIterator<Item = OsString>) -> Result<Command, String> {
    let mut args = args.into_iter();
    let identify = match args.next() {
        Some(command) if command == "run" => false,
        Some(command) if command == "identify" => true,
        Some(command) if command == "identity" => return parse_identity(args),
        Some(command) if command == "register" => return parse_register(args),
        Some(command) if command == "provision-key" => return parse_provision_key(args),
        #[cfg(debug_assertions)]
        Some(command) if command == "debug" => return parse_debug(args),
        Some(command) if command == "connect" => return parse_connect(args),
        Some(command) => return Err(format!("unknown command {command:?}")),
        None => return Err("missing command".to_owned()),
    };
    let mut api = Api::J2534;
    let mut vci = None;
    let mut mode = None;
    let mut documents: Vec<PathBuf> = Vec::new();
    let mut plan = None;
    let mut artifact = None;
    let mut artifact_sha256 = None;
    let mut workers = None;
    // Set only by `--locks`, which a release build refuses (ADR-532).
    #[cfg_attr(
        not(debug_assertions),
        expect(unused_mut, reason = "only the debug-only --locks assigns it")
    )]
    let mut locks = None;
    let mut comm_log = None;
    while let Some(flag) = args.next() {
        let flag = flag
            .into_string()
            .map_err(|flag| format!("unknown option {flag:?}"))?;
        let value = args.next().ok_or_else(|| format!("{flag} needs a value"))?;
        match flag.as_str() {
            "--vci" => {
                vci = Some(
                    value
                        .into_string()
                        .map_err(|value| format!("--vci {value:?} is not valid UTF-8"))?,
                )
            }
            "--mode" => {
                mode = Some(
                    value
                        .to_str()
                        .ok_or_else(|| format!("--mode {value:?} is not valid UTF-8"))?
                        .parse::<OperatingMode>()
                        .map_err(|error| format!("--mode: {error}"))?,
                )
            }
            "--api" => {
                api = value
                    .to_str()
                    .ok_or_else(|| format!("--api {value:?} is not valid UTF-8"))?
                    .parse()
                    .map_err(|error| format!("--api: {error}"))?
            }
            // An identification plan names any number of documents; a run takes one.
            "--document" if !identify && !documents.is_empty() => {
                return Err("give --document once".to_owned());
            }
            "--document" => documents.push(PathBuf::from(value)),
            "--plan" if identify && plan.is_some() => {
                return Err("give --plan once".to_owned());
            }
            "--plan" if identify => plan = Some(PathBuf::from(value)),
            "--artifact" | "--artifact-sha256" if identify => {
                return Err(format!("unknown option {flag:?}"));
            }
            "--artifact" if artifact.is_some() => {
                return Err("give --artifact once".to_owned());
            }
            "--artifact" => artifact = Some(PathBuf::from(value)),
            "--artifact-sha256" if artifact_sha256.is_some() => {
                return Err("give --artifact-sha256 once".to_owned());
            }
            "--artifact-sha256" => {
                artifact_sha256 = Some(
                    parse_sha256(value.to_str().ok_or_else(|| {
                        format!("--artifact-sha256 {value:?} is not valid UTF-8")
                    })?)
                    .map_err(|error| format!("--artifact-sha256: {error}"))?,
                )
            }
            "--workers" => workers = Some(PathBuf::from(value)),
            // The installation file's lock_dir is the device's; the option is for tests (ADR-532).
            #[cfg(not(debug_assertions))]
            "--locks" => return Err("--locks is only in a debug build".to_owned()),
            // A relative path would name a different lock set from each working directory.
            #[cfg(debug_assertions)]
            "--locks" if !Path::new(&value).is_absolute() => {
                return Err("--locks needs an absolute directory".to_owned());
            }
            #[cfg(debug_assertions)]
            "--locks" => locks = Some(PathBuf::from(value)),
            "--comm-log" if comm_log.is_some() => {
                return Err("give --comm-log once".to_owned());
            }
            "--comm-log" => comm_log = Some(PathBuf::from(value)),
            _ => return Err(format!("unknown option {flag:?}")),
        }
    }
    let vci = vci.ok_or("--vci is required")?;
    // The mode is fixed per device at installation (design 6.2); there is no default.
    let mode = mode.ok_or("--mode is required")?;
    if identify {
        return Ok(Command::Identify(IdentifyArgs {
            api,
            vci,
            mode,
            plan: plan.ok_or("--plan is required")?,
            documents,
            workers,
            locks,
            comm_log,
        }));
    }
    let artifact = match (artifact, artifact_sha256) {
        (Some(path), Some(sha256)) => Some((path, sha256)),
        (None, None) => None,
        _ => return Err("--artifact and --artifact-sha256 must be given together".to_owned()),
    };
    Ok(Command::Run(RunArgs {
        api,
        vci,
        mode,
        document: documents.pop().ok_or("--document is required")?,
        artifact,
        workers,
        locks,
        comm_log,
    }))
}

/// The options of `ngr-agent identity`: `--mode`, and `--service` with `--output <file>`.
fn parse_identity(args: impl Iterator<Item = OsString>) -> Result<Command, String> {
    let (service, rest) = take_service(args)?;
    let mut mode_args = Vec::new();
    let mut output = None;
    let mut rest = rest.into_iter();
    while let Some(flag) = rest.next() {
        if flag == "--output" {
            let value = rest.next().ok_or("--output needs a value")?;
            if output.is_some() {
                return Err("give --output once".to_owned());
            }
            output = Some(PathBuf::from(value));
        } else {
            mode_args.push(flag);
            mode_args.extend(rest.next());
        }
    }
    let mode = parse_mode_only(mode_args.into_iter())?;
    let service_output = service_output(service, mode, output)?;
    Ok(Command::Identity(IdentityArgs {
        mode,
        service_output,
    }))
}

/// The options of `ngr-agent provision-key`: `--mode`, required, and `--with-key`, each once.
fn parse_provision_key(mut args: impl Iterator<Item = OsString>) -> Result<Command, String> {
    let mut mode = None;
    let mut with_key = None;
    while let Some(flag) = args.next() {
        let value = args.next().ok_or("an option needs a value")?;
        let value = value
            .to_str()
            .ok_or_else(|| "an option value is not valid UTF-8".to_owned())?;
        match flag.to_str() {
            Some("--mode") if mode.is_some() => return Err("give --mode once".to_owned()),
            Some("--mode") => {
                mode = Some(
                    value
                        .parse::<OperatingMode>()
                        .map_err(|error| format!("--mode: {error}"))?,
                )
            }
            Some("--with-key") if with_key.is_some() => {
                return Err("give --with-key once".to_owned());
            }
            Some("--with-key") => {
                with_key = Some(
                    value
                        .parse::<agent::identity::WithKey>()
                        .map_err(|error| format!("--with-key {error}"))?,
                )
            }
            _ => return Err(format!("unknown option {flag:?}")),
        }
    }
    Ok(Command::ProvisionKey(ProvisionArgs {
        mode: mode.ok_or("--mode is required")?,
        with_key: with_key.unwrap_or(agent::identity::WithKey::Auto),
    }))
}

/// The options of `ngr-agent connect`: `--mode`, and `--service`, which only Windows and the
/// device mode take (design 6.5).
fn parse_connect(args: impl Iterator<Item = OsString>) -> Result<Command, String> {
    let (service, rest) = take_service(args)?;
    let mode = parse_mode_only(rest.into_iter())?;
    check_service(service, mode)?;
    Ok(Command::Connect(ConnectArgs { mode, service }))
}

/// Takes every `--service` out of `args`, which may hold it once, wherever it stands: the binary
/// asks for the service on the same rule before it parses anything
/// ([`agent::service::asks_for_service`]), so the two never disagree.
fn take_service(args: impl Iterator<Item = OsString>) -> Result<(bool, Vec<OsString>), String> {
    let (service, rest): (Vec<_>, Vec<_>) = args.partition(|arg| arg == "--service");
    if service.len() > 1 {
        return Err("give --service once".to_owned());
    }
    Ok((!service.is_empty(), rest))
}

/// `--service` runs a command as the Windows service: only Windows and the device mode take it
/// (design 6.5).
fn check_service(service: bool, mode: OperatingMode) -> Result<(), String> {
    if service && !cfg!(windows) {
        return Err("--service is only for Windows".to_owned());
    }
    if service && mode != OperatingMode::Device {
        return Err("--service needs --mode device".to_owned());
    }
    Ok(())
}

/// The result file of a one-shot service run: `--service` and `--output` come together or not at
/// all, under [`check_service`]'s rules.
fn service_output(
    service: bool,
    mode: OperatingMode,
    output: Option<PathBuf>,
) -> Result<Option<PathBuf>, String> {
    check_service(service, mode)?;
    match (service, output) {
        // A service starts in the system directory, so a relative path would land there.
        (true, Some(path)) if !path.is_absolute() => {
            Err("--output must be an absolute path".to_owned())
        }
        (true, Some(path)) => Ok(Some(path)),
        (true, None) => Err("--service needs --output".to_owned()),
        (false, Some(_)) => Err("--output is only for --service".to_owned()),
        (false, None) => Ok(None),
    }
}

/// `--mode <device|user>` and nothing else: what `identity` and `connect` take besides
/// `--service` (and `identity` besides `--output`).
fn parse_mode_only(mut args: impl Iterator<Item = OsString>) -> Result<OperatingMode, String> {
    let mut mode = None;
    while let Some(flag) = args.next() {
        if flag != "--mode" {
            return Err(format!("unknown option {flag:?}"));
        }
        let value = args.next().ok_or("--mode needs a value")?;
        if mode.is_some() {
            return Err("give --mode once".to_owned());
        }
        mode = Some(
            value
                .to_str()
                .ok_or_else(|| format!("--mode {value:?} is not valid UTF-8"))?
                .parse::<OperatingMode>()
                .map_err(|error| format!("--mode: {error}"))?,
        );
    }
    mode.ok_or_else(|| "--mode is required".to_owned())
}

/// How a flag of `register` is named in a message: only a short `--name` of letters, digits and
/// hyphens, up to its `=`, so that a value the operator mistyped as an argument is not echoed.
fn flag_name(flag: &str) -> Option<&str> {
    let name = flag.split('=').next().unwrap_or(flag);
    (name.len() <= 24
        && name.starts_with("--")
        && name[2..]
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'))
    .then_some(name)
}

/// The options of `ngr-agent register` (ADR-470, ADR-494): `--mode` and `--server-key`, each
/// once and in any order, the optional `--server`, `--code-file <file>` and `--replace`, and
/// `--service` with `--output <file>` (which then needs `--code-file`). No message repeats a value, and
/// a stray argument is never echoed.
#[expect(
    clippy::map_err_ignore,
    reason = "the error of OsString::into_string is the argument itself, which this parser never echoes"
)]
fn parse_register(args: impl Iterator<Item = OsString>) -> Result<Command, String> {
    use agent::registration::origin::{ServerOrigin, parse_server_key};
    let (service, rest) = take_service(args)?;
    let mut args = rest.into_iter();
    let mut mode = None;
    let mut server = None;
    let mut server_key = None;
    let mut code_file: Option<PathBuf> = None;
    let mut output: Option<PathBuf> = None;
    let mut replace = false;
    while let Some(arg) = args.next() {
        let flag = arg
            .into_string()
            .map_err(|_| "an argument is not valid UTF-8".to_owned())?;
        let known = matches!(
            flag.as_str(),
            "--mode" | "--server" | "--server-key" | "--code-file" | "--output" | "--replace"
        );
        if !known {
            return Err(match flag_name(&flag) {
                Some(name) => format!("unknown option {name}"),
                None if flag.starts_with("--") => "unknown option".to_owned(),
                None => "unexpected argument".to_owned(),
            });
        }
        if flag == "--replace" {
            if replace {
                return Err("give --replace once".to_owned());
            }
            replace = true;
            continue;
        }
        let value = args.next().ok_or_else(|| format!("{flag} needs a value"))?;
        let slot_taken = match flag.as_str() {
            "--mode" => mode.is_some(),
            "--server" => server.is_some(),
            "--server-key" => server_key.is_some(),
            "--output" => output.is_some(),
            _ => code_file.is_some(),
        };
        if slot_taken {
            return Err(format!("give {flag} once"));
        }
        if flag == "--code-file" {
            code_file = Some(PathBuf::from(value));
            continue;
        }
        if flag == "--output" {
            output = Some(PathBuf::from(value));
            continue;
        }
        let value = value
            .into_string()
            .map_err(|_| format!("the value of {flag} is not valid UTF-8"))?;
        match flag.as_str() {
            "--mode" => {
                mode = Some(match value.as_str() {
                    "device" => OperatingMode::Device,
                    "user" => OperatingMode::User,
                    _ => return Err("--mode must be device or user".to_owned()),
                });
            }
            "--server" => server = Some(ServerOrigin::parse(&value).map_err(|e| e.to_string())?),
            _ => {
                server_key = Some(
                    parse_server_key(&value).ok_or("--server-key must be 64 hexadecimal digits")?,
                );
            }
        }
    }
    let mode = mode.ok_or("--mode is required")?;
    let server_key = server_key.ok_or("--server-key is required")?;
    let service_output = service_output(service, mode, output)?;
    // A service has no standard input to read the code from, and starts in the system directory.
    match &code_file {
        None if service_output.is_some() => {
            return Err("--service needs --code-file".to_owned());
        }
        Some(path) if service_output.is_some() && !path.is_absolute() => {
            return Err("--code-file must be an absolute path under --service".to_owned());
        }
        _ => {}
    }
    Ok(Command::Register(RegisterArgs {
        mode,
        server,
        server_key,
        replace,
        code_file,
        service_output,
    }))
}

/// The `workers` directory next to the running executable.
fn default_workers() -> Result<PathBuf, String> {
    next_to_exe("workers", "--workers")
}

fn default_comm_logs() -> Result<PathBuf, String> {
    next_to_exe("commlog", "--comm-log")
}

fn next_to_exe(name: &str, flag: &str) -> Result<PathBuf, String> {
    agent::vci_shell::beside_executable(name)
        .map_err(|error| format!("cannot locate {name} next to ngr-agent: {error}; pass {flag}"))
}

/// Reads the job a run's document gives.
fn read_job(path: &Path) -> Result<Job, String> {
    let bytes =
        std::fs::read(path).map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    JobDocument::new(bytes)
        .and_then(Job::from_document)
        .map_err(|error| format!("{}: {error}", path.display()))
}

/// Reads the artifact file once and gives it to the job under the hash the command line names;
/// [`check_job`] compares the two.
fn with_artifact(job: Job, artifact: Option<(PathBuf, [u8; SHA256_LEN])>) -> Result<Job, String> {
    let Some((path, sha256)) = artifact else {
        return Ok(job);
    };
    let artifact = Artifact::read(&path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    Ok(job.with_artifact(sha256, artifact))
}

/// The communication log of this run, of its own in `dir` under the run's `key`
/// (`CommLogSetup::for_run_key`, ADR-347).
fn comm_log_setup(dir: PathBuf, key: JobKey) -> Result<CommLogSetup, String> {
    let shown = dir.display().to_string();
    let setup = CommLogSetup::for_run_key(dir, key)
        .map_err(|error| format!("cannot create {shown}: {error}"))?;
    setup
        .path()
        .map_err(|error| format!("--comm-log: {error}"))?;
    Ok(setup)
}

/// Runs the job, in its span of the operational log, and returns the final VM state as JSON.
async fn run(
    args: RunArgs,
    installed_locks: Option<&Path>,
    lock_owners: &[ngr_library_resolver::TrustedOwner],
) -> Result<String, String> {
    // The run's job key: its communication log's and its span's (ADR-348 item 3).
    let key = run_key();
    let span = agent::logging::job_span(&key, &args.vci);
    run_job(args, key, installed_locks, lock_owners)
        .instrument(span)
        .await
}

async fn run_job(
    args: RunArgs,
    key: JobKey,
    installed_locks: Option<&Path>,
    lock_owners: &[ngr_library_resolver::TrustedOwner],
) -> Result<String, String> {
    let mut job = with_artifact(read_job(&args.document)?, args.artifact)?;
    // A program the job would refuse does not need a worker, nor does a link the document
    // declares that cannot be used.
    check_job(&job, build_ceiling()).map_err(|error| format!("job failed: {error}"))?;
    let link = job
        .declared_link()
        .map_err(|error| format!("job failed: {error}"))?;
    // Only a job that passed its check gets a log, so a refused one creates no directory.
    // A procedure that logs messages keeps them in a log even without `--comm-log` (ADR-348
    // item 6): in `commlog/` beside the agent, as the locks are, and reported like any other.
    let log_dir = match args.comm_log {
        Some(dir) => Some(dir),
        None if job.logs_messages() => Some(default_comm_logs()?),
        None => None,
    };
    let shell = vci_shell(
        args.api,
        args.vci,
        args.mode,
        args.workers,
        args.locks,
        installed_locks,
        lock_owners,
    )?;
    let log = open_comm_log(log_dir, key)?;
    let writes = job.writes();
    let state = run_in_shell(
        shell,
        log.as_ref().and_then(|log| log.path.clone()),
        writes,
        |source, vci, guards| async move {
            if let Some(log) = log {
                job = job.with_comm_log(log.setup);
            }
            // The communication log's `vci_connected` names the API and the width (design 8.11).
            let job = job.with_vci(vci);
            let JobRun {
                result,
                guards,
                comm_log,
            } = run_program(source, &link, job, JobLimits::default(), guards).await;
            (result, guards, comm_log)
        },
    )
    .await?;
    agent::result_json::vm_state_json(&state).map_err(|error| error.to_string())
}

/// Runs an identification plan on the VCI, in its span of the operational log, and returns the
/// report as JSON.
async fn identify(
    args: IdentifyArgs,
    installed_locks: Option<&Path>,
    lock_owners: &[ngr_library_resolver::TrustedOwner],
) -> Result<String, String> {
    let key = run_key();
    let span = agent::logging::job_span(&key, &args.vci);
    identify_job(args, key, installed_locks, lock_owners)
        .instrument(span)
        .await
}

/// Reads a file the command line names.
fn read_file(path: &Path) -> Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|error| format!("cannot read {}: {error}", path.display()))
}

async fn identify_job(
    args: IdentifyArgs,
    key: JobKey,
    installed_locks: Option<&Path>,
    lock_owners: &[ngr_library_resolver::TrustedOwner],
) -> Result<String, String> {
    // The plan and its documents are read and checked before anything else: a refused plan
    // creates no log directory, takes no lock and starts no worker.
    let plan_bytes = read_file(&args.plan)?;
    let mut supplied: Vec<(Sha256, Vec<u8>)> = Vec::new();
    let mut paths: Vec<(Sha256, &Path)> = Vec::new();
    for path in &args.documents {
        let bytes = read_file(path)?;
        let hash: Sha256 = sha2::Sha256::digest(&bytes).into();
        paths.push((hash, path));
        // The same document given twice is one entry.
        if !supplied.iter().any(|(known, _)| *known == hash) {
            supplied.push((hash, bytes));
        }
    }
    let loaded = load_plan(&plan_bytes, &supplied, None)
        .map_err(|error| format!("plan refused: {error}"))?;
    // The loaded plan holds its own copy of each document; the supplied bytes are not needed
    // for the rest of the run.
    drop(supplied);
    let named = loaded.document_hashes();
    for (hash, path) in &paths {
        if !named.contains(hash) {
            eprintln!(
                "ngr-agent: warning: {} is not named by the plan and is ignored",
                path.display()
            );
        }
    }
    let plan = check_plan(&loaded).map_err(|error| format!("plan refused: {error}"))?;
    let shell = vci_shell(
        args.api,
        args.vci,
        args.mode,
        args.workers,
        args.locks,
        installed_locks,
        lock_owners,
    )?;
    let log = open_comm_log(args.comm_log, key)?;
    // The job sends only the presence request and read-only VIN and ECU reads, so it needs the VCI lock
    // (the vehicle's lock follows from the VIN it reads), and it keeps a log only when asked.
    let report = run_in_shell(
        shell,
        log.as_ref().and_then(|log| log.path.clone()),
        false,
        |source, vci, guards| async move {
            let run = run_identification(
                source,
                plan,
                JobLimits::default(),
                guards,
                log.map(|log| log.setup),
                Some(vci),
                // No VCI profile gives the agent margins, as for `run`.
                VciMargins::default(),
                Arc::new(AtomicBool::new(false)),
                None,
            )
            .await;
            (run.result, run.guards, run.comm_log)
        },
    )
    .await?;
    serde_json::to_string(&report).map_err(|error| format!("cannot print the result: {error}"))
}

/// The shell's VCI for a command, from the command line: its API and name, the worker builds
/// and the lock directory it names, or the workers next to the executable and the mode's locks.
fn vci_shell(
    api: Api,
    vci: String,
    mode: OperatingMode,
    workers: Option<PathBuf>,
    locks: Option<PathBuf>,
    installed_locks: Option<&Path>,
    lock_owners: &[ngr_library_resolver::TrustedOwner],
) -> Result<VciShell, String> {
    // `--locks` (a debug build only) wins; otherwise the directory `connect` resolves too
    // (ADR-532).
    let locks = match locks {
        Some(dir) => agent::vci_shell::LockDir::from(dir)
            .trusting(lock_owners)
            .map_err(|error| error.to_string())?,
        None => agent::vci_shell::resolve_lock_dir(
            mode,
            installed_locks,
            &agent::installation::trusted_owners(),
            lock_owners,
        )
        .map_err(|error| error.to_string())?,
    };
    let workers = match workers {
        Some(dir) => dir,
        None => default_workers()?,
    };
    Ok(VciShell {
        vci,
        mode,
        route: VciRoute {
            api,
            workers,
            locks,
        },
    })
}

/// A command's communication log: what the job writes to, and where it is.
struct CommLog {
    setup: CommLogSetup,
    path: Option<PathBuf>,
}

/// Creates the communication log in `dir` when the command has a directory for one.
fn open_comm_log(dir: Option<PathBuf>, key: JobKey) -> Result<Option<CommLog>, String> {
    let Some(dir) = dir else {
        return Ok(None);
    };
    let setup = comm_log_setup(dir, key)?;
    let path = setup.path().ok();
    Ok(Some(CommLog { setup, path }))
}

/// A command's run in the library's VCI shell ([`run_on_vci`], ADR-397, ADR-511 item 9), with
/// the command's reports on stderr: the log's path, once the log exists, then how the worker
/// ended. Nothing cancels the wait for the locks here. Returns the job's result, or the message
/// the command exits with.
async fn run_in_shell<T, Fut>(
    shell: VciShell,
    log_path: Option<PathBuf>,
    writes: bool,
    job: impl FnOnce(RelaunchingWorker, VciFacts, JobGuards) -> Fut,
) -> Result<T, String>
where
    Fut: Future<Output = JobOutcome<T>>,
{
    let run = run_on_vci(shell, writes, Arc::new(AtomicBool::new(false)), job)
        .await
        .map_err(|error| error.to_string())?;
    // The path is printed only once the log exists: a job that never ran, or a log that could
    // not be opened, names none.
    match (&run.comm_log, &log_path) {
        (CommLogStatus::None, _) => {}
        (CommLogStatus::Incomplete(agent::CommLogIncomplete::NotOpened(kind)), _) => {
            eprintln!("ngr-agent: communication log not opened: {kind:?}");
        }
        (status, Some(path)) => {
            eprintln!("ngr-agent: communication log: {}", path.display());
            if let CommLogStatus::Incomplete(incomplete) = status {
                eprintln!("ngr-agent: communication log incomplete: {incomplete:?}");
            }
        }
        (_, None) => {}
    }
    match run.worker_end {
        WorkerEnd::Exited => {}
        WorkerEnd::Killed => {
            eprintln!("ngr-agent: the worker did not stop in time and was killed");
        }
        WorkerEnd::NotClean(error) => {
            eprintln!("ngr-agent: worker did not stop cleanly: {error}");
        }
        WorkerEnd::MayStillHold(error) => {
            return Err(format!("the worker may still hold the VCI: {error}"));
        }
        WorkerEnd::NotOwned { link_unconfirmed } => unreachable!(
            "the command's shell launched its own worker, so it owns it \
             (link_unconfirmed: {link_unconfirmed})"
        ),
    }
    run.result.map_err(|error| format!("job failed: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A SHA-256 in lowercase hexadecimal.
    const HASH: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    fn parse_command(args: &[&str]) -> Result<Command, String> {
        parse_args(args.iter().map(OsString::from))
    }

    fn parse(args: &[&str]) -> Result<RunArgs, String> {
        match parse_command(args)? {
            Command::Run(args) => Ok(args),
            Command::Identify(_)
            | Command::Identity(_)
            | Command::Register(_)
            | Command::Connect(_)
            | Command::ProvisionKey(_) => Err("not a run".to_owned()),
            #[cfg(debug_assertions)]
            Command::DebugFetch(_) | Command::DebugEnqueue(_) => Err("not a run".to_owned()),
        }
    }

    /// The debug fetch command takes its five options, each once, and a release build does not
    /// know the command at all.
    #[cfg(debug_assertions)]
    #[test]
    fn debug_fetch_takes_its_options_each_once() {
        use agent::fetch::Kind;
        let base = [
            "debug",
            "fetch",
            "--mode",
            "user",
            "--instruction",
            "i.bin",
            "--kind",
            "document",
            "--sha256",
            HASH,
        ];
        let Ok(Command::DebugFetch(args)) = parse_command(&base) else {
            panic!("the command parses");
        };
        assert_eq!(args.kind, Kind::Document);
        assert_eq!(
            (args.attempts, args.instruction),
            (4, PathBuf::from("i.bin"))
        );
        let with = |extra: &[&'static str]| {
            let mut all = base.to_vec();
            all.extend_from_slice(extra);
            parse_command(&all)
        };
        assert!(matches!(
            with(&["--attempts", "1"]),
            Ok(Command::DebugFetch(a)) if a.attempts == 1
        ));
        for bad in [
            &["--attempts", "0"][..],
            &["--attempts", "x"],
            &["--kind", "plan"],
            &["--mode", "user"],
            &["--extra", "1"],
        ] {
            assert!(with(bad).is_err(), "{bad:?}");
        }
        for missing in 2..base.len() / 2 {
            let mut all = base.to_vec();
            all.drain(2 * missing..2 * missing + 2);
            assert!(parse_command(&all).is_err(), "{all:?}");
        }
        parse_command(&["debug"]).unwrap_err();
        parse_command(&["debug", "other"]).unwrap_err();
    }

    /// The debug enqueue command takes its five options, each once.
    #[cfg(debug_assertions)]
    #[test]
    fn debug_enqueue_takes_its_options_each_once() {
        use agent::upload_ledger::Kind;
        let base = [
            "debug",
            "enqueue",
            "--mode",
            "user",
            "--job",
            "0194f0a2-7c3e-7d11-8a52-3f6f9b1c2d4f",
            "--generation",
            "1",
            "--kind",
            "commLog",
            "--file",
            "log.bin",
        ];
        let Ok(Command::DebugEnqueue(args)) = parse_command(&base) else {
            panic!("the command parses");
        };
        assert_eq!(args.kind, Kind::CommLog);
        assert_eq!((args.generation, args.file), (1, PathBuf::from("log.bin")));
        let with = |extra: &[&'static str]| {
            let mut all = base.to_vec();
            all.extend_from_slice(extra);
            parse_command(&all)
        };
        for bad in [
            &["--file", "other"][..],
            &["--generation", "2"],
            &["--extra", "1"],
        ] {
            assert!(with(bad).is_err(), "{bad:?}");
        }
        // An unknown flag with no value is still an unknown option.
        let error = with(&["--extra"]).unwrap_err();
        assert!(error.contains("unknown option"), "{error}");
        for (flag, value) in [("--kind", "plan"), ("--generation", "-1")] {
            let mut all = base.to_vec();
            let at = all.iter().position(|word| *word == flag).unwrap();
            all[at + 1] = value;
            assert!(parse_command(&all).is_err(), "{all:?}");
        }
        for missing in 1..base.len() / 2 {
            let mut all = base.to_vec();
            all.drain(2 * missing..2 * missing + 2);
            assert!(parse_command(&all).is_err(), "{all:?}");
        }
    }

    #[cfg(not(debug_assertions))]
    #[test]
    fn a_release_build_has_no_debug_command() {
        for command in ["fetch", "enqueue"] {
            let error = parse_command(&["debug", command, "--mode", "user"]).unwrap_err();
            assert!(error.contains("unknown command"), "{error}");
        }
    }

    fn identify_args(args: &[&str]) -> Result<IdentifyArgs, String> {
        match parse_command(args)? {
            Command::Identify(args) => Ok(args),
            Command::Run(_)
            | Command::Identity(_)
            | Command::Register(_)
            | Command::Connect(_)
            | Command::ProvisionKey(_) => Err("not an identify".to_owned()),
            #[cfg(debug_assertions)]
            Command::DebugFetch(_) | Command::DebugEnqueue(_) => Err("not an identify".to_owned()),
        }
    }

    /// `provision-key` takes `--mode` and an optional `--with-key` from a closed list, each once.
    #[test]
    fn parses_a_provision_key_with_a_closed_list() {
        use agent::identity::WithKey;
        let ok = |mode, with_key| Ok(Command::ProvisionKey(ProvisionArgs { mode, with_key }));
        assert_eq!(
            parse_command(&["provision-key", "--mode", "device"]),
            ok(OperatingMode::Device, WithKey::Auto)
        );
        assert_eq!(
            parse_command(&["provision-key", "--with-key", "host+tpm2", "--mode", "user"]),
            ok(OperatingMode::User, WithKey::HostTpm2)
        );
        for bad in [
            &["provision-key"][..],
            &["provision-key", "--mode"],
            &["provision-key", "--mode", "machine"],
            &["provision-key", "--mode", "device", "--mode", "device"],
            &[
                "provision-key",
                "--mode",
                "device",
                "--with-key",
                "tpm2-absent",
            ],
            &[
                "provision-key",
                "--mode",
                "device",
                "--with-key",
                "host",
                "--with-key",
                "host",
            ],
            &["provision-key", "--mode", "device", "--vci", "x"],
            &["provision-key", "--mode", "device", "extra"],
        ] {
            assert!(parse_command(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn parses_an_identity_with_its_mode_only() {
        for (mode, expected) in [
            ("device", OperatingMode::Device),
            ("user", OperatingMode::User),
        ] {
            assert_eq!(
                parse_command(&["identity", "--mode", mode]),
                Ok(Command::Identity(IdentityArgs {
                    mode: expected,
                    service_output: None
                }))
            );
        }
        for bad in [
            &["identity"][..],
            &["identity", "--mode"],
            &["identity", "--mode", "machine"],
            &["identity", "--mode", "user", "--mode", "user"],
            &["identity", "--mode", "user", "--vci", "x"],
            &["identity", "--vci", "x"],
            &["identity", "extra"],
        ] {
            assert!(parse_command(bad).is_err(), "{bad:?}");
        }
    }

    /// `connect` takes `--mode` and nothing else.
    #[test]
    fn parses_a_connect_with_its_mode_only() {
        for (mode, expected) in [
            ("device", OperatingMode::Device),
            ("user", OperatingMode::User),
        ] {
            assert_eq!(
                parse_command(&["connect", "--mode", mode]),
                Ok(Command::Connect(ConnectArgs {
                    mode: expected,
                    service: false
                }))
            );
        }
        for bad in [
            &["connect"][..],
            &["connect", "--mode"],
            &["connect", "--mode", "machine"],
            &["connect", "--mode", "user", "--mode", "user"],
            &[
                "connect",
                "--mode",
                "user",
                "--server",
                "http://127.0.0.1:1",
            ],
            &["connect", "extra"],
        ] {
            assert!(parse_command(bad).is_err(), "{bad:?}");
        }
    }

    /// `--service` is for the device mode on Windows, given once, and a usage error elsewhere.
    #[test]
    fn connect_takes_the_service_flag_for_the_device_mode_on_windows_only() {
        let parsed = parse_command(&["connect", "--service", "--mode", "device"]);
        if cfg!(windows) {
            assert_eq!(
                parsed,
                Ok(Command::Connect(ConnectArgs {
                    mode: OperatingMode::Device,
                    service: true
                }))
            );
            assert_eq!(
                parse_command(&["connect", "--mode", "device", "--service", "--service"]),
                Err("give --service once".to_owned())
            );
        } else {
            assert_eq!(parsed, Err("--service is only for Windows".to_owned()));
        }
        let user = parse_command(&["connect", "--mode", "user", "--service"]);
        assert!(user.is_err(), "{user:?}");
        parse_command(&["connect", "--service"]).unwrap_err();
    }

    /// `identity --service` and `register --service` need `--output`, which needs `--service`;
    /// `register --service` also needs `--code-file`. As for `connect`, `--service` is for the
    /// device mode on Windows only.
    #[test]
    fn one_shot_commands_take_the_service_flag_with_an_output_file() {
        let key = "ab".repeat(32);
        // A service starts in the system directory, so its paths are absolute.
        let (out, code) = if cfg!(windows) {
            (r"C:\ngr\r.json", r"C:\ngr\code.txt")
        } else {
            ("/ngr/r.json", "/ngr/code.txt")
        };
        let identity =
            parse_command(&["identity", "--output", out, "--mode", "device", "--service"]);
        let register = parse_command(&[
            "register",
            "--service",
            "--mode",
            "device",
            "--server-key",
            &key,
            "--code-file",
            code,
            "--output",
            out,
        ]);
        if cfg!(windows) {
            assert_eq!(
                identity,
                Ok(Command::Identity(IdentityArgs {
                    mode: OperatingMode::Device,
                    service_output: Some(PathBuf::from(out))
                }))
            );
            assert_eq!(
                register,
                Ok(Command::Register(RegisterArgs {
                    mode: OperatingMode::Device,
                    server: None,
                    server_key: [0xab; 32],
                    replace: false,
                    code_file: Some(PathBuf::from(code)),
                    service_output: Some(PathBuf::from(out)),
                }))
            );
            assert_eq!(
                parse_command(&["identity", "--mode", "device", "--service"]),
                Err("--service needs --output".to_owned())
            );
            assert_eq!(
                parse_command(&[
                    "register",
                    "--mode",
                    "device",
                    "--server-key",
                    &key,
                    "--service",
                    "--output",
                    out,
                ]),
                Err("--service needs --code-file".to_owned())
            );
            assert_eq!(
                parse_command(&[
                    "identity",
                    "--mode",
                    "device",
                    "--service",
                    "--output",
                    "a",
                    "--output",
                    "b",
                ]),
                Err("give --output once".to_owned())
            );
            assert_eq!(
                parse_command(&[
                    "identity",
                    "--mode",
                    "device",
                    "--service",
                    "--output",
                    "r.json",
                ]),
                Err("--output must be an absolute path".to_owned())
            );
            assert_eq!(
                parse_command(&[
                    "register",
                    "--mode",
                    "device",
                    "--server-key",
                    &key,
                    "--code-file",
                    "code.txt",
                    "--service",
                    "--output",
                    out,
                ]),
                Err("--code-file must be an absolute path under --service".to_owned())
            );
        } else {
            assert_eq!(identity, Err("--service is only for Windows".to_owned()));
            assert_eq!(register, Err("--service is only for Windows".to_owned()));
        }
        assert_eq!(
            parse_command(&["identity", "--mode", "device", "--output", out]),
            Err("--output is only for --service".to_owned())
        );
        assert_eq!(
            parse_command(&[
                "register",
                "--mode",
                "device",
                "--server-key",
                &key,
                "--code-file",
                code,
                "--output",
                out,
            ]),
            Err("--output is only for --service".to_owned())
        );
        for user in [
            parse_command(&["identity", "--mode", "user", "--service", "--output", out]),
            parse_command(&[
                "register",
                "--mode",
                "user",
                "--server-key",
                &key,
                "--code-file",
                code,
                "--service",
                "--output",
                out,
            ]),
        ] {
            assert!(user.is_err(), "{user:?}");
        }
        assert_eq!(
            parse_command(&["identity", "--mode", "device", "--service", "--service"]),
            Err("give --service once".to_owned())
        );
    }

    /// A1: the two required options in any order, with the optional three.
    #[test]
    fn parses_a_register_in_any_order() {
        let key = "ab".repeat(32);
        let expected = |replace: bool, file: Option<&str>| {
            Ok(Command::Register(RegisterArgs {
                mode: OperatingMode::Device,
                server: Some(
                    agent::registration::origin::ServerOrigin::parse("http://127.0.0.1:8080")
                        .unwrap(),
                ),
                server_key: [0xab; 32],
                replace,
                code_file: file.map(PathBuf::from),
                service_output: None,
            }))
        };
        assert_eq!(
            parse_command(&[
                "register",
                "--mode",
                "device",
                "--server",
                "HTTP://127.0.0.1:8080/",
                "--server-key",
                &key.to_uppercase(),
            ]),
            expected(false, None)
        );
        assert_eq!(
            parse_command(&[
                "register",
                "--replace",
                "--server-key",
                &key,
                "--code-file",
                "code.txt",
                "--server",
                "http://127.0.0.1:8080",
                "--mode",
                "device",
            ]),
            expected(true, Some("code.txt"))
        );
    }

    /// G1: `--server` is optional now that the installation file names the server; `--mode` and
    /// `--server-key` stay required.
    #[test]
    fn a_register_needs_no_server_option() {
        let key = "ab".repeat(32);
        assert_eq!(
            parse_command(&["register", "--mode", "user", "--server-key", &key]),
            Ok(Command::Register(RegisterArgs {
                mode: OperatingMode::User,
                server: None,
                server_key: [0xab; 32],
                replace: false,
                code_file: None,
                service_output: None,
            }))
        );
        assert_eq!(
            parse_command(&["register", "--server-key", &key]),
            Err("--mode is required".to_owned())
        );
        assert_eq!(
            parse_command(&["register", "--mode", "user"]),
            Err("--server-key is required".to_owned())
        );
    }

    /// A path need not be UTF-8: `--code-file` takes one as it is.
    #[cfg(unix)]
    #[test]
    fn a_register_code_file_may_be_a_path_that_is_not_utf8() {
        use std::os::unix::ffi::OsStringExt;
        let key = "ab".repeat(32);
        let path = OsString::from_vec(vec![b'c', 0xff, b'd']);
        let mut args: Vec<OsString> = [
            "register",
            "--mode",
            "user",
            "--server",
            "http://127.0.0.1:1",
            "--server-key",
            key.as_str(),
            "--code-file",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        args.push(path.clone());
        match parse_args(args) {
            Ok(Command::Register(parsed)) => {
                assert_eq!(parsed.code_file, Some(PathBuf::from(path)));
            }
            other => panic!("{other:?}"),
        }
    }

    /// A5: the message names a `--flag` only and never echoes another argument.
    #[test]
    fn a_register_message_never_echoes_a_stray_argument() {
        let key = "ab".repeat(32);
        let base = [
            "register",
            "--mode",
            "user",
            "--server",
            "http://127.0.0.1:1",
            "--server-key",
            key.as_str(),
        ];
        for (extra, message) in [
            (vec!["--verbose"], "unknown option --verbose"),
            (vec!["ngr1-SECRETSECRET"], "unexpected argument"),
            (vec!["--code=ngr1-SECRET"], "unknown option --code"),
            (vec!["--ngr1-0123456789ABCDEFGHJKMNPQRS"], "unknown option"),
            (vec!["--replace", "true"], "unexpected argument"),
        ] {
            let args: Vec<&str> = base.iter().copied().chain(extra).collect();
            let error = parse_command(&args).unwrap_err();
            assert_eq!(error, message, "{args:?}");
        }
    }

    #[test]
    fn parses_a_run_with_defaults() {
        assert_eq!(
            parse(&[
                "run",
                "--vci",
                "sim-vci",
                "--mode",
                "user",
                "--document",
                "v.dir"
            ]),
            Ok(RunArgs {
                api: Api::J2534,
                vci: "sim-vci".to_owned(),
                mode: OperatingMode::User,
                document: PathBuf::from("v.dir"),
                artifact: None,
                workers: None,
                locks: None,
                comm_log: None,
            })
        );
    }

    #[test]
    fn parses_every_option() {
        let args = parse(&[
            "run",
            "--workers",
            "w",
            "--document",
            "v.dir",
            "--vci",
            "x",
            "--mode",
            "device",
            "--api",
            "dpdu",
            "--artifact",
            "a.bin",
            "--artifact-sha256",
            &"AB".repeat(32),
        ])
        .expect("valid arguments");
        assert_eq!(
            args.artifact,
            Some((PathBuf::from("a.bin"), [0xAB; SHA256_LEN]))
        );
        assert_eq!(args.api, Api::Dpdu);
        assert_eq!(args.vci, "x");
        assert_eq!(args.mode, OperatingMode::Device);
        assert_eq!(args.document, PathBuf::from("v.dir"));
        assert_eq!(args.workers, Some(PathBuf::from("w")));
        assert_eq!(args.locks, None);
        assert_eq!(args.comm_log, None);
    }

    /// A debug build takes `--locks` for `run` and `identify` (ADR-532).
    #[cfg(debug_assertions)]
    #[test]
    fn a_debug_build_takes_the_locks_option() {
        let locks = std::env::temp_dir().join("locks");
        let locks_arg = locks.to_str().expect("a UTF-8 temp dir");
        let run = parse(&[
            "run",
            "--vci",
            "x",
            "--mode",
            "user",
            "--document",
            "d",
            "--locks",
            locks_arg,
        ])
        .expect("valid arguments");
        assert_eq!(run.locks, Some(locks.clone()));
        let identify = identify_args(&[
            "identify", "--vci", "x", "--mode", "user", "--plan", "p", "--locks", locks_arg,
        ])
        .expect("valid arguments");
        assert_eq!(identify.locks, Some(locks));
    }

    /// A release build refuses `--locks` for `run` and `identify`, with a usage error that says
    /// where the option exists (ADR-532).
    #[cfg(not(debug_assertions))]
    #[test]
    fn a_release_build_refuses_the_locks_option() {
        let locks = std::env::temp_dir().join("locks");
        let locks_arg = locks.to_str().expect("a UTF-8 temp dir");
        for args in [
            vec![
                "run",
                "--vci",
                "x",
                "--mode",
                "user",
                "--document",
                "d",
                "--locks",
                locks_arg,
            ],
            vec![
                "identify", "--vci", "x", "--mode", "user", "--plan", "p", "--locks", locks_arg,
            ],
        ] {
            let error = parse_command(&args).unwrap_err();
            assert!(
                error.contains("--locks") && error.contains("debug build"),
                "{error}"
            );
        }
    }

    #[test]
    fn parses_the_comm_log_directory_once() {
        let base = ["run", "--vci", "x", "--mode", "user", "--document", "d"];
        let with = |extra: &[&str]| parse(&[&base[..], extra].concat());
        assert_eq!(
            with(&["--comm-log", "logs"]).expect("valid").comm_log,
            Some(PathBuf::from("logs"))
        );
        with(&["--comm-log", "a", "--comm-log", "b"]).unwrap_err();
        with(&["--comm-log"]).unwrap_err();
    }

    #[test]
    fn a_run_mints_a_log_of_its_own_in_generation_zero() {
        let dir = std::env::temp_dir().join(format!("ngr-agent-comm-log-{}", std::process::id()));
        let setup = comm_log_setup(dir.clone(), run_key()).expect("a log setup");
        assert_eq!(setup.key.generation, 0);
        let id = &setup.key.job_id.0;
        assert!(
            id.starts_with("run-") && id.contains(&format!("-{}-", std::process::id())),
            "{id}"
        );
        let path = setup.path().expect("the ID names a file");
        assert_eq!(path.parent(), Some(dir.as_path()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
            assert_eq!(
                mode & 0o777,
                0o700,
                "a new log directory is its owner's alone"
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn refuses_bad_arguments() {
        for args in [
            &[][..],
            &["start"],
            &["run", "--mode", "user", "--document", "d.dir"],
            // One document, and one is required.
            &[
                "run",
                "--vci",
                "x",
                "--mode",
                "user",
                "--document",
                "d",
                "--document",
                "d",
            ],
            &["run", "--vci", "x", "--mode", "user"],
            &["run", "--vci"],
            // The mode has no default and only the exact spellings select one.
            &["run", "--vci", "x", "--document", "d"],
            &["run", "--vci", "x", "--document", "d", "--mode"],
            &["run", "--vci", "x", "--document", "d", "--mode", ""],
            &["run", "--vci", "x", "--document", "d", "--mode", "Device"],
            &["run", "--vci", "x", "--document", "d", "--mode", "service"],
        ] {
            assert!(parse(args).is_err(), "{args:?}");
        }
        let valid = ["run", "--vci", "x", "--mode", "user", "--document", "d"];
        for extra in [
            &["--verbose", "1"][..],
            &["--locks"],
            &["--locks", ""],
            &["--locks", "locks"],
            // Only the exact spellings select an API.
            &["--api"],
            &["--api", ""],
            &["--api", "J2534"],
            &["--api", "d-pdu"],
            // Both artifact options or neither, each once, the hash exactly 64 hex digits.
            &["--artifact", "a.bin"],
            &["--artifact-sha256", HASH],
            &[
                "--artifact",
                "a",
                "--artifact",
                "b",
                "--artifact-sha256",
                HASH,
            ],
            &[
                "--artifact",
                "a",
                "--artifact-sha256",
                HASH,
                "--artifact-sha256",
                HASH,
            ],
            &["--artifact", "a", "--artifact-sha256", &HASH[1..]],
            &["--artifact", "a", "--artifact-sha256", &format!("{HASH}0")],
            &[
                "--artifact",
                "a",
                "--artifact-sha256",
                &format!("g{}", &HASH[1..]),
            ],
            &["--artifact", "a", "--artifact-sha256", ""],
        ] {
            let args: Vec<&str> = valid.iter().chain(extra).copied().collect();
            assert!(parse(&args).is_err(), "{args:?}");
        }
    }

    /// `identify` takes a plan, any number of documents and the options of `run` other than the
    /// artifact's (design 8.8.2, ADR-398).
    #[test]
    fn parses_an_identify_with_a_plan_and_any_number_of_documents() {
        let base = [
            "identify", "--vci", "x", "--mode", "user", "--plan", "p.bin",
        ];
        let none = identify_args(&base).expect("valid arguments");
        assert_eq!(none.plan, PathBuf::from("p.bin"));
        assert!(none.documents.is_empty());
        assert_eq!(none.api, Api::J2534);
        let many = identify_args(
            &[
                &base[..],
                &[
                    "--document",
                    "a.dir",
                    "--document",
                    "b.dir",
                    "--api",
                    "dpdu",
                ],
            ]
            .concat(),
        )
        .expect("valid arguments");
        assert_eq!(
            many.documents,
            [PathBuf::from("a.dir"), PathBuf::from("b.dir")]
        );
        assert_eq!(many.api, Api::Dpdu);
        assert!(matches!(parse_command(&base), Ok(Command::Identify(_))));
    }

    #[test]
    fn refuses_bad_identify_arguments() {
        let valid = [
            "identify", "--vci", "x", "--mode", "user", "--plan", "p.bin",
        ];
        for args in [
            // The plan, the VCI and the mode are required.
            &["identify", "--vci", "x", "--mode", "user"][..],
            &["identify", "--mode", "user", "--plan", "p"],
            &["identify", "--vci", "x", "--plan", "p"],
        ] {
            assert!(parse_command(args).is_err(), "{args:?}");
        }
        for extra in [
            // One plan; the artifact is a run's.
            &["--plan", "q.bin"][..],
            &["--artifact", "a.bin"],
            &["--artifact-sha256", HASH],
            &["--program", "p.json"],
            &["--bogus", "1"],
            &["--locks", "locks"],
        ] {
            let args: Vec<&str> = valid.iter().chain(extra).copied().collect();
            assert!(parse_command(&args).is_err(), "{args:?}");
        }
        // A run takes no plan.
        parse_command(&[
            "run",
            "--vci",
            "x",
            "--mode",
            "user",
            "--document",
            "d",
            "--plan",
            "p",
        ])
        .unwrap_err();
    }

    /// A job is always a document: the options that gave a bare program and its link are gone.
    #[test]
    fn the_retired_program_and_link_options_are_unknown() {
        let valid = ["run", "--vci", "x", "--mode", "user", "--document", "d"];
        for extra in [
            &["--program", "p.json"][..],
            &["--tx-id", "7E0"],
            &["--rx-id", "7E8"],
        ] {
            let args: Vec<&str> = valid.iter().chain(extra).copied().collect();
            let error = parse(&args).expect_err("a retired option");
            assert!(error.starts_with("unknown option"), "{error}");
        }
        let error = parse(&["run", "--vci", "x", "--mode", "user", "--program", "p.json"])
            .expect_err("a retired option");
        assert!(error.starts_with("unknown option"), "{error}");
    }
}
