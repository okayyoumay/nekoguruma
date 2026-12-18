//! `ngr-agent connect --service`, `identity --service` and `register --service`: the Windows
//! service control manager's side of the commands (design 6.5, 6.7).
//!
//! A command's own flow ([`crate::connect`], the key, the registration) is the same under the
//! manager and in a console; this module holds what the manager adds:
//!
//! - [`ServiceCommand`]: which command runs as the service. `connect` is the service's session,
//!   which the manager stops; `identity` and `register` are one-shot runs the installer starts
//!   under the service's own account, which accept no stop.
//! - [`Machine`]: the phase of the service (running, stopping, stopped; forward only) and the
//!   writers of its status, behind a [`StatusSink`] so the rules are the same on every platform.
//!   The status goes out in three places and nowhere else: [`Machine::start`] (running),
//!   [`Machine::control`] on the first stop request (stop pending), and [`Machine::finish`] (stopped,
//!   last). The first two hold the machine's lock across the phase change and the write;
//!   `finish` changes the phase under the lock and writes after releasing it, so the stop-pending
//!   write, which completes under the lock, always comes before it.
//! - [`exit_rule`]: the exit status a stopped service reports.
//! - [`output`]: the file a one-shot run writes its result to, in place of standard output.
//! - [`event_record`]: the event log record of a non-zero exit status.
//! - on Windows, [`dispatch`], which hands the thread to the manager and runs the command in the
//!   service's own thread, with the stop future the manager's stop and pre-shutdown requests
//!   resolve.
//!
//! A stop request is level-triggered: the future resolves also for a request made before anything
//! polled it.

use std::io;
use std::pin::Pin;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::watch;

pub mod output;

/// The stop a command waits for, as the service gives it.
pub type StopFuture = Pin<Box<dyn Future<Output = ()> + Send>>;

/// The wait hint of the stop-pending status: how long the manager waits for the service to report
/// a change before it takes the service as hung. It covers the longest stop
/// ([`crate::connect`] asserts that).
pub const STOP_WAIT_HINT: Duration = Duration::from_secs(120);

/// A command that can run as the service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceCommand {
    /// `connect`: the service's session, until the manager stops it.
    Connect,
    /// `identity`: one run that creates or reads the service account's key.
    Identity,
    /// `register`: one run that registers the service account's key.
    Register,
}

impl ServiceCommand {
    /// The command's name on the command line.
    pub fn name(self) -> &'static str {
        match self {
            ServiceCommand::Connect => "connect",
            ServiceCommand::Identity => "identity",
            ServiceCommand::Register => "register",
        }
    }

    /// Whether the service accepts the manager's stop and pre-shutdown requests while it runs.
    /// A one-shot run accepts none: it ends by itself within its own bounds, and a registration
    /// stopped half-way could be stored at the server and not here.
    pub fn accepts_stop(self) -> bool {
        self == ServiceCommand::Connect
    }
}

/// Which command the arguments (without the program name) run as the service: the command is
/// `connect`, `identity` or `register` and a later argument is `--service`. The binary decides
/// this before it reads anything, so that nothing that can fail runs before the manager has the
/// process.
pub fn asks_for_service<I>(args: I) -> Option<ServiceCommand>
where
    I: IntoIterator,
    I::Item: AsRef<std::ffi::OsStr>,
{
    let mut args = args.into_iter();
    let command = match args.next()?.as_ref().to_str()? {
        "connect" => ServiceCommand::Connect,
        "identity" => ServiceCommand::Identity,
        "register" => ServiceCommand::Register,
        _ => return None,
    };
    args.any(|arg| arg.as_ref() == "--service")
        .then_some(command)
}

/// What a stopped service reports as its exit code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoppedExit {
    /// No error.
    Success,
    /// A service-specific code, which the installer's recovery actions restart on.
    Specific(u32),
}

