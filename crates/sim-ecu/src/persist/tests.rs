use std::num::NonZeroU32;
use std::path::PathBuf;

use super::*;
use crate::{
    ControlledDid, DidConfig, DidWrite, Fault, IoControlConfig, ManualClock, RoutineConfig,
    Session, SimResponse,
};

/// A state file path in a fresh temporary directory, removed when dropped.
struct StateDir(tempfile::TempDir);

impl StateDir {
    fn new() -> Self {
        Self(tempfile::tempdir().expect("temporary directory should be writable"))
    }

    fn file(&self) -> PathBuf {
        self.0.path().join("ecu.state")
    }
}

#[test]
fn the_state_file_keeps_configured_dids_and_the_key_mask() {
    let dir = StateDir::new();
    let mut ecu = SimEcu::new(EcuConfig {
        security_key_mask: Some(0x3C3C_3C3C),
        dids: vec![DidConfig {
            did: 0x1201,
            value: vec![0, 0, 0],
            write: Some(DidWrite {
                session: Some(Session::Extended),
                security_level: None,
            }),
        }],
        ..default_ecu_config()
    });
    ecu.request(&[0x10, 0x03]);
    assert_eq!(
        ecu.request(&[0x2E, 0x12, 0x01, 7, 8, 9]),
        SimResponse::Positive(vec![0x6E, 0x12, 0x01])
    );
    save_ecu_state(&dir.file(), &mut ecu).expect("the state should be written");
    let mut loaded = load_ecu_state(&dir.file())
        .expect("the state should load")
        .expect("the file exists");
    assert_eq!(loaded.config.security_key_mask, Some(0x3C3C_3C3C));
    assert_eq!(loaded.key_for_seed(1), 1 ^ 0x3C3C_3C3C);
    assert_eq!(
        loaded.request(&[0x22, 0x12, 0x01]),
        SimResponse::Positive(vec![0x62, 0x12, 0x01, 7, 8, 9])
    );
}

#[test]
fn the_state_file_round_trips_the_ecu() {
    let dir = StateDir::new();
    let mut ecu = SimEcu::new(default_ecu_config());
    assert!(matches!(
        ecu.request(&[0x10, 0x03]),
        SimResponse::Positive(_)
    ));
    save_ecu_state(&dir.file(), &mut ecu).expect("the state should be written");
    assert!(!dir.0.path().join("ecu.state.tmp").exists());

    let loaded = load_ecu_state(&dir.file())
        .expect("the state should load")
        .expect("the file exists");
    assert_eq!(loaded.session, Session::Extended);
    assert_eq!(loaded.config.vin, "NGRSIMECU00000001");
}

#[test]
fn the_state_file_keeps_the_count_of_a_fault_for_the_nth_request() {
    let dir = StateDir::new();
    let read = [0x22, 0xF1, 0x86];
    let mut ecu = SimEcu::new(default_ecu_config());
    ecu.inject_for_nth_request(
        &read,
        NonZeroU32::new(2).expect("2 is not zero"),
        Fault::DropResponse,
    );
    assert!(matches!(ecu.request(&read), SimResponse::Positive(_)));
    save_ecu_state(&dir.file(), &mut ecu).expect("the state should be written");
    let mut loaded = load_ecu_state(&dir.file())
        .expect("the state should load")
        .expect("the file exists");
    assert_eq!(
        loaded
            .faults_for_request()
            .iter()
            .map(|waiting| waiting.matches_left.get())
            .collect::<Vec<_>>(),
        [1]
    );
    assert_eq!(loaded.request(&read), SimResponse::NoResponse);
    assert!(matches!(loaded.request(&read), SimResponse::Positive(_)));
}

#[test]
fn a_damaged_or_foreign_state_file_is_refused() {
    let dir = StateDir::new();
    assert!(
        matches!(load_ecu_state(&dir.file()), Ok(None)),
        "no file yet"
    );
    // A directory where the file should be cannot be read, which is not the same as no file.
    std::fs::create_dir(dir.file()).expect("directory should be created");
    load_ecu_state(&dir.file()).unwrap_err();
    std::fs::remove_dir(dir.file()).expect("directory should be removed");
    std::fs::write(dir.file(), b"not a state file").expect("file should be writable");
    load_ecu_state(&dir.file()).unwrap_err();

    let mut ecu = SimEcu::new(default_ecu_config());
    let other_version = StateFile {
        version: STATE_FILE_VERSION + 1,
        saved_at_ms: unix_ms(SystemTime::now()),
        ecu: ecu.snapshot(),
    };
    std::fs::write(
        dir.file(),
        postcard::to_allocvec(&other_version).expect("state should encode"),
    )
    .expect("file should be writable");
    load_ecu_state(&dir.file()).unwrap_err();

    // A file of the previous version is refused on its version, whatever follows it, before the
    // rest is decoded in this version's layout.
    let mut previous =
        postcard::to_allocvec(&(STATE_FILE_VERSION - 1)).expect("version should encode");
    previous.extend(postcard::to_allocvec(&other_version.ecu).expect("state should encode"));
    std::fs::write(dir.file(), previous).expect("file should be writable");
    load_ecu_state(&dir.file()).unwrap_err();
}

