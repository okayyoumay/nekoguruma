//! The dataset of a job's result and `GET /api/v1/datasets/{datasetId}` (design 4.3, 4.5;
//! ADR-583): results go in through the agent's upload routes into the pinned object server, and
//! jobs end by the agent's events over the control channel.
//!
//! A case is named `C<n>` in a comment: C1 and C2 the result and the job's end in either order,
//! C3 a result that makes no dataset, C4 the other ends, C5 a `completed` report that replaces an
//! end, C6 a report after `completed`, C7 a cancel that lost, C8 no result, C9 no finished
//! upload, C10 a read that fails while the result is judged, C11 the two transactions at once,
//! C12 a completion that loses its write, C13 a transaction that fails, C14 what is never a
//! dataset, C15 the other job kinds, C16 another generation, C18 a result finished without a
//! verdict, C19 a result too large to judge, C20 an instruction that does not decode, C22 values
//! that cannot be read, C23 who may read.

use diag_ir::{IR_SCHEMA_VERSION, Value as IrValue, VmState};
use ngr_server_harness::http::Reply;
use serde_json::{Value, json};
use server::storage::{MultipartStore, ObjectKey};
use server::uploads::{MAX_RESULT_SIZE, PART_BYTES};
use shared_proto::ServerMessage;

use crate::agent_events::{frame_of, send};
use crate::comm_log_uploads::{Who, who};
use crate::control::{Client, open, text};
use crate::documents::Operator;
use crate::job_read::{OTHER_TENANT, exec, headers, other_tenant, path};
use crate::job_result::{get, reader, sent, upload};
use crate::jobs::wait_for_lock;
use crate::redeem::{capture, json};
use crate::retention_settings::{admin_of, set_months};
use crate::uploads::{Fail, Fx, With};

const UNKNOWN: &str = "00000000-0000-4000-8000-000000000000";
/// The statement that the completion of a result locks its job with, and the one the job's end
/// does.
const COMPLETION_LOCK: &str = "SELECT 1 FROM jobs";
const END_LOCK: &str = "SELECT state, finished_at IS NOT NULL";

/// A final state as the agent writes it, of the schema version `version`; `pc` tells two apart.
fn state_of(version: u32, pc: u32) -> Vec<u8> {
    serde_json::to_vec(&VmState {
        schema_version: version,
        pc,
        stack: vec![IrValue::Bytes(vec![0x62, 0xf1, 0x90])],
        locals: vec![None],
        globals: vec![Some(IrValue::I64(12))],
        call_stack: Vec::new(),
        steps: 4,
        target: 0,
    })
    .unwrap()
}

pub(crate) fn good() -> Vec<u8> {
    state_of(IR_SCHEMA_VERSION, 7)
}

/// Waits for the acknowledgement of the event `seq`. The queue may first send the command of a
/// job it took before the test marked it delivered.
async fn acked(client: &mut Client, seq: u64) {
    assert_eq!(next_ack(client).await, seq);
}

/// The number of the next `eventAck`, past any command.
async fn next_ack(client: &mut Client) -> u64 {
    loop {
        match ServerMessage::decode(&text(client).await).unwrap() {
            ServerMessage::EventAck { seq } => return seq,
            ServerMessage::JobCommand { .. } => {}
            other => panic!("an eventAck was due: {other:?}"),
        }
    }
}

/// The fixture with the agent's control channel open.
pub(crate) struct Lab {
    pub(crate) fx: Fx,
    client: Client,
    seq: u64,
}

impl Lab {
    pub(crate) async fn new() -> Lab {
        let fx = Fx::queued(With::Real).await;
        let client = open(fx.u.s.addr, &fx.token).await;
        Lab { fx, client, seq: 0 }
    }

    /// A job of the fixture's agent that was delivered, so that the queue sends nothing for it.
    pub(crate) async fn job(&self) -> String {
        let job = self.fx.job().await;
        self.set(
            &job,
            "delivery_attempts = 1, delivery_sent_at = now(), delivered_at = now()",
        )
        .await;
        job
    }

    pub(crate) async fn set(&self, job: &str, columns: &str) {
        exec(
            &self.fx.u,
            format!("UPDATE jobs SET {columns} WHERE id = '{job}'"),
        )
        .await;
    }

    /// The agent reports `state` for the job, and the server has committed it.
    pub(crate) async fn report(&mut self, job: &str, state: &str) {
        self.seq += 1;
        send(&mut self.client, &frame_of(self.seq, job, state, "")).await;
        acked(&mut self.client, self.seq).await;
    }

    /// The agent sends the event `seq` again; the number the server acknowledges.
    pub(crate) async fn resend(&mut self, seq: u64, job: &str, state: &str) -> u64 {
        send(&mut self.client, &frame_of(seq, job, state, "")).await;
        next_ack(&mut self.client).await
    }

    pub(crate) async fn complete(&self, id: &str) {
        let done = self.fx.complete(id).await;
        assert_eq!(done.status, 200, "{} {}", done.head, done.body);
    }

    /// `dataset_id|dataset_error` of the job, `-` for none.
    pub(crate) async fn marks(&self, job: &str) -> String {
        self.fx
            .sql(&format!(
                "SELECT concat_ws('|', coalesce(dataset_id::text, '-'), \
                     coalesce(dataset_error, '-')) FROM jobs WHERE id = '{job}'"
            ))
            .await
    }

