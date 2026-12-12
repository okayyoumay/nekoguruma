//! `hw_web_api_acquisition` (design 13.5, ADR-514, ADR-515): on the stand-in ECU or a bench ECU,
//! an acquisition created through the Web API of a local-profile server runs on the profile's VCI
//! through the agent's control-channel session, and its result is stored.
//!
//! The check identifies the ECU's variant among the profile's definition (`[read]`) as
//! `hw_t2_t3_read` does, on the guarded client, and refuses a definition whose read procedure
//! writes before it sends anything. It then starts what a deployment runs:
//!
//! - the `ngr-server` binary over a throwaway PostgreSQL, with the pinned RustFS as its object
//!   server (`ngr-server-harness`);
//! - a local user, added with `ngr-server user add`, who logs in through the Web API;
//! - the agent, registered with `ngr-agent register` and a code issued with
//!   `ngr-server registration-code`, whose control-channel session runs in this process
//!   (`agent::connect::run_with`) on a worker supply that hands every job the guarded client.
//!
//! The user stores the identified variant's document and creates an acquisition naming it; the
//! check waits until the job has completed and its result object is stored. Every request the
//! job makes goes through the guard, as a direct check's does.
//!
//! The agent's session reads its state directory, key store and installation file from this
//! process's environment: the caller sets [`agent_environment`] before any other thread starts.

use std::ffi::OsString;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use agent::comm_log::VciFacts;
use agent::launch::Api;
use agent::vci_shell::{Supplied, VciLookup, VciRoute, VciShellError, WorkerSupply};
use ngr_server_harness::http::{document_name, login, post_job, put_document};
use ngr_server_harness::postgres::{TestPostgres, random_password};
use ngr_server_harness::process::{KillOnDrop, wait_output};
use ngr_server_harness::server::ServerBinary;
use worker_host::service::OperatingMode;

use super::t2_t3_read::{CheckError, Documents, identify, refuse_writes};
use crate::guard::GuardedClient;

/// How long one step waits: a command, the server's start, a job's end.
const LIMIT: Duration = Duration::from_secs(60);

/// The installation file's variable (`agent::installation`).
const INSTALLATION_VAR: &str = "NGR_AGENT_INSTALLATION_FILE";

/// The programs the check runs: the server, its object server and the agent.
#[derive(Debug, Clone)]
pub struct Binaries {
    pub server: PathBuf,
    /// The object server the server starts as its child: the pinned RustFS.
    pub object_server: PathBuf,
    pub agent: PathBuf,
}

/// What the check found.
#[derive(Debug)]
pub struct AcquisitionOutcome {
    /// The variant the ECU was identified as, whose document the acquisition named.
    pub variant: String,
    /// The job the Web API created.
    pub job_id: String,
}

/// The variables the agent's session reads, all below `work`: the home, the state directory and
/// the file key store of a debug agent (ADR-460), and the installation file. The caller sets
/// them before any other thread starts; `run` uses the same paths.
pub fn agent_environment(work: &Path) -> Vec<(&'static str, OsString)> {
    let home = work.join("agent-home");
    vec![
        ("HOME", home.clone().into()),
        ("XDG_STATE_HOME", home.join("xdg").into()),
        ("LOCALAPPDATA", home.join("local").into()),
        (INSTALLATION_VAR, home.join("agent.toml").into()),
        ("NGR_AGENT_KEY_STORE", "file".into()),
        (agent::state::STATE_DIR_VAR, work.join("agent-state").into()),
    ]
}

/// The harness's supply: every job runs on the guarded client, which the check keeps and ends.
struct Guarded {
    client: GuardedClient,
    facts: VciFacts,
}

impl WorkerSupply for Guarded {
    type Source = GuardedClient;

    async fn supply(
        &self,
        _vci: &str,
        _route: &VciRoute,
        _mode: OperatingMode,
    ) -> Result<Supplied<GuardedClient>, VciShellError> {
        // A job the harness runs takes the VCI's margins from the profile (design 13.5).
        Ok(Supplied::not_owned(self.client.clone(), self.facts)
            .with_margins(self.client.vci_margins()))
    }
}

/// Every VCI a job names is the check's, with its locks in the check's directory.
struct OneVci {
    api: Api,
    locks: PathBuf,
}

impl VciLookup for OneVci {
    fn find(&self, _vci: &str) -> Result<VciRoute, VciShellError> {
        Ok(VciRoute {
            api: self.api,
            workers: PathBuf::from("the-supply-gives-the-worker"),
            locks: self.locks.clone().into(),
        })
    }
}

