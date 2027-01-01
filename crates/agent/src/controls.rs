//! The IO controls and routines a run holds (design 8.2.5, ADR-605): following each request
//! the procedure sends, and giving back what the run still holds when it ends.
//!
//! [`Tracked`] stands between the VM and the host for one step. It classifies every request
//! (`diag_ir::control::classify`), journals a take or a routine start before it is sent, and
//! settles an entry when its return or stop is answered. The registry it keeps lives in the host
//! ([`ProcedurePosition::controls`]), so it outlives a run that panics.
//!
//! [`return_expired`] sends the returnControlToECU of a control held past its time limit, and
//! [`clean_up`] the returnControlToECU or stopRoutine of every entry left when the run is over,
//! before the job's link closes. A restart of a job that holds entries runs [`clean_up`] alone,
//! sending each request once (ADR-606).

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use diag_ir::control::{
    ControlAction, classify, return_control_service, stop_routine_service, undeclared_take,
};
use diag_ir::declaration::EcuVariant;
use diag_ir::{DiagHost, Program, RuntimeInput};
use tokio::time::Instant;

use crate::document::Declarations;
use crate::host::{
    HostError, OwnRead, ProcedurePosition, ResendClass, SendState, routine_control_bytes,
    service_request_bytes,
};
use crate::inputs::RuntimeInputs;
use crate::journal::{
    ControlItem, ControlOutcome, ControlStart, Journal, JournalError, NotReturned, OpenControl,
    SettledBy, Store, Vin,
};
use crate::journaling::JobJournal;
use crate::keep_alive::{DEFAULT_SESSION, KeepAlive};
use crate::restart::{Resend, resend_of};
use crate::runner::{JobLimits, recheck_vin, reopen_within};
use diag_ir::sources::ServiceSources;

/// Until when a running cleanup may take, for what waits on a stopped run to wait that long
/// too. Empty until a cleanup begins.
#[derive(Debug, Clone, Default)]
pub(crate) struct CleanupDeadline(Arc<Mutex<Option<Instant>>>);

impl CleanupDeadline {
    /// Allows `allowance` from now. A deadline already later stays.
    pub(crate) fn begin(&self, allowance: Duration) {
        let mut deadline = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        *deadline = (*deadline).max(Instant::now().checked_add(allowance));
    }

    /// The end of a wait that allows `after` past the cleanup's deadline, for the steps that
    /// follow it, when that is still to come.
    pub(crate) fn wait_until(&self, after: Duration) -> Option<Instant> {
        let deadline = (*self.0.lock().unwrap_or_else(PoisonError::into_inner))?;
        let until = deadline.checked_add(after)?;
        (until > Instant::now()).then_some(until)
    }
}

/// The longest the cleanup of `items` entries takes on a link whose longest exchange is
/// `exchange`: every reopen waiting the whole `vci_return_wait`, and every request (one for
/// each item, and the VIN read before the first and after each reopen) sent as often as it may
/// be.
pub(crate) fn allowance(limits: &JobLimits, items: usize, exchange: Duration) -> Duration {
    let reopens = u32::from(limits.max_link_reopens);
    let requests = u32::try_from(items)
        .unwrap_or(u32::MAX)
        .saturating_add(reopens + 1);
    let sends = requests.saturating_mul(u32::from(limits.max_primitive_repeats) + 1);
    limits
        .vci_return_wait
        .saturating_mul(reopens)
        .saturating_add(
            exchange
                .saturating_add(limits.wait_poll)
                .saturating_mul(sends),
        )
}

/// Why the host call that [`Tracked`] refused ends the run.
pub(crate) enum Stop {
    /// A take of control of this data identifier that no declared service is was not sent.
    Refused(u16),
    /// The record of a take or a start could not be written, so it was not sent.
    Journal(JournalError),
}

/// The host of one step of a run, with the requests of the step followed.
pub(crate) struct Tracked<'a, 'v, H, S> {
    host: &'a mut H,
    journal: Option<&'a mut Journal<S>>,
    variant: Option<&'a EcuVariant<'v>>,
    /// Why the run must end, set by a request that was refused.
    pub(crate) stop: Option<Stop>,
}