    /// The job's dataset, which must be there.
    pub(crate) async fn dataset(&self, job: &str) -> String {
        let marks = self.marks(job).await;
        let (id, error) = marks.split_once('|').unwrap();
        assert_ne!(id, "-", "{marks}");
        assert_eq!(error, "-", "{marks}");
        id.to_owned()
    }

    pub(crate) async fn neither(&self, job: &str, what: &str) {
        assert_eq!(self.marks(job).await, "-|-", "{what}");
    }

    pub(crate) async fn datasets(&self) -> String {
        self.fx.sql("SELECT count(*) FROM datasets").await
    }

    /// No completed job with a judged, finished result is left with neither mark.
    async fn assert_settled(&self) {
        let left = self
            .fx
            .sql(
                "SELECT count(*) FROM jobs j JOIN job_objects o ON o.tenant_id = j.tenant_id \
                     AND o.job_id = j.id AND o.kind = 'result' AND o.generation = 1 \
                     AND o.state = 'finished' AND o.verdict IS NOT NULL \
                 WHERE j.state = 'completed' AND j.kind <> 'identify' \
                     AND j.dataset_id IS NULL AND j.dataset_error IS NULL",
            )
            .await;
        assert_eq!(left, "0", "a job's dataset was never settled");
    }

    pub(crate) async fn finish(self) {
        self.fx.finish().await;
    }
}

pub(crate) fn dataset_path(dataset: &str) -> String {
    format!("/api/v1/datasets/{dataset}")
}

pub(crate) async fn read(fx: &Fx, who: &Who, dataset: &str) -> Reply {
    get(fx, &dataset_path(dataset), Some(&who.cookie)).await
}

pub(crate) async fn job_document(fx: &Fx, who: &Who, job: &str) -> Value {
    let r = get(fx, &path(job), Some(&who.cookie)).await;
    assert_eq!(r.status, 200, "{} {}", r.head, r.body);
    json(&r)
}

/// The dataset's row and chunk, checked against the job's row and the result's.
async fn assert_rows(fx: &Fx, job: &str) {
    let right = fx
        .sql(&format!(
            "SELECT count(*) FROM jobs j \
             JOIN datasets d ON d.tenant_id = j.tenant_id AND d.id = j.dataset_id \
                 AND d.job_id = j.id AND d.kind = 'procedure' \
                 AND d.captured_at = j.finished_at AND d.retain_until IS NULL \
                 AND d.agent_version IS NULL \
             JOIN job_objects o ON o.tenant_id = j.tenant_id AND o.job_id = j.id \
                 AND o.kind = 'result' AND o.state = 'finished' AND o.verdict = 'ok' \
             JOIN dataset_chunks c ON c.tenant_id = d.tenant_id AND c.dataset_id = d.id \
                 AND c.seq = 0 AND c.chunk_format = 'vmstate/1' \
                 AND c.from_time = j.finished_at AND c.to_time = j.finished_at \
                 AND c.storage_key = o.storage_key AND c.digest = o.digest \
                 AND c.size_bytes = o.size_bytes \
             WHERE j.id = '{job}'"
        ))
        .await;
    assert_eq!(right, "1", "the rows of the job's dataset");
    let chunks = fx
        .sql(&format!(
            "SELECT count(*) FROM dataset_chunks c JOIN jobs j ON j.dataset_id = c.dataset_id \
             WHERE j.id = '{job}'"
        ))
        .await;
    assert_eq!(chunks, "1");
}

// C1, C2
#[tokio::test]
async fn the_result_and_the_completion_make_the_dataset_in_either_order() {
    let mut lab = Lab::new().await;
    let rita = reader(&lab.fx).await;
    let bytes = good();

    let first = lab.job().await;
    upload(&lab.fx, &first, "result", &bytes).await;
    lab.neither(&first, "uploaded, not completed").await;
    lab.report(&first, "completed").await;
    let dataset = lab.dataset(&first).await;
    assert_rows(&lab.fx, &first).await;
    lab.assert_settled().await;

    let second = lab.job().await;
    lab.report(&second, "completed").await;
    lab.neither(&second, "completed, no result yet").await;
    let result = get(
        &lab.fx,
        &format!("{}/result", path(&second)),
        Some(&rita.cookie),
    )
    .await;
    assert_eq!(json(&result)["code"], "RESULT_NOT_AVAILABLE");
    let document = job_document(&lab.fx, &rita, &second).await;
    assert_eq!(document.get("datasetId"), None, "{document}");
    assert_eq!(document.get("datasetError"), None, "{document}");
    upload(&lab.fx, &second, "result", &bytes).await;
    let other = lab.dataset(&second).await;
    assert_ne!(other, dataset);
    assert_rows(&lab.fx, &second).await;
    lab.assert_settled().await;

    let document = job_document(&lab.fx, &rita, &first).await;
    assert_eq!(document["datasetId"], dataset.as_str(), "{document}");
    assert_eq!(document.get("datasetError"), None, "{document}");
    lab.finish().await;
}

