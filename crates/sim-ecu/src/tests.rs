//! Each service has a positive case and at least one NRC case, checked against its clause in
//! ISO 14229-1 (2026 edition).

use super::*;

fn config() -> EcuConfig {
    EcuConfig {
        vin: "WVWZZZ1KZAW000001".into(),
        part_number: "1K0907115".into(),
        sw_version: "0042".into(),
        require_security_access: true,
        dtcs: vec![
            DtcRecord {
                dtc: 0x01_23_45,
                status: 0x09,
            },
            DtcRecord {
                dtc: 0xC1_00_00,
                status: 0x50,
            },
        ],
        ..Default::default()
    }
}

fn ecu() -> SimEcu {
    SimEcu::new(config())
}

fn pos(bytes: &[u8]) -> SimResponse {
    SimResponse::Positive(bytes.to_vec())
}

fn neg(sid: u8, nrc: Nrc) -> SimResponse {
    SimResponse::Negative { sid, nrc }
}

fn enter(ecu: &mut SimEcu, session: Session) {
    let r = ecu.request(&[0x10, session.code()]);
    assert!(matches!(r, SimResponse::Positive(_)), "{r:?}");
}

fn unlock(ecu: &mut SimEcu) {
    let SimResponse::Positive(seed) = ecu.request(&[0x27, 0x01]) else {
        panic!("requestSeed failed");
    };
    let seed = u32::from_be_bytes([seed[2], seed[3], seed[4], seed[5]]);
    let key = ecu.key_for_seed(seed).to_be_bytes();
    assert_eq!(
        ecu.request(&[0x27, 0x02, key[0], key[1], key[2], key[3]]),
        pos(&[0x67, 0x02])
    );
}

/// Programming session, unlocked, flash erased.
fn ready_to_download() -> SimEcu {
    let mut ecu = ecu();
    enter(&mut ecu, Session::Programming);
    unlock(&mut ecu);
    assert_eq!(
        ecu.request(&[0x31, 0x01, 0xFF, 0x00]),
        pos(&[0x71, 0x01, 0xFF, 0x00])
    );
    ecu
}

/// RequestDownload of `size` bytes at `address` (4-byte address, 4-byte size).
fn request_download(address: u32, size: u32) -> Vec<u8> {
    let mut msg = vec![0x34, 0x00, 0x44];
    msg.extend_from_slice(&address.to_be_bytes());
    msg.extend_from_slice(&size.to_be_bytes());
    msg
}

fn transfer(bsc: u8, data: &[u8]) -> Vec<u8> {
    let mut msg = vec![0x36, bsc];
    msg.extend_from_slice(data);
    msg
}

// ---------------------------------------------------------------- 7.7 general behaviour

#[test]
fn unsupported_service_is_rejected_with_sns() {
    assert_eq!(
        ecu().request(&[0x85, 0x01]),
        neg(0x85, Nrc::ServiceNotSupported)
    );
}

#[test]
fn service_outside_its_session_is_rejected_with_snsias() {
    assert_eq!(
        ecu().request(&[0x27, 0x01]),
        neg(0x27, Nrc::ServiceNotSupportedInActiveSession)
    );
    let mut ecu = ecu();
    enter(&mut ecu, Session::Extended);
    assert_eq!(
        ecu.request(&request_download(0, 16)),
        neg(0x34, Nrc::ServiceNotSupportedInActiveSession)
    );
}

#[test]
fn functional_addressing_suppresses_sns_sfns_and_roor() {
    let mut ecu = ecu();
    let f = Addressing::Functional;
    assert_eq!(ecu.request_with(f, &[0x85, 0x01]), SimResponse::NoResponse);
    assert_eq!(ecu.request_with(f, &[0x3E, 0x05]), SimResponse::NoResponse);
    assert_eq!(
        ecu.request_with(f, &[0x22, 0x12, 0x34]),
        SimResponse::NoResponse
    );
    // Other NRCs are still sent.
    assert_eq!(
        ecu.request_with(f, &[0x3E]),
        neg(0x3E, Nrc::IncorrectMessageLengthOrInvalidFormat)
    );
    assert_eq!(ecu.request_with(f, &[0x3E, 0x00]), pos(&[0x7E, 0x00]));
}

#[test]
fn suppress_bit_hides_only_positive_responses() {
    let mut ecu = ecu();
    assert_eq!(ecu.request(&[0x3E, 0x80]), SimResponse::NoResponse);
    assert_eq!(
        ecu.request(&[0x3E, 0x81]),
        neg(0x3E, Nrc::SubFunctionNotSupported)
    );
}

#[test]
fn gateway_authentication_is_checked_before_the_session() {
    let mut ecu = SimEcu::new(EcuConfig {
        require_gateway_auth: true,
        ..config()
    });
    assert_eq!(
        ecu.request(&request_download(0, 16)),
        neg(0x34, Nrc::AuthenticationRequired)
    );
    ecu.gateway_authenticated = true;
    assert_eq!(
        ecu.request(&request_download(0, 16)),
        neg(0x34, Nrc::ServiceNotSupportedInActiveSession)
    );
}

#[test]
fn negative_response_wire_format() {
    assert_eq!(
        neg(0x22, Nrc::RequestOutOfRange).to_bytes(),
        Some(vec![0x7F, 0x22, 0x31])
    );
    assert_eq!(SimResponse::NoResponse.to_bytes(), None);
}

// ---------------------------------------------------------------- 0x10 (9.2)

#[test]
fn session_control_switches_session_and_reports_timing() {
    let mut ecu = ecu();
    assert_eq!(
        ecu.request(&[0x10, 0x03]),
        pos(&[0x50, 0x03, 0x00, 0x32, 0x01, 0xF4])
    );
    assert_eq!(ecu.session, Session::Extended);
}

#[test]
fn session_control_reports_the_configured_timing() {
    let report = |p2, p2_star| {
        let mut ecu = SimEcu::new(EcuConfig {
            p2_server_max_ms: p2,
            p2_star_server_max_ms: p2_star,
            ..config()
        });
        ecu.request(&[0x10, 0x01])
    };
    // The defaults are the values clause 9.2 recommends: 50 ms and 5000 ms (500 x 10 ms).
    assert_eq!(
        report(None, None),
        pos(&[0x50, 0x01, 0x00, 0x32, 0x01, 0xF4])
    );
    // P2 in 1 ms units; P2* in 10 ms units, rounded down.
    assert_eq!(
        report(Some(0x1234), Some(2_009)),
        pos(&[0x50, 0x01, 0x12, 0x34, 0x00, 0xC8])
    );
    // A P2* past what 16 bits of 10 ms hold is reported as the largest value.
    assert_eq!(
        report(Some(0), Some(700_000)),
        pos(&[0x50, 0x01, 0x00, 0x00, 0xFF, 0xFF])
    );
}

#[test]
fn session_control_rejects_unknown_session_and_bad_length() {
    let mut ecu = ecu();
    assert_eq!(
        ecu.request(&[0x10, 0x04]),
        neg(0x10, Nrc::SubFunctionNotSupported)
    );
    assert_eq!(
        ecu.request(&[0x10, 0x03, 0x00]),
        neg(0x10, Nrc::IncorrectMessageLengthOrInvalidFormat)
    );
    assert_eq!(
        ecu.request(&[0x10]),
        neg(0x10, Nrc::IncorrectMessageLengthOrInvalidFormat)
    );
    assert_eq!(ecu.session, Session::Default);
}

#[test]
fn session_restart_relocks_security() {
    let mut ecu = ecu();
    enter(&mut ecu, Session::Extended);
    unlock(&mut ecu);
    enter(&mut ecu, Session::Extended);
    assert!(!ecu.security_unlocked);
}

// ---------------------------------------------------------------- 0x11 (9.3)

#[test]
fn ecu_reset_answers_then_returns_to_default_session() {
    let mut ecu = ecu();
    enter(&mut ecu, Session::Extended);
    unlock(&mut ecu);
    assert_eq!(ecu.request(&[0x11, 0x01]), pos(&[0x51, 0x01]));
    assert_eq!(ecu.session, Session::Default);
    assert!(!ecu.security_unlocked);
}

#[test]
fn ecu_reset_rejects_rapid_power_shutdown_and_bad_length() {
    let mut ecu = ecu();
    assert_eq!(
        ecu.request(&[0x11, 0x04]),
        neg(0x11, Nrc::SubFunctionNotSupported)
    );
    assert_eq!(
        ecu.request(&[0x11, 0x01, 0x00]),
        neg(0x11, Nrc::IncorrectMessageLengthOrInvalidFormat)
    );
}

// ---------------------------------------------------------------- 0x27 (9.4)

#[test]
fn security_access_unlocks_with_the_right_key() {
    let mut ecu = ecu();
    enter(&mut ecu, Session::Extended);
    unlock(&mut ecu);
    assert!(ecu.security_unlocked);
    // An unlocked level answers requestSeed with an all-zero seed.
    assert_eq!(ecu.request(&[0x27, 0x01]), pos(&[0x67, 0x01, 0, 0, 0, 0]));
}

#[test]
fn security_access_seeds_are_deterministic_and_never_zero() {
    let seeds = |mut ecu: SimEcu| -> Vec<SimResponse> {
        enter(&mut ecu, Session::Extended);
        (0..3).map(|_| ecu.request(&[0x27, 0x01])).collect()
    };
    let a = seeds(ecu());
    assert_eq!(a, seeds(ecu()));
    for r in &a {
        let SimResponse::Positive(bytes) = r else {
            panic!("{r:?}")
        };
        assert_ne!(&bytes[2..], &[0, 0, 0, 0]);
    }
}

#[test]
fn security_access_send_key_without_seed_is_a_sequence_error() {
    let mut ecu = ecu();
    enter(&mut ecu, Session::Extended);
    assert_eq!(
        ecu.request(&[0x27, 0x02, 0, 0, 0, 0]),
        neg(0x27, Nrc::RequestSequenceError)
    );
}

#[test]
fn security_access_wrong_keys_start_the_delay_timer() {
    let mut ecu = ecu();
    enter(&mut ecu, Session::Extended);
    for attempt in 1..=MAX_SECURITY_ATTEMPTS {
        assert!(matches!(
            ecu.request(&[0x27, 0x01]),
            SimResponse::Positive(_)
        ));
        let expected = if attempt < MAX_SECURITY_ATTEMPTS {
            Nrc::InvalidKey
        } else {
            Nrc::ExceededNumberOfAttempts
        };
        assert_eq!(ecu.request(&[0x27, 0x02, 0, 0, 0, 0]), neg(0x27, expected));
    }
    assert_eq!(
        ecu.request(&[0x27, 0x01]),
        neg(0x27, Nrc::RequiredTimeDelayNotExpired)
    );
    ecu.expire_security_delay();
    unlock(&mut ecu);
}

#[test]
fn security_access_rejects_other_levels_and_bad_length() {
    let mut ecu = ecu();
    enter(&mut ecu, Session::Extended);
    assert_eq!(
        ecu.request(&[0x27, 0x03]),
        neg(0x27, Nrc::SubFunctionNotSupported)
    );
    assert_eq!(
        ecu.request(&[0x27, 0x01, 0xAA]),
        neg(0x27, Nrc::IncorrectMessageLengthOrInvalidFormat)
    );
    assert!(matches!(
        ecu.request(&[0x27, 0x01]),
        SimResponse::Positive(_)
    ));
    assert_eq!(
        ecu.request(&[0x27, 0x02, 0x00]),
        neg(0x27, Nrc::IncorrectMessageLengthOrInvalidFormat)
    );
    // The malformed sendKey used up the seed (Annex I, transition 9).
    assert_eq!(
        ecu.request(&[0x27, 0x02, 0, 0, 0, 0]),
        neg(0x27, Nrc::RequestSequenceError)
    );
    // Without a seed, sendKey is out of sequence whatever its length (Annex I, transition 4).
    assert_eq!(
        ecu.request(&[0x27, 0x02, 0x00]),
        neg(0x27, Nrc::RequestSequenceError)
    );
}

#[test]
fn ecu_reset_clears_the_false_attempt_counter() {
    let mut ecu = ecu();
    for _ in 1..MAX_SECURITY_ATTEMPTS {
        enter(&mut ecu, Session::Extended);
        ecu.request(&[0x27, 0x01]);
        ecu.request(&[0x27, 0x02, 0, 0, 0, 0]);
    }
    assert_eq!(ecu.request(&[0x11, 0x01]), pos(&[0x51, 0x01]));
    enter(&mut ecu, Session::Extended);
    ecu.request(&[0x27, 0x01]);
    assert_eq!(
        ecu.request(&[0x27, 0x02, 0, 0, 0, 0]),
        neg(0x27, Nrc::InvalidKey)
    );
}

// ---------------------------------------------------------------- 0x3E (9.7)

#[test]
fn tester_present_answers_zero_sub_function() {
    assert_eq!(ecu().request(&[0x3E, 0x00]), pos(&[0x7E, 0x00]));
}

#[test]
fn tester_present_rejects_other_sub_functions_and_bad_length() {
    let mut ecu = ecu();
    assert_eq!(
        ecu.request(&[0x3E, 0x01]),
        neg(0x3E, Nrc::SubFunctionNotSupported)
    );
    assert_eq!(
        ecu.request(&[0x3E, 0x00, 0x00]),
        neg(0x3E, Nrc::IncorrectMessageLengthOrInvalidFormat)
    );
}

// ---------------------------------------------------------------- 0x22 (10.2)

#[test]
fn read_data_by_identifier_returns_each_supported_did() {
    let mut ecu = ecu();
    let mut expected = vec![0x62, 0xF1, 0x90];
    expected.extend_from_slice(b"WVWZZZ1KZAW000001");
    expected.extend_from_slice(&[0xF1, 0x86, 0x01]);
    // The unsupported 0x1234 is left out.
    assert_eq!(
        ecu.request(&[0x22, 0xF1, 0x90, 0x12, 0x34, 0xF1, 0x86]),
        pos(&expected)
    );
    // The external supply and the ignition, in the default and the programming session.
    let flags = [0x62, 0xFD, 0x06, 0x01, 0xFD, 0x07, 0x01];
    assert_eq!(ecu.request(&[0x22, 0xFD, 0x06, 0xFD, 0x07]), pos(&flags));
    enter(&mut ecu, Session::Programming);
    assert_eq!(ecu.request(&[0x22, 0xFD, 0x06, 0xFD, 0x07]), pos(&flags));
}

#[test]
fn read_data_by_identifier_nrcs() {
    let mut ecu = ecu();
    assert_eq!(
        ecu.request(&[0x22, 0x12, 0x34]),
        neg(0x22, Nrc::RequestOutOfRange)
    );
    assert_eq!(
        ecu.request(&[0x22, 0xF1]),
        neg(0x22, Nrc::IncorrectMessageLengthOrInvalidFormat)
    );
    assert_eq!(
        ecu.request(&[0x22, 0xF1, 0x90, 0xF1]),
        neg(0x22, Nrc::IncorrectMessageLengthOrInvalidFormat)
    );
    let too_many: Vec<u8> = std::iter::once(0x22)
        .chain([0xF1, 0x86].repeat(MAX_DIDS_PER_READ + 1))
        .collect();
    assert_eq!(
        ecu.request(&too_many),
        neg(0x22, Nrc::IncorrectMessageLengthOrInvalidFormat)
    );
}

#[test]
fn read_data_by_identifier_response_too_long() {
    let mut ecu = SimEcu::new(EcuConfig {
        vin: "X".repeat(1000),
        ..config()
    });
    let req: Vec<u8> = std::iter::once(0x22)
        .chain([0xF1, 0x90].repeat(5))
        .collect();
    assert_eq!(ecu.request(&req), neg(0x22, Nrc::ResponseTooLong));
}

// ---------------------------------------------------------------- 0x2E (10.7)

fn write_vin(vin: &[u8]) -> Vec<u8> {
    let mut msg = vec![0x2E, 0xF1, 0x90];
    msg.extend_from_slice(vin);
    msg
}

#[test]
fn write_data_by_identifier_writes_the_vin() {
    let mut ecu = ecu();
    enter(&mut ecu, Session::Extended);
    unlock(&mut ecu);
    assert_eq!(
        ecu.request(&write_vin(b"1HGCM82633A004352")),
        pos(&[0x6E, 0xF1, 0x90])
    );
    assert_eq!(ecu.config.vin, "1HGCM82633A004352");
}

#[test]
fn write_data_by_identifier_nrcs() {
    let mut ecu = ecu();
    // Not writable in the default session.
    assert_eq!(
        ecu.request(&write_vin(b"1HGCM82633A004352")),
        neg(0x2E, Nrc::RequestOutOfRange)
    );
    enter(&mut ecu, Session::Extended);
    assert_eq!(
        ecu.request(&write_vin(b"1HGCM82633A004352")),
        neg(0x2E, Nrc::SecurityAccessDenied)
    );
    assert_eq!(
        ecu.request(&[0x2E, 0xF1, 0x87, 0x00]),
        neg(0x2E, Nrc::RequestOutOfRange)
    );
    assert_eq!(
        ecu.request(&write_vin(b"SHORT")),
        neg(0x2E, Nrc::IncorrectMessageLengthOrInvalidFormat)
    );
    assert_eq!(
        ecu.request(&[0x2E, 0xF1, 0x90]),
        neg(0x2E, Nrc::IncorrectMessageLengthOrInvalidFormat)
    );
    unlock(&mut ecu);
    assert_eq!(
        ecu.request(&write_vin(b"1HGCM82633A00435-")),
        neg(0x2E, Nrc::RequestOutOfRange)
    );
    assert_eq!(ecu.config.vin, "WVWZZZ1KZAW000001");
}

// ---------------------------------------------------------------- 0x14 (11.2)

#[test]
fn clear_diagnostic_information_resets_status_bits() {
    let mut ecu = ecu();
    assert_eq!(ecu.request(&[0x14, 0xFF, 0xFF, 0xFF]), pos(&[0x54]));
    assert!(ecu.dtcs.iter().all(|r| r.status == DTC_STATUS_AFTER_CLEAR));
}

#[test]
fn clear_diagnostic_information_single_dtc() {
    let mut ecu = ecu();
    assert_eq!(ecu.request(&[0x14, 0x01, 0x23, 0x45]), pos(&[0x54]));
    assert_eq!(ecu.dtcs[0].status, DTC_STATUS_AFTER_CLEAR);
}

#[test]
fn clear_diagnostic_information_nrcs() {
    let mut ecu = ecu();
    assert_eq!(
        ecu.request(&[0x14, 0x99, 0x99, 0x99]),
        neg(0x14, Nrc::RequestOutOfRange)
    );
    // MemorySelection is not supported.
    assert_eq!(
        ecu.request(&[0x14, 0xFF, 0xFF, 0xFF, 0x01]),
        neg(0x14, Nrc::IncorrectMessageLengthOrInvalidFormat)
    );
    assert_eq!(ecu.dtcs[0].status, 0x09);
}

// ---------------------------------------------------------------- 0x19 (11.3)

#[test]
fn read_dtc_information_by_status_mask() {
    let mut ecu = ecu();
    // Mask 0x08 (confirmedDTC) matches only the first DTC.
    assert_eq!(
        ecu.request(&[0x19, 0x02, 0x08]),
        pos(&[0x59, 0x02, 0xFF, 0x01, 0x23, 0x45, 0x09])
    );
    assert_eq!(
        ecu.request(&[0x19, 0x01, 0x08]),
        pos(&[0x59, 0x01, 0xFF, 0x01, 0x00, 0x01])
    );
    assert_eq!(
        ecu.request(&[0x19, 0x0A]),
        pos(&[
            0x59, 0x0A, 0xFF, 0x01, 0x23, 0x45, 0x09, 0xC1, 0x00, 0x00, 0x50
        ])
    );
}

#[test]
fn read_dtc_information_nrcs() {
    let mut ecu = ecu();
    assert_eq!(
        ecu.request(&[0x19, 0x06, 0x01, 0x23, 0x45, 0xFF]),
        neg(0x19, Nrc::SubFunctionNotSupported)
    );
    assert_eq!(
        ecu.request(&[0x19, 0x02]),
        neg(0x19, Nrc::IncorrectMessageLengthOrInvalidFormat)
    );
    assert_eq!(
        ecu.request(&[0x19, 0x0A, 0xFF]),
        neg(0x19, Nrc::IncorrectMessageLengthOrInvalidFormat)
    );
}

// ---------------------------------------------------------------- 0x31 (13.2)