impl<'a, 'v, H, S> Tracked<'a, 'v, H, S>
where
    H: DiagHost<Error = HostError> + ProcedurePosition,
    S: Store,
{
    pub(crate) fn new(
        host: &'a mut H,
        journal: Option<&'a mut Journal<S>>,
        variant: Option<&'a EcuVariant<'v>>,
    ) -> Self {
        Self {
            host,
            journal,
            variant,
            stop: None,
        }
    }

    /// Sends `request` through `send`, following what it does to the run's controls.
    fn follow(
        &mut self,
        request: &[u8],
        send: impl FnOnce(&mut H) -> Result<Vec<u8>, HostError>,
    ) -> Result<Vec<u8>, HostError> {
        let action = match self.variant {
            Some(variant) => classify(variant, request),
            None => undeclared_take(request).map_or(ControlAction::Other, |did| {
                ControlAction::UndeclaredControl { did }
            }),
        };
        match action {
            ControlAction::TakeControl {
                did,
                mask,
                time_limit_millis,
            } => {
                // A mask that takes no bit takes nothing.
                if mask.is_some_and(|mask| mask.iter().all(|&byte| byte == 0)) {
                    return send(self.host);
                }
                let item = ControlItem::IoControl { did };
                let limit = Duration::from_millis(time_limit_millis.into());
                self.take(item, mask.map(<[u8]>::to_vec), Some(limit), send)
            }
            ControlAction::StartRoutine { rid } => {
                self.take(ControlItem::Routine { rid }, None, None, send)
            }
            ControlAction::ReturnControl { did, mask } => {
                self.give(ControlItem::IoControl { did }, mask, request, send)
            }
            ControlAction::StopRoutine { rid } => {
                self.give(ControlItem::Routine { rid }, None, request, send)
            }
            ControlAction::UndeclaredControl { did }
            | ControlAction::MisshapenControl { did, .. } => {
                let error = HostError::ControlRefused { did };
                self.host.refused_request(request, &error);
                self.stop = Some(Stop::Refused(did));
                Err(error)
            }
            ControlAction::Other => {
                let response = send(self.host);
                if ends_session(request, &response) {
                    self.end_session();
                }
                response
            }
        }
    }

    /// Journals that `item` is about to be taken or started, sends, and undoes the start if the
    /// request was refused or not sent. `limit` is the time the item may be held, counted from
    /// before the send; an item held already keeps the earlier of its deadline and this one.
    fn take(
        &mut self,
        item: ControlItem,
        mask: Option<Vec<u8>>,
        limit: Option<Duration>,
        send: impl FnOnce(&mut H) -> Result<Vec<u8>, HostError>,
    ) -> Result<Vec<u8>, HostError> {
        let target = self.host.target();
        if self.host.controls().is_none() {
            return send(self.host);
        }
        let start = ControlStart {
            target,
            item,
            request: self.give_back_request(target, item),
            mask,
        };
        // Read before the request is sent, so the time the ECU holds the control is inside it.
        let deadline = limit.and_then(|limit| self.host.now().checked_add(limit));
        if let Err(error) = self.commit_start(start) {
            self.stop = Some(Stop::Journal(error));
            return Err(HostError::ControlNotJournaled);
        }
        if let (Some(controls), Some(deadline)) = (self.host.controls(), deadline) {
            controls.limit_until(target, item, deadline);
        }
        let response = send(self.host);
        let not_taken = match &response {
            Ok(response) => response.first() == Some(&0x7F),
            Err(error) => error.send_state() == SendState::NotSent,
        };
        if not_taken {
            let outcome = ControlOutcome::Settled {
                by: SettledBy::NotTaken,
                mask: None,
            };
            record(
                self.host,
                self.journal.as_deref_mut(),
                target,
                item,
                &outcome,
            );
        }
        response
    }

    fn commit_start(&mut self, start: ControlStart) -> Result<(), JournalError> {
        if let Some(controls) = self.host.controls() {
            controls
                .check_start(&start)
                .map_err(JournalError::Invariant)?;
        }
        if let Some(journal) = self.journal.as_deref_mut() {
            journal.commit_control_started(start.clone())?;
        }
        if let Some(controls) = self.host.controls() {
            controls.start(start);
        }
        Ok(())
    }

    /// The returnControlToECU or stopRoutine request of `item`, without a mask. Only an item
    /// `classify` named gets here, so the variant declares the service.
    fn give_back_request(&self, target: u8, item: ControlItem) -> Vec<u8> {
        let service = self
            .variant
            .and_then(|variant| give_back_service(variant, item));
        let Some(declared) = service.as_ref().and_then(|service| service.request()) else {
            panic!(
                "target {target}, {item:?}: a take or start was classified, so the variant must \
                 declare the request that gives it back"
            );
        };
        let mut request = vec![declared.sid()];
        request.extend(declared.prefix().map_or(&[][..], |prefix| prefix.bytes()));
        // A positive answer is what shows the item given back.
        if let (ControlItem::Routine { .. }, Some(sub)) = (item, request.get_mut(1)) {
            *sub &= 0x7F;
        }
        request
    }

    /// Sends the procedure's own return or stop of `item`, and settles what its answer shows.
    fn give(
        &mut self,
        item: ControlItem,
        mask: Option<&[u8]>,
        request: &[u8],
        send: impl FnOnce(&mut H) -> Result<Vec<u8>, HostError>,
    ) -> Result<Vec<u8>, HostError> {
        let target = self.host.target();
        let response = send(self.host);
        let held = self
            .host
            .controls()
            .is_some_and(|controls| controls.get(target, item).is_some());
        if held
            && let Some(outcome) = judge(
                request,
                &response,
                &settling_nrcs(self.variant, item),
                mask.map(<[u8]>::to_vec),
            )
        {
            record(
                self.host,
                self.journal.as_deref_mut(),
                target,
                item,
                &outcome,
            );
        }
        response
    }

    /// The ECU left the session its controls and routines belong to.
    fn end_session(&mut self) {
        let target = self.host.target();
        let items: Vec<ControlItem> = self
            .host
            .controls()
            .into_iter()
            .flat_map(|controls| controls.entries())
            .filter(|open| open.target == target)
            .map(|open| open.item)
            .collect();
        for item in items {
            let outcome = ControlOutcome::Settled {
                by: SettledBy::SessionEnded,
                mask: None,
            };
            record(
                self.host,
                self.journal.as_deref_mut(),
                target,
                item,
                &outcome,
            );
        }
    }
}