#[tokio::test]
async fn a_dataset_reads_as_its_metadata_and_the_uploaded_values() {
    let mut lab = Lab::new().await;
    let rita = reader(&lab.fx).await;
    let digest = "ab".repeat(32);
    // Spacing that a re-encoding would not keep.
    let mut bytes = b" \n".to_vec();
    bytes.extend_from_slice(&good());
    bytes.push(b'\n');
    // The end of each job writes its own row; a dataset writes none.
    let others = "SELECT count(*) FROM audit_log WHERE action <> 'jobEnded'";
    let audits = lab.fx.sql(others).await;

    for (digests, vin, ir) in [
        (
            format!("ARRAY['{digest}']"),
            "'1HGCM82633A004352'",
            Value::from(digest.as_str()),
        ),
        (
            format!("ARRAY['{digest}', '{}']", "cd".repeat(32)),
            "NULL",
            Value::Null,
        ),
    ] {
        let job = lab.job().await;
        lab.set(&job, &format!("ir_digests = {digests}, vin = {vin}"))
            .await;
        upload(&lab.fx, &job, "result", &bytes).await;
        lab.report(&job, "completed").await;
        let dataset = lab.dataset(&job).await;
        let captured = lab
            .fx
            .sql(&format!(
                "SELECT to_char(finished_at AT TIME ZONE 'UTC', \
                     'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"') FROM jobs WHERE id = '{job}'"
            ))
            .await;

        let r = read(&lab.fx, &rita, &dataset).await;
        assert_eq!(r.status, 200, "{} {}", r.head, r.body);
        assert_eq!(r.header("content-type"), Some("application/json"));
        assert_eq!(r.header("cache-control"), Some("no-store"));
        assert_eq!(
            r.header("content-security-policy"),
            Some("default-src 'none'; sandbox")
        );
        let uploaded = std::str::from_utf8(&bytes).unwrap();
        assert!(
            r.body.contains(uploaded),
            "the values as uploaded: {}",
            r.body
        );
        let vin = if vin == "NULL" {
            Value::Null
        } else {
            Value::from(vin.trim_matches('\''))
        };
        assert_eq!(
            json(&r),
            json!({
                "datasetId": dataset,
                "jobId": job,
                "kind": "procedure",
                "vin": vin,
                "ecu": {"address": null, "partNumber": null, "swVersion": null},
                "vci": {"model": null, "serial": null},
                "versions": {"library": null, "ir": ir, "agent": null},
                "clockOffsetMillis": null,
                "capturedAt": captured,
                "values": serde_json::from_slice::<Value>(&bytes).unwrap(),
            })
        );
    }
    assert_eq!(lab.fx.sql(others).await, audits);
    lab.assert_settled().await;
    lab.finish().await;
}

// C11: the completion of the upload waits for the job's row first, then the job's end; and the
// other way round. Whichever is second finds both and makes the one dataset.
#[tokio::test]
async fn the_two_transactions_at_once_make_one_dataset_whichever_takes_the_row_first() {
    let mut lab = Lab::new().await;
    for completion_first in [true, false] {
        let job = lab.job().await;
        let id = sent(&lab.fx, &job, "result", &good()).await;
        let mut hold = lab.fx.u.w.pool.begin().await.unwrap();
        sqlx::query("SELECT 1 FROM jobs WHERE id = $1::uuid FOR UPDATE")
            .bind(&job)
            .execute(&mut *hold)
            .await
            .unwrap();
        lab.seq += 1;
        let seq = lab.seq;
        let end = frame_of(seq, &job, "completed", "");
        let Lab { fx, client, .. } = &mut lab;
        let w = &fx.u.w;
        let done = if completion_first {
            let (done, ()) = tokio::join!(fx.complete(&id), async {
                wait_for_lock(w, COMPLETION_LOCK).await;
                send(client, &end).await;
                wait_for_lock(w, END_LOCK).await;
                hold.commit().await.unwrap();
            });
            done
        } else {
            send(client, &end).await;
            wait_for_lock(w, END_LOCK).await;
            let (done, ()) = tokio::join!(fx.complete(&id), async {
                wait_for_lock(w, COMPLETION_LOCK).await;
                hold.commit().await.unwrap();
            });
            done
        };
        assert_eq!(done.status, 200, "{} {}", done.head, done.body);
        acked(client, seq).await;
        lab.dataset(&job).await;
        assert_rows(&lab.fx, &job).await;
        lab.assert_settled().await;
    }
    assert_eq!(lab.datasets().await, "2");
    lab.finish().await;
}

// C11: the final write gives up on the job's row, and its whole transaction with it.
#[tokio::test]
async fn a_final_write_that_cannot_lock_the_job_leaves_the_upload_completing() {
    let mut lab = Lab::new().await;
    let job = lab.job().await;
    lab.report(&job, "completed").await;
    let id = sent(&lab.fx, &job, "result", &good()).await;
    let mut hold = lab.fx.u.w.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM jobs WHERE id = $1::uuid FOR UPDATE")
        .bind(&job)
        .execute(&mut *hold)
        .await
        .unwrap();
    // The row is held until the request is answered, which the server's lock timeout does.
    let (refused, ()) = tokio::join!(
        lab.fx.complete(&id),
        wait_for_lock(&lab.fx.u.w, COMPLETION_LOCK)
    );
    assert_eq!(refused.status, 503, "{} {}", refused.head, refused.body);
    let row = lab
        .fx
        .sql(&format!(
            "SELECT concat_ws('|', state, coalesce(verdict, '-')) FROM job_objects \
             WHERE id = '{id}'"
        ))
        .await;
    assert_eq!(row, "completing|-");
    lab.neither(&job, "the lock timed out").await;
    assert_eq!(lab.datasets().await, "0");

    hold.commit().await.unwrap();
    lab.complete(&id).await;
    lab.dataset(&job).await;
    assert_rows(&lab.fx, &job).await;
    lab.assert_settled().await;
    lab.finish().await;
}