/// Runs the check on `client`, whose device's facts are `facts`, with the candidate variants
/// `documents` (`t2_t3_read::convert` of the profile's `[read]`); the job names the VCI `vci`.
/// `work` is the check's directory, whose agent variables the caller has set
/// ([`agent_environment`]).
pub async fn run(
    client: &GuardedClient,
    facts: VciFacts,
    documents: &Documents,
    vci: &str,
    binaries: &Binaries,
    work: &Path,
) -> Result<AcquisitionOutcome, CheckError> {
    refuse_writes(documents)?;
    let variant = identify(client, documents, work).await?;
    let (name, document) = &documents[variant];
    let failed = |error: String| CheckError::Job {
        job: format!("{name} acquisition"),
        error,
    };

    // The server and who uses it, through the binaries' own commands.
    let pg = TestPostgres::start();
    let server_dir = work.join("server");
    std::fs::create_dir_all(&server_dir).map_err(|e| failed(format!("{e}")))?;
    let server = ServerBinary::new(&binaries.server, &binaries.object_server);
    let (child, port, _) = server.start_with(&server_dir, &pg, LIMIT, |_| {});
    let _server = KillOnDrop::new(child);
    let config = server_dir.join("ngr-server.toml");
    let password = random_password();
    server.add_user(
        &config,
        "hw-check",
        "Hardware check",
        &["worker"],
        &password,
    );
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let cookie = login(addr, "hw-check", &password).await;
    let agent_id = register(binaries, &server, &config, port, work, &pg)
        .await
        .map_err(failed)?;
    let reply = put_document(addr, &cookie, document).await;
    if reply.status / 100 != 2 {
        return Err(failed(format!(
            "the document was not stored: {} {}",
            reply.head, reply.body
        )));
    }

    // The agent's session, in this process, on the guarded client.
    let installed = agent::installation::read_installed()
        .map_err(|e| failed(format!("the installation file: {e}")))?;
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let session = tokio::spawn({
        let supply = Arc::new(Guarded {
            client: client.clone(),
            facts,
        });
        let lookup: Arc<dyn VciLookup + Send + Sync> = Arc::new(OneVci {
            api: facts.api,
            locks: work.join("agent-locks"),
        });
        let origin = installed.server().clone();
        let report =
            agent::capabilities::supplied(OperatingMode::User, &[(vci.to_owned(), facts.api)]);
        async move {
            agent::connect::run_with(
                OperatingMode::User,
                &origin,
                async {
                    let _ = stopped.await;
                },
                supply,
                lookup,
                report,
            )
            .await
        }
    });

    let body = serde_json::json!({
        "kind": "acquire",
        "agentId": agent_id,
        "vciId": vci,
        "irDigests": [document_name(document)],
    })
    .to_string();
    let reply = post_job(addr, &cookie, "hw-web-api-acquisition", &body).await;
    let job_id = serde_json::from_str::<serde_json::Value>(&reply.body)
        .ok()
        .and_then(|body| body["jobId"].as_str().map(str::to_owned))
        .filter(|_| reply.status == 202)
        .ok_or_else(|| {
            failed(format!(
                "the job was not created: {} {}",
                reply.head, reply.body
            ))
        })?;
    // A session that ends before the job does says why, rather than the wait running out.
    let mut session = session;
    let ended = tokio::select! {
        ended = until_stored(&pg, &job_id) => ended,
        early = &mut session => {
            return Err(failed(match early {
                Ok(Ok(())) => "the agent's session ended before the job did".to_owned(),
                Ok(Err(error)) => format!("the agent's session ended: {error}"),
                Err(error) => format!("the agent's session panicked: {error}"),
            }));
        }
    };

    let _ = stop.send(());
    let session = tokio::time::timeout(LIMIT, session).await;
    ended.map_err(failed)?;
    match session {
        Ok(Ok(Ok(()))) => {}
        Ok(Ok(Err(error))) => return Err(failed(format!("the agent's session ended: {error}"))),
        Ok(Err(error)) => return Err(failed(format!("the agent's session panicked: {error}"))),
        Err(_) => return Err(failed("the agent's session did not stop".to_owned())),
    }
    Ok(AcquisitionOutcome {
        variant: name.clone(),
        job_id,
    })
}

