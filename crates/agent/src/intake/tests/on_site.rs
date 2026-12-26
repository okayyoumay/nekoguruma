//! Holding a job for on-site approval (ADR-564): what waits, what a decision takes, and how a
//! waiting job ends.

use std::sync::atomic::AtomicU64;

use shared_proto::{APPROVAL_TOKEN_VERSION, ApprovalRefusal, ApprovalToken};

use super::*;
use crate::outbox::Step;

/// A clock a test sets, so that a boundary is judged at exactly its second.
struct ManualClock(AtomicU64);

impl ManualClock {
    fn set(&self, now: u64) {
        self.0.store(now, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now_unix(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

/// A rig whose device clock stands at `NOW` until the test sets it.
fn rig_on_a_manual_clock(preset: &'static str) -> (Rig, Arc<ManualClock>) {
    let clock = Arc::new(ManualClock(AtomicU64::new(NOW)));
    let rig = Rig::build(
        Arc::new(NoPlans),
        Arc::<ManualClock>::clone(&clock),
        preset,
        |_| Vec::new(),
    );
    (rig, clock)
}

/// An actuator test that only reads, so that a debug and a release build treat it alike.
pub(super) fn actuator_test(job: u32) -> Spec {
    Spec::new(job, JobKind::ActuatorTest, &[&actuator_document()])
}

/// What an approval token of a test says.
pub(super) struct Token {
    job: u32,
    agent: &'static str,
    operator: &'static str,
    issued_at: u64,
    expires_at: u64,
}

impl Token {
    pub(super) fn of(job: u32) -> Token {
        Token {
            job,
            agent: AGENT_ID,
            operator: "operator",
            issued_at: NOW,
            expires_at: NOW + 300,
        }
    }

    fn payload(&self) -> Vec<u8> {
        ApprovalToken {
            version: APPROVAL_TOKEN_VERSION,
            tenant_id: "tenant".to_owned(),
            operator_id: self.operator.to_owned(),
            agent_id: AgentId(self.agent.to_owned()),
            job_id: JobId(job_id(self.job)),
            issued_at: self.issued_at,
            expires_at: self.expires_at,
        }
        .encode()
        .unwrap()
    }

    pub(super) fn seal(&self, key: &SigningKey) -> Vec<u8> {
        shared_crypto::approval::seal(key, &self.payload()).unwrap()
    }
}

impl Rig {
    /// What the channel does for a job: records it in the ledger, then hands it over.
    pub(super) async fn deliver_recorded(&self, spec: &Spec) -> HeldJob {
        self.objects.has(&reading_document());
        self.objects.has(&actuator_document());
        let envelope = spec.seal(&self.signer);
        self.ledger
            .record(&job_id(spec.job), spec.generation, &envelope)
            .unwrap();
        let verified = instruction::open(&envelope, &self.signer.public_key(), AGENT_ID).unwrap();
        let held = held_of(&verified);
        self.intake.take(verified).await.unwrap();
        self.intake.received(&job_id(spec.job), spec.generation);
        held
    }

    /// Waits until the job waits for approval under `generation`.
    pub(super) async fn waits(&self, job: u32, generation: u64) {
        for _ in 0..2_000 {
            if self.intake.approvals.waiting_generation(&job_id(job)) == Some(generation) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!(
            "job {job} does not wait; events: {:?}",
            self.events(job).await
        );
    }

    pub(super) async fn decide(
        &self,
        job: u32,
        token: &Token,
        decision: Decision,
    ) -> Result<(), DecideError> {
        let token = token.seal(&self.signer);
        self.intake
            .decide(&JobId(job_id(job)), &token, decision)
            .await
    }

    /// The `onSiteDecision` events of the job.
    async fn decision_events(&self, job: u32) -> Vec<serde_json::Value> {
        let wanted = job_id(job);
        self.outbox
            .texts_for_test()
            .await
            .iter()
            .map(|text| serde_json::from_str::<serde_json::Value>(text).unwrap())
            .filter(|event| event["jobId"] == wanted.as_str() && event.get("approved").is_some())
            .collect()
    }

    pub(super) fn vci_lookups(&self) -> usize {
        self.vcis.found.load(Ordering::SeqCst)
    }
}

/// How a job that reaches the VCI ends in these tests, which have no worker.
pub(super) fn ran() -> (String, Option<String>) {
    state("preconditionFailed", Some("linkNotOpened"))
}

fn approved(value: bool) -> (String, Option<String>) {
    state(&format!("onSiteDecision:{value}"), None)
}

fn assert_refused(result: &Result<(), DecideError>, refusal: ApprovalRefusal) {
    assert!(
        matches!(result, Err(DecideError::Refused(found)) if *found == refusal),
        "{refusal:?}: {result:?}"
    );
}

pub(super) fn assert_not_waiting(result: &Result<(), DecideError>) {
    assert!(matches!(result, Err(DecideError::NotWaiting)), "{result:?}");
}

#[tokio::test(start_paused = true)]
async fn a_two_person_job_is_refused_before_any_fetch() {
    let rig = Rig::new();
    let mut spec = actuator_test(1);
    spec.level = ConfirmationLevel::TwoPerson;
    rig.deliver_recorded(&spec).await;
    assert_eq!(
        rig.ended(1).await,
        state("failed", Some("instructionRejected"))
    );
    assert!(rig.objects.fetches().is_empty());
    assert_eq!(rig.vci_lookups(), 0);
}

/// A waiting job has had nothing sent to the vehicle, has no event of its own and does not keep
/// the job behind it from being served.
#[tokio::test(start_paused = true)]
async fn a_waiting_job_sends_nothing_and_does_not_block_the_next_one() {
    let rig = Rig::new();
    rig.deliver_recorded(&actuator_test(1)).await;
    let mut leveled = Spec::new(2, JobKind::Acquire, &[&reading_document()]);
    leveled.level = ConfirmationLevel::OnSiteApproval;
    rig.deliver_recorded(&leveled).await;
    rig.deliver_recorded(&Spec::new(3, JobKind::Acquire, &[&reading_document()]))
        .await;
    assert_eq!(rig.ended(3).await, ran());
    rig.waits(1, 1).await;
    rig.waits(2, 1).await;
    assert!(rig.events(1).await.is_empty());
    assert!(rig.events(2).await.is_empty());
    assert_eq!(rig.vci_lookups(), 1, "only the third job reached a VCI");
    assert!(rig.outcomes.owed().is_empty());
}

#[tokio::test(start_paused = true)]
async fn an_approved_job_is_reported_and_then_runs() {
    let (rig, clock) = rig_on_a_manual_clock("personal");
    rig.deliver_recorded(&actuator_test(1)).await;
    rig.waits(1, 1).await;
    clock.set(NOW + 1);
    rig.decide(1, &Token::of(1), Decision::Approve)
        .await
        .unwrap();
    assert_eq!(rig.ended(1).await, ran());
    assert_eq!(rig.events(1).await, vec![approved(true), ran()]);
    assert_eq!(rig.vci_lookups(), 1);
    let events = rig.decision_events(1).await;
    assert_eq!(events[0]["operatorId"], "operator");
    // NOW + 1 as a date-time: the device's time of the decision.
    assert_eq!(events[0]["decidedAt"], "1970-01-12T13:46:41Z");
    assert!(rig.decisions.owed().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_refused_job_is_reported_and_then_cancelled_without_a_run() {
    let rig = Rig::new();
    rig.deliver_recorded(&actuator_test(1)).await;
    rig.waits(1, 1).await;
    rig.decide(1, &Token::of(1), Decision::Refuse)
        .await
        .unwrap();
    assert_eq!(rig.ended(1).await, state("cancelled", None));
    assert_eq!(
        rig.events(1).await,
        vec![approved(false), state("cancelled", None)]
    );
    assert_eq!(rig.vci_lookups(), 0);
    assert!(!rig.locks_taken());
}

/// The first decision stands: a second one, of a job decided, unknown, queued or ended, finds
/// nothing waiting.
#[tokio::test(start_paused = true)]
async fn a_decision_on_a_job_that_does_not_wait_is_not_waiting() {
    let rig = Rig::new();
    // Unknown.
    assert_not_waiting(&rig.decide(9, &Token::of(9), Decision::Approve).await);
    // Queued behind a job that holds the queue.
    rig.objects.then(Answer::Held);
    rig.deliver_recorded(&Spec::new(1, JobKind::Acquire, &[&reading_document()]))
        .await;
    rig.deliver_recorded(&actuator_test(2)).await;
    assert_not_waiting(&rig.decide(2, &Token::of(2), Decision::Approve).await);
    rig.objects.release();
    rig.waits(2, 1).await;
    // Ended.
    rig.ended(1).await;
    assert_not_waiting(&rig.decide(1, &Token::of(1), Decision::Approve).await);
    // Decided already.
    rig.decide(2, &Token::of(2), Decision::Refuse)
        .await
        .unwrap();
    assert_not_waiting(&rig.decide(2, &Token::of(2), Decision::Approve).await);
    assert_eq!(rig.ended(2).await, state("cancelled", None));
    assert_not_waiting(&rig.decide(2, &Token::of(2), Decision::Approve).await);
    assert_eq!(rig.decision_events(2).await.len(), 1);
}

/// On the personal preset the approving operator is the registered owner; the token names this
/// agent and the job decided.
#[tokio::test(start_paused = true)]
async fn a_token_for_another_agent_job_or_operator_is_refused() {
    let rig = Rig::new();
    rig.deliver_recorded(&actuator_test(1)).await;
    rig.waits(1, 1).await;
    let mut agent = Token::of(1);
    agent.agent = "0194f0a2-7c3e-7d11-8a52-ffffffffffff";
    let mut operator = Token::of(1);
    operator.operator = "someone-else";
    assert_refused(
        &rig.decide(1, &agent, Decision::Approve).await,
        ApprovalRefusal::OtherAgent,
    );
    assert_refused(
        &rig.decide(1, &Token::of(2), Decision::Approve).await,
        ApprovalRefusal::OtherJob,
    );
    assert_refused(
        &rig.decide(1, &operator, Decision::Approve).await,
        ApprovalRefusal::OtherOperator,
    );
    rig.waits(1, 1).await;
    assert!(rig.events(1).await.is_empty());
}

#[tokio::test(start_paused = true)]
async fn on_the_shared_preset_any_operator_the_server_chose_may_decide() {
    let (rig, _clock) = rig_on_a_manual_clock("shared");
    rig.deliver_recorded(&actuator_test(1)).await;
    rig.waits(1, 1).await;
    let mut token = Token::of(1);
    token.operator = "someone-else";
    rig.decide(1, &token, Decision::Approve).await.unwrap();
    assert_eq!(rig.ended(1).await, ran());
    assert_eq!(
        rig.decision_events(1).await[0]["operatorId"],
        "someone-else"
    );
}

#[tokio::test(start_paused = true)]
async fn a_token_that_does_not_open_or_read_is_a_bad_token() {
    let rig = Rig::new();
    let spec = actuator_test(1);
    rig.deliver_recorded(&spec).await;
    rig.waits(1, 1).await;
    let other = SigningKey::generate().unwrap();
    let tokens = [
        Token::of(1).seal(&other),
        b"not a token".to_vec(),
        // A job instruction's envelope is signed under another tag.
        spec.seal(&rig.signer),
        envelope::seal(&rig.signer, &Token::of(1).payload()).unwrap(),
    ];
    for token in tokens {
        let result = rig
            .intake
            .decide(&JobId(job_id(1)), &token, Decision::Approve)
            .await;
        assert!(
            matches!(result, Err(DecideError::BadToken(TokenFault::Envelope(_)))),
            "{result:?}"
        );
    }
    let junk = shared_crypto::approval::seal(&rig.signer, b"junk").unwrap();
    let result = rig
        .intake
        .decide(&JobId(job_id(1)), &junk, Decision::Approve)
        .await;
    assert!(
        matches!(result, Err(DecideError::BadToken(TokenFault::Body(_)))),
        "{result:?}"
    );
    rig.waits(1, 1).await;
}

/// The token is refused from its expiry on, with no allowance.
#[tokio::test(start_paused = true)]
async fn a_token_expires_at_exactly_its_expiry() {
    let (rig, clock) = rig_on_a_manual_clock("personal");
    rig.deliver_recorded(&actuator_test(1)).await;
    rig.waits(1, 1).await;
    clock.set(NOW + 300);
    assert_refused(
        &rig.decide(1, &Token::of(1), Decision::Approve).await,
        ApprovalRefusal::Expired,
    );
    clock.set(NOW + 299);
    rig.decide(1, &Token::of(1), Decision::Approve)
        .await
        .unwrap();
}

/// A device clock behind the highest issue time does not keep an expired token alive, and a
/// token issued after "now" is not refused for that.
#[tokio::test(start_paused = true)]
async fn a_token_is_judged_against_the_issue_mark_and_may_be_issued_later_than_now() {
    let rig = Rig::new();
    rig.deliver_recorded(&actuator_test(1)).await;
    rig.waits(1, 1).await;
    rig.marks.raise(NOW + 300);
    assert_refused(
        &rig.decide(1, &Token::of(1), Decision::Approve).await,
        ApprovalRefusal::Expired,
    );
    let mut later = Token::of(1);
    later.issued_at = NOW + 500;
    later.expires_at = NOW + 599;
    rig.decide(1, &later, Decision::Approve).await.unwrap();
    assert_eq!(rig.marks.highest(), NOW + 300, "a token raises no mark");
}

#[tokio::test(start_paused = true)]
async fn a_job_nobody_decides_ends_expired_at_its_start_deadline() {
    let rig = Rig::new();
    let mut spec = actuator_test(1);
    spec.deadline_in = 30;
    rig.deliver_recorded(&spec).await;
    rig.waits(1, 1).await;
    assert_eq!(rig.ended(1).await, state("expired", None));
    assert_eq!(rig.events(1).await, vec![state("expired", None)]);
    assert_eq!(rig.vci_lookups(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_decision_at_the_start_deadline_is_not_waiting_and_the_job_expires() {
    let (rig, clock) = rig_on_a_manual_clock("personal");
    let mut spec = actuator_test(1);
    spec.deadline_in = 30;
    rig.deliver_recorded(&spec).await;
    rig.waits(1, 1).await;
    clock.set(NOW + 30);
    assert_not_waiting(&rig.decide(1, &Token::of(1), Decision::Approve).await);
    assert_eq!(rig.ended(1).await, state("expired", None));
    assert!(rig.decision_events(1).await.is_empty());
}

/// A decision that cannot be recorded leaves the job waiting, and can be given again.
#[tokio::test(start_paused = true)]
async fn a_decision_that_is_not_recorded_can_be_given_again() {
    let rig = Rig::new();
    rig.deliver_recorded(&actuator_test(1)).await;
    rig.waits(1, 1).await;
    *rig.decisions_fail.lock().unwrap() = Some(Step::BeforeWrite);
    let result = rig.decide(1, &Token::of(1), Decision::Approve).await;
    assert!(
        matches!(
            result,
            Err(DecideError::Unavailable(Unavailability::Store(_)))
        ),
        "{result:?}"
    );
    rig.waits(1, 1).await;
    assert!(rig.events(1).await.is_empty());
    *rig.decisions_fail.lock().unwrap() = None;
    rig.decide(1, &Token::of(1), Decision::Approve)
        .await
        .unwrap();
    assert_eq!(rig.ended(1).await, ran());
}

/// A write that reaches the file and then reports a failure has decided the job: the first
/// decision stands, also against a different second one.
#[tokio::test(start_paused = true)]
async fn a_decision_that_reached_the_file_stands_against_a_later_one() {
    let rig = Rig::new();
    rig.deliver_recorded(&actuator_test(1)).await;
    rig.waits(1, 1).await;
    *rig.decisions_fail.lock().unwrap() = Some(Step::AfterRename);
    let result = rig.decide(1, &Token::of(1), Decision::Refuse).await;
    assert!(
        matches!(result, Err(DecideError::Unavailable(_))),
        "{result:?}"
    );
    *rig.decisions_fail.lock().unwrap() = None;
    assert_not_waiting(&rig.decide(1, &Token::of(1), Decision::Approve).await);
    assert_eq!(rig.ended(1).await, state("cancelled", None));
    assert_eq!(
        rig.events(1).await,
        vec![approved(false), state("cancelled", None)]
    );
    assert_eq!(rig.vci_lookups(), 0);
}

/// With an outbox that takes nothing the decision stands and the job goes on; the event is
/// appended once the outbox works again, before the job's end.
#[tokio::test(start_paused = true)]
async fn a_decision_the_outbox_did_not_take_is_owed_and_appended_later() {
    let rig = Rig::new();
    rig.deliver_recorded(&actuator_test(1)).await;
    rig.waits(1, 1).await;
    rig.outbox_fails.store(true, Ordering::SeqCst);
    rig.decide(1, &Token::of(1), Decision::Approve)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(rig.vci_lookups(), 1, "the job went on");
    assert!(rig.events(1).await.is_empty());
    assert_eq!(rig.decisions.owed().len(), 1);
    rig.outbox_fails.store(false, Ordering::SeqCst);
    rig.outbox.reopen_if_poisoned().await.unwrap();
    tokio::time::sleep(OWED_RETRY + Duration::from_secs(5)).await;
    assert_eq!(rig.events(1).await, vec![approved(true), ran()]);
    assert!(rig.decisions.owed().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_decision_during_a_stop_is_unavailable() {
    let rig = Rig::new();
    rig.deliver_recorded(&actuator_test(1)).await;
    rig.waits(1, 1).await;
    rig.handle.stop();
    rig.handle.stopped().await;
    let result = rig.decide(1, &Token::of(1), Decision::Approve).await;
    assert!(
        matches!(
            result,
            Err(DecideError::Unavailable(Unavailability::Stopping))
        ),
        "{result:?}"
    );
    assert!(rig.decisions.owed().is_empty());
}

/// Restarts never end a job nobody has decided: parking it is no attempt.
#[tokio::test(start_paused = true)]
async fn a_waiting_job_waits_again_after_every_restart() {
    let mut rig = Rig::new();
    let held = rig.deliver_recorded(&actuator_test(1)).await;
    rig.waits(1, 1).await;
    for _ in 0..6 {
        rig.restart(vec![held.clone()]).await;
        rig.waits(1, 1).await;
    }
    assert!(
        rig.events(1)
            .await
            .iter()
            .all(|event| *event == state("received", None))
    );
    assert_eq!(rig.attempts.count(&job_id(1), 1, None), 0);
    rig.decide(1, &Token::of(1), Decision::Approve)
        .await
        .unwrap();
    assert_eq!(rig.ended(1).await, ran());
    assert_eq!(rig.attempts.count(&job_id(1), 1, None), 1);
}

pub(super) fn recorded(job: u32, approved: bool) -> RecordedDecision {
    RecordedDecision {
        job_id: job_id(job),
        generation: 1,
        approved,
        operator_id: "operator".to_owned(),
        decided_at: NOW,
    }
}

/// A decision recorded and not reported before the agent ended is reported once after it starts,
/// before the job is served.
#[tokio::test(start_paused = true)]
async fn an_approval_not_reported_before_a_restart_is_reported_once_and_the_job_runs() {
    let mut rig = Rig::holding_jobs(|held| {
        held.decisions.decided(recorded(1, true)).unwrap();
        vec![held.record(&actuator_test(1))]
    });
    rig.objects.has(&actuator_document());
    assert_eq!(rig.ended(1).await, ran());
    assert_eq!(
        rig.events(1).await,
        vec![approved(true), state("received", None), ran()]
    );
    rig.restart(Vec::new()).await;
    tokio::time::sleep(OWED_RETRY * 2).await;
    assert_eq!(rig.decision_events(1).await.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn an_approval_past_the_start_deadline_at_a_restart_ends_expired() {
    let rig = Rig::holding_jobs(|held| {
        held.decisions.decided(recorded(1, true)).unwrap();
        let mut spec = actuator_test(1);
        spec.deadline_in = 0;
        vec![held.record(&spec)]
    });
    assert_eq!(rig.ended(1).await, state("expired", None));
    assert_eq!(rig.vci_lookups(), 0);
}

/// A refusal recorded and reported ends the job cancelled at the restart, with nothing fetched,
/// also past the start deadline.
#[tokio::test(start_paused = true)]
async fn a_refusal_on_record_ends_the_job_cancelled_at_a_restart() {
    let rig = Rig::holding_jobs(|held| {
        held.decisions.decided(recorded(1, false)).unwrap();
        held.decisions.reported(&job_id(1), 1).unwrap();
        let mut spec = actuator_test(1);
        spec.deadline_in = 0;
        vec![held.record(&spec)]
    });
    assert_eq!(rig.ended(1).await, state("cancelled", None));
    assert_eq!(rig.events(1).await, vec![state("cancelled", None)]);
    assert!(rig.objects.fetches().is_empty());
}

/// A job that has begun and has no record of its approval ends by its journal's standing and
/// never waits.
#[tokio::test(start_paused = true)]
async fn a_begun_job_without_a_record_of_its_approval_is_not_held() {
    let rig = Rig::holding_jobs(|held| {
        held.run_started(1);
        // Not an actuator test, which ends before the hold is reached (ADR-576).
        let mut spec = Spec::new(1, JobKind::RunSequence, &[&reading_document()]);
        spec.level = ConfirmationLevel::OnSiteApproval;
        vec![held.record(&spec)]
    });
    rig.objects.has(&reading_document());
    assert_eq!(rig.ended(1).await, state("failed", Some("internal")));
    assert_eq!(rig.intake.approvals.waiting_generation(&job_id(1)), None);
    assert_eq!(rig.vci_lookups(), 0);
}

/// A newer generation of a waiting job takes its place with no event of the older one.
#[tokio::test(start_paused = true)]
async fn a_newer_generation_takes_the_place_of_a_waiting_job() {
    let rig = Rig::new();
    let mut spec = actuator_test(1);
    spec.deadline_in = 120;
    rig.deliver_recorded(&spec).await;
    rig.waits(1, 1).await;
    // A job ahead keeps the newer generation in the queue.
    rig.objects.then(Answer::Held);
    rig.deliver_recorded(&Spec::new(2, JobKind::Acquire, &[&reading_document()]))
        .await;
    while rig.objects.fetches().len() < 2 {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    spec.generation = 2;
    rig.deliver_recorded(&spec).await;
    assert_eq!(rig.intake.approvals.waiting_generation(&job_id(1)), None);
    assert_not_waiting(&rig.decide(1, &Token::of(1), Decision::Approve).await);
    rig.objects.release();
    rig.waits(1, 2).await;
    assert!(rig.events(1).await.is_empty());
    assert_eq!(rig.ended(1).await, state("expired", None));
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(rig.events(1).await, vec![state("expired", None)]);
}

/// Decisions given at once on one job, while its deadline may pass, have one outcome: at most one
/// is taken, and the job ends once.
#[tokio::test(flavor = "multi_thread")]
async fn decisions_racing_each_other_and_the_deadline_give_one_outcome() {
    let (rig, clock) = rig_on_a_manual_clock("personal");
    let rig = Arc::new(rig);
    for job in 1..=20 {
        clock.set(NOW);
        let mut spec = actuator_test(job);
        spec.deadline_in = 30;
        rig.deliver_recorded(&spec).await;
        rig.waits(job, 1).await;
        let decide = |decision| {
            let rig = Arc::clone(&rig);
            tokio::spawn(async move { rig.decide(job, &Token::of(job), decision).await })
        };
        let first = decide(Decision::Approve);
        let second = decide(Decision::Refuse);
        if job % 2 == 0 {
            clock.set(NOW + 30);
        }
        let outcomes = [first.await.unwrap(), second.await.unwrap()];
        let taken = outcomes.iter().filter(|outcome| outcome.is_ok()).count();
        assert!(taken <= 1, "{outcomes:?}");
        for outcome in &outcomes {
            assert!(
                matches!(outcome, Ok(()) | Err(DecideError::NotWaiting)),
                "{outcome:?}"
            );
        }
        let end = rig.ended(job).await;
        let events = rig.events(job).await;
        let ends = events
            .iter()
            .filter(|event| !event.0.starts_with("onSiteDecision"))
            .count();
        assert_eq!(ends, 1, "{events:?}");
        assert_eq!(rig.decision_events(job).await.len(), taken, "{events:?}");
        if taken == 0 {
            assert_eq!(end, state("expired", None));
        }
    }
}

/// A dequeue that never gets as far as waiting, as when the agent ends during it, stays counted:
/// the bound ends the job.
#[tokio::test(start_paused = true)]
async fn a_job_whose_dequeue_never_reaches_the_wait_is_ended_by_the_attempt_bound() {
    let mut rig = Rig::new();
    rig.objects.then(Answer::Held);
    let held = rig.deliver_recorded(&actuator_test(1)).await;
    for restart in 0..5 {
        while rig.objects.fetches().len() <= restart {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        rig.objects.then(Answer::Held);
        rig.restart(vec![held.clone()]).await;
    }
    while rig.objects.fetches().len() <= 5 {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    rig.restart(vec![held.clone()]).await;
    let end = state("preconditionFailed", Some("internal"));
    for _ in 0..2_000 {
        if rig.events(1).await.last() == Some(&end) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(rig.events(1).await.last(), Some(&end));
    assert_eq!(rig.intake.approvals.waiting_generation(&job_id(1)), None);
}

/// A decision whose write reached the file and then reported a failure is found without a second
/// one: the file is opened again, the decision reported and the job goes on by it.
#[tokio::test(start_paused = true)]
async fn a_decision_that_reached_the_file_is_followed_without_a_second_one() {
    for (decision, events) in [
        (Decision::Approve, vec![approved(true), ran()]),
        (
            Decision::Refuse,
            vec![approved(false), state("cancelled", None)],
        ),
    ] {
        let rig = Rig::new();
        rig.deliver_recorded(&actuator_test(1)).await;
        rig.waits(1, 1).await;
        *rig.decisions_fail.lock().unwrap() = Some(Step::AfterRename);
        let result = rig.decide(1, &Token::of(1), decision).await;
        assert!(
            matches!(result, Err(DecideError::Unavailable(_))),
            "{result:?}"
        );
        *rig.decisions_fail.lock().unwrap() = None;
        rig.ended(1).await;
        assert_eq!(rig.events(1).await, events, "{decision:?}");
        assert!(rig.decisions.owed().is_empty());
    }
}

/// A later generation the ledger holds ends the wait of the earlier one, before its own job is
/// even handed over.
#[tokio::test(start_paused = true)]
async fn a_decision_on_a_generation_the_ledger_has_passed_is_not_waiting() {
    let rig = Rig::new();
    let mut spec = actuator_test(1);
    rig.deliver_recorded(&spec).await;
    rig.waits(1, 1).await;
    spec.generation = 2;
    rig.ledger
        .record(&job_id(1), 2, &spec.seal(&rig.signer))
        .unwrap();
    assert_not_waiting(&rig.decide(1, &Token::of(1), Decision::Approve).await);
    assert_eq!(rig.intake.approvals.waiting_generation(&job_id(1)), None);
    assert_eq!(rig.decisions.get(&job_id(1), 1), None);
    assert!(rig.events(1).await.is_empty());
}

#[tokio::test(start_paused = true)]
async fn on_the_personal_remote_preset_only_the_owner_may_decide() {
    let (rig, _clock) = rig_on_a_manual_clock("personalRemote");
    rig.deliver_recorded(&actuator_test(1)).await;
    rig.waits(1, 1).await;
    let mut other = Token::of(1);
    other.operator = "someone-else";
    assert_refused(
        &rig.decide(1, &other, Decision::Approve).await,
        ApprovalRefusal::OtherOperator,
    );
    rig.decide(1, &Token::of(1), Decision::Approve)
        .await
        .unwrap();
}
