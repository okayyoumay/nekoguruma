//! What runs a debug `ngr-agent` with the simulators against the server, shared by the server's
//! end-to-end tests and `ngr-e2e-server` (ADR-572): the agent's surroundings (its installation
//! file, key store and state), the layout it finds its workers and the simulator in, and the
//! start of `connect` in a process group of its own.
//!
//! A release agent reads none of these variables, so all of it needs a debug build of the agent.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};

use crate::ports::free_port;
use crate::{make_owner_only, sim_worker};

#[path = "../../agent/tests/support/installation_file.rs"]
mod installation_file;

/// The arguments that print the agent key's identity, creating the key on the first call.
pub const IDENTITY_ARGS: [&str; 3] = ["identity", "--mode", "user"];

/// The arguments that connect the registered agent.
pub const CONNECT_ARGS: [&str; 3] = ["connect", "--mode", "user"];

/// The arguments that register the agent with a code issued under the server key `server_key`;
/// the code goes to the command's standard input.
pub fn register_args(server_key: &str) -> Vec<String> {
    ["register", "--mode", "user", "--server-key", server_key]
        .map(str::to_owned)
        .to_vec()
}

/// The key fingerprint in the standard output of [`IDENTITY_ARGS`].
pub fn fingerprint_of(stdout: &[u8]) -> String {
    let json: serde_json::Value = serde_json::from_slice(stdout).unwrap_or_else(|e| {
        panic!(
            "ngr-agent identity printed no JSON ({e}): {}",
            String::from_utf8_lossy(stdout)
        )
    });
    json["fingerprint"]
        .as_str()
        .unwrap_or_else(|| panic!("the identity has no fingerprint: {json}"))
        .to_owned()
}

/// Writes the installation file in `home`: user mode, the server on the loopback `port`, and a
/// free `local_port` of the agent's own, which it returns, so that agents running side by side
/// do not take each other's approval listener (ADR-579).
pub fn install(home: &Path, port: u16) -> u16 {
    let local_port = free_port();
    let text = installation_file::text("user", &format!("http://127.0.0.1:{port}"));
    installation_file::write(home, &format!("{text}local_port = {local_port}\n"));
    local_port
}

/// Variables of the caller's environment that the agent, or a worker it starts, would act on and
/// that no caller means to hand over by inheritance: the browser tests' password, and what a
/// developer's shell may carry for fault injection, traces and other test setups. A caller that
/// wants one sets it on the command [`command`] returns.
const NOT_INHERITED: [&str; 6] = [
    "NGR_E2E_PASSWORD",
    "NGR_AGENT_CREDSTORE_DIR",
    "NGR_AGENT_NET_FAULT_FILE",
    "NGR_J2534_LONG_SIZE",
    "NGR_PDU_API_ROOT_FILE",
    "NGR_SIM_VCI_TRACE",
];

/// The agent executable `exe` with `args`, its installation file the one [`install`] wrote in
/// `home`, the plain-file key store and its state in `state`. It does not inherit the variables
/// of [`NOT_INHERITED`].
pub fn command(
    exe: &Path,
    args: &[impl AsRef<std::ffi::OsStr>],
    home: &Path,
    state: &Path,
) -> Command {
    let mut command = Command::new(exe);
    command
        .args(args)
        .env("HOME", home)
        .env("XDG_STATE_HOME", home.join("xdg"))
        .env("LOCALAPPDATA", home.join("local"))
        .env(installation_file::VAR, home.join("agent.toml"))
        .env("NGR_AGENT_KEY_STORE", "file")
        .env("NGR_AGENT_STATE_DIR", state);
    for name in NOT_INHERITED {
        command.env_remove(name);
    }
    command
}

/// An agent installation in a directory: the executable with its `workers` directory beside it,
/// which is where `connect` looks for workers, the simulator's definition and control
/// directories, and an empty configuration file.
#[derive(Debug)]
pub struct Layout {
    pub agent_exe: PathBuf,
    /// Where the caller writes the registration definition of the simulated VCI.
    pub definitions: PathBuf,
    pub control_dir: PathBuf,
    /// The configuration file `VCI_CONFIG_PATH` names.
    pub config: PathBuf,
}