/// The declared service of `variant` that gives `item` back.
fn give_back_service<'a>(
    variant: &EcuVariant<'a>,
    item: ControlItem,
) -> Option<diag_ir::declaration::Service<'a>> {
    match item {
        ControlItem::IoControl { did } => return_control_service(variant, did),
        ControlItem::Routine { rid } => stop_routine_service(variant, rid),
    }
}

/// The negative response codes that also show `item` given back (ADR-605 item 7).
fn settling_nrcs(variant: Option<&EcuVariant<'_>>, item: ControlItem) -> Vec<u8> {
    variant
        .and_then(|variant| give_back_service(variant, item))
        .and_then(|service| service.settling_nrcs())
        .map(|nrcs| nrcs.iter().collect())
        .unwrap_or_default()
}

/// Whether `response` is the positive answer to `request` itself: its SID plus 0x40 followed by
/// what that answer echoes of the request (the data identifier and control parameter of an IO
/// control, the sub-function and routine identifier of a routine control, the sub-function of a
/// session control or ECUReset), so an answer cut short or meant for another item settles nothing.
fn answers(request: &[u8], response: &[u8]) -> bool {
    let echoed = match request.first() {
        Some(0x2F | 0x31) => 3,
        Some(0x10 | 0x11) => 1,
        _ => 0,
    };
    let (Some(&sid), Some(echo)) = (request.first(), request.get(1..=echoed)) else {
        return false;
    };
    let Some(answer) = response.get(..=echoed) else {
        return false;
    };
    let mut expected = Vec::with_capacity(echoed + 1);
    expected.push(sid.wrapping_add(0x40));
    expected.extend_from_slice(echo);
    if matches!(sid, 0x31 | 0x10 | 0x11)
        && let Some(sub) = expected.get_mut(1)
    {
        *sub &= !0x80;
    }
    answer == expected.as_slice()
}

