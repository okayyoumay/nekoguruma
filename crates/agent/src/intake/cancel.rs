//! The operator's cancel of a job the agent holds (design 5.3, 5.6, ADR-568).
//!
//! [`JobIntake`] notes the cancel in the queue and returns. The serving task, which alone reports
//! a job's end, then ends the job: a queued one at its next dequeue, ahead of the jobs that are
//! not cancelled; one that waits for on-site approval by taking it out of the waiting set into the
//! queue; one being prepared by ending the wait it is in; a running one by setting the flag its
//! run takes at the next interruptible point. Cancels are kept in memory: the server sends one
//! again until the job ends.

use super::*;

impl Queue {
    /// Notes a cancel of `key`; false when it was noted before.
    fn note_cancel(&self, key: &JobKey) -> bool {
        self.cancels
            .send_if_modified(|cancels| cancels.insert((key.job_id.0.clone(), key.generation)))
    }

    pub(super) fn is_cancelled(&self, key: &JobKey) -> bool {
        self.cancels
            .borrow()
            .contains(&(key.job_id.0.clone(), key.generation))
    }

    /// Resolves once `key` is cancelled.
    pub(super) async fn until_cancelled(&self, key: &JobKey) {
        let id = (key.job_id.0.clone(), key.generation);
        // The sender is this queue's own, so the wait cannot fail.
        let _ = self
            .cancels
            .subscribe()
            .wait_for(|cancels| cancels.contains(&id))
            .await;
    }

    /// Takes the next job to serve: the first cancelled one, which ends without a run of its own,
    /// or else the first.
    pub(super) fn next_ready(&self) -> Option<Entry> {
        let mut state = self.lock();
        let at = state
            .ready
            .iter()
            .position(|entry| self.is_cancelled(&entry.key()))
            .unwrap_or(0);
        state.ready.remove(at)
    }
}

impl JobIntake {
    /// Takes an operator's cancel of `job_id`. One of a job the agent does not hold, or has
    /// noted before, does nothing.
    pub(super) fn cancel_job(&self, job_id: &str) {
        let held = self
            .ledger
            .highest(job_id)
            .map(|generation| JobKey {
                job_id: JobId(job_id.to_owned()),
                generation,
            })
            .filter(|key| self.outcomes.standing(key).is_none());
        let Some(key) = held else {
            tracing::debug!(
                job_id,
                "a cancel names a job the agent does not hold; it is ignored"
            );
            return;
        };
        if !self.queue.note_cancel(&key) {
            tracing::debug!(job_id, "the job's cancel was taken before");
            return;
        }
        tracing::info!(job_id, "the operator cancelled the job");
        // A job whose `received` event was not appended would not be served otherwise.
        self.queue.release(job_id, key.generation);
        // Moves a job that waits for approval to the queue.
        self.approvals.wake_due();
        self.queue.ready.notify_one();
    }
}

impl<S: WorkerSupply> Worker<S> {
    /// The end an operator's cancel gives the job as it stands before its run, if it is cancelled
    /// and that end is known ([`RunMode::ended_by_cancel`]).
    pub(super) fn ending_by_cancel(
        &self,
        key: &JobKey,
        mode: &RunMode,
        flash: Option<bool>,
    ) -> Option<Ending> {
        if !self.queue.is_cancelled(key) {
            return None;
        }
        mode.ended_by_cancel(flash).map(Ending::state)
    }

    /// Resolves with the job's ending once a wait before the run is to be given up: the agent
    /// stops, the operator cancels the job, or its start deadline passes, judged in that order.
    /// A cancel does not end the wait of a job whose end takes its program to say.
    pub(super) async fn interrupted(&self, key: &JobKey, mode: &RunMode) -> Ending {
        let cancelled = async {
            match mode.ended_by_cancel(None) {
                Some(state) => {
                    self.queue.until_cancelled(key).await;
                    state
                }
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            () = self.stop.requested() => Ending::Open,
            state = cancelled => Ending::state(state),
            () = self.deadline_passed(mode.deadline) => Ending::expired(),
        }
    }
}
