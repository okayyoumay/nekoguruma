//! The removal of datasets whose retention date has passed (design 4.3, ADR-588) against a
//! throwaway PostgreSQL: the pass itself ([`server::dataset_retention::remove_expired`]), run by
//! hand at the moment a test chooses, and the task that runs it.
//!
//! A test pauses a pass by holding a lock that one of its statements needs: the audit table (the
//! batch has removed and not committed) or a record's row (the batch waits for the cascade).

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use server::Server;
use server::config::Http;
use server::dataset_retention::{Report, remove_expired};
use server::retention_pass::Settings;
use sqlx::postgres::PgPoolOptions;
use sqlx::{PgPool, Postgres, Transaction};

use crate::job_queue::add_job_with;
use crate::job_read::{OTHER_TENANT, exec, other_tenant, path as job_path};
use crate::job_result::{get, reader, sent, upload};
use crate::jobs::{wait_for_lock, wait_for_locks};
use crate::redeem::{World, capture, instruction_key, json};
use crate::retention_settings::{admin_of, set_months};
use crate::serving::Running;
use crate::work_record_items::{ITEMS, history_path, item_body, item_path};
use crate::work_records::{Lab, made, record_id, record_path, records_path, request_body};
use crate::{annotations, datasets};

/// The statements a pass can wait in, and the writers that wait for it.
const AUDIT: &str = "INSERT INTO audit_log";
const REMOVAL: &str = "WITH records AS";
const SHARED_LOCK: &str = "SELECT pg_advisory_xact_lock_shared(";
const CHANGE_LOCK: &str = "SELECT pg_advisory_xact_lock(";
/// The statement a write about a dataset locks its job's row with, before the dataset's: where it
/// waits for a removal, which holds both.
const WRITER_JOB_LOCK: &str =
    "SELECT 1 FROM jobs WHERE tenant_id = $1::uuid AND id = (SELECT job_id";

fn report(datasets: u64, failed_tenants: u64) -> Report {
    Report {
        datasets,
        failed_tenants,
    }
}

async fn run(pool: &PgPool, limit: u32) -> Report {
    remove_expired(pool, limit).await.unwrap()
}

/// A transaction that has run `sql` and not ended.
pub(crate) async fn hold(pool: &PgPool, sql: &str) -> Transaction<'static, Postgres> {
    let mut tx = pool.begin().await.unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(&mut *tx)
        .await
        .unwrap();
    tx
}

/// Pauses a batch after its removal, before its commit.
pub(crate) async fn hold_audit_log(pool: &PgPool) -> Transaction<'static, Postgres> {
    hold(pool, "LOCK TABLE audit_log IN EXCLUSIVE MODE").await
}

/// [`hold_audit_log`] on the lab's database.
async fn hold_audit(lab: &Lab) -> Transaction<'static, Postgres> {
    hold_audit_log(&lab.u.w.pool).await
}

async fn sql(lab: &Lab, query: &str) -> String {
    lab.u.w.sql(query).await
}

async fn job_of(lab: &Lab, dataset: &str) -> String {
    sql(
        lab,
        &format!("SELECT job_id::text FROM datasets WHERE id = '{dataset}'"),
    )
    .await
}

/// Makes the dataset's date `days` from the database's UTC date.
async fn dated(lab: &Lab, dataset: &str, days: i32) {
    exec(
        &lab.u,
        format!(
            "UPDATE datasets SET retain_until = (now() AT TIME ZONE 'UTC')::date + {days} \
             WHERE id = '{dataset}'"
        ),
    )
    .await;
}

/// A `procedure` dataset dated `days` from today, with its chunk, which its job names.
pub(crate) async fn dataset(lab: &Lab, days: i32) -> String {
    let dataset = lab.dataset().await;
    exec(
        &lab.u,
        format!(
            "UPDATE jobs SET dataset_id = d.id FROM datasets d \
             WHERE d.id = '{dataset}' AND jobs.id = d.job_id; \
             INSERT INTO dataset_chunks (tenant_id, dataset_id, seq, from_time, to_time, \
                 storage_key, digest, size_bytes, chunk_format) \
             SELECT tenant_id, id, 0, now(), now(), 'k', 'd', 1, 'vmstate/1' \
             FROM datasets WHERE id = '{dataset}'"
        ),
    )
    .await;
    dated(lab, &dataset, days).await;
    dataset
}

async fn there(lab: &Lab, dataset: &str) -> bool {
    sql(
        lab,
        &format!("SELECT count(*) FROM datasets WHERE id = '{dataset}'"),
    )
    .await
        == "1"
}

/// `dataset_id set|removed mark set` of the job.
async fn marks(lab: &Lab, job: &str) -> String {
    sql(
        lab,
        &format!(
            "SELECT concat_ws('|', (dataset_id IS NOT NULL)::text, \
                 (dataset_removed_at IS NOT NULL)::text) FROM jobs WHERE id = '{job}'"
        ),
    )
    .await
}

const KEPT: &str = "true|false";
const REMOVED: &str = "false|true";

/// The details of the removal's audit rows, oldest first.
async fn removals(lab: &Lab) -> Vec<Value> {
    let text = sql(
        lab,
        "SELECT coalesce(json_agg(detail ORDER BY id), '[]')::text FROM audit_log \
         WHERE action = 'retentionRecordsRemoved'",
    )
    .await;
    serde_json::from_str(&text).unwrap()
}

/// Every other audit row, as one text.
async fn other_audits(lab: &Lab) -> String {
    sql(
        lab,
        "SELECT coalesce(json_agg(a ORDER BY a.id), '[]')::text FROM audit_log a \
         WHERE action <> 'retentionRecordsRemoved'",
    )
    .await
}

async fn day(lab: &Lab, days: i32) -> String {
    sql(
        lab,
        &format!("SELECT ((now() AT TIME ZONE 'UTC')::date + {days})::text"),
    )
    .await
}