/// What the answer to `request`, a return or stop, shows about the item: `settling` are the
/// negative response codes that also settle it, `mask` the bits the request named. `None` when it
/// shows nothing, such as the silence of a suppressed positive response or a positive answer that
/// does not echo the request's item.
fn judge(
    request: &[u8],
    response: &Result<Vec<u8>, HostError>,
    settling: &[u8],
    mask: Option<Vec<u8>>,
) -> Option<ControlOutcome> {
    let sid = request.first().copied().unwrap_or_default();
    let settled = |by, mask| Some(ControlOutcome::Settled { by, mask });
    let not_returned = |why| Some(ControlOutcome::NotReturned(why));
    match response {
        Ok(bytes) if answers(request, bytes) => settled(SettledBy::Answer, mask),
        Ok(response) => match response.as_slice() {
            [0x7F, echoed, nrc, ..] if *echoed == sid => {
                if settling.contains(nrc) {
                    settled(SettledBy::ListedNrc(*nrc), mask)
                } else {
                    not_returned(NotReturned::Nrc(*nrc))
                }
            }
            _ => None,
        },
        Err(error) if error.send_state() == SendState::NotSent => {
            not_returned(NotReturned::NotSent)
        }
        Err(_) => not_returned(NotReturned::NoAnswer),
    }
}

/// Whether `request`, ended as `response`, left the ECU in its default session: a positive
/// answer the ECU sent, judged by the keep-alive's rule ([`KeepAlive::session_after`]). The
/// silence of a suppressed positive response settles nothing (ADR-605 item 4 asks for a positive
/// answer): a request lost on the way is silent too, and the cleanup then gives the entries back.
fn ends_session(request: &[u8], response: &Result<Vec<u8>, HostError>) -> bool {
    let answered = matches!(response, Ok(bytes) if answers(request, bytes));
    answered && KeepAlive::session_after(request, response) == Some(DEFAULT_SESSION)
}

/// Records `outcome` for `item`, in the journal first. A commit that fails is logged: the run's
/// next commit fails too, and the registry, which the run's end is judged by, still changes.
fn record<H: ProcedurePosition, S: Store>(
    host: &mut H,
    journal: Option<&mut Journal<S>>,
    target: u8,
    item: ControlItem,
    outcome: &ControlOutcome,
) {
    let Some(controls) = host.controls() else {
        return;
    };
    if controls.check_settle(target, item, outcome).is_err() {
        return;
    }
    if let Some(journal) = journal
        && let Err(error) = journal.commit_control_settled(target, item, outcome.clone())
    {
        tracing::warn!(%error, "could not journal the end of a control");
    }
    controls.settle(target, item, outcome);
}

impl<H, S> DiagHost for Tracked<'_, '_, H, S>
where
    H: DiagHost<Error = HostError> + ProcedurePosition,
    S: Store,
{
    type Error = HostError;

    fn select_target(&mut self, target: u8) {
        self.host.select_target(target);
    }

    fn service_request(&mut self, service: u16, payload: &[u8]) -> Result<Vec<u8>, HostError> {
        // A service no request can carry is refused by the host, which logs it.
        match service_request_bytes(service, payload) {
            Ok(request) => self.follow(&request, |host| host.service_request(service, payload)),
            Err(_) => self.host.service_request(service, payload),
        }
    }

    fn send_receive(&mut self, service: u32, request: &[u8]) -> Result<Vec<u8>, HostError> {
        self.follow(request, |host| host.send_receive(service, request))
    }

    fn read_dtc(&mut self, mask: u8) -> Result<Vec<u8>, HostError> {
        self.host.read_dtc(mask)
    }

    fn routine_control(
        &mut self,
        routine: u16,
        sub: u8,
        payload: &[u8],
    ) -> Result<Vec<u8>, HostError> {
        let request = routine_control_bytes(routine, sub, payload);
        self.follow(&request, |host| host.routine_control(routine, sub, payload))
    }

    fn security_access(
        &mut self,
        inquiry: u64,
        level: u8,
        seed: &[u8],
    ) -> Result<Option<Vec<u8>>, HostError> {
        self.host.security_access(inquiry, level, seed)
    }

    fn flash_transfer(&mut self, block: u32, data: &[u8]) -> Result<(), HostError> {
        self.host.flash_transfer(block, data)
    }

    fn wait(&mut self, inquiry: u64, millis: u32) -> Result<bool, HostError> {
        self.host.wait(inquiry, millis)
    }

    fn hmi_request(&mut self, inquiry: u64, form: &[u8]) -> Result<Option<Vec<u8>>, HostError> {
        self.host.hmi_request(inquiry, form)
    }

    fn record_input(
        &mut self,
        inquiry: u64,
        template: &[u8],
    ) -> Result<Option<Vec<u8>>, HostError> {
        self.host.record_input(inquiry, template)
    }

    fn monitor_capture(&mut self, back_millis: u32) -> Result<(), HostError> {
        self.host.monitor_capture(back_millis)
    }

    fn artifact_bytes(&mut self, offset: u64, len: u32) -> Result<Vec<u8>, HostError> {
        self.host.artifact_bytes(offset, len)
    }

    fn runtime_input(&mut self, input: RuntimeInput) -> Result<i64, HostError> {
        self.host.runtime_input(input)
    }

    fn log(&mut self, level: u8, message: &str) {
        self.host.log(level, message);
    }

    fn note_identity(&mut self, kind: diag_ir::IdentityKind, read: diag_ir::IdentityRead<'_>) {
        self.host.note_identity(kind, read);
    }
}

