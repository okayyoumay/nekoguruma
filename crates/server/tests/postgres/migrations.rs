//! `Server::start` against a throwaway PostgreSQL: the embedded migrations are applied before the
//! listener binds, a second start is a no-op, a changed or unknown migration refuses the start
//! without hanging, and two servers starting at once both succeed (ADR-458).

use std::time::Duration;

use ngr_server_harness::postgres::TestPostgres;
use server::config::{Config, Database, Http, InstructionKeyConfig, Profile};
use server::db::{self, DbError};
use server::{Server, StartError};
use sqlx::migrate::{Migration, MigrationType, Migrator};

/// Longer than any start below should take; a hang fails the test instead of the run.
const LIMIT: Duration = Duration::from_secs(30);

fn config(pg: &TestPostgres) -> Config {
    let mut database = Database::new(pg.url());
    database.connect_timeout_secs = 5;
    Config {
        profile: Profile::Local,
        http: Http {
            port: 0,
            shutdown_grace_secs: 2,
        },
        database,
        instruction_key: InstructionKeyConfig {
            path: pg.key_path(),
        },
        object_server: None,
        ui: None,
    }
}

async fn start(pg: &TestPostgres) -> Result<Server, StartError> {
    tokio::time::timeout(LIMIT, Server::start(&config(pg)))
        .await
        .expect("Server::start must not hang")
}

/// Ends a server and closes its pool.
async fn stop(server: Server) {
    server.run(async {}, std::future::pending()).await.unwrap();
}

fn migration_error(result: Result<Server, StartError>) -> sqlx::migrate::MigrateError {
    match result {
        Err(StartError::Database(DbError::Migrate(error))) => error,
        Err(other) => panic!("a migration error was expected, not {other}"),
        Ok(_) => panic!("the start must be refused"),
    }
}

#[tokio::test]
async fn migrations_apply_to_an_empty_database_and_a_second_start_is_a_no_op() {
    let pg = TestPostgres::start();
    let embedded = db::MIGRATOR.iter().count();
    assert_eq!(
        pg.scalar("SELECT to_regclass('_sqlx_migrations')").await,
        "",
        "the cluster starts empty"
    );

    stop(start(&pg).await.unwrap()).await;
    let rows = "SELECT count(*) FROM _sqlx_migrations WHERE success";
    assert_eq!(pg.scalar(rows).await, embedded.to_string());
    // A table of the first migration exists.
    assert_eq!(pg.scalar("SELECT to_regclass('jobs')").await, "jobs");
    let applied = "SELECT string_agg(installed_on::text, ',' ORDER BY version) \
                   FROM _sqlx_migrations";
    let first = pg.scalar(applied).await;

    stop(start(&pg).await.unwrap()).await;
    assert_eq!(pg.scalar(rows).await, embedded.to_string());
    assert_eq!(
        pg.scalar(applied).await,
        first,
        "a second start changes nothing"
    );
}

#[tokio::test]
async fn an_applied_migration_that_has_changed_refuses_the_start() {
    let pg = TestPostgres::start();
    stop(start(&pg).await.unwrap()).await;
    pg.execute("UPDATE _sqlx_migrations SET checksum = decode('00', 'hex') WHERE version = 1")
        .await;
    let error = migration_error(start(&pg).await);
    assert!(
        matches!(error, sqlx::migrate::MigrateError::VersionMismatch(1)),
        "{error}"
    );
}

#[tokio::test]
async fn a_database_with_a_migration_the_binary_lacks_refuses_the_start() {
    let pg = TestPostgres::start();
    stop(start(&pg).await.unwrap()).await;
    pg.execute(
        "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
         VALUES (9999, 'from a newer binary', true, decode('00', 'hex'), 0)",
    )
    .await;
    let error = migration_error(start(&pg).await);
    assert!(
        matches!(error, sqlx::migrate::MigrateError::VersionMissing(9999)),
        "{error}"
    );
}

