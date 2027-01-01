//! Holding a job for on-site approval (design 6.3, 6.8 axis 3, ADR-564).
//!
//! A job that needs on-site approval ([`needs_on_site_approval`]) and has no decision on record
//! leaves the queue for the waiting set, after every check that comes before the VCI, and nothing
//! of it reaches the vehicle. [`Approvals::decide`] takes a person's decision, which the approval
//! token the server signed for them names (ADR-580); the decision is made durable, its
//! `onSiteDecision` event is appended to the outbox, and the job is queued again as a held job, so
//! it passes the checks of a held job once more ([`super::resume`]). The start deadline queues it
//! too, and it then ends `expired`. A job is in one place at a time: the queue, being served,
//! waiting to be queued again, or the waiting set. While its decision is written it keeps its
//! place in the waiting set, where nothing else takes it.

use shared_proto::{ApprovalRefusal, ApprovalToken, ApprovalTokenError, OnSiteDecision};

use super::*;
use crate::control::EventError;
use crate::on_site_decisions::{DecisionFileError, OnSiteDecisions, RecordedDecision};
use crate::operator_policy::OperatorPolicy;

/// Whether a job waits for a person at the vehicle: its instruction says so, or it is an actuator
/// test, which waits whatever the level says (ADR-558).
fn needs_on_site_approval(level: ConfirmationLevel, kind: JobKind) -> bool {
    level == ConfirmationLevel::OnSiteApproval || kind == JobKind::ActuatorTest
}