/// The data identifier of a control whose time limit has passed, of the last started when
/// several have; `None` when no limit has passed.
pub(crate) fn expired<H: ProcedurePosition>(host: &mut H) -> Option<u16> {
    let now = host.now();
    host.controls()?
        .entries()
        .iter()
        .rev()
        .filter(|open| open.expired(now))
        .find_map(|open| match open.item {
            ControlItem::IoControl { did } => Some(did),
            ControlItem::Routine { .. } => None,
        })
}

/// Sends the returnControlToECU of every control whose time limit has passed, last started
/// first, as [`clean_up`] sends it, and records how each ended (ADR-605 item 9).
///
/// When this send loses the path to the VCI, this control and those not yet sent are left to the
/// cleanup, which checks the vehicle's VIN on a new link first. Every other end is the
/// control's last: [`clean_up`] does not send it again, so a refusal is not repeated.
pub(crate) fn return_expired<H, S>(
    host: &mut H,
    limits: &JobLimits,
    mut journal: Option<&mut Journal<S>>,
    variant: Option<&EcuVariant<'_>>,
) where
    H: DiagHost<Error = HostError> + ProcedurePosition,
    S: Store,
{
    let now = host.now();
    let expired: Vec<OpenControl> = host
        .controls()
        .into_iter()
        .flat_map(|controls| controls.entries())
        .rev()
        .filter(|open| open.expired(now))
        .cloned()
        .collect();
    for open in &expired {
        let request = open.cleanup_request();
        let response = send_repeating(host, limits, open.target, &request, &mut 0);
        if matches!(&response, Some(Err(error)) if error.resend_class() == ResendClass::PathLost) {
            host.path_lost();
            break;
        }
        if let Some(controls) = host.controls() {
            controls.mark_returned_at_deadline(open.target, open.item);
        }
        record_given_back(
            host,
            journal.as_deref_mut(),
            variant,
            open,
            &request,
            response,
        );
    }
}

/// Records what `response`, the end of `request`, shows about `open`; `None` when the request
/// could not be sent.
fn record_given_back<H: ProcedurePosition, S: Store>(
    host: &mut H,
    journal: Option<&mut Journal<S>>,
    variant: Option<&EcuVariant<'_>>,
    open: &OpenControl,
    request: &[u8],
    response: Option<Result<Vec<u8>, HostError>>,
) {
    let outcome = match response {
        Some(response) => judge(
            request,
            &response,
            &settling_nrcs(variant, open.item),
            open.mask.clone(),
        ),
        None => Some(ControlOutcome::NotReturned(NotReturned::NotSent)),
    };
    // An unusable answer shows nothing, so the item stays as it is.
    let outcome = outcome.unwrap_or(ControlOutcome::NotReturned(NotReturned::NoAnswer));
    record(host, journal, open.target, open.item, &outcome);
}