// C3
#[tokio::test]
async fn a_result_that_is_no_state_of_this_build_marks_the_completed_job_and_stays_readable() {
    let mut lab = Lab::new().await;
    let rita = reader(&lab.fx).await;
    let other_version = state_of(IR_SCHEMA_VERSION + 1, 1);
    for (bytes, error) in [
        (&b"not a state"[..], "malformed"),
        (b"", "malformed"),
        (b"{\"variant\":\"A\"}", "malformed"),
        (&other_version, "unknownSchemaVersion"),
    ] {
        for upload_first in [true, false] {
            let job = lab.job().await;
            if upload_first {
                upload(&lab.fx, &job, "result", bytes).await;
                lab.neither(&job, "uploaded, not completed").await;
                lab.report(&job, "completed").await;
            } else {
                lab.report(&job, "completed").await;
                upload(&lab.fx, &job, "result", bytes).await;
            }
            assert_eq!(lab.marks(&job).await, format!("-|{error}"));
            let document = job_document(&lab.fx, &rita, &job).await;
            assert_eq!(document["datasetError"], error, "{document}");
            assert_eq!(document.get("datasetId"), None, "{document}");
            let r = get(
                &lab.fx,
                &format!("{}/result", path(&job)),
                Some(&rita.cookie),
            )
            .await;
            assert_eq!((r.status, r.body.as_bytes()), (200, bytes), "{}", r.head);
            lab.assert_settled().await;
        }
    }
    assert_eq!(lab.datasets().await, "0");
    lab.finish().await;
}

// C4
#[tokio::test]
async fn a_job_that_ends_any_other_way_gets_neither_a_dataset_nor_a_mark() {
    let mut lab = Lab::new().await;
    let ends = [
        "failed",
        "preconditionFailed",
        "cancelled",
        "expired",
        "needsOnSiteRecovery",
    ];
    for (end, bytes) in ends.iter().zip([good(), Vec::new()].iter().cycle()) {
        for upload_first in [true, false] {
            let job = lab.job().await;
            if upload_first {
                upload(&lab.fx, &job, "result", bytes).await;
                lab.report(&job, end).await;
            } else {
                lab.report(&job, end).await;
                upload(&lab.fx, &job, "result", bytes).await;
            }
            let state = lab
                .fx
                .sql(&format!("SELECT state FROM jobs WHERE id = '{job}'"))
                .await;
            assert_eq!(&state, end);
            lab.neither(&job, end).await;
            let judged = lab
                .fx
                .sql(&format!(
                    "SELECT verdict IS NOT NULL FROM job_objects WHERE job_id = '{job}'"
                ))
                .await;
            assert_eq!(judged, "true", "{end}");
        }
    }
    // The server's own end of a job its agent no longer held.
    let job = lab.job().await;
    lab.set(
        &job,
        "state = 'needsOnSiteRecovery', failure_code = 'notHeldByAgent', finished_at = now()",
    )
    .await;
    upload(&lab.fx, &job, "result", &good()).await;
    lab.report(&job, "completed").await;
    lab.neither(&job, "notHeldByAgent").await;
    assert_eq!(lab.datasets().await, "0");
    lab.finish().await;
}

// C5, C6, C7
#[tokio::test]
async fn a_completed_report_that_replaces_an_end_ingests_and_a_later_report_withdraws_nothing() {
    let mut lab = Lab::new().await;

    let recovery = lab.job().await;
    upload(&lab.fx, &recovery, "result", &good()).await;
    lab.report(&recovery, "needsOnSiteRecovery").await;
    lab.neither(&recovery, "needs on-site recovery").await;
    lab.report(&recovery, "completed").await;
    lab.dataset(&recovery).await;

    let expired = lab.job().await;
    lab.set(
        &expired,
        "state = 'expired', expired_at_deadline = true, finished_at = now()",
    )
    .await;
    upload(&lab.fx, &expired, "result", &good()).await;
    lab.neither(&expired, "expired at its deadline").await;
    lab.report(&expired, "running").await;
    lab.neither(&expired, "reopened").await;
    lab.report(&expired, "completed").await;
    let dataset = lab.dataset(&expired).await;
    for late in ["failed", "completed", "needsOnSiteRecovery"] {
        lab.report(&expired, late).await;
        assert_eq!(lab.dataset(&expired).await, dataset, "{late}");
    }

    let cancel = lab.job().await;
    lab.set(
        &cancel,
        "cancel_requested_at = now(), cancel_requested_by = operator_id",
    )
    .await;
    upload(&lab.fx, &cancel, "result", &good()).await;
    lab.report(&cancel, "completed").await;
    lab.dataset(&cancel).await;

    assert_eq!(lab.datasets().await, "3");
    lab.assert_settled().await;
    lab.finish().await;
}