#[test]
fn time_since_the_write_counts_against_the_session() {
    let dir = StateDir::new();
    let mut ecu = SimEcu::new(EcuConfig {
        s3_server_ms: Some(1_000),
        ..default_ecu_config()
    });
    assert!(matches!(
        ecu.request(&[0x10, 0x03]),
        SimResponse::Positive(_)
    ));
    let mut state = StateFile {
        version: STATE_FILE_VERSION,
        saved_at_ms: unix_ms(SystemTime::now()),
        ecu: ecu.snapshot(),
    };
    // Written two seconds ago: tS3_Server ran out in the meantime.
    state.saved_at_ms -= 2_000;
    std::fs::write(
        dir.file(),
        postcard::to_allocvec(&state).expect("state should encode"),
    )
    .expect("file should be writable");
    let loaded = load_ecu_state(&dir.file())
        .expect("the state should load")
        .expect("the file exists");
    assert_eq!(loaded.session, Session::Default);
}

#[test]
fn a_configuration_file_is_read_and_checked() {
    let dir = StateDir::new();
    let file = dir.0.path().join("ecu.json");
    std::fs::write(
        &file,
        r#"{"vin": "NGRSIMECU00000001", "part_number": "P", "sw_version": "S", "response_delay_ms": 7,
            "drop_at_block": 3, "require_security_access": false,
            "require_gateway_auth": false, "fail_checksum": false}"#,
    )
    .expect("file should be writable");
    let config = read_ecu_config(&file).expect("the configuration should read");
    assert_eq!(
        (config.response_delay_ms, config.drop_at_block),
        (7, Some(3))
    );

    // The error names the file and says why it failed.
    let missing = read_ecu_config(&dir.0.path().join("none.json")).unwrap_err();
    assert!(missing.contains("none.json") && missing.contains("unreadable"));
    std::fs::write(&file, "{").expect("file should be writable");
    assert!(
        read_ecu_config(&file)
            .unwrap_err()
            .contains("does not parse")
    );
    std::fs::write(
        &file,
        serde_json::to_string(&EcuConfig {
            vin: "too short".into(),
            ..default_ecu_config()
        })
        .expect("configuration should encode"),
    )
    .expect("file should be writable");
    assert!(read_ecu_config(&file).unwrap_err().contains("invalid"));
}

#[test]
fn the_state_file_keeps_configured_routines_and_a_started_one() {
    let dir = StateDir::new();
    let config = EcuConfig {
        routines: vec![RoutineConfig {
            rid: 0x0210,
            session: Session::Extended,
            security_level: None,
            start_option_length: 1,
            results: vec![0x02],
            requires_engine_stopped: true,
            run_time_ms: Some(300_000),
        }],
        ..default_ecu_config()
    };
    let mut ecu = SimEcu::new(config);
    ecu.request(&[0x10, 0x03]);
    assert_eq!(
        ecu.request(&[0x31, 0x01, 0x02, 0x10, 0x05]),
        SimResponse::Positive(vec![0x71, 0x01, 0x02, 0x10])
    );
    save_ecu_state(&dir.file(), &mut ecu).expect("the state should be written");
    let mut loaded = load_ecu_state(&dir.file())
        .expect("the state should load")
        .expect("the file exists");
    assert_eq!(loaded.config.routines, ecu.config.routines);
    assert_eq!(loaded.active_routines(), [0x0210]);
    // The time left of the run is kept: 300 s were left at the write.
    let left = loaded.snapshot().routines[0]
        .1
        .expect("the routine has a run time");
    assert!(
        left <= Duration::from_secs(300) && left > Duration::from_secs(240),
        "{left:?}"
    );
    assert_eq!(
        loaded.request(&[0x31, 0x02, 0x02, 0x10]),
        SimResponse::Positive(vec![0x71, 0x02, 0x02, 0x10])
    );
}

#[test]
fn the_state_file_keeps_io_control_and_the_time_left_of_its_limit() {
    let dir = StateDir::new();
    let clock = ManualClock::default();
    let config = EcuConfig {
        s3_server_ms: Some(600_000),
        io_controls: vec![IoControlConfig {
            did: 0x2000,
            value: vec![0x10, 0x20],
            default_state: Some(vec![0xAA, 0xBB]),
            parameters: Vec::new(),
            security_level: None,
            time_limit_ms: Some(300_000),
        }],
        ..default_ecu_config()
    };
    let mut ecu = SimEcu::with_clock(config, clock.clone());
    ecu.request(&[0x10, 0x03]);
    assert_eq!(
        ecu.request(&[0x2F, 0x20, 0x00, 0x01]),
        SimResponse::Positive(vec![0x6F, 0x20, 0x00, 0x01, 0xAA, 0xBB])
    );
    clock.advance(Duration::from_secs(100));
    save_ecu_state(&dir.file(), &mut ecu).expect("the state should be written");
    let mut loaded = load_ecu_state(&dir.file())
        .expect("the state should load")
        .expect("the file exists");
    assert_eq!(loaded.config.io_controls, ecu.config.io_controls);
    assert_eq!(
        loaded.controlled_dids(),
        [ControlledDid {
            did: 0x2000,
            controlled: vec![0xFF, 0xFF],
            state: vec![0xAA, 0xBB],
        }]
    );
    assert_eq!(
        loaded.request(&[0x22, 0x20, 0x00]),
        SimResponse::Positive(vec![0x62, 0x20, 0x00, 0xAA, 0xBB])
    );
    // 200 s were left at the write; the wall-clock time since then counts against them.
    let left = loaded.snapshot().io_controls[0]
        .1
        .expect("the item has a time limit");
    assert!(
        left <= Duration::from_secs(200) && left > Duration::from_secs(140),
        "{left:?}"
    );
}
