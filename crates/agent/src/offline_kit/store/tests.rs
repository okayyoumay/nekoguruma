use std::fs;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use shared_crypto::{Signer, SigningKey};
use shared_proto::{AgentId, MAX_OFFLINE_KIT_LEN, OfflineKit};

use super::super::open;
use super::super::tests::{kit, sealed};
use super::*;
use crate::outbox::Step;

const AGENT: &str = "0194f0a2-7c3e-7d11-8a52-3f6f9b1c2d4e";
const OTHER_AGENT: &str = "0194f0a2-7c3e-7d11-8a52-3f6f9b1c2d4f";
const KIT: &str = "0193c8a0-7b1e-7c2d-9a4f-3e5d6c7b8a90";
const LATER_KIT: &str = "0193c8a0-7b1e-7c2d-9a4f-3e5d6c7b8a91";

struct TestClock(AtomicU64);

impl TestClock {
    fn set(&self, now: u64) {
        self.0.store(now, Ordering::SeqCst);
    }
}

impl Clock for TestClock {
    fn now_unix(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    key: SigningKey,
    clock: Arc<TestClock>,
}

impl Fixture {
    fn new() -> Fixture {
        Fixture {
            dir: tempfile::tempdir().unwrap(),
            key: SigningKey::generate().unwrap(),
            clock: Arc::new(TestClock(AtomicU64::new(1_500))),
        }
    }

    fn marks(&self) -> IssueMark {
        IssueMark::open_in(self.dir.path(), AGENT).unwrap()
    }

    fn store_with(&self, marks: IssueMark, probe: Probe) -> KitStore {
        KitStore::open_with(
            self.dir.path(),
            AGENT,
            self.key.public_key(),
            marks,
            Arc::<TestClock>::clone(&self.clock),
            probe,
        )
        .unwrap()
    }

    fn store(&self) -> KitStore {
        self.store_with(self.marks(), Box::new(|_| Ok(())))
    }

    /// `kit` as the gate opens it under this agent's key.
    fn opened(&self, kit: &OfflineKit) -> VerifiedKit {
        open(&sealed(&self.key, kit), &self.key.public_key(), AGENT).unwrap()
    }

    fn path(&self) -> PathBuf {
        self.dir.path().join(format!("{AGENT}{FILE_SUFFIX}"))
    }

    fn bytes(&self) -> Vec<u8> {
        fs::read(self.path()).unwrap()
    }