// C8, C9, C16, C18
#[tokio::test]
async fn a_completed_job_without_a_judged_finished_result_of_its_generation_has_neither() {
    let mut lab = Lab::new().await;

    // Never a result.
    let job = lab.job().await;
    lab.report(&job, "completed").await;
    lab.neither(&job, "no upload").await;

    // Begun and sent, never completed.
    let job = lab.job().await;
    lab.report(&job, "completed").await;
    sent(&lab.fx, &job, "result", &good()).await;
    lab.neither(&job, "an open upload").await;

    // The store cannot complete it.
    let job = lab.job().await;
    lab.report(&job, "completed").await;
    let id = sent(&lab.fx, &job, "result", &good()).await;
    lab.fx.wrap.fail_complete(Some(Fail::Io));
    assert_eq!(lab.fx.complete(&id).await.status, 503);
    lab.neither(&job, "the store is unavailable").await;

    // The upload fails, and a new one makes the dataset.
    lab.fx.wrap.fail_complete(Some(Fail::HashMismatch));
    assert_eq!(lab.fx.complete(&id).await.status, 409);
    lab.neither(&job, "a failed upload").await;
    lab.fx.wrap.fail_complete(None);
    upload(&lab.fx, &job, "result", &good()).await;
    lab.dataset(&job).await;

    for (generation, verdict, what) in [
        (2, "'ok'", "another generation's result"),
        (1, "NULL", "a result finished without a verdict"),
    ] {
        let job = lab.job().await;
        lab.fx
            .row(&job, generation, "result", 2, "finished", PART_BYTES)
            .await;
        exec(
            &lab.fx.u,
            format!("UPDATE job_objects SET verdict = {verdict} WHERE job_id = '{job}'"),
        )
        .await;
        lab.report(&job, "completed").await;
        lab.neither(&job, what).await;
    }

    assert_eq!(lab.datasets().await, "1");
    lab.assert_settled().await;
    lab.finish().await;
}

// C10
#[tokio::test]
async fn a_result_that_cannot_be_read_back_stays_completing_until_it_can() {
    let mut lab = Lab::new().await;
    let job = lab.job().await;
    lab.report(&job, "completed").await;
    let id = sent(&lab.fx, &job, "result", &good()).await;
    let untouched = async |lab: &Lab, what: &str| {
        let r = lab.fx.complete(&id).await;
        assert_eq!(r.status, 503, "{what}: {} {}", r.head, r.body);
        let row = lab
            .fx
            .sql(&format!(
                "SELECT concat_ws('|', state, coalesce(verdict, '-')) FROM job_objects \
                 WHERE id = '{id}'"
            ))
            .await;
        assert_eq!(row, "completing|-", "{what}");
        lab.neither(&job, what).await;
    };

    lab.fx.wrap.fail_get(Some(Fail::Io));
    untouched(&lab, "the store gives nothing").await;
    lab.fx.wrap.fail_get(None);
    lab.fx.wrap.serve_get(Some(state_of(IR_SCHEMA_VERSION, 8)));
    untouched(&lab, "other bytes of the same length").await;
    lab.fx.wrap.serve_get(Some(b"{}".to_vec()));
    untouched(&lab, "shorter bytes").await;
    lab.fx.wrap.serve_get(None);

    lab.complete(&id).await;
    lab.dataset(&job).await;
    assert_rows(&lab.fx, &job).await;
    lab.assert_settled().await;
    lab.finish().await;
}

// C10: the store loses the object between its own completion and the read that judges it.
#[tokio::test]
async fn a_result_lost_before_it_is_judged_fails_its_upload_when_completed_again() {
    let mut lab = Lab::new().await;
    let job = lab.job().await;
    lab.report(&job, "completed").await;
    let id = sent(&lab.fx, &job, "result", &good()).await;
    let row = format!(
        "SELECT concat_ws('|', state, coalesce(verdict, '-')) FROM job_objects WHERE id = '{id}'"
    );
    let hold = lab.fx.wrap.hold_gets();
    let (lost, ()) = tokio::join!(lab.fx.complete(&id), async {
        hold.entered().await;
        let key = lab
            .fx
            .sql(&format!(
                "SELECT storage_key FROM job_objects WHERE id = '{id}'"
            ))
            .await;
        lab.fx
            .wrap
            .delete(&ObjectKey::parse(&key).unwrap())
            .await
            .unwrap();
        hold.release();
    });
    assert_eq!(lost.status, 503, "{} {}", lost.head, lost.body);
    assert_eq!(lab.fx.sql(&row).await, "completing|-");

    let again = lab.fx.complete(&id).await;
    assert_eq!(again.status, 409, "{} {}", again.head, again.body);
    assert_eq!(lab.fx.sql(&row).await, "failed|-");
    lab.neither(&job, "a lost result").await;
    assert_eq!(lab.datasets().await, "0");
    lab.finish().await;
}

// C12: the row is moved on, as another server's completion would, while this one judges.
#[tokio::test]
async fn a_completion_whose_row_was_moved_on_writes_nothing() {
    let mut lab = Lab::new().await;
    let job = lab.job().await;
    lab.report(&job, "completed").await;
    let id = sent(&lab.fx, &job, "result", &good()).await;
    let hold = lab.fx.wrap.hold_gets();
    let (done, ()) = tokio::join!(lab.fx.complete(&id), async {
        hold.entered().await;
        exec(
            &lab.fx.u,
            format!(
                "UPDATE job_objects SET state = 'finished', finished_at = now() \
                 WHERE id = '{id}'"
            ),
        )
        .await;
        hold.release();
    });
    assert_eq!(done.status, 200, "{} {}", done.head, done.body);
    lab.neither(&job, "the loser of the write").await;
    assert_eq!(lab.datasets().await, "0");
    lab.finish().await;
}