fn removal(datasets: u64, records: u64, notes: u64, oldest: &str, newest: &str) -> Value {
    json!({
        "datasets": datasets,
        "workRecords": records,
        "annotations": notes,
        "oldestRetainUntil": oldest,
        "newestRetainUntil": newest,
    })
}

/// A pool on the database of `pool` whose sessions run `zone`, a `SET TIME ZONE` statement.
pub(crate) async fn zoned_pool(pool: &PgPool, zone: &'static str) -> PgPool {
    PgPoolOptions::new()
        .after_connect(move |connection, _| {
            Box::pin(async move {
                sqlx::query(zone).execute(connection).await?;
                Ok(())
            })
        })
        .connect_with((*pool.connect_options()).clone())
        .await
        .unwrap()
}

// A dataset is kept through the last day of its date and removed from the day
// after, whatever the session's time zone; one without a date is kept.
#[tokio::test]
async fn a_dataset_is_removed_from_the_day_after_its_date_in_every_session_time_zone() {
    let lab = Lab::new().await;
    for zone in [
        "SET TIME ZONE 'Etc/GMT-14'",
        "SET TIME ZONE 'Etc/GMT+12'",
        "SET TIME ZONE 'UTC'",
    ] {
        let older = dataset(&lab, -400).await;
        let yesterday = dataset(&lab, -1).await;
        let today = dataset(&lab, 0).await;
        let undated = dataset(&lab, 0).await;
        exec(
            &lab.u,
            format!("UPDATE datasets SET retain_until = NULL WHERE id = '{undated}'"),
        )
        .await;
        let jobs = [
            job_of(&lab, &older).await,
            job_of(&lab, &yesterday).await,
            job_of(&lab, &today).await,
            job_of(&lab, &undated).await,
        ];
        let pool = zoned_pool(&lab.u.w.pool, zone).await;

        assert_eq!(run(&pool, 10).await, report(2, 0), "{zone}");
        pool.close().await;

        assert!(!there(&lab, &older).await, "{zone}");
        assert!(!there(&lab, &yesterday).await, "{zone}");
        assert!(there(&lab, &today).await, "{zone}");
        assert!(there(&lab, &undated).await, "{zone}");
        for (job, expected) in jobs.iter().zip([REMOVED, REMOVED, KEPT, KEPT]) {
            assert_eq!(marks(&lab, job).await, expected, "{zone}");
        }
        exec(&lab.u, "DELETE FROM datasets".to_owned()).await;
    }
    lab.u.finish().await;
}

/// The rows under the datasets, by table.
async fn children(lab: &Lab, dataset: &str) -> String {
    sql(
        lab,
        &format!(
            "SELECT concat_ws('|', \
                 (SELECT count(*) FROM dataset_chunks WHERE dataset_id = '{dataset}'), \
                 (SELECT count(*) FROM work_records WHERE dataset_id = '{dataset}'), \
                 (SELECT count(*) FROM annotations WHERE dataset_id = '{dataset}'), \
                 (SELECT count(*) FROM work_record_items), \
                 (SELECT count(*) FROM work_record_history), \
                 (SELECT count(*) FROM change_feed WHERE dataset_id = '{dataset}'))"
        ),
    )
    .await
}

// The removal takes the chunks, records, items, history, annotations and change-feed rows
// with the dataset and no other row, writes one audit row that names no record, VIN or actor, and
// leaves every earlier audit row; what was removed then reads as never made.
#[tokio::test]
async fn an_expired_dataset_goes_with_everything_under_it_and_is_audited_once() {
    let lab = Lab::new().await;
    lab.template("other", 1).await;
    let expired = dataset(&lab, -3).await;
    let kept = dataset(&lab, 3).await;
    let mut n = 0;
    for owner in [&expired, &kept] {
        for (record, template) in [(n + 1, crate::work_records::TEMPLATE), (n + 2, "other")] {
            let body = request_body(&record_id(record), template, 1);
            made(&lab.post(&lab.alice, owner, &body).await, 201);
            lab.write_item(&record_id(record), "note", "'\"x\"'").await;
        }
        for note in n + 1..=n + 3 {
            let r = annotations::add(&lab, &lab.alice, owner, &annotations::body(note)).await;
            assert_eq!(r.status, 201, "{} {}", r.head, r.body);
        }
        n += 10;
    }
    // A deleted annotation goes with its dataset and is counted with the others.
    let r = annotations::delete(&lab, &lab.alice, &expired, &record_id(1)).await;
    assert_eq!(r.status, 204, "{} {}", r.head, r.body);
    let job = job_of(&lab, &expired).await;
    let audits = other_audits(&lab).await;
    let reads = [
        records_path(&expired),
        annotations::path(&expired),
        record_path(&record_id(1)),
        history_path(&record_id(1)),
    ];
    for target in &reads {
        assert_eq!(lab.get(Some(&lab.alice), target).await.status, 200);
    }

    assert_eq!(run(&lab.u.w.pool, 10).await, report(1, 0));

    assert!(!there(&lab, &expired).await);
    assert_eq!(children(&lab, &expired).await, "0|0|0|2|2|0");
    assert_eq!(children(&lab, &kept).await, "1|2|3|2|2|5");
    assert_eq!(marks(&lab, &job).await, REMOVED);
    assert_eq!(marks(&lab, &job_of(&lab, &kept).await).await, KEPT);
    let date = day(&lab, -3).await;
    assert_eq!(removals(&lab).await, vec![removal(1, 2, 3, &date, &date)]);
    assert_eq!(other_audits(&lab).await, audits);
    assert_eq!(
        sql(
            &lab,
            &format!(
                "SELECT count(*) FROM audit_log a JOIN jobs j ON j.tenant_id = a.tenant_id \
                     AND j.id = '{job}' AND j.dataset_removed_at = a.recorded_at \
                 WHERE a.action = 'retentionRecordsRemoved' AND a.operator_id IS NULL \
                     AND a.agent_id IS NULL AND a.job_id IS NULL AND a.vin IS NULL"
            ),
        )
        .await,
        "1"
    );

    for target in &reads {
        assert_eq!(
            lab.get(Some(&lab.alice), target).await.status,
            404,
            "{target}"
        );
    }
    // A creation, a replay of one and an item write answer as for what never was.
    assert_eq!(lab.create(&lab.alice, &expired, 1).await.status, 404);
    assert_eq!(lab.create(&lab.alice, &expired, 9).await.status, 404);
    let r = annotations::add(&lab, &lab.alice, &expired, &annotations::body(1)).await;
    assert_eq!(r.status, 404, "{} {}", r.head, r.body);
    let item = item_path(&record_id(1), "note");
    let r = lab
        .put(Some(&lab.alice), &item, &item_body(1, &json!("y")))
        .await;
    assert_eq!(r.status, 404, "{} {}", r.head, r.body);

    // Nothing left to remove writes nothing.
    assert_eq!(run(&lab.u.w.pool, 10).await, report(0, 0));
    assert_eq!(removals(&lab).await.len(), 1);
    lab.u.finish().await;
}

