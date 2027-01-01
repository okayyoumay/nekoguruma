//! The operator's cancel of a job the agent holds (design 5.3, 5.6, ADR-568).
//!
//! [`JobIntake`] notes the cancel in the queue and returns. The serving task, which alone reports
//! a job's end, then ends the job: a queued one at its next dequeue, ahead of the jobs that are
//! not cancelled (one whose `received` event was not appended as a held job, which appends it
//! first); one that waits for on-site approval by taking it out of the waiting set into the
//! queue; one being prepared by ending the wait it is in; a running one by setting the flag its
//! run takes at the next interruptible point. A cancel of a held job with a section pass left
//! open ends nothing before its run, which holds it until the pass is left (ADR-610). Cancels are kept in memory until the job ends: the
//! server sends one again until then.

use shared_proto::is_canonical_uuid;

use super::*;

impl Queue {
    /// Notes a cancel of `key`; false when it was noted before.
    fn note_cancel(&self, key: &JobKey) -> bool {
        self.cancels.send_if_modified(|cancels| {
            cancels.insert(key.job_id.0.clone(), key.generation) != Some(key.generation)
        })
    }

    pub(super) fn is_cancelled(&self, key: &JobKey) -> bool {
        self.is_cancel_noted(&key.job_id.0, key.generation)
    }

    /// Whether a cancel of `generation` of `job_id` is noted.
    pub(super) fn is_cancel_noted(&self, job_id: &str, generation: u64) -> bool {
        self.cancels.borrow().get(job_id) == Some(&generation)
    }

    /// Lets the cancel of a job that has ended, or that is not held any more, go.
    pub(super) fn forget_cancel(&self, key: &JobKey) {
        self.cancels.send_if_modified(|cancels| {
            let noted = cancels.get(&key.job_id.0) == Some(&key.generation);
            noted && cancels.remove(&key.job_id.0).is_some()
        });
    }

    /// Lets the cancel of an earlier generation than `generation` go.
    pub(super) fn forget_cancels_before(&self, job_id: &str, generation: u64) {
        self.cancels.send_if_modified(|cancels| {
            let earlier = cancels.get(job_id).is_some_and(|noted| *noted < generation);
            earlier && cancels.remove(job_id).is_some()
        });
    }

    /// How many cancels are noted.
    #[cfg(test)]
    pub(super) fn noted_cancels(&self) -> usize {
        self.cancels.borrow().len()
    }

    /// Resolves once `key` is cancelled.
    pub(super) async fn until_cancelled(&self, key: &JobKey) {
        // The sender is this queue's own, so the wait cannot fail.
        let _ = self
            .cancels
            .subscribe()
            .wait_for(|cancels| cancels.get(&key.job_id.0) == Some(&key.generation))
            .await;
    }

    /// Makes a job that still waits for its `received` event ready to be served as a held job,
    /// whose checks append that event before anything else is reported of it.
    fn release_as_held(&self, key: &JobKey) {
        let mut state = self.lock();
        let at = state
            .awaiting
            .iter()
            .position(|instruction| job_key(instruction) == *key);
        if let Some(position) = at {
            let instruction = state.awaiting.remove(position);
            state.ready.push_back(Entry::Held(held_of(&instruction)));
        }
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
    /// Takes an operator's cancel of `job_id`. One of a job the agent does not hold does nothing.
    /// A repeated one only looks again for the job where it waits.
    pub(super) fn cancel_job(&self, job_id: &str) {
        // Checked first, so that no text of another shape reaches the ledger or the log.
        if !is_canonical_uuid(job_id) {
            tracing::debug!("a cancel names no job ID; it is ignored");
            return;
        }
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
        if self.queue.note_cancel(&key) {
            tracing::info!(job_id, "the operator cancelled the job");
        } else {
            tracing::debug!(job_id, "the job's cancel was taken before");
        }
        // A job whose `received` event was not appended would not be served otherwise.
        self.queue.release_as_held(&key);
        // Moves a job that waits for approval to the queue.
        self.approvals.wake_due();
        self.queue.ready.notify_one();
    }
}

impl<S: WorkerSupply> Worker<S> {
    /// The end an operator's cancel gives the job as it stands before its run, if it is cancelled
    /// and that end is known ([`RunMode::ended_by_cancel`]).
    pub(super) fn ending_by_cancel(&self, key: &JobKey, mode: &RunMode) -> Option<Ending> {
        if !self.queue.is_cancelled(key) {
            return None;
        }
        mode.ended_by_cancel().map(Ending::state)
    }

    /// Resolves with the job's ending once a wait before the run is to be given up: the agent
    /// stops, the operator cancels the job, or its start deadline passes, judged in that order.
    /// A cancel does not end the wait of a job whose end takes its program to say.
    pub(super) async fn interrupted(&self, key: &JobKey, mode: &RunMode) -> Ending {
        let cancelled = async {
            match mode.ended_by_cancel() {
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
            () = self.deadline_passed(mode.deadline) => mode.ended_by_expiry(),
        }
    }
}