/// The exit code of a stopped service for `command`'s exit `status`.
///
/// For `connect` only a status of 3 (the agent cannot run for now, which a restart may clear) is
/// reported as an error, and only when the manager did not ask for the stop: a requested stop
/// never restarts the service, and the recovery actions restart nothing else.
///
/// A one-shot run reports every status other than 0 as that service-specific code, which the
/// installer reads back; the installer keeps the recovery actions off while it runs one.
pub fn exit_rule(command: ServiceCommand, status: u8, stop_accepted: bool) -> StoppedExit {
    match command {
        ServiceCommand::Connect if status == 3 && !stop_accepted => StoppedExit::Specific(3),
        ServiceCommand::Connect => StoppedExit::Success,
        ServiceCommand::Identity | ServiceCommand::Register if status == 0 => StoppedExit::Success,
        ServiceCommand::Identity | ServiceCommand::Register => {
            StoppedExit::Specific(u32::from(status))
        }
    }
}

/// What the status sink is told to report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Running, accepting the manager's stop and pre-shutdown requests when the flag says so.
    Running { accepts_stop: bool },
    /// Stopping, accepting nothing more, with [`STOP_WAIT_HINT`].
    StopPending,
    /// Stopped, with the exit code.
    Stopped(StoppedExit),
}

/// Where the status goes: the manager's status call on Windows.
pub trait StatusSink {
    /// Reports `status`. A failure is logged by the caller; the service goes on.
    fn report(&self, status: Status) -> io::Result<()>;
}

/// A control request of the manager, as the service sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    Stop,
    Preshutdown,
    Interrogate,
    /// Any other request, which the service does not implement.
    Other,
}

/// What the handler answers the manager.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    NoError,
    NotImplemented,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Before the first status: the manager delivers no stop yet.
    Starting,
    Running,
    /// A stop request was accepted.
    Stopping,
    Stopped,
}

/// The service's phase and its status writers.
#[derive(Debug)]
pub struct Machine<S> {
    command: ServiceCommand,
    phase: Mutex<Phase>,
    sink: S,
    stop: watch::Sender<bool>,
}

impl<S: StatusSink> Machine<S> {
    pub fn new(command: ServiceCommand, sink: S) -> Self {
        Machine {
            command,
            phase: Mutex::new(Phase::Starting),
            sink,
            stop: watch::Sender::new(false),
        }
    }

    pub fn sink(&self) -> &S {
        &self.sink
    }

    /// Reports the service as running (once, first).
    pub fn start(&self) {
        let mut phase = self.lock();
        if *phase != Phase::Starting {
            return;
        }
        *phase = Phase::Running;
        self.write(Status::Running {
            accepts_stop: self.command.accepts_stop(),
        });
    }

    /// Answers a control request. The first stop or pre-shutdown request while the service runs
    /// reports stop pending and then resolves the stop future; a later one, and a request before
    /// the service runs, changes nothing. A one-shot run, which accepts no stop, answers that it
    /// does not implement one.
    pub fn control(&self, control: Control) -> Answer {
        match control {
            Control::Interrogate => Answer::NoError,
            Control::Stop | Control::Preshutdown if !self.command.accepts_stop() => {
                Answer::NotImplemented
            }
            Control::Stop | Control::Preshutdown => {
                let mut phase = self.lock();
                if *phase == Phase::Running {
                    *phase = Phase::Stopping;
                    self.write(Status::StopPending);
                    self.stop.send_replace(true);
                }
                Answer::NoError
            }
            Control::Other => Answer::NotImplemented,
        }
    }

    /// The future that resolves once a stop request was accepted, also when it was before the
    /// call. It never resolves for a closed channel.
    pub fn stop_future(&self) -> StopFuture {
        let mut requested = self.stop.subscribe();
        Box::pin(async move {
            if requested.wait_for(|stop| *stop).await.is_err() {
                std::future::pending::<()>().await;
            }
        })
    }