// The audit rows of a job that wrote to the vehicle, and of what was made about its
// dataset, stay as they are, as does its row.
#[tokio::test]
async fn the_audit_rows_of_a_write_job_outlive_its_dataset() {
    for kind in ["reprogram", "writeSettings"] {
        let lab = Lab::new().await;
        exec(
            &lab.u,
            format!("UPDATE jobs SET kind = '{kind}' WHERE id = '{}'", lab.job),
        )
        .await;
        let own = lab
            .dataset_row(
                "tenant_id",
                &format!("'{}'", lab.job),
                "procedure",
                &lab.job,
            )
            .await;
        exec(
            &lab.u,
            format!(
                "UPDATE jobs SET dataset_id = '{own}' WHERE id = '{}'",
                lab.job
            ),
        )
        .await;
        made(&lab.create(&lab.alice, &own, 1).await, 201);
        let r = annotations::add(&lab, &lab.alice, &own, &annotations::body(1)).await;
        assert_eq!(r.status, 201, "{} {}", r.head, r.body);
        dated(&lab, &own, -1).await;
        let audits = other_audits(&lab).await;
        for action in ["jobCreated", "workRecordCreated", "annotationAdded"] {
            assert!(audits.contains(action), "{action}: {audits}");
        }
        assert!(audits.contains("WVWZZZ1JZXW000001"), "{audits}");

        assert_eq!(run(&lab.u.w.pool, 10).await, report(1, 0), "{kind}");

        assert_eq!(other_audits(&lab).await, audits, "{kind}");
        assert_eq!(marks(&lab, &lab.job).await, REMOVED, "{kind}");
        lab.u.finish().await;
    }
}

// A job without a dataset is left as it is, however old; a dataset of another kind, or
// of no job, is removed on its own date and marks no job.
#[tokio::test]
async fn only_dataset_rows_are_judged_whatever_their_kind_or_job() {
    let lab = Lab::new().await;
    for state in [
        "failed",
        "cancelled",
        "expired",
        "needsOnSiteRecovery",
        "completed",
    ] {
        let job = add_job_with(&lab.u.w, &lab.u.id, 0, b"x", &lab.u.w.key.key_id(), -1).await;
        exec(
            &lab.u,
            format!(
                "UPDATE jobs SET state = '{state}', finished_at = '2000-01-01Z', \
                     retain_until = '2000-02-01' WHERE id = '{job}'"
            ),
        )
        .await;
    }
    // A job whose dataset is another one than the snapshot that names it.
    let procedure = dataset(&lab, 5).await;
    let job = job_of(&lab, &procedure).await;
    let snapshot = lab
        .dataset_row("tenant_id", &format!("'{job}'"), "snapshot", &job)
        .await;
    let jobless = lab.dataset_row("tenant_id", "NULL", "series", &job).await;
    let orphan = lab
        .dataset_row("tenant_id", "gen_random_uuid()", "series", &job)
        .await;
    let jobs = "SELECT string_agg(row_to_json(j)::text, ',' ORDER BY id) FROM jobs j";
    let before = sql(&lab, jobs).await;
    assert_eq!(run(&lab.u.w.pool, 10).await, report(0, 0));
    assert_eq!(removals(&lab).await, Vec::<Value>::new());
    for id in [&snapshot, &jobless, &orphan] {
        dated(&lab, id, -1).await;
    }

    assert_eq!(run(&lab.u.w.pool, 10).await, report(3, 0));

    assert!(there(&lab, &procedure).await);
    for id in [&snapshot, &jobless, &orphan] {
        assert!(!there(&lab, id).await);
    }
    assert_eq!(sql(&lab, jobs).await, before);
    lab.u.finish().await;
}

// A removed job can have neither a dataset nor a mark of why it has none.
#[tokio::test]
async fn the_database_refuses_a_removed_mark_beside_a_dataset_or_a_dataset_error() {
    let lab = Lab::new().await;
    for columns in [
        "dataset_removed_at = now(), dataset_id = gen_random_uuid()",
        "dataset_removed_at = now(), dataset_error = 'malformed'",
    ] {
        let error = sqlx::query(sqlx::AssertSqlSafe(format!("UPDATE jobs SET {columns}")))
            .execute(&lab.u.w.pool)
            .await
            .unwrap_err();
        assert_eq!(
            error.as_database_error().and_then(|e| e.code()).as_deref(),
            Some("23514"),
            "{columns}: {error}"
        );
    }
    lab.u.finish().await;
}