#[test]
fn routine_control_erase_and_check() {
    let mut ecu = ready_to_download();
    assert_eq!(ecu.flash, FlashPhase::Erased);
    assert_eq!(
        ecu.request(&[0x31, 0x01, 0xFF, 0x01]),
        neg(0x31, Nrc::RequestSequenceError)
    );
    assert!(matches!(
        ecu.request(&request_download(0, 4)),
        SimResponse::Positive(_)
    ));
    assert_eq!(ecu.request(&transfer(1, &[1, 2, 3, 4])), pos(&[0x76, 0x01]));
    assert_eq!(ecu.request(&[0x37]), pos(&[0x77]));
    assert_eq!(
        ecu.request(&[0x31, 0x01, 0xFF, 0x01]),
        pos(&[0x71, 0x01, 0xFF, 0x01, 0x00])
    );
    assert_eq!(ecu.flash, FlashPhase::Verified);
}

#[test]
fn routine_control_check_reports_a_bad_image() {
    let mut ecu = SimEcu::new(EcuConfig {
        fail_checksum: true,
        ..config()
    });
    enter(&mut ecu, Session::Programming);
    unlock(&mut ecu);
    ecu.request(&[0x31, 0x01, 0xFF, 0x00]);
    ecu.request(&request_download(0, 1));
    ecu.request(&transfer(1, &[0xAA]));
    ecu.request(&[0x37]);
    assert_eq!(
        ecu.request(&[0x31, 0x01, 0xFF, 0x01]),
        pos(&[0x71, 0x01, 0xFF, 0x01, 0x01])
    );
    assert_eq!(ecu.flash, FlashPhase::TransferComplete);
}

/// Erases, downloads one block and runs the check routine on an ECU that installs version
/// "0043"; returns the check routine's status byte.
fn download_new_version(ecu: &mut SimEcu) -> u8 {
    enter(ecu, Session::Programming);
    unlock(ecu);
    ecu.request(&[0x31, 0x01, 0xFF, 0x00]);
    ecu.request(&request_download(0, 1));
    ecu.request(&transfer(1, &[0xAA]));
    assert_eq!(ecu.request(&[0x37]), pos(&[0x77]));
    match ecu.request(&[0x31, 0x01, 0xFF, 0x01]) {
        SimResponse::Positive(bytes) => bytes[4],
        r => panic!("{r:?}"),
    }
}

fn read_sw_version(ecu: &mut SimEcu) -> SimResponse {
    ecu.request(&[0x22, 0xF1, 0x89])
}

#[test]
fn the_part_number_and_the_version_answer_with_a_fixed_width() {
    let mut ecu = ecu();
    assert_eq!(
        ecu.request(&[0x22, 0xF1, 0x87]),
        pos(b"\x62\xF1\x871K0907115  ")
    );
    assert_eq!(read_sw_version(&mut ecu), pos(b"\x62\xF1\x890042 "));
    // Empty values and values cut at the width keep the length too.
    let mut empty = SimEcu::new(EcuConfig::default());
    for (did, width) in [(0x87, PART_NUMBER_LENGTH), (0x89, SW_VERSION_LENGTH)] {
        match empty.request(&[0x22, 0xF1, did]) {
            SimResponse::Positive(bytes) => assert_eq!(bytes.len(), 3 + width),
            r => panic!("{r:?}"),
        }
    }
    let mut long = SimEcu::new(EcuConfig {
        sw_version: "1.2.3.4.5".into(),
        ..config()
    });
    assert_eq!(read_sw_version(&mut long), pos(b"\x62\xF1\x891.2.3"));
}

#[test]
fn validate_refuses_values_that_do_not_fit_the_fixed_widths() {
    assert_eq!(config().validate(), Ok(()));
    let exact = EcuConfig {
        part_number: "A".repeat(PART_NUMBER_LENGTH),
        sw_version: "B".repeat(SW_VERSION_LENGTH),
        downloaded_sw_version: Some("C".repeat(SW_VERSION_LENGTH)),
        ..config()
    };
    assert_eq!(exact.validate(), Ok(()));
    for bad in [
        EcuConfig {
            part_number: "A".repeat(PART_NUMBER_LENGTH + 1),
            ..config()
        },
        EcuConfig {
            sw_version: "B".repeat(SW_VERSION_LENGTH + 1),
            ..config()
        },
        EcuConfig {
            downloaded_sw_version: Some("C".repeat(SW_VERSION_LENGTH + 1)),
            ..config()
        },
        EcuConfig {
            vin: "WVWZZZ1KZAW00000".into(),
            ..config()
        },
        EcuConfig {
            vin: "WVWZZZ1KZAW0000012".into(),
            ..config()
        },
        EcuConfig {
            sw_version: "\u{e9}".into(),
            ..config()
        },
    ] {
        assert!(bad.validate().is_err(), "{bad:?}");
    }
}

fn new_version_config() -> EcuConfig {
    EcuConfig {
        downloaded_sw_version: Some("0043".into()),
        ..config()
    }
}

#[test]
fn a_verified_download_reports_its_version_after_an_ecu_reset() {
    let mut ecu = SimEcu::new(new_version_config());
    assert_eq!(download_new_version(&mut ecu), 0x00);
    // The old software runs until the ECU restarts.
    assert_eq!(read_sw_version(&mut ecu), pos(b"\x62\xF1\x890042 "));
    assert_eq!(ecu.request(&[0x11, 0x01]), pos(&[0x51, 0x01]));
    assert_eq!(read_sw_version(&mut ecu), pos(b"\x62\xF1\x890043 "));
    assert_eq!(ecu.running_sw_version, "0043");
}

#[test]
fn a_verified_download_reports_its_version_after_a_power_loss() {
    let mut ecu = SimEcu::new(new_version_config());
    assert_eq!(download_new_version(&mut ecu), 0x00);
    ecu.inject(Fault::PowerLoss);
    ecu.reconnect();
    assert_eq!(read_sw_version(&mut ecu), pos(b"\x62\xF1\x890043 "));
}

#[test]
fn a_failed_check_or_an_erase_keeps_the_old_version() {
    let mut ecu = SimEcu::new(EcuConfig {
        fail_checksum: true,
        ..new_version_config()
    });
    assert_eq!(download_new_version(&mut ecu), 0x01);
    ecu.request(&[0x11, 0x01]);
    assert_eq!(read_sw_version(&mut ecu), pos(b"\x62\xF1\x890042 "));

    // A verified image erased before the restart is never installed.
    let mut ecu = SimEcu::new(new_version_config());
    assert_eq!(download_new_version(&mut ecu), 0x00);
    assert_eq!(
        ecu.request(&[0x31, 0x01, 0xFF, 0x00]),
        pos(&[0x71, 0x01, 0xFF, 0x00])
    );
    ecu.request(&[0x11, 0x01]);
    assert_eq!(read_sw_version(&mut ecu), pos(b"\x62\xF1\x890042 "));

    // A check that fails after an earlier one passed withdraws the pending install.
    let mut ecu = SimEcu::new(new_version_config());
    assert_eq!(download_new_version(&mut ecu), 0x00);
    ecu.config.fail_checksum = true;
    assert_eq!(
        ecu.request(&[0x31, 0x01, 0xFF, 0x01]),
        pos(&[0x71, 0x01, 0xFF, 0x01, 0x01])
    );
    ecu.request(&[0x11, 0x01]);
    assert_eq!(read_sw_version(&mut ecu), pos(b"\x62\xF1\x890042 "));
}

#[test]
fn without_a_downloaded_version_f189_stays_at_the_configured_one() {
    let mut ecu = ecu();
    assert_eq!(download_new_version(&mut ecu), 0x00);
    ecu.request(&[0x11, 0x01]);
    assert_eq!(read_sw_version(&mut ecu), pos(b"\x62\xF1\x890042 "));
}

#[test]
fn routine_control_nrcs() {
    let mut ecu = ecu();
    // Routines exist only in the programming session.
    assert_eq!(
        ecu.request(&[0x31, 0x01, 0xFF, 0x00]),
        neg(0x31, Nrc::RequestOutOfRange)
    );
    enter(&mut ecu, Session::Programming);
    assert_eq!(
        ecu.request(&[0x31, 0x01, 0xFF, 0x00]),
        neg(0x31, Nrc::SecurityAccessDenied)
    );
    assert_eq!(
        ecu.request(&[0x31, 0x01, 0x12, 0x34]),
        neg(0x31, Nrc::RequestOutOfRange)
    );
    assert_eq!(
        ecu.request(&[0x31, 0x01, 0xFF]),
        neg(0x31, Nrc::IncorrectMessageLengthOrInvalidFormat)
    );
    unlock(&mut ecu);
    assert_eq!(
        ecu.request(&[0x31, 0x02, 0xFF, 0x00]),
        neg(0x31, Nrc::SubFunctionNotSupported)
    );
}

// ---------------------------------------------------------------- 0x34 / 0x36 / 0x37 (14.2, 14.4, 14.5)

#[test]
fn download_transfer_exit_stores_the_image() {
    let mut ecu = ready_to_download();
    assert_eq!(
        ecu.request(&request_download(0x100, 6)),
        pos(&[0x74, 0x20, 0x01, 0x02])
    );
    assert_eq!(ecu.flash, FlashPhase::Transferring { next_block: 1 });
    assert_eq!(ecu.request(&transfer(1, &[1, 2, 3])), pos(&[0x76, 0x01]));
    assert_eq!(ecu.request(&transfer(2, &[4, 5, 6])), pos(&[0x76, 0x02]));
    assert_eq!(ecu.request(&[0x37]), pos(&[0x77]));
    assert_eq!(ecu.image(), &[1, 2, 3, 4, 5, 6]);
    assert_eq!(ecu.flash, FlashPhase::TransferComplete);
}

#[test]
fn request_download_nrcs() {
    let mut ecu = ecu();
    enter(&mut ecu, Session::Programming);
    assert_eq!(
        ecu.request(&[0x34, 0x00, 0x11, 0x00]),
        neg(0x34, Nrc::IncorrectMessageLengthOrInvalidFormat)
    );
    assert_eq!(
        ecu.request(&[0x34, 0x10, 0x11, 0x00, 0x10]),
        neg(0x34, Nrc::RequestOutOfRange)
    );
    assert_eq!(
        ecu.request(&[0x34, 0x00, 0x05, 0x00, 0x10]),
        neg(0x34, Nrc::RequestOutOfRange)
    );
    assert_eq!(
        ecu.request(&[0x34, 0x00, 0x22, 0x00, 0x10]),
        neg(0x34, Nrc::IncorrectMessageLengthOrInvalidFormat)
    );
    assert_eq!(
        ecu.request(&request_download(FLASH_SIZE - 4, 8)),
        neg(0x34, Nrc::RequestOutOfRange)
    );
    assert_eq!(
        ecu.request(&request_download(0, 0)),
        neg(0x34, Nrc::RequestOutOfRange)
    );
    assert_eq!(
        ecu.request(&request_download(0, 16)),
        neg(0x34, Nrc::SecurityAccessDenied)
    );
    unlock(&mut ecu);
    // The flash has not been erased.
    assert_eq!(
        ecu.request(&request_download(0, 16)),
        neg(0x34, Nrc::ConditionsNotCorrect)
    );
}

#[test]
fn request_download_while_transferring_is_rejected() {
    let mut ecu = ready_to_download();
    ecu.request(&request_download(0, 16));
    assert_eq!(
        ecu.request(&request_download(0, 16)),
        neg(0x34, Nrc::ConditionsNotCorrect)
    );
    // Erasing during a transfer is refused too.
    assert_eq!(
        ecu.request(&[0x31, 0x01, 0xFF, 0x00]),
        neg(0x31, Nrc::ConditionsNotCorrect)
    );
}

#[test]
fn transfer_data_nrcs() {
    let mut ecu = ready_to_download();
    assert_eq!(
        ecu.request(&transfer(1, &[0])),
        neg(0x36, Nrc::RequestSequenceError)
    );
    ecu.request(&request_download(0, 4));
    assert_eq!(
        ecu.request(&[0x36, 0x01]),
        neg(0x36, Nrc::IncorrectMessageLengthOrInvalidFormat)
    );
    let oversized = transfer(1, &vec![0; usize::from(MAX_BLOCK_LENGTH) - 1]);
    assert_eq!(
        ecu.request(&oversized),
        neg(0x36, Nrc::IncorrectMessageLengthOrInvalidFormat)
    );
    assert_eq!(
        ecu.request(&transfer(1, &[0; 5])),
        neg(0x36, Nrc::TransferDataSuspended)
    );
    assert_eq!(
        ecu.request(&transfer(2, &[0; 2])),
        neg(0x36, Nrc::WrongBlockSequenceCounter)
    );
    assert_eq!(ecu.request(&transfer(1, &[0; 4])), pos(&[0x76, 0x01]));
    assert_eq!(
        ecu.request(&transfer(2, &[0])),
        neg(0x36, Nrc::RequestSequenceError)
    );
}

#[test]
fn transfer_data_accepts_a_repeated_block_once() {
    let mut ecu = ready_to_download();
    ecu.request(&request_download(0, 4));
    assert_eq!(ecu.request(&transfer(1, &[1, 2])), pos(&[0x76, 0x01]));
    assert_eq!(ecu.request(&transfer(1, &[1, 2])), pos(&[0x76, 0x01]));
    assert_eq!(ecu.request(&transfer(2, &[3, 4])), pos(&[0x76, 0x02]));
    assert_eq!(ecu.image(), &[1, 2, 3, 4]);
}

#[test]
fn transfer_data_block_sequence_counter_wraps_to_zero() {
    let mut ecu = ready_to_download();
    ecu.request(&request_download(0, 256));
    for block in 1..=256u32 {
        let bsc = block.to_le_bytes()[0];
        assert_eq!(ecu.request(&transfer(bsc, &[bsc])), pos(&[0x76, bsc]));
    }
    assert_eq!(ecu.request(&[0x37]), pos(&[0x77]));
    assert_eq!(ecu.image().len(), 256);
}

#[test]
fn request_transfer_exit_nrcs() {
    let mut ecu = ready_to_download();
    assert_eq!(ecu.request(&[0x37]), neg(0x37, Nrc::RequestSequenceError));
    ecu.request(&request_download(0, 4));
    ecu.request(&transfer(1, &[0; 2]));
    assert_eq!(ecu.request(&[0x37]), neg(0x37, Nrc::RequestSequenceError));
    ecu.request(&transfer(2, &[0; 2]));
    assert_eq!(
        ecu.request(&[0x37, 0x00]),
        neg(0x37, Nrc::IncorrectMessageLengthOrInvalidFormat)
    );
}

// ---------------------------------------------------------------- Interruption and resume (8.2.5)

#[test]
fn dropped_block_interrupts_and_the_transfer_resumes() {
    let mut ecu = SimEcu::new(EcuConfig {
        drop_at_block: Some(3),
        ..config()
    });
    enter(&mut ecu, Session::Programming);
    unlock(&mut ecu);
    ecu.request(&[0x31, 0x01, 0xFF, 0x00]);
    ecu.request(&request_download(0x40, 8));
    assert_eq!(ecu.request(&transfer(1, &[1, 2])), pos(&[0x76, 0x01]));
    assert_eq!(ecu.request(&transfer(2, &[3, 4])), pos(&[0x76, 0x02]));
    assert_eq!(ecu.request(&transfer(3, &[5, 6])), SimResponse::NoResponse);
    // The ECU stays silent until it is reconnected.
    assert_eq!(ecu.request(&[0x3E, 0x00]), SimResponse::NoResponse);

    // The injected drop fires once.
    assert_eq!(ecu.config.drop_at_block, None);
    ecu.reconnect();
    assert_eq!(ecu.session, Session::Default);
    assert_eq!(
        ecu.request(&[0x22, 0xFD, 0x00]),
        pos(&[0x62, 0xFD, 0x00, 0x05, 0, 0, 0, 2, 0, 0, 0, 4])
    );

    enter(&mut ecu, Session::Programming);
    unlock(&mut ecu);
    // Only the part not yet received can be requested.
    assert_eq!(
        ecu.request(&request_download(0x40, 8)),
        neg(0x34, Nrc::ConditionsNotCorrect)
    );
    assert!(matches!(
        ecu.request(&request_download(0x44, 4)),
        SimResponse::Positive(_)
    ));
    assert_eq!(ecu.flash, FlashPhase::Transferring { next_block: 3 });
    // blockSequenceCounter restarts at 1 after RequestDownload.
    assert_eq!(ecu.request(&transfer(1, &[5, 6])), pos(&[0x76, 0x01]));
    assert_eq!(ecu.request(&transfer(2, &[7, 8])), pos(&[0x76, 0x02]));
    assert_eq!(ecu.request(&[0x37]), pos(&[0x77]));
    assert_eq!(ecu.image(), &[1, 2, 3, 4, 5, 6, 7, 8]);
}

#[test]
fn leaving_the_programming_session_interrupts_the_transfer() {
    let mut ecu = ready_to_download();
    ecu.request(&request_download(0, 4));
    ecu.request(&transfer(1, &[0; 2]));
    enter(&mut ecu, Session::Default);
    assert_eq!(ecu.flash, FlashPhase::Interrupted { last_block: 1 });
}

fn read_flash_state(ecu: &mut SimEcu) -> Vec<u8> {
    let SimResponse::Positive(bytes) = ecu.request(&[0x22, 0xFD, 0x00]) else {
        panic!("FD00 read failed");
    };
    bytes[3..].to_vec()
}

/// Programming session and unlocked again after an interruption.
fn back_in_programming(ecu: &mut SimEcu) {
    enter(ecu, Session::Programming);
    unlock(ecu);
}

// ---------------------------------------------------------------- Review follow-ups

#[test]
fn any_failed_security_request_discards_the_pending_seed() {
    for bad in [&[0x27, 0x01, 0xAA][..], &[0x27, 0x03], &[0x27]] {
        let mut ecu = ecu();
        enter(&mut ecu, Session::Extended);
        let SimResponse::Positive(seed) = ecu.request(&[0x27, 0x01]) else {
            panic!("requestSeed failed");
        };
        assert!(matches!(ecu.request(bad), SimResponse::Negative { .. }));
        let seed = u32::from_be_bytes([seed[2], seed[3], seed[4], seed[5]]);
        let key = ecu.key_for_seed(seed).to_be_bytes();
        assert_eq!(
            ecu.request(&[0x27, 0x02, key[0], key[1], key[2], key[3]]),
            neg(0x27, Nrc::RequestSequenceError),
            "after {bad:02X?}"
        );
    }
}

#[test]
fn successful_unlock_resets_the_false_attempt_counter() {
    let mut ecu = ecu();
    enter(&mut ecu, Session::Extended);
    let fail = |ecu: &mut SimEcu| {
        ecu.request(&[0x27, 0x01]);
        ecu.request(&[0x27, 0x02, 0, 0, 0, 0])
    };
    for _ in 1..MAX_SECURITY_ATTEMPTS {
        assert_eq!(fail(&mut ecu), neg(0x27, Nrc::InvalidKey));
    }
    unlock(&mut ecu);
    enter(&mut ecu, Session::Extended);
    for _ in 1..MAX_SECURITY_ATTEMPTS {
        assert_eq!(fail(&mut ecu), neg(0x27, Nrc::InvalidKey));
    }
}

#[test]
fn suppressed_positive_responses_still_change_state() {
    let mut ecu = ecu();
    assert_eq!(ecu.request(&[0x10, 0x82]), SimResponse::NoResponse);
    assert_eq!(ecu.session, Session::Programming);

    let SimResponse::Positive(seed) = ecu.request(&[0x27, 0x01]) else {
        panic!("requestSeed failed");
    };
    let seed = u32::from_be_bytes([seed[2], seed[3], seed[4], seed[5]]);
    let key = ecu.key_for_seed(seed).to_be_bytes();
    assert_eq!(
        ecu.request(&[0x27, 0x82, key[0], key[1], key[2], key[3]]),
        SimResponse::NoResponse
    );
    assert!(ecu.security_unlocked);

    assert_eq!(
        ecu.request(&[0x31, 0x81, 0xFF, 0x00]),
        SimResponse::NoResponse
    );
    assert_eq!(ecu.flash, FlashPhase::Erased);

    assert_eq!(ecu.request(&[0x11, 0x81]), SimResponse::NoResponse);
    assert_eq!(ecu.session, Session::Default);
}

#[test]
fn functional_addressing_suppresses_snsias() {
    assert_eq!(
        ecu().request_with(Addressing::Functional, &[0x27, 0x01]),
        SimResponse::NoResponse
    );
}

#[test]
fn routine_control_checks_security_before_sub_function() {
    let mut ecu = ecu();
    enter(&mut ecu, Session::Programming);
    assert_eq!(
        ecu.request(&[0x31, 0x02, 0xFF, 0x00]),
        neg(0x31, Nrc::SecurityAccessDenied)
    );
}

#[test]
fn request_transfer_exit_checks_sequence_before_length() {
    let mut ecu = ready_to_download();
    assert_eq!(
        ecu.request(&[0x37, 0x00]),
        neg(0x37, Nrc::RequestSequenceError)
    );
}