#[tokio::test]
async fn a_migration_that_was_left_half_applied_refuses_the_start() {
    let pg = TestPostgres::start();
    stop(start(&pg).await.unwrap()).await;
    pg.execute("UPDATE _sqlx_migrations SET success = false WHERE version = 2")
        .await;
    let error = migration_error(start(&pg).await);
    assert!(
        matches!(error, sqlx::migrate::MigrateError::Dirty(2)),
        "{error}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_servers_starting_together_against_an_empty_database_both_succeed() {
    let pg = TestPostgres::start();
    // Each server has a store directory of its own: a store's directory is locked.
    let spawn = || {
        let config = config(&pg);
        tokio::spawn(async move { Server::start(&config).await })
    };
    let (a, b) = (spawn(), spawn());
    let (a, b) = tokio::time::timeout(LIMIT, async { (a.await.unwrap(), b.await.unwrap()) })
        .await
        .expect("both starts finish");
    let (a, b) = (a.expect("the first start"), b.expect("the second start"));
    let rows = "SELECT count(*) FROM _sqlx_migrations WHERE success";
    assert_eq!(
        pg.scalar(rows).await,
        db::MIGRATOR.iter().count().to_string()
    );
    stop(a).await;
    stop(b).await;
}

#[tokio::test]
async fn a_start_against_a_database_that_is_down_fails_within_the_connect_timeout() {
    let closed = crate::support::ClosedPort::new();
    let mut database = Database::new(format!(
        "postgres://ngr:pw@127.0.0.1:{}/nekoguruma",
        closed.port()
    ));
    database.connect_timeout_secs = 1;
    let config = Config {
        profile: Profile::Local,
        http: Http {
            port: 0,
            shutdown_grace_secs: 2,
        },
        database,
        instruction_key: InstructionKeyConfig {
            path: std::env::temp_dir().join("never-created.key"),
        },
        object_server: None,
        ui: None,
    };
    let started = std::time::Instant::now();
    let result = tokio::time::timeout(LIMIT, Server::start(&config))
        .await
        .expect("Server::start must not hang");
    assert!(
        matches!(result, Err(StartError::Database(DbError::Connect { .. }))),
        "the start must fail on the connection"
    );
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
}

fn migrator(sql: &'static str) -> Migrator {
    let migration = Migration::new(
        1,
        "test".into(),
        MigrationType::Simple,
        sqlx::SqlStr::from_static(sql),
        false,
    );
    Migrator::with_migrations(vec![migration])
}

#[tokio::test]
async fn a_migration_that_runs_too_long_is_stopped_by_the_server_and_frees_the_lock() {
    let pg = TestPostgres::start();
    let pool = pg.pool();
    let started = std::time::Instant::now();
    let result = db::migrate_with(
        &pool,
        &migrator("SELECT pg_sleep(60)"),
        Duration::from_secs(1),
    )
    .await;
    // PostgreSQL ends the statement at the limit, ahead of the client's own margin.
    assert!(matches!(result, Err(DbError::Migrate(_))), "{result:?}");
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "{:?}",
        started.elapsed()
    );
    db::close(&pool).await;

    // The lock is gone: another start (a new pool, as after a restart) goes through at once.
    let next = pg.pool();
    let started = std::time::Instant::now();
    db::migrate_with(
        &next,
        &migrator("CREATE TABLE after_timeout (id int)"),
        Duration::from_secs(5),
    )
    .await
    .expect("the lock was released");
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(
        pg.scalar("SELECT to_regclass('after_timeout')").await,
        "after_timeout"
    );
    db::close(&next).await;
}

#[tokio::test]
async fn a_migration_whose_sql_fails_is_rolled_back_and_a_fixed_one_applies() {
    let pg = TestPostgres::start();
    let pool = pg.pool();
    let broken = migrator("CREATE TABLE half_done (id int); SELECT 1 / 0;");
    let result = db::migrate_with(&pool, &broken, Duration::from_secs(5)).await;
    assert!(
        matches!(
            result,
            Err(DbError::Migrate(
                sqlx::migrate::MigrateError::ExecuteMigration(_, 1)
            ))
        ),
        "{result:?}"
    );
    db::close(&pool).await;
    assert_eq!(
        pg.scalar("SELECT to_regclass('half_done')").await,
        "",
        "rolled back"
    );
    assert_eq!(
        pg.scalar("SELECT count(*) FROM _sqlx_migrations").await,
        "0"
    );

    let pool = pg.pool();
    db::migrate_with(
        &pool,
        &migrator("CREATE TABLE half_done (id int)"),
        Duration::from_secs(5),
    )
    .await
    .expect("the corrected migration applies");
    assert_eq!(
        pg.scalar("SELECT to_regclass('half_done')").await,
        "half_done"
    );
    db::close(&pool).await;
}

/// A migrator holding the embedded migrations up to and including `version`.
fn migrator_up_to(version: i64) -> Migrator {
    Migrator::with_migrations(
        db::MIGRATOR
            .iter()
            .filter(|m| m.version <= version)
            .cloned()
            .collect::<Vec<_>>(),
    )
}

#[tokio::test]
async fn the_agent_mode_machine_becomes_device_and_the_check_follows() {
    let pg = TestPostgres::start();
    let pool = pg.pool();
    db::migrate_with(&pool, &migrator_up_to(3), Duration::from_secs(30))
        .await
        .expect("migrations 1 to 3 apply");
    pg.execute("INSERT INTO tenants (id, name) VALUES (gen_random_uuid(), 'rename test')")
        .await;
    pg.execute(
        "INSERT INTO agents (id, tenant_id, display_name, mode, public_key) \
         SELECT gen_random_uuid(), id, 'old machine agent', 'machine', '\\x01' FROM tenants",
    )
    .await;
    pg.execute(
        "INSERT INTO agents (id, tenant_id, display_name, mode, public_key) \
         SELECT gen_random_uuid(), id, 'user agent', 'user', '\\x02' FROM tenants",
    )
    .await;

    db::migrate_with(&pool, &db::MIGRATOR, Duration::from_secs(30))
        .await
        .expect("the rest apply over existing rows");
    db::close(&pool).await;

    let modes = "SELECT string_agg(display_name || '=' || mode, ',' ORDER BY display_name) \
                 FROM agents";
    assert_eq!(
        pg.scalar(modes).await,
        "old machine agent=device,user agent=user"
    );

    // The check now allows device and user and refuses machine.
    // Each probe has a key of its own: one unrevoked row per key is allowed (migration 0005).
    for (n, (mode, ok)) in [("device", true), ("user", true), ("machine", false)]
        .into_iter()
        .enumerate()
    {
        let sql = format!(
            "INSERT INTO agents (id, tenant_id, display_name, mode, public_key) \
             SELECT gen_random_uuid(), id, 'probe', '{mode}', '\\x0{}' FROM tenants",
            n + 3
        );
        let probe = pg.pool();
        let outcome = sqlx::query(sqlx::AssertSqlSafe(sql)).execute(&probe).await;
        db::close(&probe).await;
        assert_eq!(outcome.is_ok(), ok, "mode {mode}: {outcome:?}");
    }
}