    /// Reports the service as stopped, with the exit code [`exit_rule`] gives for `status` (once,
    /// last). The phase changes under the lock and the write follows it: the control handler may
    /// have to answer the manager while the manager waits on this call, so the lock is not held
    /// across the write. A stop request's stop-pending write is complete before the lock is free
    /// for this call, so it still comes first.
    pub fn finish(&self, status: u8) {
        let stopped = {
            let mut phase = self.lock();
            if *phase == Phase::Stopped {
                return;
            }
            let stop_accepted = *phase == Phase::Stopping;
            *phase = Phase::Stopped;
            Status::Stopped(exit_rule(self.command, status, stop_accepted))
        };
        self.write(stopped);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Phase> {
        // The phase is a plain value that every writer sets whole, so a panic elsewhere leaves
        // it valid.
        self.phase.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self, status: Status) {
        if let Err(error) = self.sink.report(status) {
            tracing::error!(?status, %error, "the service status could not be reported");
        }
    }
}

/// How serious an event log record is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventKind {
    Error,
    Warning,
}

/// The event log record of an exit status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventRecord {
    /// The event ID: the exit status.
    pub id: u32,
    pub kind: EventKind,
    /// Fixed words and the number; never the text of the error, since the event log may be
    /// forwarded (ADR-348 item 6).
    pub text: String,
}

/// The event log record for `command`'s exit `status`; none for 0. A status of 3 (a retry may
/// clear it) is a warning, every other status an error.
pub fn event_record(command: ServiceCommand, status: u8) -> Option<EventRecord> {
    if status == 0 {
        return None;
    }
    Some(EventRecord {
        id: u32::from(status),
        kind: if status == 3 {
            EventKind::Warning
        } else {
            EventKind::Error
        },
        text: format!(
            "ngr-agent {} ended with exit status {status}; see the agent's log",
            command.name()
        ),
    })
}

#[cfg(windows)]
pub use scm::{DispatchError, dispatch};

#[cfg(windows)]
mod scm {
    use std::ffi::{OsStr, OsString};
    use std::io;
    use std::sync::atomic::{AtomicU8, Ordering};
    use std::sync::{Mutex, OnceLock};

    use windows_service::service::{
        ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus,
        ServiceType,
    };
    use windows_service::service_control_handler::{
        self, ServiceControlHandlerResult, ServiceStatusHandle,
    };
    use windows_service::{define_windows_service, service_dispatcher};
    use windows_sys::Win32::Foundation::ERROR_FAILED_SERVICE_CONTROLLER_CONNECT;

    use super::{
        Answer, Control, EventKind, EventRecord, Machine, ServiceCommand, Status, StatusSink,
        StopFuture, StoppedExit, event_record,
    };

    /// The command the service runs: it gets the stop future and returns the exit status.
    pub type Body = fn(StopFuture) -> u8;

    /// Why [`dispatch`] gave no exit status.
    #[derive(Debug, thiserror::Error)]
    pub enum DispatchError {
        /// The process was not started by the service control manager.
        #[error("the process was not started by the service control manager")]
        OutsideManager,
        #[error("the service control dispatcher failed")]
        Failed(#[source] windows_service::Error),
    }

    /// The status calls of the service's handle.
    #[derive(Debug, Default)]
    pub struct ScmSink {
        handle: OnceLock<ServiceStatusHandle>,
    }

    impl StatusSink for ScmSink {
        fn report(&self, status: Status) -> io::Result<()> {
            let handle = self
                .handle
                .get()
                .ok_or_else(|| io::Error::other("the service has no status handle"))?;
            let (current_state, controls_accepted, exit_code, checkpoint, wait_hint) = match status
            {
                Status::Running { accepts_stop } => (
                    ServiceState::Running,
                    if accepts_stop {
                        ServiceControlAccept::STOP | ServiceControlAccept::PRESHUTDOWN
                    } else {
                        ServiceControlAccept::empty()
                    },
                    ServiceExitCode::NO_ERROR,
                    0,
                    std::time::Duration::ZERO,
                ),
                Status::StopPending => (
                    ServiceState::StopPending,
                    ServiceControlAccept::empty(),
                    ServiceExitCode::NO_ERROR,
                    1,
                    super::STOP_WAIT_HINT,
                ),
                Status::Stopped(exit) => (
                    ServiceState::Stopped,
                    ServiceControlAccept::empty(),
                    match exit {
                        StoppedExit::Success => ServiceExitCode::NO_ERROR,
                        StoppedExit::Specific(code) => ServiceExitCode::ServiceSpecific(code),
                    },
                    0,
                    std::time::Duration::ZERO,
                ),
            };
            handle
                .set_service_status(ServiceStatus {
                    service_type: ServiceType::OWN_PROCESS,
                    current_state,
                    controls_accepted,
                    exit_code,
                    checkpoint,
                    wait_hint,
                    process_id: None,
                })
                .map_err(io::Error::other)
        }
    }