// A batch holds at most the limit, oldest date first, and batches go on while one
// was full.
#[tokio::test]
async fn datasets_are_removed_in_batches_of_the_limit_oldest_first() {
    for (count, sizes) in [
        (2, vec![2]),
        (3, vec![3]),
        (4, vec![3, 1]),
        (7, vec![3, 3, 1]),
    ] {
        let lab = Lab::new().await;
        // Made newest first, so that the order of insertion is not the order of removal.
        for age in 1..=count {
            dataset(&lab, -age).await;
        }
        assert_eq!(
            run(&lab.u.w.pool, 3).await,
            report(count.unsigned_abs().into(), 0)
        );
        let mut expected = Vec::new();
        let mut oldest = count;
        for size in sizes {
            let newest = oldest - size + 1;
            expected.push(removal(
                size.unsigned_abs().into(),
                0,
                0,
                &day(&lab, -oldest).await,
                &day(&lab, -newest).await,
            ));
            oldest -= size;
        }
        assert_eq!(removals(&lab).await, expected, "{count}");
        lab.u.finish().await;
    }
}

// A batch that fails is undone whole, the earlier ones stay, and the next pass takes the
// rest.
#[tokio::test]
async fn a_failed_batch_is_undone_whole_and_the_next_pass_tries_again() {
    let lab = Lab::new().await;
    let mut ids = Vec::new();
    for age in (1..=5).rev() {
        ids.push(dataset(&lab, -age).await);
    }
    exec(
        &lab.u,
        format!(
            "CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
                 RAISE EXCEPTION 'refused'; END $$; \
             CREATE TRIGGER refuse BEFORE DELETE ON datasets FOR EACH ROW \
                 WHEN (OLD.id = '{}') EXECUTE FUNCTION refuse()",
            ids[3]
        ),
    )
    .await;

    assert_eq!(run(&lab.u.w.pool, 2).await, report(2, 1));

    for (at, id) in ids.iter().enumerate() {
        assert_eq!(there(&lab, id).await, at >= 2, "{at}");
    }
    assert_eq!(removals(&lab).await.len(), 1);
    assert_eq!(
        sql(
            &lab,
            "SELECT count(*) FROM jobs WHERE dataset_removed_at IS NOT NULL"
        )
        .await,
        "2"
    );

    exec(&lab.u, "DROP TRIGGER refuse ON datasets".to_owned()).await;
    assert_eq!(run(&lab.u.w.pool, 2).await, report(3, 0));
    lab.u.finish().await;
}

/// Copies the dataset, its chunk and its job to the other tenant under the same IDs.
async fn copy_to_other_tenant(lab: &Lab, dataset: &str) {
    let job = job_of(lab, dataset).await;
    for (table, column, id) in [
        ("jobs", "id", job.as_str()),
        ("datasets", "id", dataset),
        ("dataset_chunks", "dataset_id", dataset),
    ] {
        exec(
            &lab.u,
            format!(
                "INSERT INTO {table} SELECT n.* FROM {table} t, \
                     LATERAL jsonb_populate_record(NULL::{table}, to_jsonb(t) || \
                         jsonb_build_object('tenant_id', '{OTHER_TENANT}', \
                             'idempotency_key', gen_random_uuid())) n \
                 WHERE t.{column} = '{id}'"
            ),
        )
        .await;
    }
}

/// The tenants' datasets of this ID and whether each one's job is marked.
async fn by_tenant(lab: &Lab, dataset: &str, job: &str) -> String {
    sql(
        lab,
        &format!(
            "SELECT string_agg(concat_ws(':', (j.tenant_id = '{OTHER_TENANT}')::text, \
                 (SELECT count(*) FROM datasets d WHERE d.tenant_id = j.tenant_id \
                  AND d.id = '{dataset}'), \
                 (j.dataset_removed_at IS NOT NULL)::text), ',' \
                 ORDER BY (j.tenant_id = '{OTHER_TENANT}')) \
             FROM jobs j WHERE j.id = '{job}'"
        ),
    )
    .await
}

// A tenant's pass touches its own rows only, and a failure in one tenant does not stop the
// next.
#[tokio::test]
async fn each_tenant_is_removed_by_itself() {
    let lab = Lab::new().await;
    other_tenant(&lab.u).await;
    let shared = dataset(&lab, -1).await;
    let job = job_of(&lab, &shared).await;
    copy_to_other_tenant(&lab, &shared).await;
    dated_in(&lab, &shared, "tenant_id <>", 1).await;

    assert_eq!(run(&lab.u.w.pool, 10).await, report(1, 0));

    assert_eq!(
        by_tenant(&lab, &shared, &job).await,
        "false:1:false,true:0:true"
    );
    assert_eq!(
        sql(
            &lab,
            "SELECT string_agg(tenant_id::text, ',') FROM audit_log \
             WHERE action = 'retentionRecordsRemoved'",
        )
        .await,
        OTHER_TENANT
    );

    // The other tenant, whose ID sorts first, fails.
    let second = dataset(&lab, -1).await;
    let second_job = job_of(&lab, &second).await;
    copy_to_other_tenant(&lab, &second).await;
    exec(
        &lab.u,
        format!(
            "CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
                 RAISE EXCEPTION 'refused'; END $$; \
             CREATE TRIGGER refuse BEFORE DELETE ON datasets FOR EACH ROW \
                 WHEN (OLD.tenant_id = '{OTHER_TENANT}') EXECUTE FUNCTION refuse()"
        ),
    )
    .await;
    assert_eq!(run(&lab.u.w.pool, 10).await, report(1, 1));
    assert_eq!(
        by_tenant(&lab, &second, &second_job).await,
        "false:0:true,true:1:false"
    );
    lab.u.finish().await;
}