// C13
#[tokio::test]
async fn a_final_write_whose_ingest_fails_leaves_the_upload_completing() {
    let mut lab = Lab::new().await;
    let job = lab.job().await;
    lab.report(&job, "completed").await;
    let id = sent(&lab.fx, &job, "result", &good()).await;
    exec(
        &lab.fx.u,
        "CREATE FUNCTION refuse_dataset() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'refused'; END $$; \
         CREATE TRIGGER refuse_dataset BEFORE INSERT ON dataset_chunks \
         FOR EACH ROW EXECUTE FUNCTION refuse_dataset()"
            .to_owned(),
    )
    .await;
    let r = lab.fx.complete(&id).await;
    assert_eq!(r.status, 503, "{} {}", r.head, r.body);
    let state = lab
        .fx
        .sql(&format!("SELECT state FROM job_objects WHERE id = '{id}'"))
        .await;
    assert_eq!(state, "completing");
    lab.neither(&job, "the ingest failed").await;
    assert_eq!(lab.datasets().await, "0");

    exec(
        &lab.fx.u,
        "DROP TRIGGER refuse_dataset ON dataset_chunks".to_owned(),
    )
    .await;
    lab.complete(&id).await;
    lab.dataset(&job).await;
    lab.assert_settled().await;
    lab.finish().await;
}

// C14, C15
#[tokio::test]
async fn an_identification_report_and_a_log_are_never_datasets_and_every_other_kind_is() {
    let mut lab = Lab::new().await;

    let job = lab.job().await;
    lab.set(&job, "kind = 'identify'").await;
    upload(&lab.fx, &job, "result", &good()).await;
    lab.report(&job, "completed").await;
    lab.neither(&job, "an identification job").await;

    let job = lab.job().await;
    lab.report(&job, "completed").await;
    lab.fx
        .comm_log_request(&job, 1, &lab.fx.u.id, "requested")
        .await;
    upload(&lab.fx, &job, "commLog", &good()).await;
    lab.neither(&job, "a communication log").await;
    let judged = lab
        .fx
        .sql("SELECT count(*) FROM job_objects WHERE verdict IS NOT NULL")
        .await;
    assert_eq!(judged, "0");

    for kind in ["writeSettings", "actuatorTest"] {
        let job = lab.job().await;
        lab.set(&job, &format!("kind = '{kind}'")).await;
        upload(&lab.fx, &job, "result", &good()).await;
        lab.report(&job, "completed").await;
        lab.dataset(&job).await;
        assert_rows(&lab.fx, &job).await;
    }
    assert_eq!(lab.datasets().await, "2");
    lab.assert_settled().await;
    lab.finish().await;
}

// C19: the row is written by hand, since begin refuses such a size. The fake store gives nothing
// on a read, so a completion that finishes did not read it.
#[tokio::test]
async fn a_result_over_the_bound_is_finished_unread_and_unjudged() {
    let (log, _guard) = capture();
    let fx = Fx::new(With::Fake).await;
    let job = fx.job().await;
    let over = i64::try_from(MAX_RESULT_SIZE).unwrap() + 1;
    let id = fx.row(&job, 1, "result", over, "open", PART_BYTES).await;
    let done = fx.complete(&id).await;
    assert_eq!(done.status, 200, "{} {}", done.head, done.body);
    let row = fx
        .sql(&format!(
            "SELECT concat_ws('|', state, coalesce(verdict, '-')) FROM job_objects \
             WHERE id = '{id}'"
        ))
        .await;
    assert_eq!(row, "finished|-");
    assert!(
        log.text().contains("too large to be ingested"),
        "{}",
        log.text()
    );
    fx.finish().await;
}

// C20
#[tokio::test]
async fn an_instruction_that_does_not_decode_writes_nothing_and_stops_neither_transaction() {
    let (log, _guard) = capture();
    let mut lab = Lab::new().await;
    for upload_first in [true, false] {
        let job = lab.job().await;
        let id = sent(&lab.fx, &job, "result", &good()).await;
        if upload_first {
            lab.complete(&id).await;
            lab.set(&job, "signed_job = 'x'").await;
            lab.report(&job, "completed").await;
        } else {
            lab.report(&job, "completed").await;
            lab.set(&job, "signed_job = 'x'").await;
            lab.complete(&id).await;
        }
        lab.neither(&job, "undecodable").await;
        assert!(
            log.text()
                .lines()
                .any(|line| line.contains("dataset ingest")
                    && line.contains("does not decode")
                    && line.contains(&job)),
            "{}",
            log.text()
        );
    }
    assert_eq!(lab.datasets().await, "0");
    lab.finish().await;
}

/// A completed job with its dataset; the job's and the dataset's IDs.
async fn ingested(lab: &mut Lab) -> (String, String) {
    let job = lab.job().await;
    upload(&lab.fx, &job, "result", &good()).await;
    lab.report(&job, "completed").await;
    let dataset = lab.dataset(&job).await;
    lab.assert_settled().await;
    (job, dataset)
}