    // The manager frees the handler after the first stop request and calls it for later requests,
    // so the handler is a function that captures nothing and reads these statics.
    static MACHINE: OnceLock<Machine<ScmSink>> = OnceLock::new();
    static BODY: OnceLock<(ServiceCommand, Body)> = OnceLock::new();
    static EXIT: AtomicU8 = AtomicU8::new(1);
    /// Serializes [`dispatch`], which the statics allow once per process.
    static DISPATCHING: Mutex<()> = Mutex::new(());

    // `windows-service` rebuilds the boxed handler with `Box::from_raw` on every stop, shutdown
    // and pre-shutdown request, and goes on using the pointer for later requests. That is sound
    // only for a handler that is a zero-sized function item with nothing to free or read.
    const _: () = assert!(
        std::mem::size_of_val(&handle_control) == 0,
        "the control handler must be a zero-sized function item"
    );

    define_windows_service!(ffi_service_main, service_main);

    /// Hands the process to the service control manager and runs `body`, the service's
    /// `command`, until it ends. Returns the command's exit status once the manager has the
    /// service stopped; [`DispatchError::OutsideManager`] when the process was not started as a
    /// service.
    pub fn dispatch(command: ServiceCommand, body: Body) -> Result<u8, DispatchError> {
        let _once = DISPATCHING.lock().unwrap_or_else(|e| e.into_inner());
        assert!(
            BODY.set((command, body)).is_ok(),
            "the service dispatcher was started twice in one process"
        );
        match service_dispatcher::start("", ffi_service_main) {
            Ok(()) => Ok(EXIT.load(Ordering::SeqCst)),
            Err(windows_service::Error::Winapi(error))
                if error.raw_os_error()
                    == i32::try_from(ERROR_FAILED_SERVICE_CONTROLLER_CONNECT).ok() =>
            {
                Err(DispatchError::OutsideManager)
            }
            Err(error) => Err(DispatchError::Failed(error)),
        }
    }

    fn handle_control(control: ServiceControl) -> ServiceControlHandlerResult {
        let Some(machine) = MACHINE.get() else {
            return ServiceControlHandlerResult::NotImplemented;
        };
        let control = match control {
            ServiceControl::Stop => Control::Stop,
            ServiceControl::Preshutdown => Control::Preshutdown,
            ServiceControl::Interrogate => Control::Interrogate,
            _ => Control::Other,
        };
        match machine.control(control) {
            Answer::NoError => ServiceControlHandlerResult::NoError,
            Answer::NotImplemented => ServiceControlHandlerResult::NotImplemented,
        }
    }

    /// The service's entry point, on a thread of the manager's. `arguments[0]` is the service's
    /// name.
    fn service_main(arguments: Vec<OsString>) {
        let name = arguments.into_iter().next().unwrap_or_default();
        let &(command, body) = BODY
            .get()
            .expect("the dispatcher sets the command before the manager calls the service");
        let machine = MACHINE.get_or_init(|| Machine::new(command, ScmSink::default()));
        match service_control_handler::register(&name, handle_control) {
            Ok(handle) => {
                // Only this thread sets it, once.
                let _ = machine.sink().handle.set(handle);
            }
            Err(error) => {
                // No handle: no status can be reported, and the manager sees the process end.
                eprintln!(
                    "ngr-agent: {}: cannot register the service handler: {error}",
                    command.name()
                );
                EXIT.store(1, Ordering::SeqCst);
                return;
            }
        }
        machine.start();
        let status = body(machine.stop_future());
        if let Some(record) = event_record(command, status) {
            if let Err(error) = write_event(&name, &record) {
                tracing::error!(%error, "the event log record could not be written");
            }
        }
        // Before the stopped status: `main` may read it as soon as the manager sees the service
        // stopped.
        EXIT.store(status, Ordering::SeqCst);
        machine.finish(status);
    }

