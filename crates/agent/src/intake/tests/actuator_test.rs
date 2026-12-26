//! The job's kind against its program's actuator-test mark, and an actuator test interrupted
//! after it began (ADR-576).

use super::on_site::actuator_test;
use super::*;

impl Rig {
    /// The `detail` of the job's last event.
    async fn last_detail(&self, job: u32) -> String {
        let wanted = job_id(job);
        self.outbox
            .texts_for_test()
            .await
            .iter()
            .map(|text| serde_json::from_str::<serde_json::Value>(text).unwrap())
            .rfind(|event| event["jobId"] == wanted.as_str())
            .and_then(|event| event["detail"].as_str().map(str::to_owned))
            .unwrap_or_default()
    }

    /// Nothing was fetched, and no VCI was looked up or locked: nothing can have been sent.
    fn assert_nothing_started(&self) {
        assert!(self.objects.fetches().is_empty());
        assert_eq!(self.vci_lookups(), 0);
        assert!(!self.locks_taken());
    }
}

/// A mismatch of kind and mark is refused before the VCI is looked up, and an actuator test
/// whose program has no mark does not even wait for its approval.
#[tokio::test(start_paused = true)]
async fn a_job_whose_kind_and_mark_disagree_is_refused_before_any_link() {
    let marked = actuator_document();
    let unmarked = reading_document();
    for (kind, document) in [
        (JobKind::ActuatorTest, &unmarked),
        (JobKind::Acquire, &marked),
        (JobKind::MonitorSession, &marked),
        (JobKind::RunSequence, &marked),
        (JobKind::WriteSettings, &marked),
        (JobKind::Reprogram, &marked),
    ] {
        let rig = Rig::new();
        rig.objects.has(document);
        let mut spec = Spec::new(1, kind, &[document]);
        // Also a job that would be held for approval is refused first.
        spec.level = ConfirmationLevel::OnSiteApproval;
        rig.deliver(&spec).await;
        assert_eq!(
            rig.ended(1).await,
            state("failed", Some("instructionRejected")),
            "{kind:?}"
        );
        assert_eq!(rig.intake.approvals.waiting_generation(&job_id(1)), None);
        assert_eq!(rig.vci_lookups(), 0, "{kind:?}");
        assert!(!rig.locks_taken(), "{kind:?}");
    }
}

/// What an interrupted run can leave in its journal.
#[derive(Debug, Clone, Copy)]
enum Left {
    /// A run that started and did nothing more.
    Started,
    /// A completed step.
    Step,
    /// A request that may have reached the ECU.
    Request,
}

impl Left {
    fn write(self, held: &Held<'_>, job: u32) {
        match self {
            Left::Started => held.run_started(job),
            Left::Step => held.progressed(job),
            Left::Request => held.unconfirmed(job),
        }
    }
}

#[tokio::test(start_paused = true)]
async fn an_interrupted_actuator_test_ends_on_site_and_nothing_is_started() {
    for left in [Left::Started, Left::Step, Left::Request] {
        let rig = Rig::holding_jobs(|held| {
            left.write(held, 1);
            vec![held.record(&actuator_test(1))]
        });
        rig.objects.has(&actuator_document());
        assert_eq!(rig.ended(1).await, state("needsOnSiteRecovery", None));
        assert!(
            rig.last_detail(1)
                .await
                .contains("outputs may still be under tester control")
        );
        assert_eq!(rig.events(1).await.len(), 1, "{left:?}");
        rig.assert_nothing_started();
    }
}

/// The interrupted job of another kind goes on to its run, so the rule above is the kind's.
#[tokio::test(start_paused = true)]
async fn an_interrupted_acquisition_is_still_resumed() {
    for left in [Left::Started, Left::Step] {
        let rig = Rig::holding_jobs(|held| {
            left.write(held, 1);
            vec![held.record(&Spec::new(1, JobKind::Acquire, &[&reading_document()]))]
        });
        rig.objects.has(&reading_document());
        for _ in 0..200 {
            if rig.vci_lookups() > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(rig.vci_lookups(), 1, "{left:?}");
    }
}

/// A journal that holds the procedure's own verdict says the run ended: that verdict is
/// reported.
#[tokio::test(start_paused = true)]
async fn an_actuator_test_whose_journal_holds_a_verdict_reports_it() {
    let rig = Rig::holding_jobs(|held| {
        held.journal(1, |journal| {
            journal.commit_run_start(at(0, 0), b"state").unwrap();
            journal
                .commit_procedure_failed(at(1, 1), "E01", "the procedure said so")
                .unwrap();
        });
        vec![held.record(&actuator_test(1))]
    });
    assert_eq!(rig.ended(1).await, state("failed", Some("procedure")));
    rig.assert_nothing_started();
}

/// An operator's cancel does not make an interrupted actuator test `cancelled`, which would say
/// nothing of the outputs.
#[tokio::test(start_paused = true)]
async fn a_cancel_does_not_hide_an_interrupted_actuator_test() {
    let rig = Rig::holding_jobs(|held| {
        held.run_started(2);
        vec![
            held.record(&Spec::new(1, JobKind::Acquire, &[&reading_document()])),
            held.record(&actuator_test(2)),
        ]
    });
    rig.objects.has(&reading_document());
    rig.objects.then(Answer::Held);
    while rig.objects.fetches().is_empty() {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    rig.intake.cancel(&job_id(2));
    rig.objects.release();
    assert_eq!(rig.ended(2).await, state("needsOnSiteRecovery", None));
}
