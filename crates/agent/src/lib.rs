//! Agent (design 3.3): runs IR procedures against a worker.
//!
//! - [`launch`]: launching the worker that matches a VCI library's ABI (7.3)
//! - [`artifact`]: the flash artifact a job's `FlashBlock` reads its blocks from (ADR-336)
//! - [`client`]: the worker client as a trait, so the hardware harness can guard a job's calls (ADR-334)
//! - [`comm_log`]: the log of a job's communication, kept beside its journal (design 8.11, ADR-346,
//!   ADR-347)
//! - [`log_upload`]: what the agent does with a request for a job's communication log (design 8.11,
//!   ADR-508)
//! - [`logging`]: the agent's operational log, its `tracing` subscriber (design 12.2, ADR-348)
//! - [`control`]: the control channel session library: the exchange, the upgrade and the
//!   keepalive loop that connect the agent to the server (design 5.2, 5.3, 14.1, ADR-466, ADR-471)
//! - [`deadline`]: the device clock and the persisted highest issue time a job's start deadline is
//!   judged against (design 5.3, ADR-486)
//! - [`connect`]: the flow of `ngr-agent connect`: the record, the key and its retry, the session
//!   until a stop signal (design 5.3, ADR-471)
//! - [`service`]: `ngr-agent connect --service`: the service control manager's side of the command
//!   (design 6.5)
//! - [`link`]: the communication link a job runs on, set up through the worker's D-PDU API
//!   before the procedure starts
//! - [`host`]: [`diag_ir::DiagHost`] on top of the worker gRPC client
//! - [`identification`]: the identification job's plan, its checks and the endpoints it derives (ADR-395)
//! - [`fetch`]: the download leg: a job's documents, artifacts and identification plan from the
//!   object store into the object cache (design 14.3, ADR-497, ADR-600)
//! - [`identity`]: the agent's key in a named-secret store, created once under a lock (design 6.4,
//!   ADR-459, ADR-460)
//! - [`installation`]: the installation file `agent.toml`, what the installation decides for this
//!   device (design 6.2, 6.7, ADR-494)
//! - [`registration`]: the agent's initial registration with the server, and its record (design 6.4,
//!   ADR-463, ADR-470)
//! - [`uploader`]: the data channel client: the four upload routes and the part URL's host rule
//!   (design 5.2, 5.4, ADR-493)
//! - [`server_http`]: the HTTP/1 client for the agent's calls to the server (ADR-470)
//! - [`state`]: where the agent keeps its state for each operating mode (design 6.2, ADR-460)
//! - [`upload_ledger`]: the durable list of results and communication logs the server has not yet
//!   received (design 5.2, ADR-493)
//! - [`instruction`]: the gate that verifies a signed job instruction (design 5.3, 11.1, ADR-461)
//! - [`offline_kit`]: the gate that opens a signed offline kit and judges it whole, and the store
//!   of the held kit and its run count (design 5.7.2, ADR-593, ADR-594), and the handling of a
//!   kit delivered over the control channel (ADR-612)
//! - [`inputs`]: the runtime inputs and service fields a restart reads (ADR-229, ADR-245)
//! - [`journal`]: the write-job journal a restart resumes from (ADR-244)
//! - [`restart`]: how a job whose journal exists goes on (ADR-253, ADR-255)
//! - [`guards`]: the per-VCI lock, the reprogramming slot and the per-vehicle lock (ADR-256,
//!   ADR-262)
//! - [`vci_shell`]: the shell a job runs its VCI in: the VCI's lookup by name, its locks, its worker
//!   (design 5.3, 8.8.1, ADR-397, ADR-511)
//! - [`policy`]: which requests the runner may send (read-only, except on the simulator in a debug build)
//! - [`runner`]: runs a [`diag_ir::Program`] to its end on a link
//! - [`document`]: the variant's document a job's program decodes responses with (ADR-316)
//! - [`send_receive`]: what the generic send-receive's answer is matched against (ADR-321, ADR-322)
//!
//! The contract between the VM and the worker (what `ServiceRequest` sends, what comes back,
//! deadlines, the sync/async bridge) is ADR-235.

mod answer_proof;
pub mod artifact;
pub mod capabilities;
pub mod client;
pub mod comm_log;
pub mod connect;
pub mod control;
mod controls;
mod data_token;
pub mod deadline;
pub mod document;
pub mod fetch;
mod frame_file;
pub mod guards;
pub mod host;
pub mod identification;
pub mod identity;
pub mod inputs;
pub mod installation;
pub mod instruction;
pub mod intake;
pub mod job_report;
pub mod journal;
mod journaling;
mod keep_alive;
pub mod launch;
pub mod link;
pub mod log_upload;
pub mod logging;
pub mod offline_kit;
pub mod on_site_decisions;
mod operator_policy;
mod oplog;
pub mod outbox;
pub mod outcome_record;
pub mod policy;
pub mod received_jobs;
pub mod registration;
pub mod restart;
pub mod result_json;
pub mod resume_attempts;
pub mod runner;
pub mod send_receive;
pub mod server_http;
pub mod service;
#[cfg(windows)]
mod session_end;
pub mod state;
#[cfg(test)]
mod test_log;
pub mod upload_ledger;
pub mod uploader;
pub mod vci_shell;

pub use artifact::Artifact;
pub use client::{ExitHow, WorkerApi, WorkerExit, WorkerSource, WorkerStatus};
pub use comm_log::{
    CommLog, CommLogIncomplete, CommLogSetup, CommLogStatus, VciFacts, VciMargins, run_key,
};
pub use document::JobDocument;
pub use host::{HostError, Timings, WorkerHost};
pub use journal::Vin;
pub use journaling::JournalSetup;
pub use link::{Link, LinkConfig};
pub use runner::{
    Job, JobError, JobLimits, JobRun, check_job, check_program, resume_program_journaled,
    run_program, run_program_journaled,
};