/// [`dated`] for the rows of the tenants `condition` compares with the other tenant's ID.
async fn dated_in(lab: &Lab, dataset: &str, condition: &str, days: i32) {
    exec(
        &lab.u,
        format!(
            "UPDATE datasets SET retain_until = (now() AT TIME ZONE 'UTC')::date + {days} \
             WHERE id = '{dataset}' AND {condition} '{OTHER_TENANT}'"
        ),
    )
    .await;
}

// A record or an annotation being made holds its dataset, which the pass leaves without
// waiting; the next pass removes both, and the audit row of the creation stays.
#[tokio::test]
async fn a_dataset_that_something_is_being_made_for_is_left_for_the_next_pass() {
    let lab = Lab::new().await;
    for (table, insert, action) in [
        (
            "work_records",
            "INSERT INTO work_records",
            "workRecordCreated",
        ),
        ("annotations", "INSERT INTO annotations", "annotationAdded"),
    ] {
        let owner = dataset(&lab, -1).await;
        let held = hold(
            &lab.u.w.pool,
            &format!("LOCK TABLE {table} IN EXCLUSIVE MODE"),
        )
        .await;
        let create = async {
            if table == "work_records" {
                lab.create(&lab.alice, &owner, 1).await
            } else {
                annotations::add(&lab, &lab.alice, &owner, &annotations::body(1)).await
            }
        };
        let (r, ()) = tokio::join!(create, async {
            wait_for_lock(&lab.u.w, insert).await;
            assert_eq!(run(&lab.u.w.pool, 10).await, report(0, 0), "{table}");
            held.commit().await.unwrap();
        });
        assert_eq!(r.status, 201, "{} {}", r.head, r.body);

        assert_eq!(run(&lab.u.w.pool, 10).await, report(1, 0), "{table}");
        assert!(!there(&lab, &owner).await);
        assert_eq!(lab.count(table).await, "0");
        assert_eq!(
            lab.count(&format!("audit_log WHERE action = '{action}'"))
                .await,
            "1"
        );
    }
    lab.u.finish().await;
}

// While a removal is uncommitted the dataset still reads; a creation waits for it and is
// then 404.
#[tokio::test]
async fn a_creation_that_waits_for_the_removal_is_404_after_it() {
    let lab = Lab::new().await;
    let owner = dataset(&lab, -1).await;
    let held = hold_audit(&lab).await;
    let records = records_path(&owner);
    let pool = lab.u.w.pool.clone();
    let (removed, ()) = tokio::join!(run(&pool, 10), async {
        wait_for_lock(&lab.u.w, AUDIT).await;
        assert_eq!(lab.get(Some(&lab.alice), &records).await.status, 200);
        let body = annotations::body(1);
        let (record, note, ()) = tokio::join!(
            lab.create(&lab.alice, &owner, 1),
            annotations::add(&lab, &lab.alice, &owner, &body),
            async {
                wait_for_locks(&lab.u.w, WRITER_JOB_LOCK, 2).await;
                held.commit().await.unwrap();
            }
        );
        assert_eq!(record.status, 404, "{} {}", record.head, record.body);
        assert_eq!(note.status, 404, "{} {}", note.head, note.body);
    });
    assert_eq!(removed, report(1, 0));
    assert_eq!(lab.get(Some(&lab.alice), &records).await.status, 404);
    lab.u.finish().await;
}

// A batch that is cancelled rolls back, and a creation that waited for it is made.
#[tokio::test]
async fn a_creation_that_waits_for_a_removal_that_rolls_back_is_made() {
    let lab = Lab::new().await;
    let owner = dataset(&lab, -1).await;
    let held = hold_audit(&lab).await;
    let pool = lab.u.w.pool.clone();
    let (removed, ()) = tokio::join!(run(&pool, 10), async {
        wait_for_lock(&lab.u.w, AUDIT).await;
        let (record, ()) = tokio::join!(lab.create(&lab.alice, &owner, 1), async {
            wait_for_lock(&lab.u.w, WRITER_JOB_LOCK).await;
            assert_eq!(
                sql(
                    &lab,
                    "SELECT count(pg_cancel_backend(pid)) FROM pg_stat_activity \
                     WHERE wait_event_type = 'Lock' AND query LIKE 'INSERT INTO audit_log%'",
                )
                .await,
                "1"
            );
            // The creation writes its own audit row.
            held.commit().await.unwrap();
        });
        made(&record, 201);
    });
    assert_eq!(removed, report(0, 1));
    assert!(there(&lab, &owner).await);
    assert_eq!(marks(&lab, &job_of(&lab, &owner).await).await, KEPT);
    assert_eq!(removals(&lab).await, Vec::<Value>::new());
    lab.u.finish().await;
}

// An item write and a removal wait for each other in either order.
#[tokio::test]
async fn an_item_write_and_the_removal_take_each_other_in_turn() {
    let lab = Lab::new().await;
    lab.template_of("items", 1, ITEMS).await;
    let body = item_body(0, &json!("a"));
    let pool = lab.u.w.pool.clone();
    for (n, write_first) in [(1, true), (2, false)] {
        let owner = dataset(&lab, -1).await;
        let record = record_id(n);
        let new = request_body(&record, "items", 1);
        made(&lab.post(&lab.alice, &owner, &new).await, 201);
        let item = item_path(&record, "note");
        if write_first {
            let held = hold(
                &lab.u.w.pool,
                "LOCK TABLE work_record_history IN EXCLUSIVE MODE",
            )
            .await;
            let (r, ()) = tokio::join!(lab.put(Some(&lab.alice), &item, &body), async {
                wait_for_lock(&lab.u.w, "WITH old AS").await;
                let (removed, ()) = tokio::join!(run(&pool, 10), async {
                    wait_for_lock(&lab.u.w, REMOVAL).await;
                    held.commit().await.unwrap();
                });
                assert_eq!(removed, report(1, 0));
            });
            assert_eq!(r.status, 200, "{} {}", r.head, r.body);
            assert_eq!(json(&r)["version"], 1);
        } else {
            let held = hold_audit(&lab).await;
            let (removed, ()) = tokio::join!(run(&pool, 10), async {
                wait_for_lock(&lab.u.w, AUDIT).await;
                let (r, ()) = tokio::join!(lab.put(Some(&lab.alice), &item, &body), async {
                    wait_for_lock(&lab.u.w, crate::work_record_items::RECORD_LOCK).await;
                    held.commit().await.unwrap();
                });
                assert_eq!(r.status, 404, "{} {}", r.head, r.body);
            });
            assert_eq!(removed, report(1, 0));
        }
        // The writer's feed row committed while the removal waited for it, and went too.
        for table in [
            "work_records",
            "work_record_items",
            "work_record_history",
            "change_feed",
        ] {
            assert_eq!(lab.count(table).await, "0", "{table}");
        }
    }
    lab.u.finish().await;
}