    /// Writes `record` to the Application event log under the source `source`, which is not
    /// registered with a message file.
    #[expect(
        unsafe_code,
        reason = "ReportEventW has no safe wrapper in the dependencies (ADR-502)"
    )]
    fn write_event(source: &OsStr, record: &EventRecord) -> io::Result<()> {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::System::EventLog::{
            DeregisterEventSource, EVENTLOG_ERROR_TYPE, EVENTLOG_WARNING_TYPE,
            RegisterEventSourceW, ReportEventW,
        };
        let source: Vec<u16> = source.encode_wide().chain(Some(0)).collect();
        // SAFETY: `source` is NUL-terminated and outlives the call; a null server name selects
        // the local machine.
        let handle = unsafe { RegisterEventSourceW(std::ptr::null(), source.as_ptr()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let kind = match record.kind {
            EventKind::Error => EVENTLOG_ERROR_TYPE,
            EventKind::Warning => EVENTLOG_WARNING_TYPE,
        };
        let text: Vec<u16> = record.text.encode_utf16().chain(Some(0)).collect();
        let strings: [*const u16; 1] = [text.as_ptr()];
        // SAFETY: `handle` came from a successful `RegisterEventSourceW`; `strings` holds the one
        // pointer the string count says, to `text`, which is NUL-terminated and alive across the
        // call; the user SID and the binary data are null with a size of 0.
        let reported = unsafe {
            ReportEventW(
                handle,
                kind,
                0,
                record.id,
                std::ptr::null_mut(),
                1,
                0,
                strings.as_ptr(),
                std::ptr::null(),
            )
        };
        let result = if reported == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        };
        // SAFETY: `handle` is deregistered here, once, and not used again.
        unsafe {
            DeregisterEventSource(handle);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    /// A sink that keeps what it is told, in order.
    #[derive(Clone, Default)]
    struct Recorder(Arc<Mutex<Vec<Status>>>);

    impl StatusSink for Recorder {
        fn report(&self, status: Status) -> io::Result<()> {
            self.0.lock().unwrap().push(status);
            Ok(())
        }
    }

    impl Recorder {
        fn seen(&self) -> Vec<Status> {
            self.0.lock().unwrap().clone()
        }
    }

    /// A running `connect` service.
    fn running() -> (Machine<Recorder>, Recorder) {
        running_as(ServiceCommand::Connect)
    }

    fn running_as(command: ServiceCommand) -> (Machine<Recorder>, Recorder) {
        let recorder = Recorder::default();
        let machine = Machine::new(command, recorder.clone());
        machine.start();
        (machine, recorder)
    }

    /// What a `connect` service reports first.
    const SESSION_RUNNING: Status = Status::Running { accepts_stop: true };

    fn resolved(machine: &Machine<Recorder>) -> bool {
        use std::task::{Context, Poll, Waker};
        let mut future = machine.stop_future();
        matches!(
            future
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop())),
            Poll::Ready(())
        )
    }

    /// Row 6: a stop reports stop pending before it resolves the future, and the end reports
    /// stopped with no error.
    #[test]
    fn a_stop_reports_stop_pending_then_resolves_the_stop() {
        let (machine, recorder) = running();
        assert!(!resolved(&machine));
        assert_eq!(machine.control(Control::Stop), Answer::NoError);
        assert!(resolved(&machine));
        machine.finish(0);
        assert_eq!(
            recorder.seen(),
            [
                SESSION_RUNNING,
                Status::StopPending,
                Status::Stopped(StoppedExit::Success)
            ]
        );
    }

    /// Row 7: pre-shutdown is a stop.
    #[test]
    fn a_preshutdown_is_a_stop() {
        let (machine, recorder) = running();
        assert_eq!(machine.control(Control::Preshutdown), Answer::NoError);
        assert!(resolved(&machine));
        assert_eq!(recorder.seen(), [SESSION_RUNNING, Status::StopPending]);
    }

    /// Row 8: a stop made before anything waits for it is still seen by the future made later,
    /// and by one that already waits.
    #[tokio::test]
    async fn a_stop_made_before_the_wait_is_seen() {
        let (machine, _) = running();
        let waiting = tokio::spawn(machine.stop_future());
        machine.control(Control::Stop);
        waiting.await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), machine.stop_future())
            .await
            .expect("a stop made earlier resolves a future made later");
    }

    /// Row 15: a failed run that a stop interrupted ends with no error, even for status 3.
    #[test]
    fn a_requested_stop_never_reports_the_restart_code() {
        for status in [0, 1, 3, 4] {
            let (machine, recorder) = running();
            machine.control(Control::Stop);
            machine.finish(status);
            assert_eq!(
                recorder.seen().last(),
                Some(&Status::Stopped(StoppedExit::Success)),
                "status {status}"
            );
        }
    }

    /// Rows 13 and 16: a second request and an interrogation write nothing, and the status 3
    /// without a stop is the service-specific code.
    #[test]
    fn a_second_request_and_an_interrogation_write_nothing() {
        let (machine, recorder) = running();
        assert_eq!(machine.control(Control::Interrogate), Answer::NoError);
        machine.control(Control::Stop);
        assert_eq!(machine.control(Control::Stop), Answer::NoError);
        assert_eq!(machine.control(Control::Preshutdown), Answer::NoError);
        assert_eq!(machine.control(Control::Interrogate), Answer::NoError);
        assert_eq!(recorder.seen(), [SESSION_RUNNING, Status::StopPending]);

        let (machine, recorder) = running();
        machine.finish(3);
        assert_eq!(
            recorder.seen().last(),
            Some(&Status::Stopped(StoppedExit::Specific(3)))
        );
    }

    /// Rows 4 and 5: before the service runs a stop is not acted on, an interrogation is
    /// answered, and a request the service does not implement says so.
    #[test]
    fn requests_before_running_change_nothing() {
        let recorder = Recorder::default();
        let machine = Machine::new(ServiceCommand::Connect, recorder.clone());
        assert_eq!(machine.control(Control::Stop), Answer::NoError);
        assert_eq!(machine.control(Control::Interrogate), Answer::NoError);
        assert_eq!(machine.control(Control::Other), Answer::NotImplemented);
        assert!(recorder.seen().is_empty());
        machine.start();
        assert!(!resolved(&machine));
    }

    /// Row 19: the command ended by itself and the stop request came before the stopped status:
    /// stop pending is written first, and the stopped status carries no error.
    #[test]
    fn a_stop_after_the_command_ended_is_written_before_stopped() {
        let (machine, recorder) = running();
        machine.control(Control::Stop);
        machine.finish(3);
        assert_eq!(
            recorder.seen(),
            [
                SESSION_RUNNING,
                Status::StopPending,
                Status::Stopped(StoppedExit::Success)
            ]
        );
    }

    /// Row 19 with the two on different threads: whichever comes first, the stopped status is
    /// last and written once, stop pending is never after it, and the exit code agrees with
    /// whether the stop was accepted.
    #[test]
    fn a_stop_racing_the_end_keeps_the_writes_in_order() {
        for _ in 0..200 {
            let (machine, recorder) = running();
            let machine = Arc::new(machine);
            let stopper = {
                let machine = Arc::clone(&machine);
                std::thread::spawn(move || machine.control(Control::Stop))
            };
            machine.finish(3);
            stopper.join().unwrap();
            let seen = recorder.seen();
            match seen.as_slice() {
                [SESSION_RUNNING, Status::Stopped(StoppedExit::Specific(3))]
                | [
                    SESSION_RUNNING,
                    Status::StopPending,
                    Status::Stopped(StoppedExit::Success),
                ] => {}
                other => panic!("unexpected writes {other:?}"),
            }
        }
    }

    /// The finish is once: a second call writes nothing.
    #[test]
    fn the_stopped_status_is_written_once() {
        let (machine, recorder) = running();
        machine.finish(0);
        machine.finish(1);
        assert_eq!(recorder.seen().len(), 2);
    }

    /// The final status a stopped service reports, for a command that ended with `status`, with
    /// or without a stop request first.
    fn stopped_with(status: u8, stop_first: bool) -> Status {
        let (machine, recorder) = running();
        if stop_first {
            assert_eq!(machine.control(Control::Stop), Answer::NoError);
        }
        machine.finish(status);
        *recorder
            .seen()
            .last()
            .expect("the finish writes the stopped status")
    }

    /// The restart policy of ADR-543 item 6, as the manager sees it: an unrequested exit 3 is the
    /// only end the recovery actions restart; exits 0, 1, 2 and 4, and every end after a stop
    /// request, are clean stops.
    #[test]
    fn only_an_unrequested_exit_3_reports_the_restart_code() {
        let clean = Status::Stopped(StoppedExit::Success);
        let restart = Status::Stopped(StoppedExit::Specific(3));
        let cases = [
            (0, false, clean),
            (1, false, clean),
            (2, false, clean),
            (3, false, restart),
            (4, false, clean),
            (0, true, clean),
            (1, true, clean),
            (3, true, clean),
            (4, true, clean),
        ];
        for (status, stop_first, expected) in cases {
            assert_eq!(
                stopped_with(status, stop_first),
                expected,
                "exit {status}, stop requested first: {stop_first}"
            );
        }
    }

    /// `connect`, `identity` and `register`, each with a later `--service`, ask for the service;
    /// nothing else does.
    #[test]
    fn the_three_commands_with_the_service_flag_ask_for_the_service() {
        assert_eq!(
            asks_for_service(["connect", "--mode", "device", "--service"]),
            Some(ServiceCommand::Connect)
        );
        assert_eq!(
            asks_for_service(["identity", "--service", "--mode", "device"]),
            Some(ServiceCommand::Identity)
        );
        assert_eq!(
            asks_for_service(["register", "--mode", "device", "--service"]),
            Some(ServiceCommand::Register)
        );
        assert_eq!(asks_for_service(["connect", "--mode", "device"]), None);
        assert_eq!(asks_for_service(["--service", "connect"]), None);
        assert_eq!(asks_for_service(["run", "--service"]), None);
        assert_eq!(asks_for_service(["provision-key", "--service"]), None);
        assert_eq!(asks_for_service::<[&str; 0]>([]), None);
    }

    /// A one-shot run reports running with no stop accepted, answers a stop or pre-shutdown
    /// request as not implemented without writing anything or resolving the stop, and reports
    /// every non-zero status as that service-specific code, so the installer reads it back.
    #[test]
    fn a_one_shot_run_accepts_no_stop_and_reports_its_status() {
        for command in [ServiceCommand::Identity, ServiceCommand::Register] {
            for status in [0u8, 1, 2, 3, 4, 5] {
                let (machine, recorder) = running_as(command);
                assert_eq!(machine.control(Control::Stop), Answer::NotImplemented);
                assert_eq!(
                    machine.control(Control::Preshutdown),
                    Answer::NotImplemented
                );
                assert_eq!(machine.control(Control::Interrogate), Answer::NoError);
                assert!(!resolved(&machine));
                machine.finish(status);
                let expected = if status == 0 {
                    StoppedExit::Success
                } else {
                    StoppedExit::Specific(u32::from(status))
                };
                assert_eq!(
                    recorder.seen(),
                    [
                        Status::Running {
                            accepts_stop: false
                        },
                        Status::Stopped(expected)
                    ],
                    "{command:?}, exit {status}"
                );
            }
        }
    }

    /// A non-zero status is an event with the status as its ID; 3 is a warning, the others
    /// errors; 0 has none. The text holds only the number.
    #[test]
    fn a_non_zero_status_is_an_event() {
        for command in [
            ServiceCommand::Connect,
            ServiceCommand::Identity,
            ServiceCommand::Register,
        ] {
            assert_eq!(event_record(command, 0), None);
        }
        for status in [1u8, 2, 3, 4] {
            let record = event_record(ServiceCommand::Register, status).expect("a record");
            assert_eq!(record.id, u32::from(status));
            assert_eq!(
                record.kind,
                if status == 3 {
                    EventKind::Warning
                } else {
                    EventKind::Error
                }
            );
            assert!(record.text.contains(&status.to_string()));
            assert!(
                record.text.starts_with("ngr-agent register "),
                "{}",
                record.text
            );
        }
    }
}
