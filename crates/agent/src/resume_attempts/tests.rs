//! The resume-attempts file's cases (ADR-513 item 14).

use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};

use super::*;
use crate::outbox::Step;

const ID: &str = "0194f0a2-7c3e-7d11-8a52-3f6f9b1c2d4e";

fn job(n: u32) -> String {
    format!("0194f0a2-7c3e-7d11-8a52-{n:012x}")
}

fn file_of(dir: &Path) -> std::path::PathBuf {
    dir.join(format!("{ID}{FILE_SUFFIX}"))
}

#[test]
fn an_attempt_counts_only_the_trailing_records_that_share_the_baseline() {
    let dir = tempfile::tempdir().unwrap();
    let attempts = ResumeAttempts::open_in(dir.path(), ID).unwrap();
    assert_eq!(attempts.count(&job(1), 1, None), 0);
    for _ in 0..3 {
        attempts.record(&job(1), 1, None).unwrap();
    }
    assert_eq!(attempts.count(&job(1), 1, None), 3);
    // Progress is another baseline: it starts a new streak, and the old baseline no longer counts.
    assert_eq!(attempts.count(&job(1), 1, Some(0)), 0);
    attempts.record(&job(1), 1, Some(0)).unwrap();
    assert_eq!(attempts.count(&job(1), 1, Some(0)), 1);
    assert_eq!(attempts.count(&job(1), 1, None), 0);
    attempts.record(&job(1), 1, Some(1)).unwrap();
    attempts.record(&job(1), 1, Some(1)).unwrap();
    assert_eq!(attempts.count(&job(1), 1, Some(1)), 2);
}

#[test]
fn jobs_and_generations_are_counted_apart() {
    let dir = tempfile::tempdir().unwrap();
    let attempts = ResumeAttempts::open_in(dir.path(), ID).unwrap();
    attempts.record(&job(1), 1, None).unwrap();
    attempts.record(&job(2), 1, None).unwrap();
    attempts.record(&job(1), 2, None).unwrap();
    attempts.record(&job(1), 1, None).unwrap();
    assert_eq!(attempts.count(&job(1), 1, None), 2);
    assert_eq!(attempts.count(&job(2), 1, None), 1);
    assert_eq!(attempts.count(&job(1), 2, None), 1);
}

#[test]
fn the_count_survives_a_reopen_and_the_open_creates_no_file() {
    let dir = tempfile::tempdir().unwrap();
    drop(ResumeAttempts::open_in(dir.path(), ID).unwrap());
    assert!(!file_of(dir.path()).exists());
    {
        let attempts = ResumeAttempts::open_in(dir.path(), ID).unwrap();
        attempts.record(&job(1), 1, Some(4)).unwrap();
        attempts.record(&job(1), 1, Some(4)).unwrap();
    }
    let attempts = ResumeAttempts::open_in(dir.path(), ID).unwrap();
    assert_eq!(attempts.count(&job(1), 1, Some(4)), 2);
    assert_eq!(attempts.count(&job(1), 1, Some(5)), 0);
}

#[test]
fn a_torn_last_record_is_cut_off_and_a_damaged_file_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    {
        let attempts = ResumeAttempts::open_in(dir.path(), ID).unwrap();
        attempts.record(&job(1), 1, None).unwrap();
        attempts.record(&job(1), 1, None).unwrap();
    }
    let whole = fs::read(file_of(dir.path())).unwrap();
    fs::write(file_of(dir.path()), &whole[..whole.len() - 3]).unwrap();
    let attempts = ResumeAttempts::open_in(dir.path(), ID).unwrap();
    assert_eq!(attempts.count(&job(1), 1, None), 1);
    drop(attempts);
    fs::write(file_of(dir.path()), b"not the file of this store").unwrap();
    assert!(matches!(
        ResumeAttempts::open_in(dir.path(), ID),
        Err(AttemptError::Corrupt(..))
    ));
}

#[test]
fn a_second_open_of_the_same_directory_is_refused_and_a_bad_agent_id_names_no_file() {
    let dir = tempfile::tempdir().unwrap();
    let _held = ResumeAttempts::open_in(dir.path(), ID).unwrap();
    assert!(matches!(
        ResumeAttempts::open_in(dir.path(), ID),
        Err(AttemptError::InUse)
    ));
    assert!(matches!(
        ResumeAttempts::open_in(dir.path(), "../x"),
        Err(AttemptError::BadAgentId)
    ));
}

#[test]
fn a_failed_write_counts_nothing_and_poisons_until_the_file_is_opened_again() {
    let dir = tempfile::tempdir().unwrap();
    let failing = Arc::new(AtomicBool::new(false));
    let probe: Probe = {
        let failing = Arc::clone(&failing);
        Box::new(move |step| {
            if step == Step::BeforeWrite && failing.load(Ordering::SeqCst) {
                return Err(io::Error::other("scripted"));
            }
            Ok(())
        })
    };
    let attempts = ResumeAttempts::open_with(dir.path(), ID, probe).unwrap();
    attempts.record(&job(1), 1, None).unwrap();
    failing.store(true, Ordering::SeqCst);
    assert!(attempts.record(&job(1), 1, None).is_err());
    assert_eq!(attempts.count(&job(1), 1, None), 1);
    failing.store(false, Ordering::SeqCst);
    assert!(matches!(
        attempts.record(&job(1), 1, None),
        Err(AttemptError::Poisoned)
    ));
    assert!(attempts.reopen_if_poisoned().unwrap());
    attempts.record(&job(1), 1, None).unwrap();
    assert_eq!(attempts.count(&job(1), 1, None), 2);
    assert!(!attempts.reopen_if_poisoned().unwrap());
}

#[test]
fn a_job_id_that_is_not_a_uuid_is_refused_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let attempts = ResumeAttempts::open_in(dir.path(), ID).unwrap();
    assert!(matches!(
        attempts.record("job", 1, None),
        Err(AttemptError::Refused)
    ));
    assert!(!file_of(dir.path()).exists());
}

#[test]
fn a_withdrawn_attempt_is_not_counted_and_the_others_stay() {
    let dir = tempfile::tempdir().unwrap();
    {
        let attempts = ResumeAttempts::open_in(dir.path(), ID).unwrap();
        attempts.record(&job(1), 1, None).unwrap();
        attempts.record(&job(1), 1, None).unwrap();
        attempts.withdraw(&job(1), 1, None).unwrap();
        assert_eq!(attempts.count(&job(1), 1, None), 1);
        // Another baseline's withdrawal takes nothing from this streak.
        attempts.withdraw(&job(1), 1, Some(3)).unwrap();
        assert_eq!(attempts.count(&job(1), 1, None), 1);
    }
    let attempts = ResumeAttempts::open_in(dir.path(), ID).unwrap();
    assert_eq!(attempts.count(&job(1), 1, None), 1);
}