/// Registers the agent with the server on `port`: its installation file, its key, a code issued
/// for it, and `ngr-agent register`. Returns the agent's ID.
async fn register(
    binaries: &Binaries,
    server: &ServerBinary,
    config: &Path,
    port: u16,
    work: &Path,
    pg: &TestPostgres,
) -> Result<String, String> {
    let home = work.join("agent-home");
    std::fs::create_dir_all(&home).map_err(|e| format!("the agent's home: {e}"))?;
    std::fs::create_dir_all(work.join("agent-state"))
        .map_err(|e| format!("the agent's state directory: {e}"))?;
    write_installation(work, &home, port).map_err(|e| format!("the installation file: {e}"))?;
    let identity = agent_command(&binaries.agent, &["identity", "--mode", "user"], "")?;
    let identity: serde_json::Value = serde_json::from_slice(&identity)
        .map_err(|e| format!("`ngr-agent identity` printed no JSON: {e}"))?;
    let fingerprint = identity["fingerprint"]
        .as_str()
        .ok_or("`ngr-agent identity` printed no fingerprint")?;
    let issued = server.registration_code(config, "hw-check", "Hardware check", fingerprint);
    agent_command(
        &binaries.agent,
        &[
            "register",
            "--mode",
            "user",
            "--server-key",
            &issued.server_key_id,
        ],
        &format!("{}\n", issued.code),
    )?;
    Ok(pg.scalar("SELECT id FROM agents").await)
}

/// A distribution root no package is signed with: the check installs nothing, and the agent's
/// session reads only the installation file's mode and server (design 6.7, ADR-494).
const DISTRIBUTION_ROOT_PEM: &str = "-----BEGIN PUBLIC KEY-----\n\
MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAExLXdhtCUjjaq8kjf/fUG8XOSJd4E\n\
dc8H7X7vfRj2bz8YsntyWK78zZpqNeKMW11GF6o1CoOFXy10hm6T5evbaw==\n\
-----END PUBLIC KEY-----\n";

/// Writes the agent's installation file `agent.toml` in `home`, below `work`: user mode and the
/// server on `port`. The agent refuses the file when it, or a directory above it, can be written
/// by others (design 7.2), so `work` and `home` lose their group and other write bits and the
/// file is made 0644, whatever the umask.
fn write_installation(work: &Path, home: &Path, port: u16) -> std::io::Result<()> {
    let path = home.join("agent.toml");
    std::fs::write(
        &path,
        format!(
            "mode = \"user\"\nserver_url = \"http://127.0.0.1:{port}\"\n\
             distribution_root_pem = \"\"\"\n{DISTRIBUTION_ROOT_PEM}\"\"\"\n"
        ),
    )?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for dir in [work, home] {
            let mode = std::fs::metadata(dir)?.permissions().mode();
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode & !0o022))?;
        }
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))?;
    }
    #[cfg(not(unix))]
    let _ = work;
    Ok(())
}

/// Runs `ngr-agent <args>` with `input` on its standard input, at most [`LIMIT`], and returns its
/// standard output, or why it failed.
fn agent_command(exe: &Path, args: &[&str], input: &str) -> Result<Vec<u8>, String> {
    let mut child = Command::new(exe)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("`ngr-agent {args:?}` did not start: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        use std::io::Write;
        let _ = stdin.write_all(input.as_bytes());
    }
    let output = wait_output(child, LIMIT);
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(format!(
            "`ngr-agent {args:?}` failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ))
    }
}

/// Waits until the job has completed and its result object is stored, or says how it ended
/// otherwise.
async fn until_stored(pg: &TestPostgres, job: &str) -> Result<(), String> {
    let deadline = Instant::now() + LIMIT;
    loop {
        let row = pg
            .scalar(&format!(
                "SELECT j.state || '|' || COALESCE(j.failure_code, '-') || '|' || \
                 COALESCE(j.failure_detail, '-') || '|' || COALESCE(o.state, '-') \
                 FROM jobs j LEFT JOIN job_objects o \
                 ON o.job_id = j.id AND o.kind = 'result' AND o.state <> 'failed' \
                 WHERE j.id = '{job}'::uuid"
            ))
            .await;
        let parts: Vec<&str> = row.splitn(4, '|').collect();
        match parts.as_slice() {
            ["completed", _, _, "finished"] => return Ok(()),
            [state, code, detail, _]
                if matches!(
                    *state,
                    "failed"
                        | "preconditionFailed"
                        | "needsOnSiteRecovery"
                        | "cancelled"
                        | "expired"
                ) =>
            {
                return Err(format!(
                    "the job ended as {state}: failure code {code}, detail {detail}"
                ));
            }
            _ => {}
        }
        if Instant::now() > deadline {
            return Err(format!(
                "the job did not complete with its result stored within {LIMIT:?}: {row}"
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