#[test]
fn read_dtc_information_mask_matches_any_common_bit() {
    let mut ecu = ecu();
    // 0x41 shares bit 0 with the first DTC (0x09) and bit 6 with the second (0x50).
    assert_eq!(
        ecu.request(&[0x19, 0x01, 0x41]),
        pos(&[0x59, 0x01, 0xFF, 0x01, 0x00, 0x02])
    );
    assert_eq!(
        ecu.request(&[0x19, 0x01, 0x20]),
        pos(&[0x59, 0x01, 0xFF, 0x01, 0x00, 0x00])
    );
}

#[test]
fn read_data_by_identifier_boundaries() {
    let mut ecu = SimEcu::new(EcuConfig {
        vin: "V".repeat(MAX_RESPONSE_LENGTH - 3),
        ..config()
    });
    // Eight DIDs is the limit, not over it.
    let eight: Vec<u8> = std::iter::once(0x22)
        .chain([0xF1, 0x86].repeat(MAX_DIDS_PER_READ))
        .collect();
    assert!(matches!(ecu.request(&eight), SimResponse::Positive(_)));
    // SID + DID + record is exactly the longest response.
    let SimResponse::Positive(bytes) = ecu.request(&[0x22, 0xF1, 0x90]) else {
        panic!("VIN read failed");
    };
    assert_eq!(bytes.len(), MAX_RESPONSE_LENGTH);
}

#[test]
fn write_data_by_identifier_rejects_a_long_vin() {
    let mut ecu = ecu();
    enter(&mut ecu, Session::Extended);
    unlock(&mut ecu);
    assert_eq!(
        ecu.request(&write_vin(b"1HGCM82633A0043521")),
        neg(0x2E, Nrc::IncorrectMessageLengthOrInvalidFormat)
    );
}

#[test]
fn request_download_accepts_the_end_of_flash() {
    let mut ecu = ready_to_download();
    assert!(matches!(
        ecu.request(&request_download(FLASH_START + FLASH_SIZE - 8, 8)),
        SimResponse::Positive(_)
    ));
}

#[test]
fn transfer_data_accepts_a_block_of_max_length() {
    let mut ecu = ready_to_download();
    let data_len = usize::from(MAX_BLOCK_LENGTH) - 2;
    ecu.request(&request_download(
        0,
        u32::try_from(data_len).expect("a block length fits in u32"),
    ));
    assert_eq!(
        ecu.request(&transfer(1, &vec![0x5A; data_len])),
        pos(&[0x76, 0x01])
    );
}

#[test]
fn transfer_data_checks_memory_size_before_the_counter() {
    let mut ecu = ready_to_download();
    ecu.request(&request_download(0, 4));
    assert_eq!(
        ecu.request(&transfer(2, &[0; 5])),
        neg(0x36, Nrc::TransferDataSuspended)
    );
}

#[test]
fn transfer_data_repeat_of_the_final_block_is_accepted() {
    let mut ecu = ready_to_download();
    ecu.request(&request_download(0, 2));
    assert_eq!(ecu.request(&transfer(1, &[1, 2])), pos(&[0x76, 0x01]));
    assert_eq!(ecu.request(&transfer(1, &[1, 2])), pos(&[0x76, 0x01]));
    assert_eq!(ecu.request(&[0x37]), pos(&[0x77]));
}

#[test]
fn transfer_data_repeat_with_different_data_is_rejected() {
    let mut ecu = ready_to_download();
    ecu.request(&request_download(0, 8));
    ecu.request(&transfer(1, &[1, 2]));
    assert_eq!(
        ecu.request(&transfer(1, &[9, 9, 9, 9])),
        neg(0x36, Nrc::WrongBlockSequenceCounter)
    );
    assert_eq!(ecu.image(), &[1, 2]);
}

#[test]
fn flash_state_did_reports_each_phase() {
    let mut ecu = ready_to_download();
    assert_eq!(read_flash_state(&mut ecu), [0x01, 0, 0, 0, 0, 0, 0, 0, 0]);
    ecu.request(&request_download(0, 4));
    ecu.request(&transfer(1, &[0; 3]));
    assert_eq!(read_flash_state(&mut ecu), [0x02, 0, 0, 0, 2, 0, 0, 0, 3]);
    ecu.request(&transfer(2, &[0]));
    ecu.request(&[0x37]);
    assert_eq!(read_flash_state(&mut ecu), [0x03, 0, 0, 0, 0, 0, 0, 0, 0]);
    ecu.request(&[0x31, 0x01, 0xFF, 0x01]);
    assert_eq!(read_flash_state(&mut ecu), [0x04, 0, 0, 0, 0, 0, 0, 0, 0]);
}

#[test]
fn resume_requires_both_the_remaining_address_and_size() {
    let mut ecu = ready_to_download();
    ecu.request(&request_download(0x40, 8));
    ecu.request(&transfer(1, &[1, 2]));
    ecu.reconnect();
    back_in_programming(&mut ecu);
    assert_eq!(
        ecu.request(&request_download(0x42, 8)),
        neg(0x34, Nrc::ConditionsNotCorrect)
    );
    assert_eq!(
        ecu.request(&request_download(0x40, 6)),
        neg(0x34, Nrc::ConditionsNotCorrect)
    );
    assert!(matches!(
        ecu.request(&request_download(0x42, 6)),
        SimResponse::Positive(_)
    ));
}

#[test]
fn resume_after_ecu_reset_restarts_the_counter_at_one() {
    // One block stored with counter 1; after the resume, counter 1 is a new block, not a repeat.
    let mut ecu = ready_to_download();
    ecu.request(&request_download(0, 4));
    ecu.request(&transfer(1, &[1, 2]));
    assert_eq!(ecu.request(&[0x11, 0x01]), pos(&[0x51, 0x01]));
    assert_eq!(ecu.flash, FlashPhase::Interrupted { last_block: 1 });
    back_in_programming(&mut ecu);
    ecu.request(&request_download(2, 2));
    assert_eq!(ecu.request(&transfer(1, &[3, 4])), pos(&[0x76, 0x01]));
    assert_eq!(ecu.request(&[0x37]), pos(&[0x77]));
    assert_eq!(ecu.image(), &[1, 2, 3, 4]);
}

#[test]
fn interrupted_after_the_last_block_can_still_exit() {
    let mut ecu = ready_to_download();
    ecu.request(&request_download(0, 4));
    ecu.request(&transfer(1, &[1, 2, 3, 4]));
    ecu.reconnect();
    back_in_programming(&mut ecu);
    assert_eq!(read_flash_state(&mut ecu), [0x05, 0, 0, 0, 1, 0, 0, 0, 4]);
    assert_eq!(ecu.request(&[0x37]), pos(&[0x77]));
    assert_eq!(ecu.flash, FlashPhase::TransferComplete);
}

#[test]
fn erase_from_interrupted_discards_the_partial_image() {
    let mut ecu = ready_to_download();
    ecu.request(&request_download(0, 8));
    ecu.request(&transfer(1, &[1, 2]));
    ecu.reconnect();
    back_in_programming(&mut ecu);
    assert_eq!(
        ecu.request(&[0x31, 0x01, 0xFF, 0x00]),
        pos(&[0x71, 0x01, 0xFF, 0x00])
    );
    assert_eq!(ecu.flash, FlashPhase::Erased);
    assert!(ecu.image().is_empty());
    assert_eq!(ecu.request(&[0x37]), neg(0x37, Nrc::RequestSequenceError));
}

#[test]
fn restarting_the_programming_session_interrupts_the_transfer() {
    let mut ecu = ready_to_download();
    ecu.request(&request_download(0, 4));
    ecu.request(&transfer(1, &[0; 2]));
    enter(&mut ecu, Session::Programming);
    assert_eq!(ecu.flash, FlashPhase::Interrupted { last_block: 1 });
}

#[test]
fn restarting_the_programming_session_keeps_an_unsecured_transfer() {
    let mut ecu = SimEcu::new(EcuConfig {
        require_security_access: false,
        ..config()
    });
    enter(&mut ecu, Session::Programming);
    ecu.request(&[0x31, 0x01, 0xFF, 0x00]);
    ecu.request(&request_download(0, 4));
    ecu.request(&transfer(1, &[1, 2]));
    enter(&mut ecu, Session::Programming);
    assert_eq!(ecu.flash, FlashPhase::Transferring { next_block: 2 });
    assert_eq!(ecu.request(&transfer(2, &[3, 4])), pos(&[0x76, 0x02]));
    // Leaving the programming session still interrupts it.
    ecu.request(&request_download(0, 4));
    enter(&mut ecu, Session::Extended);
    assert_eq!(
        ecu.request(&[0x37]),
        neg(0x37, Nrc::ServiceNotSupportedInActiveSession)
    );
}

#[test]
fn rejected_session_control_changes_nothing() {
    let mut ecu = ready_to_download();
    ecu.request(&request_download(0, 4));
    ecu.request(&transfer(1, &[0; 2]));
    assert_eq!(
        ecu.request(&[0x10, 0x04]),
        neg(0x10, Nrc::SubFunctionNotSupported)
    );
    assert_eq!(
        ecu.request(&[0x10, 0x02, 0x00]),
        neg(0x10, Nrc::IncorrectMessageLengthOrInvalidFormat)
    );
    assert!(ecu.security_unlocked);
    assert_eq!(ecu.flash, FlashPhase::Transferring { next_block: 2 });
}

#[test]
fn gateway_authentication_survives_an_ecu_reset_and_the_transfer_resumes() {
    let mut ecu = SimEcu::new(EcuConfig {
        require_gateway_auth: true,
        drop_at_block: Some(2),
        ..config()
    });
    ecu.gateway_authenticated = true;
    enter(&mut ecu, Session::Programming);
    unlock(&mut ecu);
    ecu.request(&[0x31, 0x01, 0xFF, 0x00]);
    ecu.request(&request_download(0, 4));
    ecu.request(&transfer(1, &[1, 2]));
    assert_eq!(ecu.request(&transfer(2, &[3, 4])), SimResponse::NoResponse);
    ecu.reconnect();
    assert_eq!(ecu.request(&[0x11, 0x01]), pos(&[0x51, 0x01]));
    assert!(ecu.gateway_authenticated);
    back_in_programming(&mut ecu);
    assert!(matches!(
        ecu.request(&request_download(2, 2)),
        SimResponse::Positive(_)
    ));
    assert_eq!(ecu.request(&transfer(1, &[3, 4])), pos(&[0x76, 0x01]));
}

#[test]
fn transfer_data_needs_gateway_authentication() {
    let mut ecu = ready_to_download();
    ecu.request(&request_download(0, 4));
    ecu.config.require_gateway_auth = true;
    assert_eq!(
        ecu.request(&transfer(1, &[0; 2])),
        neg(0x36, Nrc::AuthenticationRequired)
    );
}

#[test]
fn session_change_and_reset_discard_the_pending_seed() {
    for reset in [&[0x10, 0x03][..], &[0x11, 0x01]] {
        let mut ecu = ecu();
        enter(&mut ecu, Session::Extended);
        let SimResponse::Positive(seed) = ecu.request(&[0x27, 0x01]) else {
            panic!("requestSeed failed");
        };
        assert!(matches!(ecu.request(reset), SimResponse::Positive(_)));
        enter(&mut ecu, Session::Extended);
        let seed = u32::from_be_bytes([seed[2], seed[3], seed[4], seed[5]]);
        let key = ecu.key_for_seed(seed).to_be_bytes();
        assert_eq!(
            ecu.request(&[0x27, 0x02, key[0], key[1], key[2], key[3]]),
            neg(0x27, Nrc::RequestSequenceError),
            "after {reset:02X?}"
        );
    }
}

#[test]
fn a_wrong_key_consumes_the_seed() {
    let mut ecu = ecu();
    enter(&mut ecu, Session::Extended);
    let SimResponse::Positive(seed) = ecu.request(&[0x27, 0x01]) else {
        panic!("requestSeed failed");
    };
    assert_eq!(
        ecu.request(&[0x27, 0x02, 0, 0, 0, 0]),
        neg(0x27, Nrc::InvalidKey)
    );
    let seed = u32::from_be_bytes([seed[2], seed[3], seed[4], seed[5]]);
    let key = ecu.key_for_seed(seed).to_be_bytes();
    assert_eq!(
        ecu.request(&[0x27, 0x02, key[0], key[1], key[2], key[3]]),
        neg(0x27, Nrc::RequestSequenceError)
    );
}

#[test]
fn a_second_request_seed_replaces_the_first() {
    let mut ecu = ecu();
    enter(&mut ecu, Session::Extended);
    let SimResponse::Positive(first) = ecu.request(&[0x27, 0x01]) else {
        panic!("requestSeed failed");
    };
    assert!(matches!(
        ecu.request(&[0x27, 0x01]),
        SimResponse::Positive(_)
    ));
    let first = u32::from_be_bytes([first[2], first[3], first[4], first[5]]);
    let key = ecu.key_for_seed(first).to_be_bytes();
    assert_eq!(
        ecu.request(&[0x27, 0x02, key[0], key[1], key[2], key[3]]),
        neg(0x27, Nrc::InvalidKey)
    );
}

#[test]
fn request_transfer_exit_from_interrupted_needs_all_data() {
    let mut ecu = ready_to_download();
    ecu.request(&request_download(0, 4));
    ecu.request(&transfer(1, &[0; 2]));
    ecu.reconnect();
    back_in_programming(&mut ecu);
    assert_eq!(ecu.request(&[0x37]), neg(0x37, Nrc::RequestSequenceError));
    assert_eq!(ecu.flash, FlashPhase::Interrupted { last_block: 1 });
}

#[test]
fn transfer_data_repeat_compares_against_the_last_block() {
    let mut ecu = ready_to_download();
    ecu.request(&request_download(0, 6));
    ecu.request(&transfer(1, &[1, 2, 3, 4]));
    assert_eq!(ecu.request(&transfer(2, &[5, 6])), pos(&[0x76, 0x02]));
    assert_eq!(ecu.request(&transfer(2, &[5, 6])), pos(&[0x76, 0x02]));
    assert_eq!(
        ecu.request(&transfer(2, &[1, 2])),
        neg(0x36, Nrc::WrongBlockSequenceCounter)
    );
    assert_eq!(ecu.image(), &[1, 2, 3, 4, 5, 6]);
}

#[test]
fn leaving_the_programming_session_interrupts_an_unsecured_transfer() {
    for session in [Session::Default, Session::Extended] {
        let mut ecu = SimEcu::new(EcuConfig {
            require_security_access: false,
            ..config()
        });
        enter(&mut ecu, Session::Programming);
        ecu.request(&[0x31, 0x01, 0xFF, 0x00]);
        ecu.request(&request_download(0, 6));
        ecu.request(&transfer(1, &[1, 2]));
        enter(&mut ecu, session);
        assert_eq!(
            ecu.flash,
            FlashPhase::Interrupted { last_block: 1 },
            "{session:?}"
        );
    }
}

#[test]
fn restart_decision_follows_how_the_download_was_opened() {
    // Opened behind security access: a restart interrupts it even if the flag is cleared later.
    let mut ecu = ready_to_download();
    ecu.request(&request_download(0, 4));
    ecu.request(&transfer(1, &[1, 2]));
    ecu.config.require_security_access = false;
    enter(&mut ecu, Session::Programming);
    assert_eq!(ecu.flash, FlashPhase::Interrupted { last_block: 1 });
}

#[test]
fn a_resumed_download_takes_its_secured_state_from_the_resume() {
    for (flag_at_resume, expected) in [
        (true, FlashPhase::Interrupted { last_block: 1 }),
        (false, FlashPhase::Transferring { next_block: 2 }),
    ] {
        let mut ecu = ready_to_download();
        ecu.request(&request_download(0, 6));
        ecu.request(&transfer(1, &[1, 2]));
        ecu.reconnect();
        ecu.config.require_security_access = flag_at_resume;
        back_in_programming(&mut ecu);
        assert!(matches!(
            ecu.request(&request_download(2, 4)),
            SimResponse::Positive(_)
        ));
        enter(&mut ecu, Session::Programming);
        assert_eq!(ecu.flash, expected, "flag at resume: {flag_at_resume}");
    }
}

// ---------------------------------------------------------------- Fault injection (13.4)

#[test]
fn exchange_reports_the_configured_response_delay() {
    let mut ecu = SimEcu::new(EcuConfig {
        response_delay_ms: 20,
        ..config()
    });
    assert_eq!(
        ecu.exchange(Addressing::Physical, &[0x3E, 0x00]),
        Exchange {
            response: pos(&[0x7E, 0x00]),
            delay_ms: 20,
            pending: Vec::new(),
            after: Vec::new(),
            reached: true,
        }
    );
    // A suppressed response has no delay.
    assert_eq!(
        ecu.exchange(Addressing::Physical, &[0x3E, 0x80]),
        Exchange {
            response: SimResponse::NoResponse,
            delay_ms: 0,
            pending: Vec::new(),
            after: Vec::new(),
            reached: true,
        }
    );
}

#[test]
fn delay_response_fault_delays_only_the_next_response() {
    let mut ecu = SimEcu::new(EcuConfig {
        response_delay_ms: 20,
        ..config()
    });
    ecu.inject(Fault::DelayResponse { ms: 100 });
    ecu.inject(Fault::DelayResponse { ms: 5 });
    let first = ecu.exchange(Addressing::Physical, &[0x3E, 0x00]);
    assert_eq!(first.response, pos(&[0x7E, 0x00]));
    assert_eq!(first.delay_ms, 125);
    assert_eq!(
        ecu.exchange(Addressing::Physical, &[0x3E, 0x00]).delay_ms,
        20
    );
    assert!(ecu.armed_faults().is_empty());
}

#[test]
fn drop_response_fault_keeps_the_state_change() {
    let mut ecu = ecu();
    ecu.inject(Fault::DropResponse);
    // The session change takes effect although its response is lost.
    assert_eq!(ecu.request(&[0x10, 0x03]), SimResponse::NoResponse);
    assert_eq!(ecu.session, Session::Extended);
    // Only one response is lost.
    assert_eq!(
        ecu.request(&[0x22, 0xF1, 0x86]),
        pos(&[0x62, 0xF1, 0x86, 0x03])
    );
}

#[test]
fn truncate_response_fault_cuts_the_next_positive_response() {
    let mut ecu = ecu();
    ecu.inject(Fault::TruncateResponse { len: 2 });
    // A refusal is no positive response, so the fault stays armed.
    assert!(matches!(
        ecu.request(&[0x22, 0x00, 0x00]),
        SimResponse::Negative { .. }
    ));
    assert_eq!(ecu.request(&[0x22, 0xF1, 0x86]), pos(&[0x62, 0xF1]));
    // The request is handled as usual: a session change takes effect, only its response cut.
    ecu.inject(Fault::TruncateResponse { len: 1 });
    assert_eq!(ecu.request(&[0x10, 0x03]), pos(&[0x50]));
    assert_eq!(ecu.session, Session::Extended);
    assert!(ecu.armed_faults().is_empty());
    assert_eq!(
        ecu.request(&[0x22, 0xF1, 0x86]),
        pos(&[0x62, 0xF1, 0x86, 0x03])
    );
}

#[test]
fn drop_response_fault_on_a_block_lets_the_client_repeat_it() {
    let mut ecu = ready_to_download();
    ecu.request(&request_download(0, 4));
    ecu.inject(Fault::DropResponse);
    assert_eq!(ecu.request(&transfer(1, &[1, 2])), SimResponse::NoResponse);
    // The repeated block is answered without storing it twice.
    assert_eq!(ecu.request(&transfer(1, &[1, 2])), pos(&[0x76, 0x01]));
    assert_eq!(ecu.request(&transfer(2, &[3, 4])), pos(&[0x76, 0x02]));
    assert_eq!(ecu.image(), &[1, 2, 3, 4]);
}

#[test]
fn negative_response_fault_refuses_the_next_request_without_effect() {
    let mut ecu = ecu();
    ecu.inject(Fault::NegativeResponse {
        nrc: Nrc::ConditionsNotCorrect,
    });
    assert_eq!(
        ecu.request(&[0x10, 0x03]),
        neg(0x10, Nrc::ConditionsNotCorrect)
    );
    assert_eq!(ecu.session, Session::Default);
    assert_eq!(ecu.power_cycles(), 0);
    // Used up: the same request now works, and an ECU reset the fault refused did not happen.
    assert!(matches!(
        ecu.request(&[0x10, 0x03]),
        SimResponse::Positive(_)
    ));
    ecu.inject(Fault::NegativeResponse {
        nrc: Nrc::ConditionsNotCorrect,
    });
    assert_eq!(
        ecu.request(&[0x11, 0x01]),
        neg(0x11, Nrc::ConditionsNotCorrect)
    );
    assert_eq!(ecu.session, Session::Extended);
    assert_eq!(ecu.power_cycles(), 0);
    assert_eq!(ecu.request(&[0x11, 0x01]), pos(&[0x51, 0x01]));
    assert_eq!(ecu.session, Session::Default);
}