impl Layout {
    /// Lays out `agent` and the J2534 worker `service`, built for the ABI of the library
    /// `sim_vci`, in `root`. The directories are made writable by their owner alone, whatever
    /// the umask.
    pub fn new(root: &Path, agent: &Path, service: &Path, sim_vci: &Path) -> Layout {
        let bin = root.join("bin");
        let workers = bin.join("workers");
        let definitions = root.join("definitions");
        let control_dir = root.join("control");
        for dir in [&bin, &definitions, &control_dir] {
            std::fs::create_dir_all(dir)
                .unwrap_or_else(|e| panic!("create {}: {e}", dir.display()));
        }
        let agent_exe = bin.join(format!("ngr-agent{}", std::env::consts::EXE_SUFFIX));
        if std::fs::hard_link(agent, &agent_exe).is_err() {
            std::fs::copy(agent, &agent_exe)
                .unwrap_or_else(|e| panic!("copy the agent {}: {e}", agent.display()));
        }
        let abi = worker_host::abi::detect_file(sim_vci)
            .unwrap_or_else(|e| panic!("{} has no known ABI: {e}", sim_vci.display()));
        sim_worker::install_worker(service, &workers, abi.name());
        for dir in [
            root,
            &bin,
            &workers,
            &workers.join(abi.name()),
            &definitions,
            &control_dir,
        ] {
            make_owner_only(dir);
        }
        let config = root.join("sim-vci.toml");
        std::fs::write(&config, "").unwrap_or_else(|e| panic!("write {}: {e}", config.display()));
        Layout {
            agent_exe,
            definitions,
            control_dir,
            config,
        }
    }

    /// Puts the simulators into the environment of the agent, which its workers inherit:
    /// `ecu_config` describes the simulated ECU and `ecu_state` is the file that keeps its state
    /// from one worker to the next.
    pub fn simulate(&self, command: &mut Command, ecu_config: &Path, ecu_state: &Path) {
        command
            .env("VCI_CONFIG_PATH", &self.config)
            .env("NGR_J2534_DEFINITION_DIR", &self.definitions)
            .env_remove("VCI_SERVICE_INSECURE_NO_AUTH")
            .env("NGR_SIM_ECU_CONFIG", ecu_config)
            .env("NGR_SIM_ECU_STATE", ecu_state)
            .env("NGR_SIM_VCI_CONTROL_DIR", &self.control_dir);
    }
}