/// Why an approval token is not one the agent accepts.
#[derive(Debug, thiserror::Error)]
pub enum TokenFault {
    #[error("the token's envelope does not open")]
    Envelope(#[from] shared_crypto::instruction::OpenError),
    #[error("the token's body does not read")]
    Body(#[from] ApprovalTokenError),
}

/// Why a decision cannot be taken although the job waits for one.
#[derive(Debug, thiserror::Error)]
pub enum Unavailability {
    #[error("the agent is stopping")]
    Stopping,
    #[error("the decision was not recorded")]
    Store(#[from] DecisionFileError),
}

/// Why [`Approvals::decide`] did not take a decision.
#[derive(Debug, thiserror::Error)]
pub enum DecideError {
    #[error("the approval token is not one this agent accepts")]
    BadToken(#[source] TokenFault),
    #[error("the approval token does not allow this decision")]
    Refused(#[source] ApprovalRefusal),
    /// The job does not wait for a decision: it is unknown, queued, being decided, decided,
    /// ended, superseded, cancelled or past its start deadline.
    #[error("the job does not wait for on-site approval")]
    NotWaiting,
    /// The job still waits and the decision can be given again. A decision whose write reached
    /// the file before it failed stands all the same, and the job then goes on by it.
    #[error("the decision cannot be taken now")]
    Unavailable(#[source] Unavailability),
    /// The task that took the decision failed: it may or may not stand.
    #[error("the decision's task failed")]
    Uncertain(#[source] tokio::task::JoinError),
}

/// Why the event of a decision on record was not appended and recorded as appended.
#[derive(Debug, thiserror::Error)]
pub(super) enum ReportError {
    #[error("the decision's event was not appended")]
    Append(#[from] EventError),
    #[error("the decision's report was not recorded")]
    Record(#[from] DecisionFileError),
    #[error("the decision's report task failed")]
    Task(#[from] tokio::task::JoinError),
}

/// A job that waits.
struct Parked {
    generation: u64,
    /// The start deadline of its instruction.
    deadline: u64,
    /// `None` while its decision is being written.
    held: Option<HeldJob>,
}

/// A waiting job taken for the writing of its decision. Dropped without [`Deciding::decided`],
/// as after a failed write, it gives the job back to the waiting set.
struct Deciding<'a> {
    approvals: &'a Approvals,
    job_id: &'a str,
    generation: u64,
    held: Option<HeldJob>,
}

impl Deciding<'_> {
    /// Takes the job out of the waiting set, unless a later generation took its place there.
    fn decided(mut self) -> Option<HeldJob> {
        let mut waiting = self.approvals.waiting();
        if waiting
            .get(self.job_id)
            .is_some_and(|parked| parked.generation == self.generation)
        {
            waiting.remove(self.job_id);
        }
        self.held.take()
    }
}

impl Drop for Deciding<'_> {
    fn drop(&mut self) {
        let Some(held) = self.held.take() else {
            return;
        };
        if let Some(parked) = self.approvals.waiting().get_mut(self.job_id)
            && parked.generation == self.generation
        {
            parked.held = Some(held);
        }
    }
}

/// The waiting set and what takes a decision: shared by the serving task and [`JobIntake`].
pub(super) struct Approvals {
    /// By job ID: a job waits under one generation. Whoever takes a job's [`Parked::held`] under
    /// this lock is the only one to queue it. Locked before the queue, and never across a file
    /// write.
    waiting: Mutex<HashMap<String, Parked>>,
    pub(super) decisions: OnSiteDecisions,
    ledger: ReceivedJobs,
    trust: Arc<Trust>,
    marks: IssueMark,
    clock: Arc<dyn Clock>,
    outbox: SharedOutbox,
    queue: Arc<Queue>,
    stop: Stop,
    /// Held while a decision is reported, so that it is appended once: the jobs and generations
    /// whose event this process appended, whatever became of their `Reported` record.
    reporting: tokio::sync::Mutex<HashSet<(String, u64)>>,
}

impl Approvals {
    pub(super) fn new<S>(parts: &Parts<S>, queue: Arc<Queue>, stop: Stop) -> Arc<Approvals> {
        Arc::new(Approvals {
            waiting: Mutex::default(),
            decisions: parts.resume.decisions.clone(),
            ledger: parts.resume.ledger.clone(),
            trust: Arc::clone(&parts.resume.trust),
            marks: parts.marks.clone(),
            clock: Arc::clone(&parts.clock),
            outbox: parts.outbox.clone(),
            queue,
            stop,
            reporting: tokio::sync::Mutex::default(),
        })
    }

    fn waiting(&self) -> std::sync::MutexGuard<'_, HashMap<String, Parked>> {
        self.waiting.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether the ledger holds a later generation of the job than `generation`.
    fn superseded(&self, job_id: &str, generation: u64) -> bool {
        self.ledger
            .highest(job_id)
            .is_some_and(|highest| highest > generation)
    }

    /// Puts the job in the waiting set; false when a later generation took its place.
    pub(super) fn park(&self, held: HeldJob, deadline: u64) -> bool {
        let mut waiting = self.waiting();
        if self.superseded(&held.job_id, held.generation) {
            return false;
        }
        let parked_id = held.job_id.clone();
        let parked = Parked {
            generation: held.generation,
            deadline,
            held: Some(held),
        };
        waiting.insert(parked_id, parked);
        true
    }

    /// Lets a waiting job of an earlier generation than `generation` go, with no event.
    pub(super) fn drop_superseded(&self, job_id: &str, generation: u64) {
        let mut waiting = self.waiting();
        if waiting
            .get(job_id)
            .is_some_and(|parked| parked.generation < generation)
        {
            waiting.remove(job_id);
        }
    }

    /// The generation under which the job waits.
    #[cfg(test)]
    pub(super) fn waiting_generation(&self, job_id: &str) -> Option<u64> {
        self.waiting().get(job_id).map(|parked| parked.generation)
    }

    /// Whether the job's decision is being written.
    #[cfg(test)]
    pub(super) fn being_decided(&self, job_id: &str) -> bool {
        self.waiting()
            .get(job_id)
            .is_some_and(|parked| parked.held.is_none())
    }

    pub(super) fn any_waiting(&self) -> bool {
        !self.waiting().is_empty()
    }

    /// Whether a job waits that a decision can still be taken of: one before its start deadline
    /// that no operator cancelled.
    pub(super) fn awaits_decision(&self) -> bool {
        let waiting = self.waiting();
        if waiting.is_empty() {
            return false;
        }
        let now = self.marks.now(&*self.clock);
        waiting.iter().any(|(job_id, parked)| {
            now < parked.deadline && !self.queue.is_cancel_noted(job_id, parked.generation)
        })
    }

    /// Resolves once the intake is asked to stop.
    pub(super) async fn stopped(&self) {
        self.stop.requested().await;
    }

    /// Queues every waiting job whose start deadline has passed or that the operator cancelled,
    /// which the checks of a held job then end, and every one whose decision reached the file
    /// although its write reported a failure.
    pub(super) fn wake_due(&self) {
        let mut waiting = self.waiting();
        if waiting.is_empty() {
            return;
        }
        let now = self.marks.now(&*self.clock);
        let due: Vec<String> = waiting
            .iter()
            .filter(|(job_id, parked)| {
                parked.held.as_ref().is_some_and(|held| {
                    now >= parked.deadline
                        || self.decisions.get(job_id, parked.generation).is_some()
                        || self.queue.is_cancelled(&Entry::held_key(held))
                })
            })
            .map(|(job_id, _)| job_id.clone())
            .collect();
        for job_id in due {
            if let Some(held) = waiting.remove(&job_id).and_then(|parked| parked.held) {
                self.enqueue(held);
            }
        }
    }

    fn enqueue(&self, held: HeldJob) {
        let mut state = self.queue.lock();
        if state.closed {
            return;
        }
        state.ready.push_back(Entry::Held(held));
        drop(state);
        self.queue.ready.notify_one();
    }

    /// Takes the decision on `job` that `token` names. On `Ok` the decision is on record and the
    /// job is queued; its event is appended, or owed when the outbox did not take it. The work goes
    /// on when the caller drops the future. Needs a tokio runtime.
    pub(super) async fn decide(
        self: Arc<Self>,
        job: JobId,
        token: Vec<u8>,
    ) -> Result<(), DecideError> {
        tokio::spawn(self.decide_to_the_end(job, token))
            .await
            .unwrap_or_else(|error| {
                tracing::error!(
                    error = &error as &dyn std::error::Error,
                    "a decision's task failed"
                );
                Err(DecideError::Uncertain(error))
            })
    }

    async fn decide_to_the_end(
        self: Arc<Self>,
        job: JobId,
        token: Vec<u8>,
    ) -> Result<(), DecideError> {
        let job_id = job.0.clone();
        let approvals = Arc::clone(&self);
        let (held, decision, recorded) =
            tokio::task::spawn_blocking(move || approvals.take_decision(&job, &token))
                .await
                .unwrap_or_else(|error| {
                    tracing::error!(
                        error = &error as &dyn std::error::Error,
                        "a decision's task failed"
                    );
                    Err(DecideError::Uncertain(error))
                })?;
        let span = crate::logging::job_span_without_vci(&JobKey {
            job_id: JobId(recorded.job_id.clone()),
            generation: recorded.generation,
        });
        let approved = recorded.approved;
        // Its own task, so that the job is queued whatever becomes of the report.
        let approvals = Arc::clone(&self);
        let reported = tokio::spawn(
            async move {
                tracing::info!(approved, "a decision was taken at the vehicle");
                if let Err(error) = approvals.report(&recorded).await {
                    tracing::warn!(
                        error = &error as &dyn std::error::Error,
                        "the decision stands and its report is owed"
                    );
                }
            }
            .instrument(span),
        )
        .await;
        if let Err(error) = reported {
            tracing::error!(
                error = &error as &dyn std::error::Error,
                "the report's task failed; the decision stands"
            );
        }
        self.enqueue(held);
        // A decision whose write had reported a failure stands as it was first given.
        if approved == (decision == OnSiteDecision::Approve) {
            Ok(())
        } else {
            Err(not_waiting(&job_id, "an earlier decision stands"))
        }
    }

    /// Checks the token, then records the decision and takes the job out of the waiting set.
    /// Blocking (file syncs).
    fn take_decision(
        &self,
        job: &JobId,
        token: &[u8],
    ) -> Result<(HeldJob, OnSiteDecision, RecordedDecision), DecideError> {
        let token = self.open_token(token).map_err(|fault| {
            tracing::warn!(
                error = &fault as &dyn std::error::Error,
                "an approval token was refused"
            );
            DecideError::BadToken(fault)
        })?;
        let now = self.marks.now(&*self.clock);
        let owner =
            OperatorPolicy::of_preset(&self.trust.preset).required_operator(&self.trust.owner_id);
        token
            .check(&AgentId(self.trust.agent_id.clone()), job, owner, now)
            .map_err(|refusal| {
                tracing::warn!(
                    error = &refusal as &dyn std::error::Error,
                    "an approval token does not allow the decision"
                );
                DecideError::Refused(refusal)
            })?;
        let deciding = self.begin_deciding(&job.0, now)?;
        let recorded = self
            .record(RecordedDecision {
                job_id: job.0.clone(),
                generation: deciding.generation,
                approved: token.decision == OnSiteDecision::Approve,
                operator_id: token.operator_id,
                decided_at: self.clock.now_unix(),
            })
            .map_err(|error| {
                tracing::warn!(
                    error = &error as &dyn std::error::Error,
                    "the decision was not recorded; the job goes on waiting"
                );
                DecideError::Unavailable(error.into())
            })?;
        let held = deciding
            .decided()
            .ok_or_else(|| not_waiting(&job.0, "another decision took it"))?;
        Ok((held, token.decision, recorded))
    }

    /// Takes the job `job_id` out of reach of everything else while its decision is written.
    fn begin_deciding<'a>(
        &'a self,
        job_id: &'a str,
        now: u64,
    ) -> Result<Deciding<'a>, DecideError> {
        let mut waiting = self.waiting();
        let Some(parked) = waiting.get_mut(job_id) else {
            return Err(not_waiting(job_id, "it is not in the waiting set"));
        };
        let generation = parked.generation;
        if self.superseded(job_id, generation) {
            waiting.remove(job_id);
            return Err(not_waiting(job_id, "a later generation took its place"));
        }
        // Under the waiting set's lock, so that a job given back after a failed write is refused
        // too.
        if self.queue.is_cancel_noted(job_id, generation) {
            return Err(not_waiting(job_id, "the operator cancelled it"));
        }
        if now >= parked.deadline {
            return Err(not_waiting(job_id, "its start deadline has passed"));
        }
        if self.stop.is_set() || self.queue.lock().closed {
            return Err(DecideError::Unavailable(Unavailability::Stopping));
        }
        let Some(held) = parked.held.take() else {
            return Err(not_waiting(job_id, "another decision of it is being taken"));
        };
        Ok(Deciding {
            approvals: self,
            job_id,
            generation,
            held: Some(held),
        })
    }

    fn open_token(&self, token: &[u8]) -> Result<ApprovalToken, TokenFault> {
        let payload = shared_crypto::approval::open(&self.trust.instruction_key, token)?;
        Ok(ApprovalToken::decode(payload)?)
    }

    /// Makes `decision` durable and returns the one that stands: an earlier one of the same job
    /// and generation, when a write that reported a failure had reached the file.
    fn record(&self, decision: RecordedDecision) -> Result<RecordedDecision, DecisionFileError> {
        self.decisions.reopen_if_poisoned()?;
        if let Some(earlier) = self.decisions.get(&decision.job_id, decision.generation) {
            return Ok(earlier);
        }
        self.decisions.decided(decision.clone())?;
        Ok(decision)
    }

    /// Appends the event of `decision` and records that it is there, unless it is recorded
    /// already. An event this process appended is not appended again: only its record is tried.
    pub(super) async fn report(&self, decision: &RecordedDecision) -> Result<(), ReportError> {
        let mut appended = self.reporting.lock().await;
        if !self
            .decisions
            .is_owed(&decision.job_id, decision.generation)
        {
            return Ok(());
        }
        let id = (decision.job_id.clone(), decision.generation);
        if !appended.contains(&id) {
            self.outbox
                .append_on_site_decision(
                    decision.job_id.clone(),
                    decision.operator_id.clone(),
                    decision.approved,
                    ngr_oplog::utc_seconds(decision.decided_at),
                )
                .await?;
            appended.insert(id);
        }
        let (decisions, job_id, generation) = (
            self.decisions.clone(),
            decision.job_id.clone(),
            decision.generation,
        );
        tokio::task::spawn_blocking(move || {
            decisions.reopen_if_poisoned()?;
            decisions.reported(&job_id, generation)
        })
        .await??;
        Ok(())
    }
}

/// Refuses a decision on a job that does not wait, and logs why.
fn not_waiting(job_id: &str, cause: &str) -> DecideError {
    tracing::info!(
        job_id,
        cause,
        "a decision is not taken: the job does not wait"
    );
    DecideError::NotWaiting
}

impl<S: WorkerSupply> Worker<S> {
    /// The last step before the VCI: whether the job may go on to it. A job that needs on-site
    /// approval and has none on record waits, unless it has begun: the record of its approval is
    /// then lost, and it ends by its journal's standing.
    pub(super) async fn hold(
        &self,
        instruction: &VerifiedInstruction,
        key: &JobKey,
        mode: &RunMode,
    ) -> Result<(), Ending> {
        let named = instruction.instruction();
        if !needs_on_site_approval(named.confirmation_level, named.kind) {
            return Ok(());
        }
        match self
            .approvals
            .decisions
            .get(&named.job_id.0, named.ownership_generation)
        {
            Some(decision) if decision.approved => Ok(()),
            Some(_) => Err(Ending::state(JobState::Cancelled)),
            None if !mode.first_run() => {
                tracing::warn!("a job that has begun holds no record of its approval; it ends");
                Err(Ending::state(job_report::ended_by_standing(
                    true,
                    mode.standing.as_ref(),
                    mode.in_open_section(),
                    FailureCode::Internal,
                )))
            }
            None => {
                if self
                    .approvals
                    .park(held_of(instruction), named.start_deadline)
                {
                    tracing::info!("the job waits for on-site approval");
                    if let Some(attempt) = mode.attempt {
                        self.withdraw_attempt(key, attempt).await;
                    }
                    Err(Ending::AwaitingApproval)
                } else {
                    Err(Ending::Dropped)
                }
            }
        }
    }
}