#[test]
fn bus_error_fault_loses_the_request() {
    let mut ecu = ecu();
    ecu.inject(Fault::BusError);
    let lost = ecu.exchange(Addressing::Physical, &[0x10, 0x03]);
    assert_eq!(lost.response, SimResponse::NoResponse);
    assert!(!lost.reached);
    // The request never reached the ECU.
    assert_eq!(ecu.session, Session::Default);
    // A suppressed request reaches it, though it sends nothing back.
    assert!(ecu.exchange(Addressing::Physical, &[0x3E, 0x80]).reached);
    assert_eq!(
        ecu.request(&[0x10, 0x03]),
        pos(&[0x50, 0x03, 0x00, 0x32, 0x01, 0xF4])
    );
    assert_eq!(ecu.session, Session::Extended);
}

#[test]
fn power_loss_fault_interrupts_the_transfer_until_reconnect() {
    let mut ecu = ready_to_download();
    ecu.request(&request_download(0, 6));
    ecu.request(&transfer(1, &[1, 2]));
    ecu.inject(Fault::PowerLoss);
    assert_eq!(ecu.session, Session::Default);
    assert!(!ecu.security_unlocked);
    assert_eq!(ecu.flash, FlashPhase::Interrupted { last_block: 1 });
    assert_eq!(ecu.request(&[0x3E, 0x00]), SimResponse::NoResponse);

    ecu.reconnect();
    assert_eq!(ecu.request(&[0x3E, 0x00]), pos(&[0x7E, 0x00]));
    // Flash progress survives the power loss.
    assert_eq!(read_flash_state(&mut ecu), [0x05, 0, 0, 0, 1, 0, 0, 0, 2]);
}

#[test]
fn corrupt_block_fault_fails_that_block_once() {
    let mut ecu = ready_to_download();
    ecu.request(&request_download(0, 6));
    ecu.inject(Fault::CorruptBlock { block: 2 });
    assert_eq!(ecu.request(&transfer(1, &[1, 2])), pos(&[0x76, 0x01]));
    assert_eq!(
        ecu.request(&transfer(2, &[3, 4])),
        neg(0x36, Nrc::GeneralProgrammingFailure)
    );
    // Nothing was stored, so the same block is accepted when sent again.
    assert_eq!(ecu.image(), &[1, 2]);
    assert_eq!(ecu.flash, FlashPhase::Transferring { next_block: 2 });
    assert_eq!(ecu.request(&transfer(2, &[3, 4])), pos(&[0x76, 0x02]));
    assert_eq!(ecu.request(&transfer(3, &[5, 6])), pos(&[0x76, 0x03]));
    assert_eq!(ecu.request(&[0x37]), pos(&[0x77]));
    assert_eq!(ecu.image(), &[1, 2, 3, 4, 5, 6]);
    assert!(ecu.armed_faults().is_empty());
}

#[test]
fn faults_stay_armed_while_the_ecu_is_silent() {
    let mut ecu = ecu();
    ecu.inject(Fault::PowerLoss);
    ecu.inject(Fault::BusError);
    assert_eq!(ecu.request(&[0x3E, 0x00]), SimResponse::NoResponse);
    assert_eq!(ecu.armed_faults(), &[Fault::BusError]);
    ecu.reconnect();
    assert_eq!(ecu.request(&[0x3E, 0x00]), SimResponse::NoResponse);
    assert_eq!(ecu.request(&[0x3E, 0x00]), pos(&[0x7E, 0x00]));
}

#[test]
fn power_cycles_count_resets_power_loss_and_reconnect() {
    let mut ecu = ecu();
    assert_eq!(ecu.power_cycles(), 0);
    // A rejected reset does not restart the ECU; a suppressed one does.
    assert_eq!(
        ecu.request(&[0x11, 0x04]),
        neg(0x11, Nrc::SubFunctionNotSupported)
    );
    assert_eq!(ecu.power_cycles(), 0);
    assert_eq!(ecu.request(&[0x11, 0x81]), SimResponse::NoResponse);
    assert_eq!(ecu.power_cycles(), 1);
    ecu.inject(Fault::PowerLoss);
    assert_eq!(ecu.power_cycles(), 2);
    ecu.reconnect();
    assert_eq!(ecu.power_cycles(), 3);
}

#[test]
fn the_power_cycle_count_is_readable_as_a_did() {
    let mut ecu = ecu();
    let read = |ecu: &mut SimEcu| ecu.request(&[0x22, 0xFD, 0x01]);
    assert_eq!(
        read(&mut ecu),
        SimResponse::Positive(vec![0x62, 0xFD, 0x01, 0, 0, 0, 0])
    );
    ecu.request(&[0x11, 0x81]);
    ecu.inject(Fault::PowerLoss);
    ecu.reconnect();
    assert_eq!(
        read(&mut ecu),
        SimResponse::Positive(vec![0x62, 0xFD, 0x01, 0, 0, 0, 3])
    );
}

// ---------------------------------------------------------------- Timers

/// An ECU on a manual clock, and the clock to advance it with.
fn ecu_with_clock(config: EcuConfig) -> (SimEcu, ManualClock) {
    let clock = ManualClock::default();
    (SimEcu::with_clock(config, clock.clone()), clock)
}

fn ms(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

/// The active session as reported by DID F186.
fn reported_session(ecu: &mut SimEcu) -> u8 {
    let SimResponse::Positive(r) = ecu.request(&[0x22, 0xF1, 0x86]) else {
        panic!("F186 should be readable");
    };
    r[3]
}

/// A held session outlasts tS3_Server, through a snapshot taken long before its restore, until
/// the next request: that one is handled in the session, and the timer runs again from it.
#[test]
fn a_held_session_waits_for_the_next_request() {
    let (mut ecu, clock) = ecu_with_clock(config());
    enter(&mut ecu, Session::Extended);
    ecu.hold_session();
    clock.advance(ms(u64::from(DEFAULT_S3_SERVER_MS) * 3));
    ecu.check_timers();
    assert_eq!(ecu.session, Session::Extended);
    let mut ecu = SimEcu::restore(
        ecu.snapshot(),
        ManualClock::default(),
        ms(u64::from(DEFAULT_S3_SERVER_MS) * 3),
    )
    .expect("valid snapshot");
    assert_eq!(reported_session(&mut ecu), Session::Extended.code());
    // The read ended the hold: the timer runs from it as usual.
    assert!(!ecu.session_held);
    assert!(ecu.s3_deadline.is_some());
}

/// A hold does not bring back a session that timed out, and means nothing in the default one.
#[test]
fn a_hold_keeps_only_a_session_still_running() {
    let (mut ecu, clock) = ecu_with_clock(config());
    ecu.hold_session();
    assert!(!ecu.session_held);
    enter(&mut ecu, Session::Extended);
    clock.advance(ms(u64::from(DEFAULT_S3_SERVER_MS)));
    ecu.hold_session();
    assert!(!ecu.session_held);
    assert_eq!(ecu.session, Session::Default);
}

#[test]
fn a_non_default_session_falls_back_after_s3_without_requests() {
    let (mut ecu, clock) = ecu_with_clock(config());
    enter(&mut ecu, Session::Extended);
    unlock(&mut ecu);
    clock.advance(ms(u64::from(DEFAULT_S3_SERVER_MS) - 1));
    ecu.check_timers();
    assert_eq!(ecu.session, Session::Extended);
    clock.advance(ms(1));
    ecu.check_timers();
    assert_eq!(ecu.session, Session::Default);
    // Security is relocked with the session change.
    assert!(!ecu.security_unlocked);
    assert_eq!(reported_session(&mut ecu), Session::Default.code());
}

#[test]
fn every_request_restarts_s3() {
    let (mut ecu, clock) = ecu_with_clock(EcuConfig {
        s3_server_ms: Some(1_000),
        ..config()
    });
    enter(&mut ecu, Session::Extended);
    // TesterPresent, an unsupported service and a negative response all keep the session.
    for request in [&[0x3E, 0x00][..], &[0x85, 0x01], &[0x22, 0x12, 0x34]] {
        clock.advance(ms(900));
        ecu.request(request);
    }
    clock.advance(ms(900));
    assert_eq!(reported_session(&mut ecu), Session::Extended.code());
    // Suppressed TesterPresent too.
    clock.advance(ms(900));
    assert_eq!(ecu.request(&[0x3E, 0x80]), SimResponse::NoResponse);
    clock.advance(ms(999));
    ecu.check_timers();
    assert_eq!(ecu.session, Session::Extended);
    clock.advance(ms(1));
    ecu.check_timers();
    assert_eq!(ecu.session, Session::Default);
}

#[test]
fn s3_runs_from_when_the_response_goes_out() {
    let (mut ecu, clock) = ecu_with_clock(EcuConfig {
        s3_server_ms: Some(1_000),
        response_delay_ms: 300,
        ..config()
    });
    let exchange = ecu.exchange(Addressing::Physical, &[0x10, 0x03]);
    assert_eq!(exchange.delay_ms, 300);
    clock.advance(ms(1_299));
    ecu.check_timers();
    assert_eq!(ecu.session, Session::Extended);
    clock.advance(ms(1));
    ecu.check_timers();
    assert_eq!(ecu.session, Session::Default);
}

#[test]
fn requests_lost_before_the_ecu_do_not_restart_s3() {
    let (mut ecu, clock) = ecu_with_clock(EcuConfig {
        s3_server_ms: Some(1_000),
        ..config()
    });
    enter(&mut ecu, Session::Extended);
    clock.advance(ms(900));
    ecu.inject(Fault::BusError);
    assert_eq!(ecu.request(&[0x3E, 0x00]), SimResponse::NoResponse);
    clock.advance(ms(100));
    ecu.check_timers();
    assert_eq!(ecu.session, Session::Default);
}

#[test]
fn an_s3_timeout_interrupts_a_download() {
    let clock = ManualClock::default();
    let mut ecu = SimEcu::with_clock(config(), clock.clone());
    enter(&mut ecu, Session::Programming);
    unlock(&mut ecu);
    assert!(matches!(
        ecu.request(&[0x31, 0x01, 0xFF, 0x00]),
        SimResponse::Positive(_)
    ));
    assert!(matches!(
        ecu.request(&[0x34, 0x00, 0x44, 0, 0, 0, 0, 0, 0, 0, 4]),
        SimResponse::Positive(_)
    ));
    assert!(matches!(
        ecu.request(&[0x36, 0x01, 0xAA, 0xBB]),
        SimResponse::Positive(_)
    ));
    clock.advance(ms(u64::from(DEFAULT_S3_SERVER_MS)));
    ecu.check_timers();
    assert_eq!(ecu.session, Session::Default);
    assert_eq!(ecu.flash, FlashPhase::Interrupted { last_block: 1 });
}

#[test]
fn the_default_session_has_no_s3_timer() {
    let (mut ecu, clock) = ecu_with_clock(config());
    clock.advance(ms(60_000));
    assert_eq!(reported_session(&mut ecu), Session::Default.code());
}

/// Three false keys in a row, which start the security delay.
fn exceed_attempts(ecu: &mut SimEcu) {
    for _ in 0..MAX_SECURITY_ATTEMPTS {
        assert!(matches!(
            ecu.request(&[0x27, 0x01]),
            SimResponse::Positive(_)
        ));
        ecu.request(&[0x27, 0x02, 0, 0, 0, 0]);
    }
    assert!(ecu.security_delay_active());
}

#[test]
fn the_security_delay_ends_after_the_configured_time() {
    let (mut ecu, clock) = ecu_with_clock(EcuConfig {
        security_delay_ms: Some(2_000),
        ..config()
    });
    enter(&mut ecu, Session::Extended);
    exceed_attempts(&mut ecu);
    clock.advance(ms(1_000));
    assert_eq!(
        ecu.request(&[0x27, 0x01]),
        neg(0x27, Nrc::RequiredTimeDelayNotExpired)
    );
    clock.advance(ms(999));
    assert!(ecu.security_delay_active());
    clock.advance(ms(1));
    assert!(!ecu.security_delay_active());
    unlock(&mut ecu);
}

#[test]
fn the_default_security_delay_is_used_when_none_is_configured() {
    let (mut ecu, clock) = ecu_with_clock(config());
    enter(&mut ecu, Session::Extended);
    exceed_attempts(&mut ecu);
    clock.advance(ms(u64::from(DEFAULT_SECURITY_DELAY_MS) - 1));
    assert!(ecu.security_delay_active());
    clock.advance(ms(1));
    assert!(!ecu.security_delay_active());
}

#[test]
fn a_power_cycle_restarts_a_running_security_delay() {
    let (mut ecu, clock) = ecu_with_clock(EcuConfig {
        security_delay_ms: Some(2_000),
        ..config()
    });
    enter(&mut ecu, Session::Extended);
    exceed_attempts(&mut ecu);
    clock.advance(ms(1_500));
    assert!(matches!(
        ecu.request(&[0x11, 0x01]),
        SimResponse::Positive(_)
    ));
    clock.advance(ms(1_999));
    assert!(ecu.security_delay_active());
    clock.advance(ms(1));
    assert!(!ecu.security_delay_active());
}

#[test]
fn timer_settings_are_optional_in_json() {
    let config: EcuConfig = serde_json::from_str(
        r#"{"vin": "V", "part_number": "P", "sw_version": "S", "response_delay_ms": 0,
            "drop_at_block": null, "require_security_access": false,
            "require_gateway_auth": false, "fail_checksum": false}"#,
    )
    .expect("a configuration without timer settings parses");
    assert_eq!(
        (config.s3_server_ms, config.security_delay_ms),
        (None, None)
    );
}

#[test]
fn a_power_cycle_does_not_revive_a_security_delay_that_ran_out() {
    for request_while_off in [false, true] {
        let (mut ecu, clock) = ecu_with_clock(EcuConfig {
            security_delay_ms: Some(2_000),
            ..config()
        });
        enter(&mut ecu, Session::Extended);
        exceed_attempts(&mut ecu);
        ecu.inject(Fault::PowerLoss);
        // The delay restarts with the power loss and runs while the ECU is off.
        clock.advance(ms(2_500));
        if request_while_off {
            assert_eq!(ecu.request(&[0x3E, 0x00]), SimResponse::NoResponse);
        }
        ecu.reconnect();
        assert!(
            !ecu.security_delay_active(),
            "request while off: {request_while_off}"
        );
        enter(&mut ecu, Session::Extended);
        unlock(&mut ecu);
    }
}

#[test]
fn a_reconnect_restarts_a_security_delay_still_running() {
    let (mut ecu, clock) = ecu_with_clock(EcuConfig {
        security_delay_ms: Some(2_000),
        ..config()
    });
    enter(&mut ecu, Session::Extended);
    exceed_attempts(&mut ecu);
    clock.advance(ms(1_500));
    ecu.reconnect();
    clock.advance(ms(1_999));
    assert!(ecu.security_delay_active());
    clock.advance(ms(1));
    assert!(!ecu.security_delay_active());
}

#[test]
fn s3_runs_from_when_a_dropped_response_would_have_gone_out() {
    let (mut ecu, clock) = ecu_with_clock(EcuConfig {
        s3_server_ms: Some(1_000),
        ..config()
    });
    enter(&mut ecu, Session::Extended);
    ecu.inject(Fault::DelayResponse { ms: 4_000 });
    ecu.inject(Fault::DropResponse);
    assert_eq!(ecu.request(&[0x3E, 0x00]), SimResponse::NoResponse);
    clock.advance(ms(4_999));
    ecu.check_timers();
    assert_eq!(ecu.session, Session::Extended);
    clock.advance(ms(1));
    ecu.check_timers();
    assert_eq!(ecu.session, Session::Default);
}

#[test]
fn timers_do_not_overflow_at_the_end_of_time() {
    let (mut ecu, clock) = ecu_with_clock(config());
    clock.advance(Duration::MAX);
    // Starting either timer saturates instead of panicking; both then expire at once.
    enter(&mut ecu, Session::Extended);
    ecu.start_security_delay();
    ecu.check_timers();
    assert_eq!(ecu.session, Session::Default);
    assert!(!ecu.security_delay_active());
}

#[test]
fn s3_waits_for_a_delayed_response_overtaken_by_a_later_one() {
    let (mut ecu, clock) = ecu_with_clock(EcuConfig {
        s3_server_ms: Some(1_000),
        ..config()
    });
    enter(&mut ecu, Session::Extended);
    ecu.inject(Fault::DelayResponse { ms: 3_000 });
    assert_eq!(
        ecu.exchange(Addressing::Physical, &[0x3E, 0x00]).delay_ms,
        3_000
    );
    // An immediate response to a later request goes out first.
    assert_eq!(
        ecu.exchange(Addressing::Physical, &[0x3E, 0x00]).delay_ms,
        0
    );
    clock.advance(ms(3_999));
    ecu.check_timers();
    assert_eq!(ecu.session, Session::Extended);
    clock.advance(ms(1));
    ecu.check_timers();
    assert_eq!(ecu.session, Session::Default);
}

#[test]
fn a_delay_restarted_by_an_ecu_reset_runs_from_its_response() {
    let (mut ecu, clock) = ecu_with_clock(EcuConfig {
        security_delay_ms: Some(2_000),
        response_delay_ms: 500,
        ..config()
    });
    enter(&mut ecu, Session::Extended);
    exceed_attempts(&mut ecu);
    assert_eq!(
        ecu.exchange(Addressing::Physical, &[0x11, 0x01]).delay_ms,
        500
    );
    clock.advance(ms(2_499));
    assert!(ecu.security_delay_active());
    clock.advance(ms(1));
    assert!(!ecu.security_delay_active());
}

#[test]
fn a_delayed_reset_does_not_revive_a_delay_that_ends_before_its_response() {
    let (mut ecu, clock) = ecu_with_clock(EcuConfig {
        security_delay_ms: Some(2_000),
        response_delay_ms: 500,
        ..config()
    });
    enter(&mut ecu, Session::Extended);
    exceed_attempts(&mut ecu);
    // The delay ends at 2000 ms; the reset response goes out at 2400 ms.
    clock.advance(ms(1_900));
    ecu.exchange(Addressing::Physical, &[0x11, 0x01]);
    // Still running until its own end, then over and not restarted.
    clock.advance(ms(99));
    assert!(ecu.security_delay_active());
    clock.advance(ms(1));
    assert!(!ecu.security_delay_active());
    clock.advance(ms(500));
    assert!(!ecu.security_delay_active());
}

#[test]
fn responses_pending_at_a_power_loss_do_not_hold_a_later_session() {
    let (mut ecu, clock) = ecu_with_clock(EcuConfig {
        s3_server_ms: Some(1_000),
        ..config()
    });
    enter(&mut ecu, Session::Extended);
    ecu.inject(Fault::DelayResponse { ms: 10_000 });
    assert_eq!(
        ecu.exchange(Addressing::Physical, &[0x3E, 0x00]).delay_ms,
        10_000
    );
    ecu.inject(Fault::PowerLoss);
    ecu.reconnect();
    enter(&mut ecu, Session::Extended);
    clock.advance(ms(1_000));
    ecu.check_timers();
    assert_eq!(ecu.session, Session::Default);
}

#[test]
fn a_dropped_reset_response_still_times_the_restarted_delay() {
    let (mut ecu, clock) = ecu_with_clock(EcuConfig {
        security_delay_ms: Some(2_000),
        response_delay_ms: 500,
        ..config()
    });
    enter(&mut ecu, Session::Extended);
    exceed_attempts(&mut ecu);
    ecu.inject(Fault::DropResponse);
    assert_eq!(ecu.request(&[0x11, 0x01]), SimResponse::NoResponse);
    clock.advance(ms(2_499));
    assert!(ecu.security_delay_active());
    clock.advance(ms(1));
    assert!(!ecu.security_delay_active());
}

// ---------------------------------------------------------------- Startup after an ECUReset

#[test]
fn an_ecu_answers_nothing_while_starting_up_after_a_reset() {
    let (mut ecu, clock) = ecu_with_clock(EcuConfig {
        startup_ms: Some(300),
        ..config()
    });
    enter(&mut ecu, Session::Extended);
    // The reset itself is answered; the startup runs from its response.
    assert!(matches!(
        ecu.request(&[0x11, 0x01]),
        SimResponse::Positive(_)
    ));
    assert_eq!(ecu.power_cycles(), 1);
    clock.advance(ms(299));
    assert_eq!(ecu.request(&[0x22, 0xF1, 0x86]), SimResponse::NoResponse);
    clock.advance(ms(1));
    assert_eq!(reported_session(&mut ecu), 0x01);
}