/// Gives back every control and routine the host still holds, from the last started to the
/// first (ADR-605 item 5), but for those [`return_expired`] already sent. Each request is sent in whatever session and security state the ECU
/// is in, and repeated up to `max_primitive_repeats` times after the errors the run repeats a
/// request safe to repeat for ([`resend_of`]).
///
/// `lost_path` says the run lost the path to the VCI at some point. The job's VIN, `identity`,
/// is then read again before anything is sent, on a link opened again if it cannot be read on
/// the one there is; a path lost during the cleanup opens a new link the same way. Without a
/// VIN to compare, nothing is sent after a lost path. The cleanup reopens up to the run's
/// reopen limit (`max_link_reopens`), counted for the cleanup on its own. Without a link to
/// the job's vehicle, what is left stays held, recorded as not sent. Entries that stay in the
/// registry were not given back. With `resend_after_loss` false, a request whose path was lost
/// is not sent again on the new link; the entries after it still are.
pub(crate) fn clean_up<H, S>(
    program: &Program,
    host: &mut H,
    limits: &JobLimits,
    mut journal: Option<&mut JobJournal<S>>,
    identity: Option<&Identity>,
    lost_path: bool,
    resend_after_loss: bool,
) where
    H: DiagHost<Error = HostError> + RuntimeInputs + ProcedurePosition + Declarations,
    S: Store,
{
    // What a run that ended inside a step left set.
    host.step_ends();
    let held: Vec<OpenControl> = host
        .controls()
        .map(|controls| controls.entries().to_vec())
        .unwrap_or_default();
    if held.is_empty() {
        return;
    }
    let document = host.declarations();
    let variant = document.as_ref().map(|document| document.variant());
    // Only a cancel stops the runner's waits and reads, and the cleanup outlives it.
    let never = AtomicBool::new(false);
    let mut reopens = 0;
    let mut reachable = !lost_path
        || verified(program, host, identity, &never)
        || restore(program, host, limits, identity, &mut reopens);
    for open in held
        .iter()
        .rev()
        .filter(|open| !open.returned_at_deadline())
    {
        let request = open.cleanup_request();
        let response = if reachable {
            send(
                program,
                host,
                limits,
                identity,
                open.target,
                &request,
                &mut reopens,
                &mut reachable,
                resend_after_loss,
            )
        } else {
            None
        };
        record_given_back(
            host,
            journal.as_deref_mut().map(JobJournal::journal_mut),
            variant.as_ref(),
            open,
            &request,
            response,
        );
    }
}

/// Sends one cleanup request, repeating it while it gets no answer and going on a new link when
/// the path is lost (again only where `resend_after_loss`). `None` when no link could be had, so
/// nothing more can be sent.
#[expect(
    clippy::too_many_arguments,
    reason = "the cleanup's whole context, split only by what the caller owns"
)]
fn send<H>(
    program: &Program,
    host: &mut H,
    limits: &JobLimits,
    identity: Option<&Identity>,
    target: u8,
    request: &[u8],
    reopens: &mut u8,
    reachable: &mut bool,
    resend_after_loss: bool,
) -> Option<Result<Vec<u8>, HostError>>
where
    H: DiagHost<Error = HostError> + RuntimeInputs + ProcedurePosition,
{
    let mut repeats = 0;
    loop {
        let response = send_repeating(host, limits, target, request, &mut repeats)?;
        if !matches!(&response, Err(error) if error.resend_class() == ResendClass::PathLost) {
            return Some(response);
        }
        host.path_lost();
        if !restore(program, host, limits, identity, reopens) {
            *reachable = false;
            return Some(response);
        }
        if !resend_after_loss {
            return Some(response);
        }
    }
}

/// Sends `request` as a cleanup request on the link there is, repeating it after the errors the
/// run repeats a request safe to repeat for, up to the repeat limit counted in `repeats`. A
/// lost path is the caller's. `None` for an empty request.
fn send_repeating<H>(
    host: &mut H,
    limits: &JobLimits,
    target: u8,
    request: &[u8],
    repeats: &mut u8,
) -> Option<Result<Vec<u8>, HostError>>
where
    H: DiagHost<Error = HostError> + ProcedurePosition,
{
    let (&sid, payload) = request.split_first()?;
    loop {
        host.select_target(target);
        host.own_reads(Some(OwnRead::Cleanup));
        let response = host.service_request(sid.into(), payload);
        host.own_reads(None);
        match &response {
            Err(error)
                if error.resend_class() != ResendClass::PathLost
                    && matches!(resend_of(error), Resend::Unsent | Resend::IfSafe)
                    && *repeats < limits.max_primitive_repeats =>
            {
                *repeats += 1;
                std::thread::sleep(limits.wait_poll);
            }
            _ => return Some(response),
        }
    }
}