// The ID of a record that a removal is taking is used once the removal has committed.
#[tokio::test]
async fn a_record_id_of_a_dataset_being_removed_is_used_after_it() {
    let lab = Lab::new().await;
    let gone = dataset(&lab, -1).await;
    let kept = dataset(&lab, 1).await;
    made(&lab.create(&lab.alice, &gone, 1).await, 201);
    let held = hold_audit(&lab).await;
    let pool = lab.u.w.pool.clone();
    let (removed, ()) = tokio::join!(run(&pool, 10), async {
        wait_for_lock(&lab.u.w, AUDIT).await;
        let (r, ()) = tokio::join!(lab.create(&lab.alice, &kept, 1), async {
            wait_for_lock(&lab.u.w, "INSERT INTO work_records").await;
            held.commit().await.unwrap();
        });
        assert_eq!(made(&r, 201)["datasetId"], kept.as_str());
    });
    assert_eq!(removed, report(1, 0));
    assert_eq!(lab.count("work_records").await, "1");
    lab.u.finish().await;
}

/// The tenant's retention-setting lock, held as a change holds it.
async fn hold_setting(lab: &Lab) -> Transaction<'static, Postgres> {
    hold(
        &lab.u.w.pool,
        "SELECT pg_advisory_xact_lock(hashtextextended('retentionSetting/' || tenant_id, 0)) \
         FROM agents LIMIT 1",
    )
    .await
}

// A batch waits for a change of the setting and judges the dates the change committed.
#[tokio::test]
async fn a_batch_that_waits_for_a_change_sees_the_changed_dates() {
    let lab = Lab::new().await;
    let owner = dataset(&lab, -1).await;
    let mut held = hold_setting(&lab).await;
    let pool = lab.u.w.pool.clone();
    let (removed, ()) = tokio::join!(run(&pool, 10), async {
        wait_for_lock(&lab.u.w, SHARED_LOCK).await;
        sqlx::query("UPDATE datasets SET retain_until = '2100-01-01'")
            .execute(&mut *held)
            .await
            .unwrap();
        held.commit().await.unwrap();
    });
    assert_eq!(removed, report(0, 0));
    assert!(there(&lab, &owner).await);
    lab.u.finish().await;
}

// A setting that moves dates into the past has them removed; a change that runs between
// two batches keeps what the first removed removed and recomputes the rest.
#[tokio::test]
async fn a_change_between_two_batches_keeps_what_it_moves_and_cannot_restore_the_rest() {
    let lab = Lab::new().await;
    let tenant = sql(&lab, "SELECT tenant_id::text FROM agents").await;
    let admin = admin_of(&lab.u, &tenant, "ada").await;
    let first = dataset(&lab, 0).await;
    let second = dataset(&lab, 0).await;
    for (owner, finished) in [(&first, "2000-01-15Z"), (&second, "2000-03-15Z")] {
        let job = job_of(&lab, owner).await;
        exec(
            &lab.u,
            format!(
                "UPDATE jobs SET state = 'completed', finished_at = '{finished}' \
                 WHERE id = '{job}'"
            ),
        )
        .await;
    }
    assert_eq!(run(&lab.u.w.pool, 1).await, report(0, 0));
    set_months(&lab.u, &admin, 1).await;

    let held = hold_audit(&lab).await;
    let pool = lab.u.w.pool.clone();
    let (removed, ()) = tokio::join!(run(&pool, 1), async {
        wait_for_lock(&lab.u.w, AUDIT).await;
        tokio::join!(set_months(&lab.u, &admin, 1200), async {
            wait_for_lock(&lab.u.w, CHANGE_LOCK).await;
            held.commit().await.unwrap();
        });
    });
    assert_eq!(removed, report(1, 0));
    assert!(!there(&lab, &first).await);
    assert!(there(&lab, &second).await);
    assert_eq!(
        sql(&lab, "SELECT retain_until::text FROM datasets").await,
        "2100-03-15"
    );
    lab.u.finish().await;
}

// A dataset whose job's row another transaction holds is left, without waiting.
#[tokio::test]
async fn a_dataset_whose_job_is_held_is_left_for_the_next_pass() {
    let lab = Lab::new().await;
    let busy = dataset(&lab, -2).await;
    let free = dataset(&lab, -1).await;
    let job = job_of(&lab, &busy).await;
    let held = hold(
        &lab.u.w.pool,
        &format!("SELECT 1 FROM jobs WHERE id = '{job}' FOR UPDATE"),
    )
    .await;

    assert_eq!(run(&lab.u.w.pool, 10).await, report(1, 0));
    assert!(there(&lab, &busy).await);
    assert!(!there(&lab, &free).await);
    assert_eq!(marks(&lab, &job).await, KEPT);
    // A batch that obtains none of its datasets ends the tenant's part.
    assert_eq!(run(&lab.u.w.pool, 1).await, report(0, 0));
    assert_eq!(removals(&lab).await.len(), 1);

    held.rollback().await.unwrap();
    assert_eq!(run(&lab.u.w.pool, 10).await, report(1, 0));
    assert_eq!(marks(&lab, &job).await, REMOVED);
    lab.u.finish().await;
}