// C22
#[tokio::test]
async fn values_that_are_not_what_was_uploaded_or_cannot_be_read_are_not_answered() {
    let (log, _guard) = capture();
    let mut lab = Lab::new().await;
    let rita = reader(&lab.fx).await;
    let (job, dataset) = ingested(&mut lab).await;
    let refused = |r: &Reply, status: u16, what: &str| {
        assert_eq!(r.status, status, "{what}: {} {}", r.head, r.body);
        assert_eq!(r.header("content-type"), Some("application/problem+json"));
        assert!(!r.body.contains("values"), "{what}: {}", r.body);
    };

    lab.fx.wrap.fail_get(Some(Fail::Io));
    refused(&read(&lab.fx, &rita, &dataset).await, 503, "the store");
    lab.fx.wrap.fail_get(None);

    lab.fx.wrap.serve_get(Some(state_of(IR_SCHEMA_VERSION, 8)));
    refused(&read(&lab.fx, &rita, &dataset).await, 500, "the digest");
    assert!(log.text().contains("the SHA-256 differs"), "{}", log.text());
    lab.fx.wrap.serve_get(Some(b"{}".to_vec()));
    refused(&read(&lab.fx, &rita, &dataset).await, 500, "the length");
    lab.fx.wrap.serve_get(None);
    assert_eq!(read(&lab.fx, &rita, &dataset).await.status, 200);

    let key = lab
        .fx
        .sql(&format!(
            "SELECT storage_key FROM job_objects WHERE job_id = '{job}'"
        ))
        .await;
    lab.fx
        .wrap
        .delete(&ObjectKey::parse(&key).unwrap())
        .await
        .unwrap();
    refused(&read(&lab.fx, &rita, &dataset).await, 500, "the object");
    lab.finish().await;
}

// C22: the slots are the result route's.
#[tokio::test]
async fn a_dataset_read_beyond_the_results_held_in_memory_is_told_to_come_back() {
    let mut lab = Lab::new().await;
    let rita = reader(&lab.fx).await;
    let (job, dataset) = ingested(&mut lab).await;
    let hold = lab.fx.wrap.hold_gets();
    let fx = &lab.fx;
    let result = format!("{}/result", path(&job));
    let released = async {
        // As many reads as run at once are inside the store.
        for _ in 0..server::job_results::MAX_CONCURRENT {
            hold.entered().await;
        }
        let r = read(fx, &rita, &dataset).await;
        assert_eq!(r.status, 503, "{} {}", r.head, r.body);
        assert_eq!(r.header("retry-after"), Some("5"));
        hold.release();
    };
    let (first, second, ()) = tokio::join!(
        get(fx, &result, Some(&rita.cookie)),
        read(fx, &rita, &dataset),
        released
    );
    assert_eq!((first.status, second.status), (200, 200));
    lab.finish().await;
}

// C23
#[tokio::test]
async fn whoever_cannot_read_the_job_cannot_tell_its_dataset_from_none() {
    let mut lab = Lab::new().await;
    let rita = reader(&lab.fx).await;
    let stranger = who(&lab.fx.u, "bob", &["worker", "admin"]).await;
    let (job, dataset) = ingested(&mut lab).await;
    let (_, orphan) = ingested(&mut lab).await;
    exec(
        &lab.fx.u,
        format!("UPDATE datasets SET job_id = NULL WHERE id = '{orphan}'"),
    )
    .await;
    let fx = &lab.fx;

    // The answer to `who` is the job read's for a job there is not.
    async fn same(fx: &Fx, who: &Who, dataset: &str, what: &str) {
        let job_read = get(fx, &path(UNKNOWN), Some(&who.cookie)).await;
        assert_eq!(job_read.status, 404);
        let r = read(fx, who, dataset).await;
        assert_eq!(r.status, 404, "{what}: {} {}", r.head, r.body);
        assert_eq!(r.body, job_read.body, "{what}");
        assert_eq!(headers(&r), headers(&job_read), "{what}");
    }

    same(fx, &stranger, &dataset, "not on the allow-list").await;
    same(fx, &rita, UNKNOWN, "an unknown ID").await;
    for malformed in ["not-a-dataset", "%FF", &dataset.to_uppercase()] {
        same(fx, &rita, malformed, malformed).await;
    }
    same(fx, &rita, &orphan, "a dataset of no job").await;
    let anonymous = get(fx, &dataset_path(&dataset), None).await;
    assert_eq!(anonymous.status, 401, "{}", anonymous.head);

    // A revoked agent's job stays readable, and so does its dataset.
    exec(
        &fx.u,
        format!(
            "UPDATE agents SET revoked_at = now() WHERE id = '{}'",
            fx.u.id
        ),
    )
    .await;
    assert_eq!(read(fx, &rita, &dataset).await.status, 200);

    other_tenant(&fx.u).await;
    exec(
        &fx.u,
        format!(
            "DELETE FROM job_objects WHERE job_id = '{job}'; \
             DELETE FROM dataset_chunks WHERE dataset_id = '{dataset}'; \
             UPDATE datasets SET tenant_id = '{OTHER_TENANT}' WHERE id = '{dataset}'; \
             UPDATE jobs SET tenant_id = '{OTHER_TENANT}' WHERE id = '{job}'"
        ),
    )
    .await;
    same(fx, &rita, &dataset, "another tenant's dataset").await;
    lab.finish().await;
}

/// An unscoped administrator of the lab's tenant.
async fn administrator(lab: &Lab) -> Operator {
    let tenant = lab
        .fx
        .sql(&format!(
            "SELECT tenant_id::text FROM agents WHERE id = '{}'",
            lab.fx.u.id
        ))
        .await;
    admin_of(&lab.fx.u, &tenant, "ada").await
}