/// The vehicle the job is for and how its VIN is read.
pub(crate) type Identity = (Vin, ServiceSources);

/// Opens the link again and reads the vehicle's identity on it.
fn restore<H>(
    program: &Program,
    host: &mut H,
    limits: &JobLimits,
    identity: Option<&Identity>,
    reopens: &mut u8,
) -> bool
where
    H: DiagHost<Error = HostError> + RuntimeInputs + ProcedurePosition,
{
    let never = AtomicBool::new(false);
    identity.is_some()
        && matches!(reopen_within(host, limits, &never, reopens), Ok(true))
        && verified(program, host, identity, &never)
}

/// Whether the vehicle on the link is the job's: never, without a VIN to compare.
fn verified<H>(
    program: &Program,
    host: &mut H,
    identity: Option<&Identity>,
    cancelled: &AtomicBool,
) -> bool
where
    H: DiagHost<Error = HostError> + RuntimeInputs + ProcedurePosition,
{
    let Some((vin, sources)) = identity else {
        return false;
    };
    match recheck_vin(program, host, vin, sources, cancelled) {
        Ok(()) => true,
        Err(error) => {
            use crate::oplog::LogSafe as _;
            tracing::warn!(
                error = %error.log_text(),
                "the vehicle could not be identified, so nothing is given back on this link"
            );
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_positive_answer_to_a_change_to_the_default_session_ends_it() {
        let silence = Ok(Vec::new());
        assert!(!ends_session(&[0x10, 0x81], &silence));
        assert!(!ends_session(&[0x11, 0x81], &silence));
        assert!(ends_session(&[0x11, 0x01], &Ok(vec![0x51, 0x01])));
        assert!(ends_session(
            &[0x10, 0x01],
            &Ok(vec![0x50, 0x01, 0x00, 0x32, 0x01, 0xF4])
        ));
        assert!(!ends_session(&[0x10, 0x81], &Ok(vec![0x7F, 0x10, 0x22])));
        assert!(!ends_session(&[0x10, 0x01], &Ok(vec![0x50, 0x03])));
        assert!(!ends_session(&[0x11, 0x01], &Ok(vec![0x51])));
        assert!(!ends_session(&[0x10, 0x83], &silence));
        assert!(!ends_session(&[0x11, 0x84], &silence));
    }

    #[test]
    fn only_a_positive_answer_that_echoes_the_item_settles_it() {
        let ret = [0x2F, 0x01, 0x23, 0x00];
        let stop = [0x31, 0x02, 0x02, 0x10];
        let settles = |request: &[u8], response: Vec<u8>| {
            matches!(
                judge(request, &Ok(response), &[], None),
                Some(ControlOutcome::Settled {
                    by: SettledBy::Answer,
                    ..
                })
            )
        };
        assert!(settles(&ret, vec![0x6F, 0x01, 0x23, 0x00, 0x00]));
        assert!(!settles(&ret, vec![0x6F, 0x04, 0x56, 0x00, 0x00]));
        assert!(!settles(&ret, vec![0x6F, 0x01]));
        assert!(settles(&stop, vec![0x71, 0x02, 0x02, 0x10]));
        assert!(!settles(&stop, vec![0x71, 0x02, 0x02, 0x11]));
        assert!(!settles(&stop, vec![0x71]));
    }

    #[tokio::test(start_paused = true)]
    async fn a_cleanup_deadline_is_waited_for_until_it_and_the_margin_pass() {
        let deadline = CleanupDeadline::default();
        let margin = Duration::from_secs(5);
        assert_eq!(deadline.wait_until(margin), None);
        deadline.begin(Duration::from_secs(10));
        let until = Instant::now() + Duration::from_secs(15);
        assert_eq!(deadline.wait_until(margin), Some(until));
        // A shorter allowance does not bring the end forward.
        deadline.begin(Duration::from_secs(1));
        assert_eq!(deadline.wait_until(margin), Some(until));
        tokio::time::advance(Duration::from_secs(16)).await;
        assert_eq!(deadline.wait_until(margin), None);
    }
}