/// Applies migrations 1 to 4, runs `seed` (statements of fixed text), then applies the rest, as a
/// server upgrading a database that already holds agents does.
async fn upgrade_from_4(pg: &TestPostgres, seed: &[&'static str]) {
    let pool = pg.pool();
    db::migrate_with(&pool, &migrator_up_to(4), Duration::from_secs(30))
        .await
        .expect("migrations 1 to 4 apply");
    for sql in seed {
        pg.execute(sql).await;
    }
    db::migrate_with(&pool, &db::MIGRATOR, Duration::from_secs(30))
        .await
        .expect("migration 5 applies over the seeded rows");
    db::close(&pool).await;
}

const TWO_TENANTS: &str = "INSERT INTO tenants (id, name) VALUES \
    ('00000000-0000-0000-0000-0000000000a1', 'first'), \
    ('00000000-0000-0000-0000-0000000000a2', 'second')";

const UNREVOKED_OF_KEY_A: &str = "SELECT string_agg(id::text, ',' ORDER BY id) FROM agents \
    WHERE public_key = '\\x0a' AND revoked_at IS NULL";

#[tokio::test]
async fn distinct_keys_are_left_alone_and_owner_id_starts_null() {
    let pg = TestPostgres::start();
    upgrade_from_4(
        &pg,
        &[
            TWO_TENANTS,
            "INSERT INTO agents (id, tenant_id, display_name, mode, public_key) VALUES \
             ('00000000-0000-0000-0000-000000000001', '00000000-0000-0000-0000-0000000000a1', \
              'one', 'user', '\\x01'), \
             ('00000000-0000-0000-0000-000000000002', '00000000-0000-0000-0000-0000000000a2', \
              'two', 'device', '\\x02')",
        ],
    )
    .await;
    assert_eq!(
        pg.scalar("SELECT count(*) FROM agents WHERE revoked_at IS NULL AND owner_id IS NULL")
            .await,
        "2"
    );
    assert_eq!(
        pg.scalar("SELECT count(*) FROM agents WHERE revoked_at IS NOT NULL")
            .await,
        "0"
    );
}

#[tokio::test]
async fn duplicate_unrevoked_rows_of_a_key_keep_only_the_newest_and_the_index_follows() {
    let pg = TestPostgres::start();
    // The key's rows are in two tenants; the newest is in the second.
    upgrade_from_4(
        &pg,
        &[
            TWO_TENANTS,
            "INSERT INTO agents (id, tenant_id, display_name, mode, public_key, registered_at) \
             VALUES \
             ('00000000-0000-0000-0000-000000000001', '00000000-0000-0000-0000-0000000000a1', \
              'old', 'user', '\\x0a', '2026-01-01T00:00:00Z'), \
             ('00000000-0000-0000-0000-000000000003', '00000000-0000-0000-0000-0000000000a2', \
              'newest', 'user', '\\x0a', '2026-01-03T00:00:00Z'), \
             ('00000000-0000-0000-0000-000000000002', '00000000-0000-0000-0000-0000000000a1', \
              'middle', 'user', '\\x0a', '2026-01-02T00:00:00Z'), \
             ('00000000-0000-0000-0000-000000000009', '00000000-0000-0000-0000-0000000000a1', \
              'other key', 'user', '\\x0b', '2026-01-01T00:00:00Z')",
        ],
    )
    .await;
    assert_eq!(
        pg.scalar(UNREVOKED_OF_KEY_A).await,
        "00000000-0000-0000-0000-000000000003"
    );
    assert_eq!(
        pg.scalar("SELECT count(*) FROM agents WHERE public_key = '\\x0b' AND revoked_at IS NULL")
            .await,
        "1"
    );
    // The index is in place and refuses a second unrevoked row, in any tenant.
    let pool = pg.pool();
    let second = sqlx::query(
        "INSERT INTO agents (id, tenant_id, display_name, mode, public_key) VALUES \
         (gen_random_uuid(), '00000000-0000-0000-0000-0000000000a1', 'again', 'user', '\\x0a')",
    )
    .execute(&pool)
    .await;
    assert!(second.is_err(), "a second unrevoked row of one key");
    db::close(&pool).await;
}

#[tokio::test]
async fn equal_registration_times_are_broken_by_the_larger_id() {
    let pg = TestPostgres::start();
    upgrade_from_4(
        &pg,
        &[
            TWO_TENANTS,
            "INSERT INTO agents (id, tenant_id, display_name, mode, public_key, registered_at) \
             VALUES \
             ('00000000-0000-0000-0000-000000000001', '00000000-0000-0000-0000-0000000000a1', \
              'a', 'user', '\\x0a', '2026-01-01T00:00:00Z'), \
             ('00000000-0000-0000-0000-00000000000f', '00000000-0000-0000-0000-0000000000a1', \
              'b', 'user', '\\x0a', '2026-01-01T00:00:00Z'), \
             ('00000000-0000-0000-0000-000000000005', '00000000-0000-0000-0000-0000000000a1', \
              'c', 'user', '\\x0a', '2026-01-01T00:00:00Z')",
        ],
    )
    .await;
    assert_eq!(
        pg.scalar(UNREVOKED_OF_KEY_A).await,
        "00000000-0000-0000-0000-00000000000f"
    );
}

#[tokio::test]
async fn already_revoked_duplicates_are_untouched() {
    let pg = TestPostgres::start();
    upgrade_from_4(
        &pg,
        &[
            TWO_TENANTS,
            "INSERT INTO agents \
                 (id, tenant_id, display_name, mode, public_key, registered_at, revoked_at) \
             VALUES \
             ('00000000-0000-0000-0000-000000000001', '00000000-0000-0000-0000-0000000000a1', \
              'revoked early', 'user', '\\x0a', '2026-01-01T00:00:00Z', '2026-02-01T00:00:00Z'), \
             ('00000000-0000-0000-0000-000000000002', '00000000-0000-0000-0000-0000000000a1', \
              'revoked later', 'user', '\\x0a', '2026-01-02T00:00:00Z', '2026-02-02T00:00:00Z'), \
             ('00000000-0000-0000-0000-000000000003', '00000000-0000-0000-0000-0000000000a1', \
              'live', 'user', '\\x0a', '2026-01-03T00:00:00Z', NULL)",
        ],
    )
    .await;
    assert_eq!(
        pg.scalar(UNREVOKED_OF_KEY_A).await,
        "00000000-0000-0000-0000-000000000003"
    );
    assert_eq!(
        pg.scalar(
            "SELECT string_agg(revoked_at::date::text, ',' ORDER BY id) FROM agents \
             WHERE revoked_at IS NOT NULL"
        )
        .await,
        "2026-02-01,2026-02-02"
    );
}

/// A tracing writer that keeps what it is given.
#[derive(Clone, Default)]
struct Captured(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn the_migration_reports_how_many_duplicate_rows_it_revoked() {
    let pg = TestPostgres::start();
    let captured = Captured::default();
    let writer = captured.clone();
    // PostgreSQL's notices reach tracing from sqlx, on the target below, in the task that runs the
    // statement; the default subscriber of this thread covers the whole test (current-thread
    // runtime).
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .finish();
    crate::support::pin_dispatchers();
    let _guard = tracing::subscriber::set_default(subscriber);
    upgrade_from_4(
        &pg,
        &[
            TWO_TENANTS,
            "INSERT INTO agents (id, tenant_id, display_name, mode, public_key, registered_at) \
             VALUES \
             ('00000000-0000-0000-0000-000000000001', '00000000-0000-0000-0000-0000000000a1', \
              'a', 'user', '\\x0a', '2026-01-01T00:00:00Z'), \
             ('00000000-0000-0000-0000-000000000002', '00000000-0000-0000-0000-0000000000a2', \
              'b', 'user', '\\x0a', '2026-01-02T00:00:00Z'), \
             ('00000000-0000-0000-0000-000000000003', '00000000-0000-0000-0000-0000000000a1', \
              'c', 'user', '\\x0a', '2026-01-03T00:00:00Z')",
        ],
    )
    .await;
    let text = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    assert!(
        text.contains("sqlx::postgres::notice")
            && text.contains("revoked 2 duplicate unrevoked agent rows"),
        "{text}"
    );
}

/// A job row of kind `kind` (fixed text, from the test) for the agent and operator the seed made,
/// with `extra` columns and their values appended.
fn job_insert(kind: &str, extra_columns: &str, extra_values: &str) -> String {
    format!(
        "INSERT INTO jobs (tenant_id, id, kind, agent_id, operator_id, vci_id, \
             confirmation_level, start_deadline, signed_job, signing_key_id, idempotency_key{extra_columns}) \
         SELECT a.tenant_id, gen_random_uuid(), '{kind}', a.id, o.id, 'v', 'notifyOnly', now(), \
             '\\x01', 'k', gen_random_uuid()::text{extra_values} \
         FROM agents a JOIN operators o ON o.tenant_id = a.tenant_id"
    )
}

#[tokio::test]
async fn job_creation_columns_replace_the_digest_and_the_kind_check_allows_identify() {
    // M1 of ADR-477: a job row that exists before the migration survives it.
    let pg = TestPostgres::start();
    let pool = pg.pool();
    db::migrate_with(&pool, &migrator_up_to(7), Duration::from_secs(30))
        .await
        .expect("migrations 1 to 7 apply");
    pg.execute("INSERT INTO tenants (id, name) VALUES (gen_random_uuid(), 'jobs')")
        .await;
    pg.execute(
        "INSERT INTO operators (id, tenant_id, subject, display_name) \
         SELECT gen_random_uuid(), id, 'op', 'op' FROM tenants",
    )
    .await;
    pg.execute(
        "INSERT INTO agents (id, tenant_id, display_name, mode, public_key) \
         SELECT gen_random_uuid(), id, 'agent', 'user', '\\x01' FROM tenants",
    )
    .await;
    sqlx::query(sqlx::AssertSqlSafe(job_insert(
        "acquire",
        ", ir_digest",
        ", 'old'",
    )))
    .execute(&pool)
    .await
    .unwrap();
    db::migrate_with(&pool, &db::MIGRATOR, Duration::from_secs(30))
        .await
        .expect("migration 8 applies over the existing row");

    assert_eq!(
        pg.scalar("SELECT concat_ws('|', ir_digests::text, request_hash IS NULL) FROM jobs")
            .await,
        "{}|t"
    );
    assert_eq!(
        pg.scalar(
            "SELECT count(*) FROM information_schema.columns \
             WHERE table_name = 'jobs' AND column_name = 'ir_digest'"
        )
        .await,
        "0"
    );

    // Each job kind of the protocol is accepted; a name outside it is not.
    for kind in [
        "acquire",
        "monitorSession",
        "monitorCapture",
        "runSequence",
        "writeSettings",
        "reprogram",
        "identify",
        "actuatorTest",
    ] {
        sqlx::query(sqlx::AssertSqlSafe(job_insert(kind, "", "")))
            .execute(&pool)
            .await
            .unwrap_or_else(|e| panic!("{kind}: {e}"));
    }
    let unknown = sqlx::query(sqlx::AssertSqlSafe(job_insert("bogus", "", "")))
        .execute(&pool)
        .await;
    assert_eq!(
        sqlstate(&unknown),
        Some("23514".to_owned()),
        "an unknown kind: {unknown:?}"
    );

    // The request hash is 32 bytes or absent.
    for (bytes, ok) in [(32, true), (31, false), (33, false), (0, false)] {
        let outcome = sqlx::query(sqlx::AssertSqlSafe(job_insert(
            "acquire",
            ", request_hash",
            &format!(", decode(repeat('ab', {bytes}), 'hex')"),
        )))
        .execute(&pool)
        .await;
        assert_eq!(outcome.is_ok(), ok, "{bytes} bytes: {outcome:?}");
        if !ok {
            assert_eq!(
                sqlstate(&outcome),
                Some("23514".to_owned()),
                "{bytes} bytes"
            );
        }
    }

    // The column that holds the job's ID says who makes it.
    let comment = pg
        .scalar(
            "SELECT col_description('jobs'::regclass, attnum) FROM pg_attribute \
             WHERE attrelid = 'jobs'::regclass AND attname = 'id'",
        )
        .await;
    assert!(comment.contains("server"), "{comment}");
    db::close(&pool).await;
}

// J22 (ADR-481): a job row that exists before the migration survives it with no procedure code.
#[tokio::test]
async fn the_procedure_code_column_is_added_null_to_existing_jobs() {
    let pg = TestPostgres::start();
    let pool = pg.pool();
    db::migrate_with(&pool, &migrator_up_to(9), Duration::from_secs(30))
        .await
        .expect("migrations 1 to 9 apply");
    pg.execute("INSERT INTO tenants (id, name) VALUES (gen_random_uuid(), 'jobs')")
        .await;
    pg.execute(
        "INSERT INTO operators (id, tenant_id, subject, display_name) \
         SELECT gen_random_uuid(), id, 'op', 'op' FROM tenants",
    )
    .await;
    pg.execute(
        "INSERT INTO agents (id, tenant_id, display_name, mode, public_key) \
         SELECT gen_random_uuid(), id, 'agent', 'user', '\\x01' FROM tenants",
    )
    .await;
    sqlx::query(sqlx::AssertSqlSafe(job_insert(
        "acquire",
        ", state, failure_code",
        ", 'failed', 'procedure'",
    )))
    .execute(&pool)
    .await
    .unwrap();
    db::migrate_with(&pool, &db::MIGRATOR, Duration::from_secs(30))
        .await
        .expect("migration 10 applies over the existing row");
    assert_eq!(
        pg.scalar("SELECT concat_ws('|', failure_code, procedure_code IS NULL) FROM jobs")
            .await,
        "procedure|t"
    );
    pg.execute("UPDATE jobs SET procedure_code = 'P-17'").await;
    assert_eq!(pg.scalar("SELECT procedure_code FROM jobs").await, "P-17");
    db::close(&pool).await;
}

// Migration 0011: on a database the migrations just built, `audit_log` and `change_feed` each take
// a row, of any time, and give it back; both rows land in the default partitions.
#[tokio::test]
async fn audit_log_and_change_feed_take_rows_of_any_time_in_their_default_partitions() {
    let pg = TestPostgres::start();
    let pool = pg.pool();
    db::migrate_with(&pool, &db::MIGRATOR, Duration::from_secs(30))
        .await
        .expect("the migrations apply");
    pg.execute(
        "INSERT INTO audit_log (tenant_id, action) VALUES \
         (gen_random_uuid(), 'now'), \
         (gen_random_uuid(), 'past'), (gen_random_uuid(), 'future')",
    )
    .await;
    pg.execute(
        "UPDATE audit_log SET recorded_at = CASE action \
           WHEN 'past' THEN timestamptz '1970-01-01 00:00:00+00' \
           WHEN 'future' THEN timestamptz '2999-12-31 23:59:59+00' \
           ELSE recorded_at END",
    )
    .await;
    pg.execute(
        "INSERT INTO change_feed (tenant_id, seq, kind, payload, occurred_at) VALUES \
         (gen_random_uuid(), 1, 'now', '{\"a\": 1}', now()), \
         (gen_random_uuid(), 1, 'past', '{}', timestamptz '1970-01-01 00:00:00+00')",
    )
    .await;
    // Migration 0033: the writer gives the number, and no sequence does.
    assert_eq!(
        pg.scalar(
            "SELECT concat_ws('|', (to_regclass('change_feed_seq_seq') IS NULL), \
                 (SELECT count(*) FROM pg_attrdef a JOIN pg_attribute c \
                      ON c.attrelid = a.adrelid AND c.attnum = a.adnum \
                  WHERE c.attname = 'seq' \
                      AND a.adrelid IN ('change_feed'::regclass, 'change_feed_default'::regclass)))"
        )
        .await,
        "t|0"
    );
    assert_eq!(
        pg.scalar("SELECT string_agg(action, ',' ORDER BY action) FROM audit_log")
            .await,
        "future,now,past"
    );
    assert_eq!(
        pg.scalar("SELECT payload->>'a' FROM change_feed WHERE kind = 'now'")
            .await,
        "1"
    );
    // Every row is in the default partitions, the tables' only partitions.
    assert_eq!(
        pg.scalar(
            "SELECT (SELECT count(*) FROM audit_log_default) || '|' || \
                    (SELECT count(*) FROM change_feed_default)"
        )
        .await,
        "3|2"
    );
    assert_eq!(
        pg.scalar(
            "SELECT string_agg(c.relname || ':' || pg_get_expr(c.relpartbound, c.oid), ',' \
                    ORDER BY c.relname) \
             FROM pg_inherits i JOIN pg_class c ON c.oid = i.inhrelid \
             WHERE i.inhparent IN ('audit_log'::regclass, 'change_feed'::regclass)"
        )
        .await,
        "audit_log_default:DEFAULT,change_feed_default:DEFAULT"
    );
    db::close(&pool).await;
}

// Migrations 0012, 0021 and 0036: a fresh database holds exactly the seeded defaults, and the CHECKs
// refuse a kind or level outside the lists and a grace period on any level but `gracePeriod`.
#[tokio::test]
async fn confirmation_defaults_hold_the_seeded_rows_and_refuse_an_unknown_kind_or_level() {
    let pg = TestPostgres::start();
    let pool = pg.pool();
    db::migrate_with(&pool, &db::MIGRATOR, Duration::from_secs(30))
        .await
        .expect("the migrations apply");
    assert_eq!(
        pg.scalar(
            "SELECT string_agg(kind || '=' || level, ',' ORDER BY kind) \
             FROM confirmation_defaults"
        )
        .await,
        "acquire=notifyOnly,actuatorTest=onSiteApproval,monitorCapture=notifyOnly,monitorSession=notifyOnly,\
         reprogram=onSiteApproval,runSequence=gracePeriod,writeSettings=gracePeriod"
    );
    assert_eq!(
        pg.scalar(
            "SELECT string_agg(kind || '=' || grace_seconds, ',' ORDER BY kind) \
             FROM confirmation_defaults WHERE grace_seconds IS NOT NULL"
        )
        .await,
        "runSequence=60,writeSettings=60"
    );
    // A grace period and the level `gracePeriod` go together, and the period is above 0.
    for sql in [
        "UPDATE confirmation_defaults SET grace_seconds = NULL WHERE kind = 'writeSettings'",
        "UPDATE confirmation_defaults SET grace_seconds = 0 WHERE kind = 'writeSettings'",
        "UPDATE confirmation_defaults SET grace_seconds = 60 WHERE kind = 'acquire'",
        "UPDATE confirmation_defaults SET level = 'notifyOnly' WHERE kind = 'writeSettings'",
    ] {
        let outcome = sqlx::query(sql).execute(&pool).await;
        assert_eq!(sqlstate(&outcome).as_deref(), Some("23514"), "{sql}");
    }
    for (sql, what) in [
        (
            "INSERT INTO confirmation_defaults VALUES ('unknownKind', 'notifyOnly')",
            "kind",
        ),
        (
            "INSERT INTO confirmation_defaults VALUES ('identify', 'unknownLevel')",
            "level",
        ),
    ] {
        let outcome = sqlx::query(sql).execute(&pool).await;
        assert_eq!(sqlstate(&outcome).as_deref(), Some("23514"), "{what}");
    }
    let outcome = sqlx::query("INSERT INTO confirmation_defaults VALUES ('acquire', 'twoPerson')")
        .execute(&pool)
        .await;
    assert_eq!(
        sqlstate(&outcome).as_deref(),
        Some("23505"),
        "one row per kind"
    );
    assert_eq!(
        pg.scalar("SELECT count(*) FROM confirmation_defaults")
            .await,
        "7"
    );
    db::close(&pool).await;
}

// Migration 0016 (ADR-508): a request is one row per job and generation; its state and refusal
// are the lists, a refusal goes with the `refused` state and only with it, and the job, the agent
// and the operator must exist.
#[tokio::test]
async fn a_comm_log_request_is_one_row_per_job_and_generation_with_its_state_and_refusal_checked() {
    let pg = TestPostgres::start();
    let pool = pg.pool();
    db::migrate_with(&pool, &db::MIGRATOR, Duration::from_secs(30))
        .await
        .expect("the migrations apply");
    pg.execute("INSERT INTO tenants (id, name) VALUES (gen_random_uuid(), 'requests')")
        .await;
    pg.execute(
        "INSERT INTO operators (id, tenant_id, subject, display_name) \
         SELECT gen_random_uuid(), id, 'op', 'op' FROM tenants",
    )
    .await;
    pg.execute(
        "INSERT INTO agents (id, tenant_id, display_name, mode, public_key) \
         SELECT gen_random_uuid(), id, 'agent', 'user', '\\x01' FROM tenants",
    )
    .await;
    sqlx::query(sqlx::AssertSqlSafe(job_insert("acquire", "", "")))
        .execute(&pool)
        .await
        .unwrap();
    let insert = |generation: i64| {
        format!(
            "INSERT INTO comm_log_requests (tenant_id, job_id, generation, agent_id, \
                 requested_by) \
             SELECT tenant_id, id, {generation}, agent_id, operator_id FROM jobs"
        )
    };
    let run = |sql: String| {
        let pool = pool.clone();
        async move { sqlx::query(sqlx::AssertSqlSafe(sql)).execute(&pool).await }
    };
    // The state starts as `requested`, with no refusal, no send and no answer.
    run(insert(1)).await.unwrap();
    assert_eq!(
        pg.scalar(
            "SELECT concat_ws('|', state, refusal IS NULL, sent_at IS NULL, answered_at IS NULL) \
             FROM comm_log_requests"
        )
        .await,
        "requested|t|t|t"
    );
    // One row per job and generation.
    let again = run(insert(1)).await;
    assert_eq!(sqlstate(&again).as_deref(), Some("23505"), "{again:?}");
    // The generation is not negative.
    let negative = run(insert(-1)).await;
    assert_eq!(
        sqlstate(&negative).as_deref(),
        Some("23514"),
        "{negative:?}"
    );
    // Each state is accepted; a refusal belongs to `refused` alone, and an answer's time to
    // `accepted` and `refused` alone.
    for (generation, state, refusal, answered, ok) in [
        (2, "accepted", "NULL", "now()", true),
        (3, "expired", "NULL", "NULL", true),
        (4, "refused", "'busy'", "now()", true),
        (5, "refused", "NULL", "now()", false),
        (6, "accepted", "'busy'", "now()", false),
        (7, "refused", "'other'", "now()", false),
        (8, "stored", "NULL", "NULL", false),
        (13, "accepted", "NULL", "NULL", false),
        (14, "refused", "'busy'", "NULL", false),
        (15, "expired", "NULL", "now()", false),
        (16, "requested", "NULL", "now()", false),
    ] {
        let outcome = run(format!(
            "INSERT INTO comm_log_requests (tenant_id, job_id, generation, agent_id, \
                 requested_by, state, refusal, answered_at) \
             SELECT tenant_id, id, {generation}, agent_id, operator_id, '{state}', {refusal}, \
                 {answered} FROM jobs"
        ))
        .await;
        assert_eq!(
            outcome.is_ok(),
            ok,
            "{state} {refusal} {answered}: {outcome:?}"
        );
        if !ok {
            assert_eq!(
                sqlstate(&outcome).as_deref(),
                Some("23514"),
                "{state} {refusal} {answered}"
            );
        }
    }
    // The four reasons an agent gives are the refusals the column takes.
    for (generation, refusal) in [
        (9, "unknownJob"),
        (10, "noLog"),
        (11, "busy"),
        (12, "tooLarge"),
    ] {
        let outcome = run(format!(
            "INSERT INTO comm_log_requests (tenant_id, job_id, generation, agent_id, \
                 requested_by, state, refusal, answered_at) \
             SELECT tenant_id, id, {generation}, agent_id, operator_id, 'refused', \
                 '{refusal}', now() FROM jobs"
        ))
        .await;
        assert!(outcome.is_ok(), "{refusal}: {outcome:?}");
    }
    // The job, the agent and the operator must exist, and the agent is the job's own.
    pg.execute(
        "INSERT INTO agents (id, tenant_id, display_name, mode, public_key) \
         SELECT gen_random_uuid(), tenant_id, 'other', 'user', '\\x02' FROM agents",
    )
    .await;
    for (what, sql) in [
        (
            "another agent",
            "INSERT INTO comm_log_requests (tenant_id, job_id, generation, agent_id, requested_by) \
             SELECT j.tenant_id, j.id, 23, a.id, j.operator_id FROM jobs j \
             JOIN agents a ON a.id <> j.agent_id",
        ),
        (
            "job",
            "INSERT INTO comm_log_requests (tenant_id, job_id, generation, agent_id, requested_by) \
             SELECT tenant_id, gen_random_uuid(), 20, agent_id, operator_id FROM jobs",
        ),
        (
            "agent",
            "INSERT INTO comm_log_requests (tenant_id, job_id, generation, agent_id, requested_by) \
             SELECT tenant_id, id, 21, gen_random_uuid(), operator_id FROM jobs",
        ),
        (
            "operator",
            "INSERT INTO comm_log_requests (tenant_id, job_id, generation, agent_id, requested_by) \
             SELECT tenant_id, id, 22, agent_id, gen_random_uuid() FROM jobs",
        ),
    ] {
        let outcome = run(sql.to_owned()).await;
        assert_eq!(
            sqlstate(&outcome).as_deref(),
            Some("23503"),
            "{what}: {outcome:?}"
        );
    }
    // A job that has requests is not deleted under them.
    let delete = sqlx::query("DELETE FROM jobs").execute(&pool).await;
    assert_eq!(sqlstate(&delete).as_deref(), Some("23503"), "{delete:?}");
    db::close(&pool).await;
}

/// The SQLSTATE of a failed statement.
fn sqlstate<T>(outcome: &Result<T, sqlx::Error>) -> Option<String> {
    match outcome {
        Err(sqlx::Error::Database(e)) => e.code().map(|c| c.into_owned()),
        _ => None,
    }
}

// C1 (ADR-585): what migration 0027 refuses of rows written by hand.
#[tokio::test]
async fn work_records_follow_their_dataset_and_name_a_stored_template_version() {
    const TENANT: &str = "00000000-0000-4000-8000-0000000000aa";
    const OPERATOR: &str = "00000000-0000-4000-8000-0000000000bb";
    const DATASET: &str = "00000000-0000-4000-8000-0000000000cc";
    const RECORD: &str = "01890a5d-ac96-774b-8bcc-000000000001";
    let pg = TestPostgres::start();
    stop(start(&pg).await.unwrap()).await;
    let pool = sqlx::PgPool::connect(&pg.url()).await.unwrap();
    let run = async |sql: String| sqlx::raw_sql(sqlx::AssertSqlSafe(sql)).execute(&pool).await;
    run(format!(
        "INSERT INTO tenants (id, name) VALUES ('{TENANT}', 't'); \
         INSERT INTO operators (id, tenant_id, subject, display_name) \
             VALUES ('{OPERATOR}', '{TENANT}', 'a', 'a'); \
         INSERT INTO datasets (tenant_id, id, kind, captured_at) \
             VALUES ('{TENANT}', '{DATASET}', 'procedure', now()); \
         INSERT INTO record_templates (tenant_id, id, version, body, digest, created_by) \
             VALUES ('{TENANT}', 't', 1, '{{}}', 'd', '{OPERATOR}')"
    ))
    .await
    .unwrap();
    let refused = async |sql: String| {
        let error = run(sql).await.expect_err("a row the constraints refuse");
        error
            .as_database_error()
            .unwrap()
            .code()
            .unwrap()
            .into_owned()
    };
    let record = |id: &str, dataset: &str, version: i32, by: &str| {
        format!(
            "INSERT INTO work_records (tenant_id, id, dataset_id, template_id, \
                 template_version, created_by) \
             VALUES ('{TENANT}', '{id}', {dataset}, 't', {version}, {by})"
        )
    };
    let dataset = format!("'{DATASET}'");
    let operator = format!("'{OPERATOR}'");
    let unknown = "'00000000-0000-4000-8000-0000000000dd'";
    // A record needs a dataset, a stored template version and a creator.
    assert_eq!(refused(record(RECORD, "NULL", 1, &operator)).await, "23502");
    assert_eq!(
        refused(record(RECORD, unknown, 1, &operator)).await,
        "23503"
    );
    assert_eq!(
        refused(record(RECORD, &dataset, 2, &operator)).await,
        "23503"
    );
    assert_eq!(refused(record(RECORD, &dataset, 1, "NULL")).await, "23502");
    assert_eq!(refused(record(RECORD, &dataset, 1, unknown)).await, "23503");
    run(record(RECORD, &dataset, 1, &operator)).await.unwrap();
    let other = "01890a5d-ac96-774b-8bcc-000000000002";
    assert_eq!(
        refused(record(other, &dataset, 1, &operator)).await,
        "23505"
    );

    // Items and history rows belong to a record; an item's version names one edit.
    let item = |record: &str| {
        format!(
            "INSERT INTO work_record_items (tenant_id, record_id, item_id, origin) \
             VALUES ('{TENANT}', '{record}', 'a', 'manual')"
        )
    };
    let edit = |record: &str, version: &str| {
        format!(
            "INSERT INTO work_record_history (tenant_id, record_id, item_id, version, \
                 editor_id) VALUES ('{TENANT}', '{record}', 'a', {version}, '{OPERATOR}')"
        )
    };
    assert_eq!(refused(item(other)).await, "23503");
    assert_eq!(refused(edit(other, "1")).await, "23503");
    assert_eq!(refused(edit(RECORD, "NULL")).await, "23502");
    run(item(RECORD)).await.unwrap();
    run(edit(RECORD, "1")).await.unwrap();
    run(edit(RECORD, "2")).await.unwrap();
    assert_eq!(refused(edit(RECORD, "2")).await, "23505");

    // A version a record names is not removed.
    assert_eq!(
        refused("DELETE FROM record_templates".to_owned()).await,
        "23503"
    );
    pool.close().await;
}

// ADR-590: a job marked before migration 32 that still has an object, a log request or a dataset
// loses its mark, so that the pass takes it again; a marked job with none keeps it.
#[tokio::test]
async fn a_marked_job_that_still_holds_something_is_unmarked() {
    let pg = TestPostgres::start();
    let pool = pg.pool();
    db::migrate_with(&pool, &migrator_up_to(31), Duration::from_secs(30))
        .await
        .expect("migrations 1 to 31 apply");
    pg.execute("INSERT INTO tenants (id, name) VALUES (gen_random_uuid(), 'jobs')")
        .await;
    pg.execute(
        "INSERT INTO operators (id, tenant_id, subject, display_name) \
         SELECT gen_random_uuid(), id, 'op', 'op' FROM tenants",
    )
    .await;
    pg.execute(
        "INSERT INTO agents (id, tenant_id, display_name, mode, public_key) \
         SELECT gen_random_uuid(), id, 'agent', 'user', '\\x01' FROM tenants",
    )
    .await;
    for vin in ["object", "request", "dataset", "nothing"] {
        sqlx::query(sqlx::AssertSqlSafe(job_insert(
            "acquire",
            ", vin, state, finished_at, details_removed_at",
            &format!(", '{vin}', 'completed', now(), now()"),
        )))
        .execute(&pool)
        .await
        .unwrap();
    }
    pg.execute(
        "INSERT INTO job_objects (tenant_id, id, job_id, generation, kind, agent_id, \
             storage_key, upload_id, part_bytes, size_bytes, digest, state, finished_at) \
         SELECT tenant_id, gen_random_uuid(), id, 1, 'result', agent_id, \
             gen_random_uuid()::text, 'u', 1, 1, repeat('ab', 32), 'finished', now() \
         FROM jobs WHERE vin = 'object'",
    )
    .await;
    pg.execute(
        "INSERT INTO comm_log_requests (tenant_id, job_id, generation, agent_id, requested_by, \
             state) \
         SELECT tenant_id, id, 1, agent_id, operator_id, 'requested' FROM jobs \
         WHERE vin = 'request'",
    )
    .await;
    pg.execute(
        "INSERT INTO datasets (tenant_id, id, job_id, kind, captured_at) \
         SELECT tenant_id, gen_random_uuid(), id, 'procedure', now() FROM jobs \
         WHERE vin = 'dataset'",
    )
    .await;

    db::migrate_with(&pool, &db::MIGRATOR, Duration::from_secs(30))
        .await
        .expect("migration 32 applies over marked jobs");

    assert_eq!(
        pg.scalar(
            "SELECT string_agg(vin, ',' ORDER BY vin) FROM jobs WHERE details_removed_at IS NULL"
        )
        .await,
        "dataset,object,request"
    );
    db::close(&pool).await;
}