/// `retain_until` of the job and of its dataset, and the months from the job's end to it.
async fn dates(lab: &Lab, job: &str) -> String {
    lab.fx
        .sql(&format!(
            "SELECT concat_ws('|', (d.retain_until = j.retain_until)::text, \
                 (extract(year FROM age(j.retain_until, (j.finished_at AT TIME ZONE 'UTC')::date)) \
                  * 12)::int::text) \
             FROM jobs j JOIN datasets d ON d.tenant_id = j.tenant_id AND d.id = j.dataset_id \
             WHERE j.id = '{job}'"
        ))
        .await
}

// ADR-587: a dataset takes its job's retention date when it is made, whichever of the job's end
// and the upload comes second, and follows a changed setting; a job with no dataset has a date
// all the same.
#[tokio::test]
async fn a_dataset_takes_its_jobs_retention_date_and_follows_a_change() {
    let mut lab = Lab::new().await;
    let admin = administrator(&lab).await;
    let rita = reader(&lab.fx).await;
    set_months(&lab.fx.u, &admin, 12).await;

    // The upload is finished when the job completes.
    let first = lab.job().await;
    upload(&lab.fx, &first, "result", &good()).await;
    lab.report(&first, "completed").await;
    assert_eq!(dates(&lab, &first).await, "true|12");

    // The setting changes between the job's end and the upload's.
    let second = lab.job().await;
    let id = sent(&lab.fx, &second, "result", &good()).await;
    lab.report(&second, "completed").await;
    set_months(&lab.fx.u, &admin, 24).await;
    assert_eq!(dates(&lab, &first).await, "true|24");
    lab.complete(&id).await;
    assert_eq!(dates(&lab, &second).await, "true|24");

    // No dataset, and a date on the job all the same.
    let failed = lab.job().await;
    upload(&lab.fx, &failed, "result", &good()).await;
    lab.report(&failed, "failed").await;
    lab.neither(&failed, "failed").await;
    assert_eq!(
        lab.fx
            .sql(&format!(
                "SELECT (retain_until IS NOT NULL)::text FROM jobs WHERE id = '{failed}'"
            ))
            .await,
        "true"
    );

    // Both documents show the date, the job's and the dataset's own.
    let dataset = lab.dataset(&first).await;
    let shown = read(&lab.fx, &rita, &dataset).await;
    assert_eq!(shown.status, 200, "{} {}", shown.head, shown.body);
    let date = lab
        .fx
        .sql(&format!(
            "SELECT retain_until::text FROM jobs WHERE id = '{first}'"
        ))
        .await;
    assert_eq!(json(&shown)["retainUntil"], date.as_str(), "{}", shown.body);
    let document = job_document(&lab.fx, &rita, &first).await;
    assert_eq!(document["retainUntil"], date.as_str(), "{document}");

    // Without a date there is no member, and the members that are null stay.
    exec(
        &lab.fx.u,
        format!(
            "UPDATE jobs SET retain_until = NULL WHERE id = '{first}'; \
             UPDATE datasets SET retain_until = NULL WHERE id = '{dataset}'"
        ),
    )
    .await;
    let shown = json(&read(&lab.fx, &rita, &dataset).await);
    assert!(shown.get("retainUntil").is_none(), "{shown}");
    assert_eq!(shown.get("vin"), Some(&Value::Null), "{shown}");
    let document = job_document(&lab.fx, &rita, &first).await;
    assert!(document.get("retainUntil").is_none(), "{document}");

    // The audit row counts the jobs and the datasets whose date changed.
    set_months(&lab.fx.u, &admin, 36).await;
    let last = lab
        .fx
        .sql(
            "SELECT detail::text FROM audit_log WHERE action = 'retentionSettingChanged' \
             ORDER BY id DESC LIMIT 1",
        )
        .await;
    assert_eq!(
        serde_json::from_str::<Value>(&last).unwrap(),
        json!({
            "kind": "jobResult",
            "previousMonths": 24,
            "months": 36,
            "jobs": 3,
            "datasets": 2,
        })
    );
    lab.finish().await;
}

// ADR-587: a dataset made while a change waits for its job gets the changed date.
#[tokio::test]
async fn a_dataset_made_while_a_change_runs_gets_the_changed_date() {
    let mut lab = Lab::new().await;
    let admin = administrator(&lab).await;
    set_months(&lab.fx.u, &admin, 12).await;
    let job = lab.job().await;
    lab.report(&job, "completed").await;
    let id = sent(&lab.fx, &job, "result", &good()).await;

    // The completion locks the job, then waits to insert its dataset.
    let mut held = lab.fx.u.w.pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE datasets IN EXCLUSIVE MODE")
        .execute(&mut *held)
        .await
        .unwrap();
    let (done, ()) = tokio::join!(lab.fx.complete(&id), async {
        wait_for_lock(&lab.fx.u.w, "WITH d AS").await;
        tokio::join!(set_months(&lab.fx.u, &admin, 24), async {
            wait_for_lock(&lab.fx.u.w, "UPDATE jobs SET retain_until").await;
            held.commit().await.unwrap();
        });
    });
    assert_eq!(done.status, 200, "{} {}", done.head, done.body);
    assert_eq!(dates(&lab, &job).await, "true|24");
    lab.finish().await;
}