/// Makes the process of `command` lead a process group of its own, which holds its workers, and
/// on Linux has the kernel kill it when the thread that starts it ends, so that a caller that is
/// killed leaves no agent behind (the workers end with their agent). A child whose parent has
/// ended before it could ask for that fails to start. Elsewhere it changes nothing.
#[cfg_attr(
    target_os = "linux",
    expect(
        unsafe_code,
        reason = "`pre_exec` asks the kernel to kill the child when its parent ends (ADR-502)"
    )
)]
pub fn in_own_group(command: &mut Command) {
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(command, 0);
    #[cfg(not(unix))]
    let _ = command;
    #[cfg(target_os = "linux")]
    let parent = libc::pid_t::try_from(std::process::id()).expect("a process ID fits in pid_t");
    // SAFETY: the closure makes a `prctl` and a `getppid` call, which are async-signal-safe, and
    // allocates nothing.
    #[cfg(target_os = "linux")]
    unsafe {
        std::os::unix::process::CommandExt::pre_exec(command, move || {
            if libc::prctl(
                libc::PR_SET_PDEATHSIG,
                libc::SIGKILL as libc::c_ulong,
                0,
                0,
                0,
            ) != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            // The signal is not sent for a parent that ended before the `prctl`.
            if libc::getppid() != parent {
                return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
}

/// How long [`Connected::stop`] waits for the agent to end after asking it to. The agent's
/// longest stop is 77 seconds (the total bound in `ngr-agent`'s `connect`), and this leaves a
/// margin over it.
#[cfg(unix)]
const STOP_LIMIT: std::time::Duration = std::time::Duration::from_secs(90);

/// A running `connect` started [`in_own_group`]. It is stopped when dropped.
#[derive(Debug)]
pub struct Connected {
    child: Child,
    /// Set when the agent has been reaped, after which neither it nor its group is signalled
    /// again: its ID, which is the group's too, may then belong to another process.
    end: Option<End>,
}

/// How a reaped agent ended.
#[derive(Debug, Clone, Copy)]
struct End {
    status: Option<ExitStatus>,
    /// Whether it was still running when it was killed.
    killed: bool,
}

impl Connected {
    /// `child` must lead its process group ([`in_own_group`]) and must not have been reaped.
    pub fn new(child: Child) -> Connected {
        Connected { child, end: None }
    }

    /// How the agent ended, if it has. When it is first seen to have ended, what is left of its
    /// group is killed.
    pub fn status(&mut self) -> Option<ExitStatus> {
        if self.end.is_none() && self.has_ended().expect("ask whether the agent has ended") {
            self.end();
        }
        self.end.and_then(|end| end.status)
    }

    /// Asks the agent to stop (SIGTERM; elsewhere a kill), waits for it, kills it when it does
    /// not end in time, and kills whatever is left of its group. Returns how the agent ended, or
    /// `None` when it had to be killed. It does not panic, so that a drop during a panic still
    /// ends the processes.
    pub fn stop(&mut self) -> Option<ExitStatus> {
        if self.end.is_none() {
            #[cfg(unix)]
            if !self.has_ended().unwrap_or(false) {
                self.ask_to_stop();
            }
            self.end();
        }
        self.end
            .filter(|end| !end.killed)
            .and_then(|end| end.status)
    }

    /// Whether the agent has ended. On Unix it is left unreaped, so that its group can still be
    /// signalled.
    fn has_ended(&mut self) -> std::io::Result<bool> {
        #[cfg(unix)]
        return crate::process::has_exited(&self.child);
        #[cfg(not(unix))]
        return self.child.try_wait().map(|status| status.is_some());
    }

    /// Kills the agent's group, and the agent if it still runs, and then reaps it. Only for an
    /// agent that has not been reaped by an earlier call.
    fn end(&mut self) {
        let killed = !self.has_ended().unwrap_or(false);
        #[cfg(unix)]
        crate::process::kill_group(&self.child);
        if killed {
            let _ = self.child.kill();
        }
        self.end = Some(End {
            status: self.child.wait().ok(),
            killed,
        });
    }
}

#[cfg(unix)]
impl Connected {
    /// Sends the agent SIGTERM and waits up to [`STOP_LIMIT`] for it to end.
    fn ask_to_stop(&mut self) {
        crate::process::send_sigterm(&self.child);
        let deadline = std::time::Instant::now() + STOP_LIMIT;
        while std::time::Instant::now() < deadline && !self.has_ended().unwrap_or(false) {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}

impl Drop for Connected {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::io::{BufRead, BufReader, Read};
    use std::process::{ChildStdout, Command, Stdio};

    use super::{Connected, in_own_group};

    /// Starts `script` in a group of its own and returns it with its standard output.
    fn start(script: &str) -> (Connected, BufReader<ChildStdout>) {
        let mut command = Command::new("sh");
        command.args(["-c", script]).stdout(Stdio::piped());
        in_own_group(&mut command);
        let mut child = command.spawn().unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        assert_eq!(line, "started\n");
        (Connected::new(child), output)
    }

    /// Fails unless every process holding the pipe behind `output` ends.
    fn assert_group_gone(mut output: BufReader<ChildStdout>) {
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut rest = Vec::new();
            sender.send(output.read_to_end(&mut rest).map(|_| rest))
        });
        let rest = receiver
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("the grandchild is gone")
            .unwrap();
        assert!(rest.is_empty());
    }

    /// Stopping the agent ends what it started too: a grandchild that outlives its parent keeps
    /// the pipe open, so the pipe ends only once it is gone.
    #[test]
    fn stop_ends_the_whole_group() {
        // The background `sleep` ignores SIGTERM, so only the group's kill ends it.
        let (mut agent, output) =
            start("trap 'exit 0' TERM; (trap '' TERM; exec sleep 60) & echo started; wait");
        let status = agent.stop().expect("the shell ends on SIGTERM");
        assert!(status.success(), "{status}");
        assert_group_gone(output);
    }

    /// An agent that ends by itself takes its group with it once its end is seen, and a later
    /// stop still tells how it ended.
    #[test]
    fn an_agent_that_ended_by_itself_leaves_no_group() {
        let (mut agent, output) = start("sleep 60 & echo started; exit 3");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let status = loop {
            if let Some(status) = agent.status() {
                break status;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the shell did not end"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        assert_eq!(status.code(), Some(3));
        assert_group_gone(output);
        assert_eq!(agent.stop(), Some(status));
    }
}