#[test]
fn a_request_lost_during_the_startup_fires_no_armed_fault() {
    let (mut ecu, clock) = ecu_with_clock(EcuConfig {
        startup_ms: Some(100),
        ..config()
    });
    ecu.request(&[0x11, 0x01]);
    ecu.inject(Fault::BusError);
    assert_eq!(ecu.request(&[0x3E, 0x00]), SimResponse::NoResponse);
    assert_eq!(ecu.armed_faults(), &[Fault::BusError]);
    clock.advance(ms(100));
    // The armed fault is still there and now takes the next request.
    assert_eq!(ecu.request(&[0x3E, 0x00]), SimResponse::NoResponse);
    assert!(ecu.armed_faults().is_empty());
    assert!(matches!(
        ecu.request(&[0x3E, 0x00]),
        SimResponse::Positive(_)
    ));
}

#[test]
fn the_startup_runs_from_the_response_and_also_after_a_lost_one() {
    let (mut ecu, clock) = ecu_with_clock(EcuConfig {
        startup_ms: Some(100),
        response_delay_ms: 50,
        ..config()
    });
    ecu.inject(Fault::DropResponse);
    assert_eq!(ecu.request(&[0x11, 0x01]), SimResponse::NoResponse);
    // The response would go out after 50 ms, so the ECU is up 150 ms after the request.
    clock.advance(ms(149));
    assert_eq!(ecu.request(&[0x3E, 0x00]), SimResponse::NoResponse);
    clock.advance(ms(1));
    assert!(matches!(
        ecu.request(&[0x3E, 0x00]),
        SimResponse::Positive(_)
    ));
}

#[test]
fn no_startup_is_the_default_and_reconnect_starts_none() {
    let (mut ecu, _clock) = ecu_with_clock(config());
    ecu.request(&[0x11, 0x01]);
    assert!(matches!(
        ecu.request(&[0x3E, 0x00]),
        SimResponse::Positive(_)
    ));

    let (mut ecu, _clock) = ecu_with_clock(EcuConfig {
        startup_ms: Some(1_000),
        ..config()
    });
    ecu.inject(Fault::PowerLoss);
    ecu.reconnect();
    assert!(matches!(
        ecu.request(&[0x3E, 0x00]),
        SimResponse::Positive(_)
    ));
    // A reconnect ends a startup in progress.
    ecu.request(&[0x11, 0x01]);
    assert_eq!(ecu.request(&[0x3E, 0x00]), SimResponse::NoResponse);
    ecu.reconnect();
    assert!(matches!(
        ecu.request(&[0x3E, 0x00]),
        SimResponse::Positive(_)
    ));
}

#[test]
fn a_startup_in_progress_survives_a_snapshot() {
    let (mut ecu, clock) = ecu_with_clock(EcuConfig {
        startup_ms: Some(500),
        ..config()
    });
    ecu.request(&[0x11, 0x01]);
    clock.advance(ms(100));
    let snapshot = ecu.snapshot();
    let json = serde_json::to_string(&snapshot).unwrap();
    // A snapshot written before the field existed still reads.
    let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert!(value.as_object_mut().unwrap().contains_key("startup_left"));
    let snapshot: EcuSnapshot = serde_json::from_str(&json).unwrap();
    let clock = ManualClock::default();
    let mut restored = SimEcu::restore(snapshot, clock.clone(), ms(100)).unwrap();
    // 400 ms of the startup were left after the snapshot, 100 of them passed meanwhile.
    clock.advance(ms(299));
    assert_eq!(restored.request(&[0x3E, 0x00]), SimResponse::NoResponse);
    clock.advance(ms(1));
    assert!(matches!(
        restored.request(&[0x3E, 0x00]),
        SimResponse::Positive(_)
    ));
    value.as_object_mut().unwrap().remove("startup_left");
    let old: EcuSnapshot = serde_json::from_value(value).unwrap();
    SimEcu::restore(old, ManualClock::default(), ms(0)).unwrap();
}

#[test]
fn a_reset_with_response_pending_starts_up_after_the_chain() {
    let (mut ecu, clock) = ecu_with_clock(EcuConfig {
        startup_ms: Some(500),
        ..config()
    });
    ecu.inject(Fault::ResponsePending {
        count: 2,
        interval_ms: 1_000,
    });
    let exchange = ecu.exchange(Addressing::Physical, &[0x11, 0x01]);
    assert_eq!(exchange.delay_ms, 2_000);
    // The chain runs 2000 ms and the startup 500 ms after it; all requests in between are lost.
    for at in [100, 1_999, 2_499] {
        clock.advance(ms(at) - clock.now());
        assert_eq!(ecu.request(&[0x3E, 0x00]), SimResponse::NoResponse, "{at}");
    }
    clock.advance(ms(1));
    assert!(matches!(
        ecu.request(&[0x3E, 0x00]),
        SimResponse::Positive(_)
    ));
}

// ---------------------------------------------------------------- Snapshot and restore

/// Programming session, unlocked, two 2-byte blocks of a 6-byte download stored, on `clock`.
fn mid_download(clock: &ManualClock) -> SimEcu {
    let mut ecu = SimEcu::with_clock(config(), clock.clone());
    enter(&mut ecu, Session::Programming);
    unlock(&mut ecu);
    assert!(matches!(
        ecu.request(&[0x31, 0x01, 0xFF, 0x00]),
        SimResponse::Positive(_)
    ));
    assert!(matches!(
        ecu.request(&request_download(0, 6)),
        SimResponse::Positive(_)
    ));
    for (bsc, data) in [(1, [0xAA, 0xBB]), (2, [0xCC, 0xDD])] {
        assert!(matches!(
            ecu.request(&transfer(bsc, &data)),
            SimResponse::Positive(_)
        ));
    }
    ecu
}

/// A snapshot after a round trip through JSON, as another process would read it.
fn reread(snapshot: &EcuSnapshot) -> EcuSnapshot {
    serde_json::from_str(&serde_json::to_string(snapshot).expect("snapshot serializes"))
        .expect("snapshot deserializes")
}

#[test]
fn a_restored_ecu_continues_the_download() {
    let clock = ManualClock::default();
    let snapshot = reread(&mid_download(&clock).snapshot());

    // The new process's clock has its own origin.
    let later = ManualClock::default();
    later.advance(ms(60_000));
    let mut ecu = SimEcu::restore(snapshot, later, Duration::ZERO).expect("valid snapshot");
    assert_eq!(ecu.session, Session::Programming);
    assert!(ecu.security_unlocked);
    assert_eq!(ecu.flash, FlashPhase::Transferring { next_block: 3 });
    assert_eq!(ecu.image(), [0xAA, 0xBB, 0xCC, 0xDD]);
    // The block sequence counter goes on where it stopped, and the download completes.
    assert_eq!(ecu.request(&transfer(3, &[0xEE, 0xFF])), pos(&[0x76, 0x03]));
    assert_eq!(ecu.request(&[0x37]), pos(&[0x77]));
    assert_eq!(ecu.image(), [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]);
}

#[test]
fn time_between_snapshot_and_restore_counts_against_s3() {
    let clock = ManualClock::default();
    let mut ecu = mid_download(&clock);
    clock.advance(ms(1_000));
    let snapshot = ecu.snapshot();

    // Still within tS3_Server: the session goes on, and times out when the rest has passed.
    let later = ManualClock::default();
    let mut restored =
        SimEcu::restore(snapshot.clone(), later.clone(), ms(3_000)).expect("valid snapshot");
    assert_eq!(restored.session, Session::Programming);
    later.advance(ms(999));
    restored.check_timers();
    assert_eq!(restored.session, Session::Programming);
    later.advance(ms(1));
    restored.check_timers();
    assert_eq!(restored.session, Session::Default);
    assert_eq!(restored.flash, FlashPhase::Interrupted { last_block: 2 });

    // Past tS3_Server: the session has ended by the time the ECU is restored.
    let mut late =
        SimEcu::restore(snapshot, ManualClock::default(), ms(4_000)).expect("valid snapshot");
    assert_eq!(late.session, Session::Default);
    assert!(!late.security_unlocked);
    assert_eq!(reported_session(&mut late), 0x01);
    let SimResponse::Positive(state) = late.request(&[0x22, 0xFD, 0x00]) else {
        panic!("FD00 should be readable");
    };
    assert_eq!(
        state[3..8],
        FlashPhase::Interrupted { last_block: 2 }.encode()
    );
}

#[test]
fn a_restored_security_delay_runs_out_on_time() {
    let (mut ecu, clock) = ecu_with_clock(EcuConfig {
        security_delay_ms: Some(10_000),
        ..config()
    });
    enter(&mut ecu, Session::Extended);
    for _ in 0..MAX_SECURITY_ATTEMPTS {
        let _ = ecu.request(&[0x27, 0x01]);
        let _ = ecu.request(&[0x27, 0x02, 0, 0, 0, 0]);
    }
    assert!(ecu.security_delay_active());
    clock.advance(ms(4_000));
    let snapshot = reread(&ecu.snapshot());

    let later = ManualClock::default();
    let mut restored = SimEcu::restore(snapshot, later.clone(), ms(5_000)).expect("valid snapshot");
    assert!(restored.security_delay_active());
    later.advance(ms(1_000));
    assert!(!restored.security_delay_active());
}

#[test]
fn a_restored_ecu_keeps_its_faults_and_counters() {
    let (mut ecu, _clock) = ecu_with_clock(config());
    ecu.inject(Fault::DropResponse);
    ecu.reconnect();
    let snapshot = reread(&ecu.snapshot());
    let mut restored =
        SimEcu::restore(snapshot, ManualClock::default(), Duration::ZERO).expect("valid snapshot");
    assert_eq!(restored.power_cycles(), 1);
    // The armed fault still fires on the next request.
    assert_eq!(restored.request(&[0x3E, 0x00]), SimResponse::NoResponse);
    assert_eq!(restored.request(&[0x3E, 0x00]), pos(&[0x7E, 0x00]));
}

#[test]
fn restore_brings_back_every_field() {
    let clock = ManualClock::default();
    clock.advance(ms(1_000));
    let mut ecu = SimEcu::with_clock(config(), clock);
    // Every field away from its power-up value.
    ecu.config.drop_at_block = Some(9);
    ecu.session = Session::Programming;
    ecu.flash = FlashPhase::Transferring { next_block: 4 };
    ecu.security_unlocked = true;
    ecu.gateway_authenticated = true;
    ecu.dtcs.push(DtcRecord {
        dtc: 0x12_34_56,
        status: 0x01,
    });
    ecu.running_sw_version = "0043".into();
    ecu.pending_sw_version = Some("0044".into());
    ecu.seed_counter = 7;
    ecu.pending_seed = Some(0x1234);
    ecu.failed_attempts = 2;
    ecu.security_delay_until = Some(ms(9_000));
    ecu.s3_deadline = Some(ms(4_000));
    ecu.last_response_at = ms(1_500);
    ecu.download = Some(Download {
        start: 0x100,
        size: 0x40,
        received: 0x20,
        expected_bsc: 4,
        last_bsc: Some(3),
        last_len: 0x10,
        secured: true,
    });
    // As much as the download has received.
    ecu.image = vec![7; 0x20];
    ecu.silent = true;
    ecu.armed = vec![Fault::DropResponse, Fault::CorruptBlock { block: 5 }];
    ecu.armed_for_request = vec![RequestFault {
        prefix: vec![0x11],
        fault: Fault::DropResponse,
        matches_left: NonZeroU32::MIN,
    }];
    ecu.power_cycles = 3;
    let snapshot = ecu.snapshot();

    let mut restored = SimEcu::restore(reread(&snapshot), ManualClock::default(), Duration::ZERO)
        .expect("valid snapshot");
    let json = |snapshot: &EcuSnapshot| serde_json::to_string(snapshot).expect("serializes");
    assert_eq!(json(&restored.snapshot()), json(&snapshot));
    // The timers were recorded as the time left.
    assert_eq!(restored.s3_deadline, Some(ms(3_000)));
    assert_eq!(restored.security_delay_until, Some(ms(8_000)));
    assert_eq!(restored.last_response_at, ms(500));
}

#[test]
fn restore_refuses_a_snapshot_that_contradicts_itself() {
    let clock = ManualClock::default();
    let good = mid_download(&clock).snapshot();
    let restore = |snapshot: EcuSnapshot| {
        SimEcu::restore(snapshot, ManualClock::default(), Duration::ZERO).map(|_| ())
    };
    assert_eq!(restore(good.clone()), Ok(()));

    let mut short_image = good.clone();
    short_image.image.pop();
    let mut long_last_block = good.clone();
    long_last_block
        .download
        .as_mut()
        .expect("download")
        .last_len = 99;
    let mut past_the_end = good.clone();
    past_the_end.download.as_mut().expect("download").start = FLASH_SIZE - 1;
    let mut over_received = good.clone();
    over_received.download.as_mut().expect("download").received = 7;
    let mut no_download = good.clone();
    no_download.download = None;
    let mut last_block = good.clone();
    last_block.flash = FlashPhase::Transferring {
        next_block: u32::MAX,
    };
    let mut huge = good;
    huge.download = None;
    huge.flash = FlashPhase::Idle;
    huge.image = vec![0; FLASH_SIZE as usize + 1];
    for snapshot in [
        short_image,
        long_last_block,
        past_the_end,
        over_received,
        no_download,
        last_block,
        huge,
    ] {
        assert!(
            restore(snapshot.clone()).is_err(),
            "{:?}",
            snapshot.download
        );
    }
}

#[test]
fn response_pending_fault_precedes_the_response_with_nrc_78() {
    let mut ecu = SimEcu::new(EcuConfig {
        response_delay_ms: 20,
        ..config()
    });
    ecu.inject(Fault::ResponsePending {
        count: 3,
        interval_ms: 100,
    });
    // A functional request the ECU does not answer leaves the fault armed.
    assert_eq!(
        ecu.exchange(Addressing::Functional, &[0x22, 0xF1, 0xFF]),
        Exchange {
            reached: true,
            ..Exchange::none()
        }
    );
    let pending = |at| (at, vec![0x7F, 0x22, 0x78]);
    assert_eq!(
        ecu.exchange(Addressing::Physical, &[0x22, 0xF1, 0x90])
            .pending,
        [pending(20), pending(120), pending(220)]
    );
    // Once only.
    assert!(ecu.armed_faults().is_empty());
    assert_eq!(
        ecu.exchange(Addressing::Physical, &[0x3E, 0x00]),
        Exchange {
            response: pos(&[0x7E, 0x00]),
            delay_ms: 20,
            pending: Vec::new(),
            after: Vec::new(),
            reached: true,
        }
    );
}

#[test]
fn repeat_response_sends_the_next_final_response_a_second_time() {
    let mut ecu = SimEcu::new(EcuConfig {
        response_delay_ms: 20,
        ..config()
    });
    ecu.inject(Fault::RepeatResponse { interval_ms: 30 });
    // A request with no response leaves the fault armed.
    assert!(
        ecu.exchange(Addressing::Physical, &[0x3E, 0x80])
            .after
            .is_empty()
    );
    assert_eq!(
        ecu.armed_faults(),
        [Fault::RepeatResponse { interval_ms: 30 }]
    );
    let repeated = ecu.exchange(Addressing::Physical, &[0x3E, 0x00]);
    assert_eq!(repeated.response, pos(&[0x7E, 0x00]));
    assert_eq!(repeated.delay_ms, 20);
    assert_eq!(repeated.after, [(50, vec![0x7E, 0x00])]);
    // Once only.
    assert!(ecu.armed_faults().is_empty());
    assert!(
        ecu.exchange(Addressing::Physical, &[0x3E, 0x00])
            .after
            .is_empty()
    );
}

#[test]
fn repeat_response_follows_the_pendings_and_a_lost_response_keeps_it_armed() {
    let mut ecu = SimEcu::new(config());
    ecu.inject(Fault::ResponsePending {
        count: 1,
        interval_ms: 100,
    });
    ecu.inject(Fault::RepeatResponse { interval_ms: 10 });
    let exchange = ecu.exchange(Addressing::Physical, &[0x22, 0xF1, 0x90]);
    // The pending at the original delay, the response one interval later, the copy after it.
    assert_eq!(exchange.pending.len(), 1);
    assert_eq!(exchange.delay_ms, 100);
    assert_eq!(exchange.after.len(), 1);
    assert_eq!(exchange.after[0].0, 110);
    ecu.inject(Fault::RepeatResponse { interval_ms: 10 });
    ecu.inject(Fault::DropResponse);
    let dropped = ecu.exchange(Addressing::Physical, &[0x3E, 0x00]);
    assert!(dropped.after.is_empty());
    assert_eq!(
        ecu.armed_faults(),
        [Fault::RepeatResponse { interval_ms: 10 }]
    );
}