// A held job's row does not cut the backlog short: a full batch that removed only part of its
// datasets is followed by the next one, and one that removed nothing ends the tenant's part.
#[tokio::test]
async fn a_held_job_does_not_stop_the_pass_at_its_first_full_batch() {
    let lab = Lab::new().await;
    let busy = dataset(&lab, -7).await;
    for age in 1..=6 {
        dataset(&lab, -age).await;
    }
    let job = job_of(&lab, &busy).await;
    let held = hold(
        &lab.u.w.pool,
        &format!("SELECT 1 FROM jobs WHERE id = '{job}' FOR UPDATE"),
    )
    .await;

    assert_eq!(run(&lab.u.w.pool, 3).await, report(6, 0));

    assert!(there(&lab, &busy).await);
    assert_eq!(lab.count("datasets").await, "1");
    held.rollback().await.unwrap();
    lab.u.finish().await;
}

// Two passes at once take different datasets and do not wait for each other.
#[tokio::test]
async fn two_passes_at_once_remove_different_datasets() {
    let lab = Lab::new().await;
    let mut ids = Vec::new();
    for age in (1..=4).rev() {
        ids.push(dataset(&lab, -age).await);
    }
    made(&lab.create(&lab.alice, &ids[0], 1).await, 201);
    // The first pass takes the two oldest and waits for the record of the first.
    let held = hold(&lab.u.w.pool, "SELECT 1 FROM work_records FOR UPDATE").await;
    let pool = lab.u.w.pool.clone();
    let (first, ()) = tokio::join!(run(&pool, 2), async {
        wait_for_lock(&lab.u.w, REMOVAL).await;
        assert_eq!(run(&pool, 2).await, report(2, 0));
        assert!(!there(&lab, &ids[2]).await);
        assert!(!there(&lab, &ids[3]).await);
        held.commit().await.unwrap();
    });
    assert_eq!(first, report(2, 0));
    assert_eq!(lab.count("datasets").await, "0");
    let audited: u64 = removals(&lab)
        .await
        .iter()
        .map(|detail| detail["datasets"].as_u64().unwrap())
        .sum();
    assert_eq!(audited, 4);
    lab.u.finish().await;
}

/// A second server on the world's database, on which `tune` turns a task on.
pub(crate) async fn server_with(world: &World, tune: impl FnOnce(Server) -> Server) -> Running {
    // A grace above the statements' 5 s lock timeout: a task that ignored the stop would then see
    // its statement time out (a failure) before the hub aborted it.
    let http = Http {
        port: 0,
        shutdown_grace_secs: 8,
    };
    // Its own pool, which its stop closes.
    let server = Server::bind(&http, world.pg.pool_connected().await, instruction_key())
        .await
        .unwrap();
    Running::spawn(tune(server))
}

/// A second server on the lab's database whose removal task runs with `settings`.
async fn server_with_task(lab: &Lab, settings: Settings) -> Running {
    server_with(&lab.u.w, |server| server.with_dataset_retention(settings)).await
}