    fn file(&self) -> serde_json::Value {
        serde_json::from_slice(&self.bytes()).unwrap()
    }
}

/// A kit of this agent, issued at 1000, expiring at 2000, with 5 runs.
fn first() -> OfflineKit {
    let mut kit = kit(vec![[1; 32]]);
    kit.agent_id = AgentId(AGENT.to_owned());
    kit
}

fn issued_at(time: u64, kit_id: &str) -> OfflineKit {
    let mut kit = first();
    kit.kit_id = kit_id.to_owned();
    kit.issued_at = time;
    kit
}

fn runs(store: &KitStore) -> u32 {
    store.held().unwrap().unwrap().runs_used()
}

/// Fails at `at` while `armed` is set.
fn failing_at(at: Step, armed: &Arc<AtomicBool>) -> Probe {
    let armed = Arc::clone(armed);
    Box::new(move |step| {
        if step == at && armed.load(Ordering::SeqCst) {
            Err(io::Error::other("injected"))
        } else {
            Ok(())
        }
    })
}

#[test]
fn an_empty_store_holds_nothing_and_keeps_a_first_kit() {
    let fx = Fixture::new();
    let store = fx.store();
    assert!(store.held().unwrap().is_none());
    assert!(matches!(store.begin_run(), Err(RunError::NoKit)));
    assert!(!fx.path().exists());
    let kit = fx.opened(&first());
    assert_eq!(store.keep(&kit).unwrap(), Kept::Kept);
    let held = store.held().unwrap().unwrap();
    assert_eq!(held.kit().envelope(), kit.envelope());
    assert_eq!(held.runs_used(), 0);
    assert_eq!(fx.file()["agent_id"], AGENT);
    assert_eq!(fx.file()["version"], 1);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(fx.path()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

#[test]
fn a_redelivery_keeps_the_count() {
    let fx = Fixture::new();
    let store = fx.store();
    let kit = fx.opened(&first());
    store.keep(&kit).unwrap();
    store.begin_run().unwrap();
    store.begin_run().unwrap();
    assert_eq!(store.keep(&kit).unwrap(), Kept::Kept);
    assert_eq!(runs(&store), 2);
}

#[test]
fn a_later_kit_replaces_the_held_one_and_starts_at_no_runs() {
    let fx = Fixture::new();
    let store = fx.store();
    store.keep(&fx.opened(&first())).unwrap();
    store.begin_run().unwrap();
    let later = fx.opened(&issued_at(1_001, LATER_KIT));
    assert_eq!(store.keep(&later).unwrap(), Kept::Replaced);
    let held = store.held().unwrap().unwrap();
    assert_eq!(held.kit().kit().kit_id, LATER_KIT);
    assert_eq!(held.runs_used(), 0);
}

#[test]
fn an_earlier_or_equally_old_other_kit_is_refused_and_the_held_one_stays() {
    let fx = Fixture::new();
    let store = fx.store();
    store.keep(&fx.opened(&first())).unwrap();
    store.begin_run().unwrap();
    let held = fx.bytes();
    let mut same_id = first();
    same_id.run_limit = 6;
    for other in [
        issued_at(999, LATER_KIT),
        issued_at(1_000, LATER_KIT),
        same_id,
    ] {
        assert!(
            matches!(store.keep(&fx.opened(&other)), Err(KeepError::Stale)),
            "{other:?}"
        );
        assert_eq!(fx.bytes(), held);
    }
}

#[test]
fn a_kit_that_does_not_open_for_the_store_is_not_written() {
    let fx = Fixture::new();
    let store = fx.store();
    let other_key = SigningKey::generate().unwrap();
    let foreign = open(
        &sealed(&other_key, &first()),
        &other_key.public_key(),
        AGENT,
    )
    .unwrap();
    assert!(matches!(
        store.keep(&foreign),
        Err(KeepError::Unopenable {
            code: "unknownKey",
            ..
        })
    ));
    assert!(!fx.path().exists());
}

#[test]
fn a_run_at_or_after_the_expiry_is_refused() {
    let fx = Fixture::new();
    let store = fx.store();
    store.keep(&fx.opened(&first())).unwrap();
    fx.clock.set(1_999);
    store.begin_run().unwrap();
    for now in [2_000, 2_001] {
        fx.clock.set(now);
        assert!(matches!(
            store.begin_run(),
            Err(RunError::Expired { by_mark: false })
        ));
    }
    assert_eq!(runs(&store), 1);
}

#[test]
fn a_clock_set_back_after_a_later_issue_time_was_seen_leaves_the_kit_expired() {
    let fx = Fixture::new();
    let marks = fx.marks();
    let store = fx.store_with(marks.clone(), Box::new(|_| Ok(())));
    store.keep(&fx.opened(&first())).unwrap();
    store.begin_run().unwrap();
    // A job instruction issued at the kit's expiry, then the clock set back.
    marks.raise(2_000);
    marks.sync().unwrap();
    fx.clock.set(10);
    assert!(matches!(
        store.begin_run(),
        Err(RunError::Expired { by_mark: true })
    ));
    drop((store, marks));
    let restarted = fx.store();
    assert!(matches!(
        restarted.begin_run(),
        Err(RunError::Expired { by_mark: true })
    ));
    assert_eq!(runs(&restarted), 1);
}

#[test]
fn keeping_a_kit_makes_its_issue_time_the_durable_mark() {
    let fx = Fixture::new();
    let store = fx.store();
    store.keep(&fx.opened(&first())).unwrap();
    drop(store);
    assert_eq!(fx.marks().highest(), 1_000);
}

#[test]
fn a_mark_that_cannot_be_written_keeps_nothing() {
    let fx = Fixture::new();
    let armed = Arc::new(AtomicBool::new(true));
    let marks =
        IssueMark::open_with(fx.dir.path(), AGENT, failing_at(Step::BeforeRename, &armed)).unwrap();
    let store = fx.store_with(marks, Box::new(|_| Ok(())));
    assert!(matches!(
        store.keep(&fx.opened(&first())),
        Err(KeepError::Store(StoreError::Mark(_)))
    ));
    assert!(!fx.path().exists());
}

#[test]
fn the_run_after_the_last_is_refused_for_a_small_limit_and_at_the_cap() {
    for limit in [1, 5, shared_proto::MAX_KIT_RUNS] {
        let fx = Fixture::new();
        let store = fx.store();
        let mut kit = first();
        kit.run_limit = limit;
        store.keep(&fx.opened(&kit)).unwrap();
        for run in 1..=limit {
            let permit = store.begin_run().unwrap();
            assert_eq!(permit.run(), run);
            assert_eq!(permit.kit().kit().kit_id, KIT);
            // The count is in the file by the time the permit is returned.
            assert_eq!(fx.file()["runs_used"], run);
        }
        assert!(matches!(store.begin_run(), Err(RunError::RunsUsedUp)));
        assert_eq!(runs(&store), limit);
    }
}

#[test]
fn a_restart_does_not_reset_the_count() {
    let fx = Fixture::new();
    let store = fx.store();
    let kit = fx.opened(&first());
    store.keep(&kit).unwrap();
    store.begin_run().unwrap();
    drop(store);
    let restarted = fx.store();
    assert_eq!(runs(&restarted), 1);
    assert_eq!(restarted.begin_run().unwrap().run(), 2);
}

#[test]
fn a_run_whose_count_is_not_written_is_not_permitted() {
    for (at, counted) in [
        (Step::BeforeWrite, 0),
        (Step::AfterWrite, 0),
        (Step::AfterSync, 0),
        (Step::BeforeRename, 0),
        // The file is in place, so the run stays counted.
        (Step::AfterRename, 1),
    ] {
        let fx = Fixture::new();
        let armed = Arc::new(AtomicBool::new(false));
        let store = fx.store_with(fx.marks(), failing_at(at, &armed));
        store.keep(&fx.opened(&first())).unwrap();
        armed.store(true, Ordering::SeqCst);
        assert!(
            matches!(store.begin_run(), Err(RunError::Store(StoreError::Io(_)))),
            "{at:?}"
        );
        assert_eq!(runs(&store), counted, "{at:?}");
        assert!(!fx.path().with_extension("json.tmp").exists(), "{at:?}");
    }
}

#[test]
fn a_store_that_does_not_read_back_is_an_error_and_is_left_as_it_is() {
    let fx = Fixture::new();
    let store = fx.store();
    let kit = fx.opened(&first());
    store.keep(&kit).unwrap();
    let good = fx.file();
    let with = |field: &str, value: serde_json::Value| {
        let mut file = good.clone();
        file[field] = value;
        file.to_string().into_bytes()
    };
    let other_key = SigningKey::generate().unwrap();
    let cases = [
        ("bad JSON", b"{\"version\": 1,".to_vec()),
        ("unknown field", with("extra", 1.into())),
        ("version", with("version", 2.into())),
        ("agent ID", with("agent_id", OTHER_AGENT.into())),
        ("base64", with("envelope", "*".into())),
        (
            "another key's envelope",
            with(
                "envelope",
                STANDARD.encode(sealed(&other_key, &first())).into(),
            ),
        ),
        (
            "over the size limit",
            vec![b' '; usize::try_from(MAX_FILE).unwrap() + 1],
        ),
    ];
    let unreadable = |error: &StoreError| {
        matches!(
            error,
            StoreError::Corrupt(..) | StoreError::Unopenable { .. }
        )
    };
    let later = fx.opened(&issued_at(1_001, LATER_KIT));
    for (name, bytes) in cases {
        fs::write(fx.path(), &bytes).unwrap();
        assert!(unreadable(&store.held().unwrap_err()), "{name}");
        assert!(
            matches!(store.begin_run(), Err(RunError::Store(e)) if unreadable(&e)),
            "{name}"
        );
        for offered in [&kit, &later] {
            assert!(
                matches!(store.keep(offered), Err(KeepError::Store(e)) if unreadable(&e)),
                "{name}"
            );
        }
        assert_eq!(fx.bytes(), bytes, "{name}");
    }
}

#[test]
fn a_parse_error_keeps_its_cause() {
    let fx = Fixture::new();
    let store = fx.store();
    fs::write(fx.path(), b"[").unwrap();
    let error = store.held().unwrap_err();
    assert!(std::error::Error::source(&error).is_some(), "{error:?}");
}

#[test]
fn a_second_store_and_an_agent_id_that_names_no_file_are_refused() {
    let fx = Fixture::new();
    let marks = fx.marks();
    let store = fx.store_with(marks.clone(), Box::new(|_| Ok(())));
    let open_as = |agent: &str| {
        KitStore::open_in(
            fx.dir.path(),
            agent,
            fx.key.public_key(),
            marks.clone(),
            Arc::<TestClock>::clone(&fx.clock),
        )
    };
    assert!(matches!(open_as(AGENT), Err(StoreError::InUse)));
    assert!(matches!(open_as("../x"), Err(StoreError::BadAgentId)));
    drop(store);
    open_as(AGENT).unwrap();
}

#[test]
fn refusals_and_store_errors_are_logged_without_the_operator_or_times() {
    let fx = Fixture::new();
    let store = fx.store();
    let mut kit = issued_at(1_700_000_000, KIT);
    kit.expires_at = 1_700_000_900;
    store.keep(&fx.opened(&kit)).unwrap();
    let log = crate::test_log::capture(tracing::Level::DEBUG);
    let entries = |code: &str| {
        log.text()
            .lines()
            .filter(|line| line.contains(code))
            .count()
    };

    store
        .keep(&fx.opened(&issued_at(1_000, LATER_KIT)))
        .unwrap_err();
    assert_eq!(entries("reason=\"stale\""), 1, "{}", log.text());
    assert!(log.text().contains(LATER_KIT), "{}", log.text());
    fx.clock.set(1_700_000_901);
    store.begin_run().unwrap_err();
    assert_eq!(entries("reason=\"expired\""), 1, "{}", log.text());
    fs::write(fx.path(), b"{\"operator-in-the-file\": 1}").unwrap();
    store.begin_run().unwrap_err();
    assert_eq!(entries("storeCorrupt"), 1, "{}", log.text());

    let text = log.text();
    for absent in [
        kit.operator_id.as_str(),
        AGENT,
        "1700000",
        "operator-in-the-file",
    ] {
        assert!(!text.contains(absent), "{absent}: {text}");
    }
}

#[test]
fn a_redelivery_whose_write_fails_is_an_error() {
    for at in [Step::BeforeWrite, Step::AfterRename] {
        let fx = Fixture::new();
        let armed = Arc::new(AtomicBool::new(false));
        let store = fx.store_with(fx.marks(), failing_at(at, &armed));
        let kit = fx.opened(&first());
        store.keep(&kit).unwrap();
        store.begin_run().unwrap();
        armed.store(true, Ordering::SeqCst);
        assert!(
            matches!(store.keep(&kit), Err(KeepError::Store(StoreError::Io(_)))),
            "{at:?}"
        );
        assert_eq!(runs(&store), 1, "{at:?}");
    }
}

#[test]
fn a_stored_count_over_the_limit_is_used_up_and_one_outside_u32_is_corrupt() {
    let fx = Fixture::new();
    let store = fx.store();
    store.keep(&fx.opened(&first())).unwrap();
    let mut file = fx.file();
    file["runs_used"] = 7.into();
    fs::write(fx.path(), file.to_string()).unwrap();
    assert!(matches!(store.begin_run(), Err(RunError::RunsUsedUp)));
    for count in [
        serde_json::Value::from(-1),
        serde_json::Value::from(u64::from(u32::MAX) + 1),
    ] {
        file["runs_used"] = count;
        fs::write(fx.path(), file.to_string()).unwrap();
        assert!(
            matches!(
                store.begin_run(),
                Err(RunError::Store(StoreError::Corrupt(..)))
            ),
            "{file}"
        );
    }
}

#[test]
fn a_stored_envelope_for_another_agent_is_an_error() {
    let fx = Fixture::new();
    let store = fx.store();
    store.keep(&fx.opened(&first())).unwrap();
    let mut other = first();
    other.agent_id = AgentId(OTHER_AGENT.to_owned());
    let mut file = fx.file();
    file["envelope"] = STANDARD.encode(sealed(&fx.key, &other)).into();
    fs::write(fx.path(), file.to_string()).unwrap();
    assert!(matches!(
        store.begin_run(),
        Err(RunError::Store(StoreError::Unopenable {
            code: "notForThisAgent",
            ..
        }))
    ));
}

#[test]
fn the_largest_kit_is_kept_and_read_back() {
    let fx = Fixture::new();
    let store = fx.store();
    let mut kit = first();
    kit.document_hashes = (0_u32..2040)
        .map(|n| {
            let mut digest = [0; 32];
            digest[..4].copy_from_slice(&n.to_be_bytes());
            digest
        })
        .collect();
    // The operator ID takes up what the hashes leave of the payload's bound.
    kit.operator_id = "o".repeat(128);
    let short = MAX_OFFLINE_KIT_LEN - kit.encode().unwrap().len();
    kit.operator_id = "o".repeat(128 + short);
    assert_eq!(kit.encode().unwrap().len(), MAX_OFFLINE_KIT_LEN);
    let kit = fx.opened(&kit);
    assert_eq!(store.keep(&kit).unwrap(), Kept::Kept);
    let permit = store.begin_run().unwrap();
    assert_eq!(permit.kit().envelope(), kit.envelope());
    assert_eq!(runs(&store), 1);
}

#[test]
fn a_mark_of_another_agent_is_refused() {
    let fx = Fixture::new();
    let marks = IssueMark::open_in(fx.dir.path(), OTHER_AGENT).unwrap();
    let opened = KitStore::open_in(
        fx.dir.path(),
        AGENT,
        fx.key.public_key(),
        marks,
        Arc::<TestClock>::clone(&fx.clock),
    );
    assert!(matches!(opened, Err(StoreError::ForeignMark)));
}

#[test]
fn the_log_names_the_offered_key_and_where_a_corrupt_file_breaks() {
    let fx = Fixture::new();
    let store = fx.store();
    let other_key = SigningKey::generate().unwrap();
    let foreign = open(
        &sealed(&other_key, &first()),
        &other_key.public_key(),
        AGENT,
    )
    .unwrap();
    let log = crate::test_log::capture(tracing::Level::DEBUG);
    store.keep(&foreign).unwrap_err();
    let offered = hex(&other_key.public_key().fingerprint());
    assert!(log.text().contains(&offered), "{}", log.text());
    fs::write(fx.path(), b"{\n\"secret-in-the-file\": 1}").unwrap();
    store.held().unwrap_err();
    assert!(
        log.text().contains("Data error at line 2 column"),
        "{}",
        log.text()
    );
    assert!(!log.text().contains("secret-in-the-file"), "{}", log.text());
}