#[test]
fn repeat_response_is_serialized_in_snake_case() {
    let fault: Fault = serde_json::from_str(r#"{"repeat_response": {"interval_ms": 40}}"#).unwrap();
    assert_eq!(fault, Fault::RepeatResponse { interval_ms: 40 });
}

#[test]
fn response_pending_delays_the_response_and_s3() {
    let (mut ecu, clock) = ecu_with_clock(config());
    enter(&mut ecu, Session::Extended);
    ecu.inject(Fault::ResponsePending {
        count: 2,
        interval_ms: 1_000,
    });
    let exchange = ecu.exchange(Addressing::Physical, &[0x3E, 0x00]);
    assert_eq!(exchange.delay_ms, 2_000);
    assert_eq!(exchange.response, pos(&[0x7E, 0x00]));
    // tS3_Server runs from when the final response goes out.
    clock.advance(ms(2_000 + u64::from(DEFAULT_S3_SERVER_MS) - 1));
    ecu.check_timers();
    assert_eq!(ecu.session, Session::Extended);
    clock.advance(ms(1));
    ecu.check_timers();
    assert_eq!(ecu.session, Session::Default);
}

#[test]
fn a_dropped_response_still_follows_its_response_pending_messages() {
    let mut ecu = SimEcu::new(config());
    ecu.inject(Fault::ResponsePending {
        count: 1,
        interval_ms: 50,
    });
    ecu.inject(Fault::DropResponse);
    let exchange = ecu.exchange(Addressing::Physical, &[0x3E, 0x00]);
    assert_eq!(exchange.response, SimResponse::NoResponse);
    assert_eq!(exchange.pending, [(0, vec![0x7F, 0x3E, 0x78])]);
}

#[test]
fn a_suppressed_request_with_a_pending_fault_gets_its_final_response() {
    // After a response pending message the final response is owed whatever the suppress bit says
    // (clause 7.7.3.2); the positive response goes out last, with the bit cleared in its echo.
    let mut ecu = SimEcu::new(EcuConfig {
        response_delay_ms: 20,
        ..config()
    });
    ecu.inject(Fault::ResponsePending {
        count: 2,
        interval_ms: 100,
    });
    let exchange = ecu.exchange(Addressing::Physical, &[0x10, 0x83]);
    assert_eq!(
        exchange.response,
        pos(&[0x50, 0x03, 0x00, 0x32, 0x01, 0xF4])
    );
    assert_eq!(exchange.delay_ms, 220);
    assert_eq!(
        exchange.pending,
        [(20, vec![0x7F, 0x10, 0x78]), (120, vec![0x7F, 0x10, 0x78])]
    );
    assert_eq!(ecu.session, Session::Extended);
    assert!(ecu.armed_faults().is_empty());
    // A negative response is sent whatever the bit says, after the pending as well.
    ecu.inject(Fault::ResponsePending {
        count: 1,
        interval_ms: 100,
    });
    let exchange = ecu.exchange(Addressing::Physical, &[0x10, 0xFF]);
    assert_eq!(
        exchange.response,
        SimResponse::Negative {
            sid: 0x10,
            nrc: Nrc::SubFunctionNotSupported
        }
    );
    assert_eq!(exchange.pending.len(), 1);
    // Without the fault the bit suppresses as before, and a count of zero does not owe one.
    assert_eq!(
        ecu.exchange(Addressing::Physical, &[0x10, 0x81]).response,
        SimResponse::NoResponse
    );
    ecu.inject(Fault::ResponsePending {
        count: 0,
        interval_ms: 100,
    });
    assert_eq!(
        ecu.exchange(Addressing::Physical, &[0x10, 0x81]).response,
        SimResponse::NoResponse
    );
    // The zero-count fault waits for a request that is answered, and uses itself up there.
    assert!(
        ecu.exchange(Addressing::Physical, &[0x22, 0xF1, 0x90])
            .pending
            .is_empty()
    );
    // A service without a sub-function reads bit 7 as data, not as the suppress bit.
    ecu.inject(Fault::ResponsePending {
        count: 1,
        interval_ms: 100,
    });
    let exchange = ecu.exchange(Addressing::Physical, &[0x22, 0xF1, 0x90]);
    assert_eq!(exchange.pending.len(), 1);
}

#[test]
fn a_suppressed_request_owes_its_final_response_only_for_the_pending_fault_that_fires() {
    // The fault that fires is the first armed pending fault. A zero count first sends no
    // pending, so the request is not owed an answer and the bit suppresses it; the second
    // fault, which would owe one, does not fire on it.
    let mut ecu = SimEcu::new(config());
    ecu.inject(Fault::ResponsePending {
        count: 0,
        interval_ms: 100,
    });
    ecu.inject(Fault::ResponsePending {
        count: 2,
        interval_ms: 100,
    });
    let exchange = ecu.exchange(Addressing::Physical, &[0x10, 0x81]);
    assert_eq!(exchange.response, SimResponse::NoResponse);
    assert!(
        exchange.pending.is_empty(),
        "no positive response without a pending, and no pending without one"
    );
    assert_eq!(ecu.armed_faults().len(), 2, "neither fault fired");
    // The same request when the owing fault is first: pendings, then the positive response.
    let mut ecu = SimEcu::new(config());
    ecu.inject(Fault::ResponsePending {
        count: 2,
        interval_ms: 100,
    });
    ecu.inject(Fault::ResponsePending {
        count: 0,
        interval_ms: 100,
    });
    let exchange = ecu.exchange(Addressing::Physical, &[0x10, 0x81]);
    assert_eq!(exchange.pending.len(), 2);
    assert!(matches!(exchange.response, SimResponse::Positive(_)));
}

#[test]
fn response_pending_counts_are_capped_and_zero_sends_none() {
    let mut ecu = SimEcu::new(config());
    ecu.inject(Fault::ResponsePending {
        count: u32::MAX,
        interval_ms: 0,
    });
    let exchange = ecu.exchange(Addressing::Physical, &[0x3E, 0x00]);
    assert_eq!(exchange.pending.len(), MAX_RESPONSE_PENDING as usize);
    ecu.inject(Fault::ResponsePending {
        count: 0,
        interval_ms: 100,
    });
    let exchange = ecu.exchange(Addressing::Physical, &[0x3E, 0x00]);
    assert!(exchange.pending.is_empty());
    assert_eq!(exchange.delay_ms, 0);
    assert!(ecu.armed_faults().is_empty());
}

#[test]
fn response_pending_fault_parses_from_json() {
    let fault: Fault =
        serde_json::from_str(r#"{"response_pending": {"count": 2, "interval_ms": 300}}"#)
            .expect("fault should parse");
    assert_eq!(
        fault,
        Fault::ResponsePending {
            count: 2,
            interval_ms: 300
        }
    );
}

/// What [`SimEcu::faults_for_request`] lists for a fault waiting for its `matches_left`-th match.
fn waiting(prefix: &[u8], matches_left: u32, fault: Fault) -> RequestFault {
    RequestFault {
        prefix: prefix.to_vec(),
        fault,
        matches_left: NonZeroU32::new(matches_left).unwrap(),
    }
}

#[test]
fn a_fault_for_a_service_passes_other_services_by_and_fires_on_that_one() {
    let mut ecu = ecu();
    ecu.inject_for_service(0x11, Fault::DropResponse);
    assert_eq!(
        ecu.request(&[0x22, 0xF1, 0x86]),
        pos(&[0x62, 0xF1, 0x86, 0x01])
    );
    assert_eq!(
        ecu.faults_for_request(),
        [waiting(&[0x11], 1, Fault::DropResponse)]
    );
    // The reset takes effect although its response is lost.
    let cycles = ecu.power_cycles();
    assert_eq!(ecu.request(&[0x11, 0x01]), SimResponse::NoResponse);
    assert_eq!(ecu.power_cycles(), cycles + 1);
    assert!(ecu.faults_for_request().is_empty());
    assert!(ecu.armed_faults().is_empty());
}

#[test]
fn faults_for_the_same_service_all_fire_on_its_request() {
    let mut ecu = ecu();
    ecu.inject_for_service(
        0x11,
        Fault::NegativeResponse {
            nrc: Nrc::ConditionsNotCorrect,
        },
    );
    ecu.inject_for_service(0x11, Fault::DelayResponse { ms: 7 });
    ecu.request(&[0x22, 0xF1, 0x86]);
    // The reset is refused, without effect, and late.
    let cycles = ecu.power_cycles();
    let exchange = ecu.exchange(Addressing::Physical, &[0x11, 0x01]);
    assert_eq!(exchange.response, neg(0x11, Nrc::ConditionsNotCorrect));
    assert_eq!(exchange.delay_ms, 7);
    assert_eq!(ecu.power_cycles(), cycles);
    assert!(ecu.armed_faults().is_empty());
}

#[test]
fn a_power_loss_for_a_service_takes_the_ecu_off_when_that_request_arrives() {
    let mut ecu = ecu();
    ecu.inject_for_service(0x11, Fault::PowerLoss);
    assert_eq!(
        ecu.request(&[0x22, 0xF1, 0x86]),
        pos(&[0x62, 0xF1, 0x86, 0x01])
    );
    assert_eq!(ecu.request(&[0x11, 0x01]), SimResponse::NoResponse);
    assert_eq!(ecu.request(&[0x22, 0xF1, 0x86]), SimResponse::NoResponse);
    ecu.reconnect();
    assert_eq!(
        ecu.request(&[0x22, 0xF1, 0x86]),
        pos(&[0x62, 0xF1, 0x86, 0x01])
    );
}

#[test]
fn a_fault_for_a_service_keeps_waiting_through_a_request_lost_in_the_startup() {
    let (mut ecu, clock) = ecu_with_clock(EcuConfig {
        startup_ms: Some(100),
        ..config()
    });
    ecu.request(&[0x11, 0x01]);
    ecu.inject_for_service(0x11, Fault::DropResponse);
    // Lost while the ECU starts up: the fault waits on.
    assert_eq!(ecu.request(&[0x11, 0x01]), SimResponse::NoResponse);
    assert_eq!(
        ecu.faults_for_request(),
        [waiting(&[0x11], 1, Fault::DropResponse)]
    );
    clock.advance(ms(100));
    let cycles = ecu.power_cycles();
    assert_eq!(ecu.request(&[0x11, 0x01]), SimResponse::NoResponse);
    assert_eq!(ecu.power_cycles(), cycles + 1);
    assert!(ecu.faults_for_request().is_empty());
}

#[test]
fn a_fault_for_a_service_fires_ahead_of_one_armed_for_any_request() {
    let mut ecu = ecu();
    ecu.inject(Fault::NegativeResponse {
        nrc: Nrc::RequestOutOfRange,
    });
    ecu.inject_for_service(
        0x22,
        Fault::NegativeResponse {
            nrc: Nrc::ConditionsNotCorrect,
        },
    );
    assert_eq!(
        ecu.request(&[0x22, 0xF1, 0x86]),
        neg(0x22, Nrc::ConditionsNotCorrect)
    );
    // The fault armed for any request fires on the next one.
    assert_eq!(
        ecu.request(&[0x22, 0xF1, 0x86]),
        neg(0x22, Nrc::RequestOutOfRange)
    );
}

#[test]
fn a_snapshot_without_faults_for_a_request_still_reads() {
    let mut ecu = ecu();
    let json = serde_json::to_string(&ecu.snapshot()).unwrap();
    let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert!(
        value
            .as_object_mut()
            .unwrap()
            .remove("armed_for_request")
            .is_some()
    );
    let old: EcuSnapshot = serde_json::from_value(value).unwrap();
    let restored = SimEcu::restore(old, ManualClock::default(), ms(0)).unwrap();
    assert!(restored.faults_for_request().is_empty());
}

#[test]
fn a_request_lost_to_a_bus_error_leaves_the_fault_for_its_service_waiting() {
    let mut ecu = ecu();
    ecu.inject(Fault::BusError);
    ecu.inject_for_service(0x11, Fault::DropResponse);
    // The bus error loses the reset before it reaches the ECU: no reset, the fault waits on.
    let cycles = ecu.power_cycles();
    assert_eq!(ecu.request(&[0x11, 0x01]), SimResponse::NoResponse);
    assert_eq!(ecu.power_cycles(), cycles);
    assert_eq!(
        ecu.faults_for_request(),
        [waiting(&[0x11], 1, Fault::DropResponse)]
    );
    // A request of another service is answered as usual.
    assert_eq!(
        ecu.request(&[0x22, 0xF1, 0x86]),
        pos(&[0x62, 0xF1, 0x86, 0x01])
    );
    // The next reset takes effect and its response is lost.
    assert_eq!(ecu.request(&[0x11, 0x01]), SimResponse::NoResponse);
    assert_eq!(ecu.power_cycles(), cycles + 1);
    assert!(ecu.faults_for_request().is_empty());
}

#[test]
fn a_bus_error_for_a_service_loses_that_request() {
    let mut ecu = ecu();
    ecu.inject_for_service(0x11, Fault::BusError);
    let cycles = ecu.power_cycles();
    assert_eq!(ecu.request(&[0x11, 0x01]), SimResponse::NoResponse);
    assert_eq!(ecu.power_cycles(), cycles);
    assert!(ecu.armed_faults().is_empty());
}

#[test]
fn a_fault_for_a_request_passes_other_requests_of_its_service_by() {
    let mut ecu = ecu();
    ecu.inject_for_request(
        &[0x22, 0xF1, 0x86],
        Fault::NegativeResponse {
            nrc: Nrc::ConditionsNotCorrect,
        },
    );
    // A read of another DID passes it by.
    assert!(matches!(
        ecu.request(&[0x22, 0xF1, 0x90]),
        SimResponse::Positive(_)
    ));
    assert_eq!(ecu.faults_for_request().len(), 1);
    assert_eq!(
        ecu.request(&[0x22, 0xF1, 0x86]),
        neg(0x22, Nrc::ConditionsNotCorrect)
    );
    assert!(ecu.faults_for_request().is_empty());
    assert_eq!(
        ecu.request(&[0x22, 0xF1, 0x86]),
        pos(&[0x62, 0xF1, 0x86, 0x01])
    );
}

#[test]
fn a_fault_for_the_nth_request_lets_the_matches_before_it_through_and_is_then_spent() {
    let read = [0x22, 0xF1, 0x86];
    let mut ecu = ecu();
    ecu.inject_for_nth_request(
        &read,
        NonZeroU32::new(3).unwrap(),
        Fault::NegativeResponse {
            nrc: Nrc::ConditionsNotCorrect,
        },
    );
    assert_eq!(ecu.request(&read), pos(&[0x62, 0xF1, 0x86, 0x01]));
    // Requests that do not start with the prefix are not counted.
    assert!(matches!(
        ecu.request(&[0x22, 0xF1, 0x90]),
        SimResponse::Positive(_)
    ));
    assert!(matches!(
        ecu.request(&[0x3E, 0x00]),
        SimResponse::Positive(_)
    ));
    assert_eq!(
        ecu.faults_for_request()
            .iter()
            .map(|waiting| waiting.matches_left.get())
            .collect::<Vec<_>>(),
        [2]
    );
    assert_eq!(ecu.request(&read), pos(&[0x62, 0xF1, 0x86, 0x01]));
    assert!(ecu.armed_faults().is_empty());
    assert_eq!(ecu.request(&read), neg(0x22, Nrc::ConditionsNotCorrect));
    assert!(ecu.faults_for_request().is_empty());
    assert_eq!(ecu.request(&read), pos(&[0x62, 0xF1, 0x86, 0x01]));
}

#[test]
fn a_request_lost_to_a_bus_error_aimed_at_it_is_not_counted_for_the_nth_request() {
    let read = [0x22, 0xF1, 0x86];
    let mut ecu = ecu();
    ecu.inject_for_request(&[0x22], Fault::BusError);
    ecu.inject_for_nth_request(
        &read,
        NonZeroU32::new(2).unwrap(),
        Fault::NegativeResponse {
            nrc: Nrc::ConditionsNotCorrect,
        },
    );
    // The first request is lost, so it is not a match that reached the ECU.
    assert_eq!(ecu.request(&read), SimResponse::NoResponse);
    assert_eq!(
        ecu.faults_for_request(),
        [waiting(
            &read,
            2,
            Fault::NegativeResponse {
                nrc: Nrc::ConditionsNotCorrect
            }
        )]
    );
    assert_eq!(ecu.request(&read), pos(&[0x62, 0xF1, 0x86, 0x01]));
    assert_eq!(ecu.request(&read), neg(0x22, Nrc::ConditionsNotCorrect));
    assert_eq!(ecu.request(&read), pos(&[0x62, 0xF1, 0x86, 0x01]));
}

#[test]
fn a_request_lost_on_the_way_leaves_the_count_of_a_fault_for_the_nth_request_unchanged() {
    let n = NonZeroU32::new(2).unwrap();
    let still_waiting = |ecu: &SimEcu| ecu.faults_for_request().to_vec();
    let expected = [waiting(&[0x11], 2, Fault::DropResponse)];

    // Lost to a bus error armed by `inject`.
    let mut bus = ecu();
    bus.inject_for_nth_request(&[0x11], n, Fault::DropResponse);
    bus.inject(Fault::BusError);
    assert_eq!(bus.request(&[0x11, 0x01]), SimResponse::NoResponse);
    assert_eq!(still_waiting(&bus), expected);

    // Lost to a silent ECU.
    let mut off = ecu();
    off.inject(Fault::PowerLoss);
    off.inject_for_nth_request(&[0x11], n, Fault::DropResponse);
    assert_eq!(off.request(&[0x11, 0x01]), SimResponse::NoResponse);
    assert_eq!(still_waiting(&off), expected);

    // Lost while the ECU starts up after an ECUReset.
    let (mut starting, _clock) = ecu_with_clock(EcuConfig {
        startup_ms: Some(100),
        ..config()
    });
    starting.request(&[0x11, 0x01]);
    starting.inject_for_nth_request(&[0x11], n, Fault::DropResponse);
    assert_eq!(starting.request(&[0x11, 0x01]), SimResponse::NoResponse);
    assert_eq!(still_waiting(&starting), expected);
}

#[test]
fn faults_for_the_nth_request_on_overlapping_prefixes_each_count_on_their_own() {
    let read = [0x22, 0xF1, 0x86];
    let mut ecu = ecu();
    ecu.inject_for_nth_request(
        &[0x22],
        NonZeroU32::new(2).unwrap(),
        Fault::NegativeResponse {
            nrc: Nrc::ConditionsNotCorrect,
        },
    );
    ecu.inject_for_nth_request(
        &read,
        NonZeroU32::new(3).unwrap(),
        Fault::NegativeResponse {
            nrc: Nrc::RequestOutOfRange,
        },
    );
    assert_eq!(ecu.request(&read), pos(&[0x62, 0xF1, 0x86, 0x01]));
    // The second request of service 22 fires the first fault, and is the read's second match.
    assert_eq!(ecu.request(&read), neg(0x22, Nrc::ConditionsNotCorrect));
    // Another read does not match the second fault's prefix.
    assert!(matches!(
        ecu.request(&[0x22, 0xF1, 0x90]),
        SimResponse::Positive(_)
    ));
    assert_eq!(ecu.request(&read), neg(0x22, Nrc::RequestOutOfRange));
    assert!(ecu.faults_for_request().is_empty());
}

#[test]
fn a_fault_for_the_first_request_fires_as_inject_for_request_does() {
    let read = [0x22, 0xF1, 0x86];
    let mut ecu = ecu();
    ecu.inject_for_nth_request(&read, NonZeroU32::MIN, Fault::DropResponse);
    assert_eq!(ecu.request(&read), SimResponse::NoResponse);
    assert!(ecu.faults_for_request().is_empty());
    assert_eq!(ecu.request(&read), pos(&[0x62, 0xF1, 0x86, 0x01]));
}

#[test]
fn the_count_of_a_fault_for_the_nth_request_survives_a_serialized_snapshot() {
    let read = [0x22, 0xF1, 0x86];
    let mut ecu = ecu();
    ecu.inject_for_nth_request(
        &read,
        NonZeroU32::new(2).unwrap(),
        Fault::NegativeResponse {
            nrc: Nrc::RequestOutOfRange,
        },
    );
    assert_eq!(ecu.request(&read), pos(&[0x62, 0xF1, 0x86, 0x01]));
    // The serialized snapshot, as the state file keeps it, read by another ECU.
    let text = serde_json::to_string(&ecu.snapshot()).unwrap();
    let snapshot: EcuSnapshot = serde_json::from_str(&text).unwrap();
    let mut restored = SimEcu::restore(snapshot, ManualClock::default(), ms(0)).unwrap();
    assert_eq!(
        restored.faults_for_request(),
        [waiting(
            &read,
            1,
            Fault::NegativeResponse {
                nrc: Nrc::RequestOutOfRange
            }
        )]
    );
    assert_eq!(restored.request(&read), neg(0x22, Nrc::RequestOutOfRange));
    assert_eq!(restored.request(&read), pos(&[0x62, 0xF1, 0x86, 0x01]));
}

#[test]
fn the_battery_voltage_and_boot_time_dids_report_their_fixed_readings() {
    let mut ecu = ecu();
    assert_eq!(
        ecu.request(&[0x22, 0xFD, 0x04, 0xFD, 0x05]),
        SimResponse::Positive(vec![0x62, 0xFD, 0x04, 0x00, 0x7D, 0xFD, 0x05, 0x00, 0x2D])
    );
}

// ---------------------------------------------------------------- Configured DIDs

/// Both number forms in one file: R is read-only, C needs the extended session and the unlocked
/// level, L needs the extended session only, P is writable in every session without a level.
const DIDS_JSON: &str = r#"{
    "vin": "WVWZZZ1KZAW000001", "part_number": "1K0907115", "sw_version": "0042",
    "response_delay_ms": 0, "require_security_access": true, "require_gateway_auth": false,
    "fail_checksum": false,
    "security_key_mask": "0x3C3C3C3C",
    "dids": [
        {"did": "0x1200", "value": "010203"},
        {"did": 4609, "value": [0, 0, 0],
         "write": {"session": "extended", "security_level": 1}},
        {"did": "0x1202", "value": [9, 9], "write": {"session": "extended"}},
        {"did": "0x1203", "value": "AA", "write": {}}
    ]
}"#;

fn dids_config() -> EcuConfig {
    serde_json::from_str(DIDS_JSON).unwrap()
}

fn dids_ecu() -> SimEcu {
    SimEcu::new(dids_config())
}

fn write(did: u16, record: &[u8]) -> Vec<u8> {
    let [hi, lo] = did.to_be_bytes();
    let mut m = vec![0x2E, hi, lo];
    m.extend_from_slice(record);
    m
}

fn read(ecu: &mut SimEcu, did: u16) -> SimResponse {
    let [hi, lo] = did.to_be_bytes();
    ecu.request(&[0x22, hi, lo])
}

fn wrote(did: u16) -> SimResponse {
    let [hi, lo] = did.to_be_bytes();
    pos(&[0x6E, hi, lo])
}

#[test]
fn configured_dids_parse_in_both_number_forms_to_the_same_config() {
    // D1: a configuration without the new fields keeps the fixed behaviour.
    let old = r#"{"vin": "WVWZZZ1KZAW000001", "part_number": "P", "sw_version": "1",
        "response_delay_ms": 0, "require_security_access": false, "require_gateway_auth": false,
        "fail_checksum": false}"#;
    let old: EcuConfig = serde_json::from_str(old).unwrap();
    assert!(old.dids.is_empty());
    assert_eq!(old.security_key_mask, None);
    assert_eq!(old.key_for_seed(0x1), 0x1 ^ SECURITY_KEY_MASK);

    let c = dids_config();
    assert_eq!(c.security_key_mask, Some(0x3C3C_3C3C));
    assert_eq!(c.dids[0].did, 0x1200);
    assert_eq!(c.dids[0].value, [1, 2, 3]);
    assert_eq!(c.dids[1].did, 0x1201);
    assert_eq!(c.dids[3].value, [0xAA]);
    let numeric = DIDS_JSON
        .replace("\"0x3C3C3C3C\"", "1010580540")
        .replace("\"0x1200\"", "4608")
        .replace("\"010203\"", "[1, 2, 3]");
    let n: EcuConfig = serde_json::from_str(&numeric).unwrap();
    assert_eq!(n.security_key_mask, c.security_key_mask);
    assert_eq!(n.dids, c.dids);
    // The serialized form is numbers and byte arrays, and reads back the same.
    let json = serde_json::to_value(&c).unwrap();
    assert_eq!(json["dids"][0]["did"], 0x1200);
    assert_eq!(json["dids"][0]["value"], serde_json::json!([1, 2, 3]));
    assert_eq!(json["dids"][1]["write"]["session"], "extended");
    let back: EcuConfig = serde_json::from_value(json).unwrap();
    assert_eq!(back.dids, c.dids);
    assert_eq!(back.security_key_mask, c.security_key_mask);
}