pub(crate) async fn until_at_least(counter: &AtomicU64, at_least: u64, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while counter.load(Ordering::Relaxed) < at_least {
        assert!(Instant::now() < deadline, "{what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

pub(crate) fn task(
    period: Duration,
    passes: &Arc<AtomicU64>,
    failures: &Arc<AtomicU64>,
) -> Settings {
    Settings {
        period,
        passes: Some(Arc::clone(passes)),
        failures: Some(Arc::clone(failures)),
        ..Settings::default()
    }
}

// The task passes as the server starts, without waiting for its period.
#[tokio::test]
async fn the_task_passes_as_the_server_starts() {
    let lab = Lab::new().await;
    let owner = dataset(&lab, -1).await;
    let (passes, failures) = Default::default();
    let server = server_with_task(&lab, task(Duration::from_secs(3600), &passes, &failures)).await;
    until_at_least(&passes, 1, "no pass at the start").await;
    assert!(!there(&lab, &owner).await);
    server.finish().await;
    lab.u.finish().await;
}

// A failing pass is warned about once and tried again at every tick.
#[tokio::test]
async fn the_task_tries_a_failed_batch_again_and_warns_once() {
    let (log, _guard) = capture();
    let lab = Lab::new().await;
    let owner = dataset(&lab, -1).await;
    exec(
        &lab.u,
        "CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
             RAISE EXCEPTION 'refused'; END $$; \
         CREATE TRIGGER refuse BEFORE DELETE ON datasets FOR EACH ROW \
             EXECUTE FUNCTION refuse()"
            .to_owned(),
    )
    .await;
    let (passes, failures) = Default::default();
    let server = server_with_task(&lab, task(Duration::from_millis(50), &passes, &failures)).await;
    until_at_least(&failures, 3, "no retry").await;
    assert!(there(&lab, &owner).await);
    assert_eq!(
        log.text()
            .matches("a batch of expired datasets was not removed")
            .count(),
        1,
        "{}",
        log.text()
    );
    exec(&lab.u, "DROP TRIGGER refuse ON datasets".to_owned()).await;
    until_at_least(&passes, 1, "no pass after the failures").await;
    assert!(!there(&lab, &owner).await);
    server.finish().await;
    lab.u.finish().await;
}

// A stop ends a pass that waits inside a statement, and its batch rolls back.
#[tokio::test]
async fn a_stop_during_a_batch_rolls_it_back() {
    let lab = Lab::new().await;
    let owner = dataset(&lab, -1).await;
    let held = hold_audit(&lab).await;
    let (passes, failures) = Default::default();
    let server = server_with_task(&lab, task(Duration::from_secs(3600), &passes, &failures)).await;
    wait_for_lock(&lab.u.w, AUDIT).await;
    server.finish().await;
    held.commit().await.unwrap();
    assert!(there(&lab, &owner).await);
    assert_eq!(removals(&lab).await, Vec::<Value>::new());
    assert_eq!(passes.load(Ordering::Relaxed), 0);
    // The pass the stop cut off is not counted as a failure.
    assert_eq!(failures.load(Ordering::Relaxed), 0);
    lab.u.finish().await;
}

/// Gives the dataset of the job of an ingest fixture a date that has passed.
async fn expire_ingested(lab: &datasets::Lab, dataset: &str) {
    exec(
        &lab.fx.u,
        format!("UPDATE datasets SET retain_until = '2000-01-01' WHERE id = '{dataset}'"),
    )
    .await;
}

// The job's stored objects, request rows, events and other columns stay, its result
// still reads, the dataset does not, and the job's document says when it was removed.
#[tokio::test]
async fn a_removal_leaves_the_jobs_objects_and_shows_in_its_document() {
    let mut lab = datasets::Lab::new().await;
    let rita = reader(&lab.fx).await;
    let job = lab.job().await;
    upload(&lab.fx, &job, "result", &datasets::good()).await;
    lab.report(&job, "completed").await;
    let dataset = lab.dataset(&job).await;
    lab.fx
        .comm_log_request(&job, 1, &lab.fx.u.id, "requested")
        .await;
    lab.set(&job, "retain_until = '2000-01-01'").await;
    expire_ingested(&lab, &dataset).await;
    let others = "SELECT concat_ws('|', \
         (SELECT json_agg(o ORDER BY o.id)::text FROM job_objects o), \
         (SELECT json_agg(r ORDER BY r.job_id)::text FROM comm_log_requests r), \
         (SELECT string_agg(e::text, ',' ORDER BY e::text) FROM agent_events e), \
         (SELECT json_agg(to_jsonb(j) - 'dataset_id' - 'dataset_removed_at' ORDER BY j.id)::text \
          FROM jobs j))";
    let before = lab.fx.sql(others).await;

    let removed = remove_expired(&lab.fx.u.w.pool, 10).await.unwrap();

    assert_eq!(removed, report(1, 0));
    assert_eq!(lab.fx.sql(others).await, before);
    assert_eq!(lab.fx.sql("SELECT count(*) FROM dataset_chunks").await, "0");
    assert_eq!(datasets::read(&lab.fx, &rita, &dataset).await.status, 404);
    let result = format!("{}/result", job_path(&job));
    let read = get(&lab.fx, &result, Some(&rita.cookie)).await;
    assert_eq!(read.status, 200, "{} {}", read.head, read.body);
    let document = datasets::job_document(&lab.fx, &rita, &job).await;
    assert!(document.get("datasetId").is_none(), "{document}");
    assert!(document.get("datasetError").is_none(), "{document}");
    let removed_at = lab
        .fx
        .sql(&format!(
            "SELECT to_char(dataset_removed_at AT TIME ZONE 'UTC', \
                 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"') FROM jobs WHERE id = '{job}'"
        ))
        .await;
    assert_eq!(document["datasetRemovedAt"], removed_at.as_str());
    lab.finish().await;
}

// No dataset is made for a removed job, by the upload's completion or by the job's end.
#[tokio::test]
async fn the_ingest_makes_nothing_for_a_job_whose_dataset_was_removed() {
    let mut lab = datasets::Lab::new().await;

    // The job ended first: the upload's completion is the caller.
    let job = lab.job().await;
    lab.report(&job, "completed").await;
    let id = sent(&lab.fx, &job, "result", &datasets::good()).await;
    lab.set(&job, "dataset_removed_at = '2000-01-01Z'").await;
    let marked = "SELECT row_to_json(j)::text FROM jobs j";
    let before = lab.fx.sql(marked).await;
    lab.complete(&id).await;
    assert_eq!(lab.fx.sql(marked).await, before);
    assert_eq!(lab.datasets().await, "0");

    // The upload finished first: the job's end is the caller, and its event is stored.
    let second = lab.job().await;
    upload(&lab.fx, &second, "result", &datasets::good()).await;
    lab.set(&second, "dataset_removed_at = now()").await;
    lab.report(&second, "completed").await;
    lab.neither(&second, "the job's end").await;
    assert_eq!(lab.datasets().await, "0");
    assert_eq!(
        lab.fx
            .sql(&format!("SELECT state FROM jobs WHERE id = '{second}'"))
            .await,
        "completed"
    );

    // A result that is no run's state marks no error either.
    let third = lab.job().await;
    upload(&lab.fx, &third, "result", b"{}").await;
    lab.set(&third, "dataset_removed_at = now()").await;
    lab.report(&third, "completed").await;
    lab.neither(&third, "a malformed result").await;
    lab.finish().await;
}

// A result that finishes after the job's date has passed makes a dataset with that date,
// which the next pass removes.
#[tokio::test]
async fn a_late_result_is_ingested_and_then_removed() {
    let mut lab = datasets::Lab::new().await;
    let job = lab.job().await;
    lab.report(&job, "completed").await;
    let id = sent(&lab.fx, &job, "result", &datasets::good()).await;
    lab.set(&job, "retain_until = '2000-02-15'").await;
    lab.complete(&id).await;
    lab.dataset(&job).await;

    let removed = remove_expired(&lab.fx.u.w.pool, 10).await.unwrap();

    assert_eq!(removed, report(1, 0));
    lab.neither(&job, "removed").await;
    assert_eq!(
        lab.fx
            .sql(&format!(
                "SELECT (dataset_removed_at IS NOT NULL)::text FROM jobs WHERE id = '{job}'"
            ))
            .await,
        "true"
    );
    lab.finish().await;
}