#[test]
fn malformed_hex_in_a_configuration_is_refused() {
    for (from, to) in [
        ("\"0x1200\"", "\"1200\""),
        ("\"0x1200\"", "\"0x12G0\""),
        ("\"0x1200\"", "\"0x\""),
        ("\"0x1200\"", "\"0x10000\""),
        ("\"0x1200\"", "70000"),
        ("\"0x1200\"", "-1"),
        ("\"010203\"", "\"01020\""),
        ("\"010203\"", "\"01 02 03\""),
        ("\"010203\"", "\"0102zz\""),
        ("\"010203\"", "[256]"),
        ("\"0x3C3C3C3C\"", "\"0x100000000\""),
        ("\"0x3C3C3C3C\"", "\"3C3C3C3C\""),
        ("\"session\": \"extended\"", "\"session\": \"Extended\""),
    ] {
        let json = DIDS_JSON.replacen(from, to, 1);
        assert!(
            serde_json::from_str::<EcuConfig>(&json).is_err(),
            "{from} -> {to}"
        );
    }
    let err = serde_json::from_str::<EcuConfig>(&DIDS_JSON.replacen("\"010203\"", "\"01020\"", 1))
        .unwrap_err();
    assert!(err.to_string().contains("hex digits"), "{err}");
}

#[test]
fn configured_dids_are_read_with_the_builtin_ones() {
    // D2
    let mut ecu = dids_ecu();
    assert_eq!(read(&mut ecu, 0x1200), pos(&[0x62, 0x12, 0x00, 1, 2, 3]));
    assert_eq!(ecu.request(&[0x22, 0xF1, 0x90, 0x12, 0x02]), {
        let mut r = vec![0x62, 0xF1, 0x90];
        r.extend_from_slice(b"WVWZZZ1KZAW000001");
        r.extend_from_slice(&[0x12, 0x02, 9, 9]);
        pos(&r)
    });
    assert_eq!(read(&mut ecu, 0x1299), neg(0x22, Nrc::RequestOutOfRange));
}

#[test]
fn a_configured_did_is_written_in_its_session_after_unlock_and_kept() {
    // D3
    let mut ecu = dids_ecu();
    enter(&mut ecu, Session::Extended);
    unlock(&mut ecu);
    assert_eq!(ecu.request(&write(0x1201, &[7, 8, 9])), wrote(0x1201));
    assert_eq!(read(&mut ecu, 0x1201), pos(&[0x62, 0x12, 0x01, 7, 8, 9]));
    assert_eq!(ecu.request(&[0x11, 0x01]), pos(&[0x51, 0x01]));
    ecu.reconnect();
    assert_eq!(read(&mut ecu, 0x1201), pos(&[0x62, 0x12, 0x01, 7, 8, 9]));
}

#[test]
fn a_write_outside_the_configured_session_is_out_of_range() {
    // D4
    let mut ecu = dids_ecu();
    let w = write(0x1201, &[7, 8, 9]);
    assert_eq!(ecu.request(&w), neg(0x2E, Nrc::RequestOutOfRange));
    enter(&mut ecu, Session::Programming);
    unlock(&mut ecu);
    assert_eq!(ecu.request(&w), neg(0x2E, Nrc::RequestOutOfRange));
    assert_eq!(read(&mut ecu, 0x1201), pos(&[0x62, 0x12, 0x01, 0, 0, 0]));
}

#[test]
fn a_locked_write_is_denied_again_after_a_relock() {
    // D5
    let mut ecu = dids_ecu();
    let w = write(0x1201, &[7, 8, 9]);
    enter(&mut ecu, Session::Extended);
    assert_eq!(ecu.request(&w), neg(0x2E, Nrc::SecurityAccessDenied));
    unlock(&mut ecu);
    enter(&mut ecu, Session::Extended);
    assert_eq!(ecu.request(&w), neg(0x2E, Nrc::SecurityAccessDenied));
    assert_eq!(read(&mut ecu, 0x1201), pos(&[0x62, 0x12, 0x01, 0, 0, 0]));
}

#[test]
fn the_length_is_judged_before_security() {
    // D6
    let mut ecu = dids_ecu();
    enter(&mut ecu, Session::Extended);
    for m in [write(0x1201, &[1, 2]), write(0x1201, &[1, 2, 3, 4])] {
        assert_eq!(
            ecu.request(&m),
            neg(0x2E, Nrc::IncorrectMessageLengthOrInvalidFormat)
        );
    }
    // A request with a DID and no record is too short for the service.
    assert_eq!(
        ecu.request(&[0x2E, 0x12, 0x01]),
        neg(0x2E, Nrc::IncorrectMessageLengthOrInvalidFormat)
    );
}

#[test]
fn read_only_unknown_and_builtin_dids_are_not_writable() {
    // D7
    let mut ecu = dids_ecu();
    enter(&mut ecu, Session::Extended);
    unlock(&mut ecu);
    for m in [
        write(0x1200, &[1, 2, 3]),
        write(0x1299, &[1]),
        write(0xF187, b"12345678901"),
    ] {
        assert_eq!(ecu.request(&m), neg(0x2E, Nrc::RequestOutOfRange));
    }
    assert_eq!(
        ecu.request_with(Addressing::Functional, &write(0x1200, &[1, 2, 3])),
        SimResponse::NoResponse
    );
    assert_eq!(read(&mut ecu, 0x1200), pos(&[0x62, 0x12, 0x00, 1, 2, 3]));
}

#[test]
fn a_did_without_a_level_needs_no_unlock() {
    // D8
    let mut ecu = dids_ecu();
    assert_eq!(
        ecu.request(&write(0x1202, &[1, 1])),
        neg(0x2E, Nrc::RequestOutOfRange)
    );
    enter(&mut ecu, Session::Extended);
    assert_eq!(ecu.request(&write(0x1202, &[1, 1])), wrote(0x1202));
    // P has no session and no level: any session, never locked.
    let mut ecu = dids_ecu();
    assert_eq!(ecu.request(&write(0x1203, &[0x55])), wrote(0x1203));
}

#[test]
fn a_dids_own_level_decides_whatever_the_ecu_flag_says() {
    // D9 (ADR-482)
    let mut c = dids_config();
    c.require_security_access = false;
    let mut ecu = SimEcu::new(c);
    enter(&mut ecu, Session::Extended);
    assert_eq!(
        ecu.request(&write(0x1201, &[7, 8, 9])),
        neg(0x2E, Nrc::SecurityAccessDenied)
    );
    unlock(&mut ecu);
    assert_eq!(ecu.request(&write(0x1201, &[7, 8, 9])), wrote(0x1201));
    // The flag keeps gating only the built-in services: the VIN needs no unlock here.
    let mut c = dids_config();
    c.require_security_access = false;
    let mut ecu = SimEcu::new(c);
    enter(&mut ecu, Session::Extended);
    assert_eq!(
        ecu.request(&write(0xF190, b"WVWZZZ1KZAW000002")),
        wrote(0xF190)
    );
}

#[test]
fn gateway_authentication_is_judged_before_a_configured_write() {
    // D10
    let mut c = dids_config();
    c.require_gateway_auth = true;
    let mut ecu = SimEcu::new(c);
    enter(&mut ecu, Session::Extended);
    assert_eq!(
        ecu.request(&write(0x1201, &[7, 8, 9])),
        neg(0x2E, Nrc::AuthenticationRequired)
    );
    assert_eq!(
        ecu.request(&write(0x1299, &[7])),
        neg(0x2E, Nrc::AuthenticationRequired)
    );
}

#[test]
fn the_key_mask_is_configurable() {
    // D11: the fixture's mask 3C3C3C3C unlocks; the default mask's key does not.
    let mut ecu = dids_ecu();
    enter(&mut ecu, Session::Extended);
    let SimResponse::Positive(seed) = ecu.request(&[0x27, 0x01]) else {
        panic!("requestSeed failed");
    };
    let seed = u32::from_be_bytes([seed[2], seed[3], seed[4], seed[5]]);
    assert_eq!(ecu.key_for_seed(seed), seed ^ 0x3C3C_3C3C);
    let wrong = (seed ^ SECURITY_KEY_MASK).to_be_bytes();
    assert_eq!(
        ecu.request(&[0x27, 0x02, wrong[0], wrong[1], wrong[2], wrong[3]]),
        neg(0x27, Nrc::InvalidKey)
    );
    unlock(&mut ecu);
    assert!(ecu.security_unlocked);
}

#[test]
fn validate_refuses_bad_configured_dids_and_new_does_not_panic() {
    // D12
    let with = |d: DidConfig| EcuConfig {
        dids: vec![d],
        ..config()
    };
    let did = |did: u16, value: Vec<u8>, write: Option<DidWrite>| DidConfig { did, value, write };
    let w = |session, security_level| {
        Some(DidWrite {
            session,
            security_level,
        })
    };
    with(did(0x1200, vec![1], None)).validate().unwrap();
    with(did(0x1200, vec![1], w(Some(Session::Extended), Some(1))))
        .validate()
        .unwrap();
    for built_in in [
        DID_ACTIVE_DIAGNOSTIC_SESSION,
        DID_SPARE_PART_NUMBER,
        DID_SOFTWARE_VERSION,
        DID_VIN,
        DID_FLASH_STATE,
        DID_POWER_CYCLES,
        DID_BATTERY_VOLTAGE,
        DID_BOOT_TIME,
        DID_EXTERNAL_SUPPLY,
        DID_IGNITION,
    ] {
        assert!(with(did(built_in, vec![1], None)).validate().is_err());
    }
    let dup = EcuConfig {
        dids: vec![did(0x1200, vec![1], None), did(0x1200, vec![2], None)],
        ..config()
    };
    assert!(dup.validate().unwrap_err().contains("more than once"));
    assert!(with(did(0x1200, vec![], None)).validate().is_err());
    assert!(
        with(did(0x1200, vec![0; MAX_RESPONSE_LENGTH - 2], None))
            .validate()
            .is_err()
    );
    with(did(0x1200, vec![0; MAX_RESPONSE_LENGTH - 3], None))
        .validate()
        .unwrap();
    assert!(
        with(did(0x1200, vec![1], w(None, Some(2))))
            .validate()
            .is_err()
    );
    assert!(
        with(did(0x1200, vec![1], w(Some(Session::Default), Some(1))))
            .validate()
            .is_err()
    );
    // Every session (absent) includes the default one, so a level needs a session named.
    assert!(
        with(did(0x1200, vec![1], w(None, Some(1))))
            .validate()
            .is_err()
    );
    with(did(0x1200, vec![1], w(Some(Session::Default), None)))
        .validate()
        .unwrap();
    // An unvalidated configuration builds: the built-in wins, the first duplicate wins.
    let mut ecu = SimEcu::new(EcuConfig {
        dids: vec![
            did(DID_VIN, vec![1], w(None, None)),
            did(0x1200, vec![1], None),
            did(0x1200, vec![2], None),
        ],
        ..config()
    });
    assert_eq!(read(&mut ecu, 0x1200), pos(&[0x62, 0x12, 0x00, 1]));
    let SimResponse::Positive(vin) = read(&mut ecu, DID_VIN) else {
        panic!("VIN read failed");
    };
    assert_eq!(&vin[3..], b"WVWZZZ1KZAW000001");
    enter(&mut ecu, Session::Extended);
    unlock(&mut ecu);
    assert_eq!(
        ecu.request(&write(DID_VIN, &[1])),
        neg(0x2E, Nrc::IncorrectMessageLengthOrInvalidFormat)
    );
}

#[test]
fn a_snapshot_keeps_a_written_value_and_the_mask() {
    // D14
    let mut ecu = dids_ecu();
    enter(&mut ecu, Session::Extended);
    unlock(&mut ecu);
    assert_eq!(ecu.request(&write(0x1201, &[7, 8, 9])), wrote(0x1201));
    let json = serde_json::to_string(&ecu.snapshot()).unwrap();
    let snapshot: EcuSnapshot = serde_json::from_str(&json).unwrap();
    let mut restored = SimEcu::restore(snapshot, ManualClock::default(), ms(0)).unwrap();
    assert_eq!(
        read(&mut restored, 0x1201),
        pos(&[0x62, 0x12, 0x01, 7, 8, 9])
    );
    assert_eq!(restored.key_for_seed(1), 1 ^ 0x3C3C_3C3C);
    assert_eq!(restored.config.dids[1].write, dids_config().dids[1].write);
}

#[test]
fn faults_act_on_a_configured_write_as_on_any_request() {
    // D16
    let mut ecu = dids_ecu();
    enter(&mut ecu, Session::Extended);
    unlock(&mut ecu);
    ecu.inject(Fault::DropResponse);
    assert_eq!(
        ecu.request(&write(0x1201, &[7, 8, 9])),
        SimResponse::NoResponse
    );
    assert_eq!(read(&mut ecu, 0x1201), pos(&[0x62, 0x12, 0x01, 7, 8, 9]));
    ecu.inject(Fault::NegativeResponse {
        nrc: Nrc::ConditionsNotCorrect,
    });
    assert_eq!(
        ecu.request(&write(0x1201, &[1, 1, 1])),
        neg(0x2E, Nrc::ConditionsNotCorrect)
    );
    assert_eq!(read(&mut ecu, 0x1201), pos(&[0x62, 0x12, 0x01, 7, 8, 9]));
}

// ---------------------------------------------------------------- 0x2F (12.2)

const IO_JSON: &str = r#"{
    "vin": "NGRSIMECU00000001", "part_number": "P", "sw_version": "S",
    "response_delay_ms": 0, "require_security_access": false,
    "require_gateway_auth": false, "fail_checksum": false,
    "io_controls": [
        {"did": "0x2000", "value": "1020", "default_state": "AABB"},
        {"did": "0x2001", "value": "00", "security_level": 1},
        {"did": "0x2002", "value": [1, 2, 3], "default_state": "F0F1F2",
         "parameters": [8, 4, 12]},
        {"did": "0x2003", "value": "05", "time_limit_ms": 1000}
    ]
}"#;

fn io_config() -> EcuConfig {
    serde_json::from_str(IO_JSON).unwrap()
}

/// An ECU with the IO control items of [`IO_JSON`], in the extended session.
fn io_ecu() -> (SimEcu, ManualClock) {
    let (mut ecu, clock) = ecu_with_clock(io_config());
    enter(&mut ecu, Session::Extended);
    (ecu, clock)
}

/// An InputOutputControlByIdentifier request; `rest` is the controlState and the mask.
fn io(did: u16, parameter: u8, rest: &[u8]) -> Vec<u8> {
    let [hi, lo] = did.to_be_bytes();
    let mut m = vec![0x2F, hi, lo, parameter];
    m.extend_from_slice(rest);
    m
}

fn io_done(did: u16, parameter: u8, state: &[u8]) -> SimResponse {
    let [hi, lo] = did.to_be_bytes();
    let mut m = vec![0x6F, hi, lo, parameter];
    m.extend_from_slice(state);
    SimResponse::Positive(m)
}

/// Asserts the state ReadDataByIdentifier reports for `did`.
#[track_caller]
fn assert_state(ecu: &mut SimEcu, did: u16, state: &[u8]) {
    let [hi, lo] = did.to_be_bytes();
    let mut expected = vec![0x62, hi, lo];
    expected.extend_from_slice(state);
    assert_eq!(read(ecu, did), SimResponse::Positive(expected));
}

/// Takes control of the unsecured item 0x2000 and, after unlocking, the secured 0x2001.
fn control_an_unsecured_and_a_secured_item(ecu: &mut SimEcu) {
    unlock(ecu);
    assert_eq!(
        ecu.request(&io(0x2000, 0x03, &[0x55, 0x66])),
        io_done(0x2000, 0x03, &[0x55, 0x66])
    );
    assert_eq!(
        ecu.request(&io(0x2001, 0x03, &[0x77])),
        io_done(0x2001, 0x03, &[0x77])
    );
}

#[test]
fn each_control_parameter_sets_the_state_and_return_control_ends_it() {
    let (mut ecu, _clock) = io_ecu();
    assert_state(&mut ecu, 0x2000, &[0x10, 0x20]);
    assert_eq!(
        ecu.request(&io(0x2000, 0x01, &[])),
        io_done(0x2000, 0x01, &[0xAA, 0xBB])
    );
    assert_state(&mut ecu, 0x2000, &[0xAA, 0xBB]);
    assert_eq!(
        ecu.request(&io(0x2000, 0x03, &[0x55, 0x66])),
        io_done(0x2000, 0x03, &[0x55, 0x66])
    );
    assert_state(&mut ecu, 0x2000, &[0x55, 0x66]);
    assert_eq!(
        ecu.request(&io(0x2000, 0x00, &[])),
        io_done(0x2000, 0x00, &[0x10, 0x20])
    );
    assert_state(&mut ecu, 0x2000, &[0x10, 0x20]);
    // Returning control that no tester holds succeeds too.
    assert_eq!(
        ecu.request(&io(0x2000, 0x00, &[])),
        io_done(0x2000, 0x00, &[0x10, 0x20])
    );
}

#[test]
fn a_frozen_state_stays_when_the_ecus_own_state_changes() {
    let (mut ecu, _clock) = io_ecu();
    assert_eq!(
        ecu.request(&io(0x2000, 0x02, &[])),
        io_done(0x2000, 0x02, &[0x10, 0x20])
    );
    ecu.config.io_controls[0].value = vec![0x11, 0x21];
    assert_state(&mut ecu, 0x2000, &[0x10, 0x20]);
    assert_eq!(
        ecu.request(&io(0x2000, 0x00, &[])),
        io_done(0x2000, 0x00, &[0x11, 0x21])
    );
}

#[test]
fn reset_to_default_without_a_default_state_uses_the_ecus_value() {
    let (mut ecu, _clock) = io_ecu();
    assert_eq!(
        ecu.request(&io(0x2003, 0x03, &[0x09])),
        io_done(0x2003, 0x03, &[0x09])
    );
    assert_eq!(
        ecu.request(&io(0x2003, 0x01, &[])),
        io_done(0x2003, 0x01, &[0x05])
    );
}

#[test]
fn the_control_enable_mask_selects_parameters() {
    // 0x2002 has parameters of 8, 4 and 12 bits: mask bits 80, 40 and 20.
    let (mut ecu, _clock) = io_ecu();
    // Only the middle parameter, the upper half of the second byte.
    assert_eq!(
        ecu.request(&io(0x2002, 0x03, &[0xFF, 0xFF, 0xFF, 0x40])),
        io_done(0x2002, 0x03, &[0x01, 0xF2, 0x03])
    );
    // The first parameter as well; the middle one stays controlled.
    assert_eq!(
        ecu.request(&io(0x2002, 0x01, &[0x80])),
        io_done(0x2002, 0x01, &[0xF0, 0xF2, 0x03])
    );
    // The last one is still the ECU's.
    ecu.config.io_controls[2].value = vec![0x0A, 0x0B, 0x0C];
    assert_state(&mut ecu, 0x2002, &[0xF0, 0xFB, 0x0C]);
    // Freezing it keeps what the ECU gives now and leaves the others as held.
    assert_eq!(
        ecu.request(&io(0x2002, 0x02, &[0x20])),
        io_done(0x2002, 0x02, &[0xF0, 0xFB, 0x0C])
    );
    ecu.config.io_controls[2].value = vec![1, 2, 3];
    assert_state(&mut ecu, 0x2002, &[0xF0, 0xFB, 0x0C]);
    // Returning one parameter leaves the others controlled.
    assert_eq!(
        ecu.request(&io(0x2002, 0x00, &[0x40])),
        io_done(0x2002, 0x00, &[0xF0, 0x0B, 0x0C])
    );
    // All ones returns everything, the bits with no parameter included.
    assert_eq!(
        ecu.request(&io(0x2002, 0x00, &[0xFF])),
        io_done(0x2002, 0x00, &[1, 2, 3])
    );
}

#[test]
fn io_control_is_refused_outside_the_extended_session() {
    let (mut ecu, _clock) = ecu_with_clock(io_config());
    for session in [Session::Default, Session::Programming] {
        enter(&mut ecu, session);
        assert_eq!(
            ecu.request(&io(0x2000, 0x03, &[0, 0])),
            neg(0x2F, Nrc::ServiceNotSupportedInActiveSession)
        );
        assert_state(&mut ecu, 0x2000, &[0x10, 0x20]);
    }
}

#[test]
fn io_control_checks_run_in_the_order_of_clause_12_2() {
    let (mut ecu, _clock) = io_ecu();
    let length = neg(0x2F, Nrc::IncorrectMessageLengthOrInvalidFormat);
    let range = neg(0x2F, Nrc::RequestOutOfRange);
    let security = neg(0x2F, Nrc::SecurityAccessDenied);
    for (request, expected) in [
        // Too short, whatever the DID.
        (vec![0x2F, 0x99, 0x99], &length),
        // An unknown, a built-in DID and a reserved parameter come before the total length.
        (io(0x9999, 0x03, &[]), &range),
        (io(DID_VIN, 0x00, &[]), &range),
        (io(0x2000, 0x04, &[1, 2, 3]), &range),
        // controlState missing, one too many, and one where none belongs.
        (io(0x2000, 0x03, &[1]), &length),
        (io(0x2000, 0x03, &[1, 2, 3]), &length),
        (io(0x2000, 0x01, &[1]), &length),
        // An item with parameters needs its mask.
        (io(0x2002, 0x00, &[]), &length),
        (io(0x2002, 0x03, &[1, 2, 3]), &length),
        // A mask that selects no parameter.
        (io(0x2002, 0x00, &[0x1F]), &range),
        // Length comes before security, security applies to every parameter.
        (io(0x2001, 0x03, &[]), &length),
        (io(0x2001, 0x03, &[1]), &security),
        (io(0x2001, 0x00, &[]), &security),
    ] {
        assert_eq!(&ecu.request(&request), expected, "{request:02X?}");
    }
    assert_state(&mut ecu, 0x2001, &[0x00]);
}

#[test]
fn gateway_authentication_is_judged_before_the_session_for_io_control() {
    let mut ecu = SimEcu::new(EcuConfig {
        require_gateway_auth: true,
        ..io_config()
    });
    assert_eq!(
        ecu.request(&io(0x2000, 0x00, &[])),
        neg(0x2F, Nrc::AuthenticationRequired)
    );
}

#[test]
fn a_change_to_a_session_without_io_control_returns_every_item() {
    for session in [Session::Default, Session::Programming] {
        let (mut ecu, _clock) = io_ecu();
        control_an_unsecured_and_a_secured_item(&mut ecu);
        enter(&mut ecu, session);
        assert_state(&mut ecu, 0x2000, &[0x10, 0x20]);
        assert_state(&mut ecu, 0x2001, &[0x00]);
        // It does not come back with the session.
        enter(&mut ecu, Session::Extended);
        assert_state(&mut ecu, 0x2000, &[0x10, 0x20]);
    }
}

#[test]
fn a_restart_of_the_extended_session_returns_only_the_secured_items() {
    let (mut ecu, _clock) = io_ecu();
    control_an_unsecured_and_a_secured_item(&mut ecu);
    enter(&mut ecu, Session::Extended);
    assert_state(&mut ecu, 0x2000, &[0x55, 0x66]);
    assert_state(&mut ecu, 0x2001, &[0x00]);
}

#[test]
fn an_s3_timeout_returns_every_item() {
    let (mut ecu, clock) = io_ecu();
    control_an_unsecured_and_a_secured_item(&mut ecu);
    clock.advance(ms(u64::from(DEFAULT_S3_SERVER_MS)));
    assert_state(&mut ecu, 0x2000, &[0x10, 0x20]);
    assert_state(&mut ecu, 0x2001, &[0x00]);
}

#[test]
fn a_power_cycle_returns_every_item() {
    for end in [
        |ecu: &mut SimEcu| assert_eq!(ecu.request(&[0x11, 0x01]), pos(&[0x51, 0x01])),
        |ecu: &mut SimEcu| {
            ecu.inject(Fault::PowerLoss);
            ecu.reconnect();
        },
        SimEcu::reconnect,
    ] {
        let (mut ecu, _clock) = io_ecu();
        control_an_unsecured_and_a_secured_item(&mut ecu);
        end(&mut ecu);
        assert_state(&mut ecu, 0x2000, &[0x10, 0x20]);
        assert_state(&mut ecu, 0x2001, &[0x00]);
    }
}

#[test]
fn an_items_time_limit_returns_it_although_the_session_is_kept() {
    let (mut ecu, clock) = io_ecu();
    assert_eq!(
        ecu.request(&io(0x2000, 0x03, &[0x55, 0x66])),
        io_done(0x2000, 0x03, &[0x55, 0x66])
    );
    assert_eq!(
        ecu.request(&io(0x2003, 0x03, &[0x09])),
        io_done(0x2003, 0x03, &[0x09])
    );
    clock.advance(ms(800));
    // A new control request starts the limit again; TesterPresent does not.
    assert_eq!(
        ecu.request(&io(0x2003, 0x02, &[])),
        io_done(0x2003, 0x02, &[0x09])
    );
    clock.advance(ms(999));
    assert_eq!(ecu.request(&[0x3E, 0x00]), pos(&[0x7E, 0x00]));
    assert_state(&mut ecu, 0x2003, &[0x09]);
    clock.advance(ms(1));
    assert_state(&mut ecu, 0x2003, &[0x05]);
    // The item without a limit is still controlled, and the session goes on.
    assert_state(&mut ecu, 0x2000, &[0x55, 0x66]);
    assert_eq!(ecu.session, Session::Extended);
}

#[test]
fn a_snapshot_keeps_the_controlled_state_and_its_time_left() {
    let (mut ecu, clock) = io_ecu();
    assert_eq!(
        ecu.request(&io(0x2003, 0x03, &[0x09])),
        io_done(0x2003, 0x03, &[0x09])
    );
    clock.advance(ms(400));
    let snapshot = reread(&ecu.snapshot());
    let later = ManualClock::default();
    let mut restored = SimEcu::restore(snapshot, later.clone(), ms(100)).expect("valid snapshot");
    assert_state(&mut restored, 0x2003, &[0x09]);
    later.advance(ms(499));
    assert_state(&mut restored, 0x2003, &[0x09]);
    later.advance(ms(1));
    assert_state(&mut restored, 0x2003, &[0x05]);
}

#[test]
fn validate_refuses_bad_io_control_items() {
    assert_eq!(io_config().validate(), Ok(()));
    let refused = |change: fn(&mut IoControlConfig)| {
        let mut config = io_config();
        change(&mut config.io_controls[0]);
        assert!(config.validate().is_err(), "{:?}", config.io_controls[0]);
    };
    refused(|i| i.did = DID_VIN);
    refused(|i| i.did = 0x2001);
    refused(|i| i.value.clear());
    refused(|i| i.default_state = Some(vec![1]));
    refused(|i| i.parameters = vec![8, 4]);
    refused(|i| i.parameters = vec![16, 0]);
    refused(|i| i.security_level = Some(2));
    refused(|i| i.time_limit_ms = Some(0));
    let mut shared = io_config();
    shared.dids.push(DidConfig {
        did: 0x2000,
        value: vec![1],
        write: None,
    });
    assert!(shared.validate().is_err());
}

/// [`io_config`] with one more item.
fn io_config_with(item: &str) -> EcuConfig {
    let mut config = io_config();
    config
        .io_controls
        .push(serde_json::from_str(item).expect("item parses"));
    assert_eq!(config.validate(), Ok(()));
    config
}

#[test]
fn the_ninth_parameter_is_the_first_bit_of_the_second_mask_byte() {
    // Eight 1-bit parameters in the first byte, the ninth in the second.
    let mut ecu = SimEcu::new(io_config_with(
        r#"{"did": "0x2010", "value": "0000", "parameters": [1,1,1,1,1,1,1,1,8]}"#,
    ));
    enter(&mut ecu, Session::Extended);
    assert_eq!(
        ecu.request(&io(0x2010, 0x03, &[0xFF, 0xFF, 0x00, 0x80])),
        io_done(0x2010, 0x03, &[0x00, 0xFF])
    );
    assert_state(&mut ecu, 0x2010, &[0x00, 0xFF]);
}

#[test]
fn a_locked_items_empty_mask_is_out_of_range_before_security_is_judged() {
    let mut ecu = SimEcu::new(io_config_with(
        r#"{"did": "0x2011", "value": "00", "parameters": [4, 4], "security_level": 1}"#,
    ));
    enter(&mut ecu, Session::Extended);
    assert_eq!(
        ecu.request(&io(0x2011, 0x00, &[0x00])),
        neg(0x2F, Nrc::RequestOutOfRange)
    );
    assert_eq!(
        ecu.request(&io(0x2011, 0x00, &[0x80])),
        neg(0x2F, Nrc::SecurityAccessDenied)
    );
}

#[test]
fn an_item_with_one_parameter_takes_no_mask() {
    let mut ecu = SimEcu::new(io_config_with(
        r#"{"did": "0x2012", "value": "0000", "parameters": [16]}"#,
    ));
    enter(&mut ecu, Session::Extended);
    assert_eq!(
        ecu.request(&io(0x2012, 0x03, &[1, 2, 0x80])),
        neg(0x2F, Nrc::IncorrectMessageLengthOrInvalidFormat)
    );
    assert_eq!(
        ecu.request(&io(0x2012, 0x03, &[1, 2])),
        io_done(0x2012, 0x03, &[1, 2])
    );
}

#[test]
fn an_io_control_item_cannot_be_written() {
    let (mut ecu, _clock) = io_ecu();
    assert_eq!(
        ecu.request(&write(0x2000, &[1, 2])),
        neg(0x2E, Nrc::RequestOutOfRange)
    );
    assert_state(&mut ecu, 0x2000, &[0x10, 0x20]);
}

#[test]
fn restore_refuses_io_control_the_ecu_could_not_be_holding() {
    let (mut ecu, _clock) = io_ecu();
    assert_eq!(
        ecu.request(&io(0x2000, 0x03, &[0x55, 0x66])),
        io_done(0x2000, 0x03, &[0x55, 0x66])
    );
    let good = ecu.snapshot();
    let restore = |snapshot: EcuSnapshot| {
        SimEcu::restore(snapshot, ManualClock::default(), Duration::ZERO).map(|_| ())
    };
    assert_eq!(restore(good.clone()), Ok(()));
    let changed = |change: fn(&mut EcuSnapshot)| {
        let mut snapshot = good.clone();
        change(&mut snapshot);
        snapshot
    };
    for snapshot in [
        changed(|s| s.session = Session::Default),
        changed(|s| s.session = Session::Programming),
        changed(|s| s.io_controls[0].0.did = 0x9999),
        changed(|s| s.io_controls[0].0.controlled.push(0)),
        changed(|s| s.io_controls[0].0.state.truncate(1)),
        changed(|s| s.config.io_controls[0].value.push(0)),
    ] {
        assert!(
            restore(snapshot.clone()).is_err(),
            "{:?}",
            snapshot.io_controls
        );
    }
}

// ---------------------------------------------------------------- configured routines (13.2)

fn routines_config() -> EcuConfig {
    let routine = r#"{"rid": "0x0210", "session": "extended", "security_level": 1,
        "start_option_length": 1, "results": "02", "requires_engine_stopped": true}"#;
    EcuConfig {
        routines: vec![serde_json::from_str(routine).expect("the routine parses")],
        ..config()
    }
}

const START: [u8; 5] = [0x31, 0x01, 0x02, 0x10, 0x05];
const STOP: [u8; 4] = [0x31, 0x02, 0x02, 0x10];
const RESULTS: [u8; 4] = [0x31, 0x03, 0x02, 0x10];

fn routines_ecu() -> SimEcu {
    let mut ecu = SimEcu::new(routines_config());
    enter(&mut ecu, Session::Extended);
    unlock(&mut ecu);
    ecu
}

#[test]
fn a_configured_routine_starts_stops_and_reports_its_results() {
    let mut ecu = routines_ecu();
    assert_eq!(ecu.request(&START), pos(&[0x71, 0x01, 0x02, 0x10]));
    let results = pos(&[0x71, 0x03, 0x02, 0x10, 0x02]);
    assert_eq!(ecu.request(&RESULTS), results);
    assert_eq!(ecu.request(&STOP), pos(&[0x71, 0x02, 0x02, 0x10]));
    // Results stay available once stopped; there is nothing left to stop.
    assert_eq!(ecu.request(&RESULTS), results);
    assert_eq!(ecu.request(&STOP), neg(0x31, Nrc::RequestSequenceError));
    assert_eq!(ecu.request(&START), pos(&[0x71, 0x01, 0x02, 0x10]));
    assert_eq!(ecu.request(&STOP), pos(&[0x71, 0x02, 0x02, 0x10]));
}

#[test]
fn a_configured_routine_that_was_not_started_has_no_stop_and_no_results() {
    let mut ecu = routines_ecu();
    for request in [STOP, RESULTS] {
        assert_eq!(ecu.request(&request), neg(0x31, Nrc::RequestSequenceError));
    }
}

#[test]
fn a_session_start_or_a_power_cycle_forgets_a_started_routine() {
    let ends: [fn(&mut SimEcu); 3] = [
        |ecu| enter(ecu, Session::Extended),
        |ecu| enter(ecu, Session::Default),
        |ecu| ecu.reconnect(),
    ];
    for end in ends {
        let mut ecu = routines_ecu();
        ecu.request(&START);
        end(&mut ecu);
        enter(&mut ecu, Session::Extended);
        unlock(&mut ecu);
        assert_eq!(ecu.request(&RESULTS), neg(0x31, Nrc::RequestSequenceError));
    }
}

#[test]
fn an_unsecured_routine_stays_started_only_across_a_restart_of_its_session() {
    let started = || {
        let mut config = routines_config();
        config.routines[0].security_level = None;
        let mut ecu = SimEcu::new(config);
        enter(&mut ecu, Session::Extended);
        assert_eq!(ecu.request(&START), pos(&[0x71, 0x01, 0x02, 0x10]));
        ecu
    };
    let mut ecu = started();
    enter(&mut ecu, Session::Extended);
    assert_eq!(ecu.request(&STOP), pos(&[0x71, 0x02, 0x02, 0x10]));

    for other in [Session::Default, Session::Programming] {
        let mut ecu = started();
        enter(&mut ecu, other);
        enter(&mut ecu, Session::Extended);
        assert_eq!(ecu.request(&RESULTS), neg(0x31, Nrc::RequestSequenceError));
    }
}

#[test]
fn a_configured_routine_checks_session_security_sub_function_and_length() {
    let mut ecu = SimEcu::new(routines_config());
    assert_eq!(ecu.request(&START), neg(0x31, Nrc::RequestOutOfRange));
    enter(&mut ecu, Session::Extended);
    assert_eq!(ecu.request(&START), neg(0x31, Nrc::SecurityAccessDenied));
    unlock(&mut ecu);
    assert_eq!(
        ecu.request(&[0x31, 0x04, 0x02, 0x10]),
        neg(0x31, Nrc::SubFunctionNotSupported)
    );
    for request in [
        &START[..4],
        &[0x31, 0x01, 0x02, 0x10, 0x05, 0x00],
        &[0x31, 0x02, 0x02, 0x10, 0x00],
        &[0x31, 0x03, 0x02, 0x10, 0x00],
    ] {
        assert_eq!(
            ecu.request(request),
            neg(0x31, Nrc::IncorrectMessageLengthOrInvalidFormat),
            "{request:02X?}"
        );
    }
    // The suppress bit suppresses the positive response of a start that happens.
    assert_eq!(
        ecu.request(&[0x31, 0x81, 0x02, 0x10, 0x05]),
        SimResponse::NoResponse
    );
    assert_eq!(ecu.request(&STOP), pos(&[0x71, 0x02, 0x02, 0x10]));
}

#[test]
fn only_a_routine_that_needs_a_stopped_engine_refuses_to_start_while_it_runs() {
    let mut ecu = routines_ecu();
    ecu.config.engine_running = true;
    assert_eq!(ecu.request(&START), neg(0x31, Nrc::EngineIsRunning));
    assert_eq!(ecu.request(&RESULTS), neg(0x31, Nrc::RequestSequenceError));
    ecu.config.routines[0].requires_engine_stopped = false;
    assert_eq!(ecu.request(&START), pos(&[0x71, 0x01, 0x02, 0x10]));
}

#[test]
fn a_start_and_a_stop_change_the_active_routines() {
    let mut ecu = routines_ecu();
    assert!(ecu.active_routines().is_empty());
    ecu.request(&START);
    assert_eq!(ecu.active_routines(), [0x0210]);
    ecu.request(&STOP);
    assert!(ecu.active_routines().is_empty());
    // A session start forgets the routine.
    ecu.request(&START);
    enter(&mut ecu, Session::Default);
    assert!(ecu.active_routines().is_empty());
}

/// [`routines_ecu`] on a manual clock, its routine running for one second, with a session that
/// does not time out meanwhile.
fn timed_routine_ecu() -> (SimEcu, ManualClock) {
    let mut config = routines_config();
    config.routines[0].run_time_ms = Some(1_000);
    config.s3_server_ms = Some(60_000);
    let (mut ecu, clock) = ecu_with_clock(config);
    enter(&mut ecu, Session::Extended);
    unlock(&mut ecu);
    (ecu, clock)
}

#[test]
fn a_routine_ends_by_itself_after_its_run_time() {
    let (mut ecu, clock) = timed_routine_ecu();
    ecu.request(&START);
    clock.advance(ms(999));
    assert_eq!(ecu.active_routines(), [0x0210]);
    clock.advance(ms(1));
    assert!(ecu.active_routines().is_empty());
    // It has ended as a stopped one has: results, but nothing to stop.
    assert_eq!(ecu.request(&RESULTS), pos(&[0x71, 0x03, 0x02, 0x10, 0x02]));
    assert_eq!(ecu.request(&STOP), neg(0x31, Nrc::RequestSequenceError));
}

#[test]
fn a_new_start_runs_a_routine_for_its_whole_run_time_again() {
    let (mut ecu, clock) = timed_routine_ecu();
    ecu.request(&START);
    clock.advance(ms(600));
    ecu.request(&START);
    clock.advance(ms(600));
    assert_eq!(ecu.request(&STOP), pos(&[0x71, 0x02, 0x02, 0x10]));
}

#[test]
fn a_snapshot_keeps_the_time_left_of_a_routine() {
    let (mut ecu, clock) = timed_routine_ecu();
    ecu.request(&START);
    clock.advance(ms(400));
    let snapshot = ecu.snapshot();
    let later = ManualClock::default();
    let mut restored =
        SimEcu::restore(snapshot.clone(), later.clone(), ms(100)).expect("valid snapshot");
    later.advance(ms(499));
    assert_eq!(restored.active_routines(), [0x0210]);
    later.advance(ms(1));
    assert!(restored.active_routines().is_empty());
    let mut expired =
        SimEcu::restore(snapshot, ManualClock::default(), ms(600)).expect("valid snapshot");
    assert!(expired.active_routines().is_empty());
}

#[test]
fn a_take_and_a_return_change_the_controlled_dids() {
    let (mut ecu, _clock) = io_ecu();
    assert!(ecu.controlled_dids().is_empty());
    control_an_unsecured_and_a_secured_item(&mut ecu);
    let dids = |ecu: &mut SimEcu| -> Vec<u16> {
        ecu.controlled_dids().iter().map(|held| held.did).collect()
    };
    assert_eq!(dids(&mut ecu), [0x2000, 0x2001]);
    assert_eq!(ecu.controlled_dids()[1].state, [0x77]);
    ecu.request(&io(0x2000, 0x00, &[]));
    assert_eq!(dids(&mut ecu), [0x2001]);
}

#[test]
fn validate_refuses_bad_routines() {
    assert_eq!(routines_config().validate(), Ok(()));
    let changes: [fn(&mut RoutineConfig); 6] = [
        |r| r.rid = 0xFF00,
        |r| r.rid = 0xFF01,
        |r| r.results.clear(),
        |r| r.security_level = Some(2),
        |r| r.session = Session::Default,
        |r| r.run_time_ms = Some(0),
    ];
    for change in changes {
        let mut config = routines_config();
        change(&mut config.routines[0]);
        assert!(config.validate().is_err(), "{:?}", config.routines[0]);
    }
    let mut twice = routines_config();
    twice.routines.push(twice.routines[0].clone());
    assert!(twice.validate().is_err());
}

#[test]
fn restore_keeps_a_started_routine_and_refuses_one_the_session_does_not_have() {
    let mut ecu = routines_ecu();
    ecu.request(&START);
    let snapshot = ecu.snapshot();
    let mut restored = SimEcu::restore(snapshot.clone(), ManualClock::default(), Duration::ZERO)
        .expect("the snapshot is valid");
    assert_eq!(restored.request(&STOP), pos(&[0x71, 0x02, 0x02, 0x10]));

    let mut json = serde_json::to_value(&snapshot).expect("serializes");
    json["config"]["routines"] = serde_json::json!([]);
    let changed: EcuSnapshot = serde_json::from_value(json).expect("deserializes");
    SimEcu::restore(changed, ManualClock::default(), Duration::ZERO)
        .expect_err("a started routine the configuration does not declare");

    let mut json = serde_json::to_value(&snapshot).expect("serializes");
    json["security_unlocked"] = serde_json::json!(false);
    let locked: EcuSnapshot = serde_json::from_value(json).expect("deserializes");
    SimEcu::restore(locked, ManualClock::default(), Duration::ZERO)
        .expect_err("a started secured routine while security is locked");
}
