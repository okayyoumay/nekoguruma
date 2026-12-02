use super::*;
use crate::declaration::{
    EcuDocumentT, EcuVariantT, FieldT, GroupT, LayoutT, PositiveResponseT, RepeatT, RequestT,
    ServiceT, ShapeT, encode_ecu_document, load_ecu_document,
};
use crate::decode::PhysicalValue;
use crate::{IR_SCHEMA_VERSION, Op};

/// A variant with `services` and `layouts`, encoded and loaded through the checking loader.
fn document(services: Vec<ServiceT>, layouts: Vec<LayoutT>) -> Vec<u8> {
    encode_ecu_document(&EcuDocumentT {
        schema_version: IR_SCHEMA_VERSION,
        definition_id: None,
        source_format: Some("csv-starlark".into()),
        source_digest: Some("00".into()),
        variant: Some(Box::new(EcuVariantT {
            id: 1,
            services: Some(services),
            layouts: Some(layouts),
            ..Default::default()
        })),
        procedure: None,
    })
}

/// A service `id` named `name` whose request is `sid` and `prefix`, answered by `sid + 0x40`
/// with no prefix and `fields`.
fn service(id: u32, name: &str, sid: u8, prefix: &[u8], fields: Vec<FieldT>) -> ServiceT {
    ServiceT {
        id,
        short_name: Some(name.into()),
        request: Some(Box::new(RequestT {
            sid,
            prefix: Some(prefix.to_vec()),
            params: None,
        })),
        positive: Some(Box::new(PositiveResponseT {
            sid: sid + 0x40,
            prefix: Some(Vec::new()),
            fields: Some(fields),
        })),
        ..Default::default()
    }
}

/// A `Fixed` field at an absolute bit offset.
fn at(id: u32, kind: DataKind, bit_offset: u32, bit_length: u32) -> FieldT {
    FieldT {
        id,
        short_name: Some(format!("f{id}")),
        bit_offset,
        bit_length,
        kind,
        ..Default::default()
    }
}

/// A `Fixed` field that follows the previous one.
fn next(id: u32, kind: DataKind, bit_length: u32) -> FieldT {
    FieldT {
        placement: Placement::AfterPrevious,
        ..at(id, kind, 0, bit_length)
    }
}

fn terminated(id: u32, kind: DataKind, termination: Termination, min: u32, max: u32) -> FieldT {
    FieldT {
        length_kind: LengthKind::Terminated,
        termination,
        min_bytes: min,
        max_bytes: max,
        ..next(id, kind, 0)
    }
}

/// The answer built for the only service of a document with `fields` and `layouts`, and what
/// it decodes to.
fn built(
    fields: Vec<FieldT>,
    layouts: Vec<LayoutT>,
) -> (Vec<u8>, Result<Vec<PhysicalValue>, DecodeError>) {
    let buf = document(vec![service(1, "s", 0x22, &[], fields)], layouts);
    let loaded = load_ecu_document(&buf).expect("test document loads");
    let variant = loaded.variant().expect("a variant");
    let positive = variant
        .services()
        .and_then(|s| s.get(0).positive())
        .expect("a positive response");
    let answer = built_response(&positive, variant.layouts());
    let decoded = decode_positive_response(&positive, variant.layouts(), &answer)
        .map(|fields| fields.into_iter().map(|f| f.value).collect());
    (answer, decoded)
}

fn program(code: Vec<Op>, constants: Vec<Vec<u8>>) -> Program {
    Program {
        schema_version: IR_SCHEMA_VERSION,
        code,
        constants,
        sections: Vec::new(),
        source_map: Vec::new(),
        identity: Default::default(),
        preconditions: Default::default(),
        flash: Vec::new(),
        targets: Vec::new(),
    }
}

fn run(buf: &[u8], program: &Program, script: &Script) -> DryRunReport {
    let loaded = load_ecu_document(buf).expect("test document loads");
    dry_run(
        program,
        &loaded.variant().expect("a variant"),
        script,
        10_000,
    )
}

use PhysicalValue::{Bytes, Text, Unsigned};

// ---------------------------------------------------------------- Built answers

#[test]
fn fixed_fields_are_built_as_zeros_up_to_the_last_one() {
    let fields = vec![
        next(1, DataKind::Uint, 16),
        // A 4-bit field 3 bits into the byte after the first, then one after it.
        FieldT {
            bit_offset: 3,
            ..next(2, DataKind::Uint, 4)
        },
        next(3, DataKind::Uint, 8),
        at(4, DataKind::Uint, 8 * 6, 8),
    ];
    let (answer, decoded) = built(fields, vec![]);
    assert_eq!(answer, [0x62, 0, 0, 0, 0, 0, 0]);
    assert_eq!(
        decoded,
        Ok(vec![Unsigned(0), Unsigned(0), Unsigned(0), Unsigned(0)])
    );
}

#[test]
fn a_terminated_string_gets_its_least_bytes_and_a_terminator() {
    let fields = vec![
        terminated(1, DataKind::Ascii, Termination::Zero, 1, 0),
        terminated(2, DataKind::Bytes, Termination::HexFF, 0, 4),
        terminated(3, DataKind::Unicode2, Termination::HexFF, 2, 0),
        next(4, DataKind::Uint, 8),
    ];
    let (answer, decoded) = built(fields, vec![]);
    assert_eq!(answer, [0x62, 0, 0, 0xFF, 0, 0, 0xFF, 0xFF, 0]);
    assert_eq!(
        decoded,
        Ok(vec![
            Text("\0".into()),
            Bytes(vec![]),
            Text("\0".into()),
            Unsigned(0)
        ])
    );
}

#[test]
fn a_terminated_string_with_no_room_for_a_terminator_takes_max_bytes() {
    let fields = vec![
        terminated(1, DataKind::Bytes, Termination::Zero, 2, 2),
        terminated(2, DataKind::Bytes, Termination::EndOfPdu, 1, 3),
        next(3, DataKind::Uint, 8),
    ];
    let (answer, decoded) = built(fields, vec![]);
    assert_eq!(answer.len(), 1 + 2 + 3 + 1);
    assert_eq!(
        decoded,
        Ok(vec![Bytes(vec![0, 0]), Bytes(vec![0, 0, 0]), Unsigned(0)])
    );
}

#[test]
fn a_value_that_reads_to_the_end_ends_the_built_answer() {
    let fields = vec![
        terminated(1, DataKind::Bytes, Termination::EndOfPdu, 2, 0),
        next(2, DataKind::Uint, 8),
    ];
    let (answer, decoded) = built(fields, vec![]);
    assert_eq!(answer, [0x62, 0, 0]);
    // The field after it has no bytes left: it needs a scripted answer.
    assert!(decoded.is_err(), "{decoded:?}");
}

#[test]
fn leading_and_field_lengths_are_built_as_zero() {
    let fields = vec![
        FieldT {
            length_kind: LengthKind::LeadingLength,
            ..next(1, DataKind::Ascii, 8)
        },
        next(2, DataKind::Uint, 8),
        FieldT {
            length_kind: LengthKind::FromField,
            length_field_id: 2,
            ..next(3, DataKind::Bytes, 0)
        },
        next(4, DataKind::Uint, 16),
    ];
    let (answer, decoded) = built(fields, vec![]);
    assert_eq!(answer, [0x62, 0, 0, 0, 0]);
    assert_eq!(
        decoded,
        Ok(vec![
            Text(String::new()),
            Unsigned(0),
            Bytes(vec![]),
            Unsigned(0)
        ])
    );
}

#[test]
fn groups_and_repeats_of_known_size_are_built() {
    let layout = |id: u32, byte_size: u32| LayoutT {
        id,
        short_name: Some(format!("l{id}")),
        byte_size,
        fields: Some(vec![at(10 + id, DataKind::Uint, 0, 8)]),
    };
    let shaped = |id: u32, shape: ShapeT| FieldT {
        shape,
        ..next(id, DataKind::Bytes, 0)
    };
    let fields = vec![
        shaped(1, ShapeT::Group(Box::new(GroupT { layout_id: 1 }))),
        shaped(
            2,
            ShapeT::Repeat(Box::new(RepeatT {
                layout_id: 2,
                count: RepeatCount::Fixed,
                fixed_count: 2,
                item_byte_size: 3,
                ..Default::default()
            })),
        ),
        next(3, DataKind::Uint, 8),
        shaped(
            4,
            ShapeT::Repeat(Box::new(RepeatT {
                layout_id: 2,
                count: RepeatCount::UntilEndOfPdu,
                ..Default::default()
            })),
        ),
    ];
    let (answer, decoded) = built(fields, vec![layout(1, 2), layout(2, 3)]);
    assert_eq!(answer.len(), 1 + 2 + 6 + 1);
    let values = decoded.expect("the built answer decodes");
    assert_eq!(values.len(), 4);
    assert_eq!(values[2], Unsigned(0));
}

#[test]
fn a_field_placed_far_out_is_capped() {
    let (answer, _) = built(vec![at(1, DataKind::Uint, u32::MAX - 8, 8)], vec![]);
    assert_eq!(answer.len(), crate::MAX_BYTES_LEN);
}

// ---------------------------------------------------------------- Resolving requests

#[test]
fn the_longest_matching_prefix_decides_and_a_tie_is_ambiguous() {
    let buf = document(
        vec![
            service(1, "any", 0x31, &[], vec![]),
            service(2, "start", 0x31, &[0x01], vec![]),
            service(3, "startFf01", 0x31, &[0x01, 0xFF, 0x01], vec![]),
            service(4, "a", 0x22, &[0xF1], vec![]),
            service(5, "b", 0x22, &[0xF1], vec![]),
        ],
        vec![],
    );
    let routine = |routine: u16| {
        program(
            vec![Op::PushBytes(0), Op::RoutineControl { routine, sub: 0x01 }],
            vec![vec![]],
        )
    };
    let services = |report: &DryRunReport| -> Vec<String> {
        report
            .events
            .iter()
            .filter_map(|e| match e {
                DryRunEvent::Request { service, .. } => Some(service.clone()),
                _ => None,
            })
            .collect()
    };
    let report = run(&buf, &routine(0xFF01), &Script::new());
    assert_eq!(report.end, DryRunEnd::Finished, "{report:?}");
    assert_eq!(services(&report), ["startFf01"]);
    let report = run(&buf, &routine(0xFF00), &Script::new());
    assert_eq!(services(&report), ["start"]);

    let read = program(
        vec![Op::PushBytes(0), Op::ServiceRequest { service: 0x22 }],
        vec![vec![0xF1, 0x90]],
    );
    let report = run(&buf, &read, &Script::new());
    assert_eq!(
        report.end,
        DryRunEnd::Host(DryRunError::Ambiguous {
            request: vec![0x22, 0xF1, 0x90],
            services: vec!["a".into(), "b".into()],
        })
    );

    let wide = program(
        vec![Op::PushBytes(0), Op::ServiceRequest { service: 0x122 }],
        vec![vec![0xF1, 0x90]],
    );
    let report = run(&buf, &wide, &Script::new());
    let DryRunEnd::Host(error) = report.end else {
        panic!("the run ended with {:?}", report.end);
    };
    assert!(
        matches!(error, DryRunError::NotASid { service: 0x122, .. }),
        "{error:?}"
    );
    assert!(std::error::Error::source(&error).is_some());
}

#[test]
fn a_send_receive_must_start_with_its_services_sid() {
    let buf = document(vec![service(7, "vin", 0x22, &[0xF1, 0x90], vec![])], vec![]);
    let send = |request: Vec<u8>| {
        program(
            vec![Op::PushBytes(0), Op::SendReceive { service: 7 }],
            vec![request],
        )
    };
    let report = run(&buf, &send(vec![0x22, 0xF1, 0x90]), &Script::new());
    assert_eq!(report.end, DryRunEnd::Finished, "{report:?}");
    assert!(matches!(
        &report.events[..],
        [DryRunEvent::Request { service, answer, built: true, .. }]
            if service == "vin" && answer == &[0x62]
    ));
    for request in [vec![], vec![0x2E, 0xF1, 0x90]] {
        let report = run(&buf, &send(request.clone()), &Script::new());
        assert_eq!(
            report.end,
            DryRunEnd::Host(DryRunError::WrongService {
                service: "vin".into(),
                sid: 0x22,
                request,
            })
        );
    }
}

#[test]
fn a_request_with_a_suppressed_positive_response_is_answered_with_no_bytes_unless_scripted() {
    // ECUReset with the suppress bit set (ISO 14229-1:2026 8.2.2); a plain request is built.
    let buf = document(
        vec![service(
            7,
            "reset",
            0x11,
            &[0x01],
            vec![at(1, DataKind::Uint, 8, 8)],
        )],
        vec![],
    );
    let send = |request: Vec<u8>| {
        program(
            vec![Op::PushBytes(0), Op::SendReceive { service: 7 }, Op::Pop],
            vec![request],
        )
    };
    let report = run(&buf, &send(vec![0x11, 0x81]), &Script::new());
    assert_eq!(report.end, DryRunEnd::Finished, "{report:?}");
    assert!(matches!(
        &report.events[..],
        [DryRunEvent::Request { answer, built: true, decoded: None, .. }] if answer.is_empty()
    ));
    // A scripted answer is still given: a test can script the negative response.
    let script = Script::new().response("reset", [0x7F, 0x11, 0x12]);
    let report = run(&buf, &send(vec![0x11, 0x81]), &script);
    assert!(matches!(
        &report.events[..],
        [DryRunEvent::Request { answer, built: false, .. }] if answer == &[0x7F, 0x11, 0x12]
    ));
    // Without the bit the answer is built from the declaration.
    let report = run(&buf, &send(vec![0x11, 0x01]), &Script::new());
    assert!(matches!(
        &report.events[..],
        [DryRunEvent::Request { answer, built: true, decoded: Some(_), .. }] if answer.len() == 2
    ));
}

#[test]
fn the_suppress_bit_counts_on_a_service_with_a_sub_function() {
    for suppressed in [
        [0x3E, 0x80],
        [0x10, 0x81],
        [0x87, 0x83],
        [0x29, 0x80],
        [0x31, 0x81],
        [0x19, 0x82],
    ] {
        assert!(
            suppresses_positive_response(&suppressed),
            "{suppressed:02X?}"
        );
    }
    for not in [&[0x3E, 0x00][..], &[0x22, 0x80, 0x01], &[0x3E], &[]] {
        assert!(!suppresses_positive_response(not), "{not:02X?}");
    }
}

// ---------------------------------------------------------------- Other primitives

#[test]
fn keys_and_records_come_from_the_script() {
    let buf = document(vec![], vec![]);
    let code = vec![
        Op::PushBytes(0),
        Op::SecurityAccess { level: 1 },
        Op::Pop,
        Op::RecordInput { template: 1 },
        Op::Pop,
    ];
    let template = crate::hmi::HmiTemplate {
        id: "template".to_owned(),
        params: Vec::new(),
    };
    let constants = vec![
        vec![0xAA],
        crate::hmi::encode_template(&template).expect("encodes"),
    ];
    let report = run(
        &buf,
        &program(code.clone(), constants.clone()),
        &Script::new(),
    );
    assert_eq!(
        report.end,
        DryRunEnd::Host(DryRunError::NotScripted { what: "key" })
    );
    let script = Script::new().key(vec![0x55]).record_answer(true, "ok");
    let report = run(&buf, &program(code, constants), &script);
    assert_eq!(report.end, DryRunEnd::Finished, "{report:?}");
    assert_eq!(
        report.events,
        [
            DryRunEvent::SecurityAccess {
                level: 1,
                seed: vec![0xAA],
                key: vec![0x55]
            },
            DryRunEvent::RecordInput {
                template: crate::hmi::HmiForm {
                    id: "template".to_owned(),
                    params: Vec::new(),
                },
                answer: b"\x01ok".to_vec()
            }
        ]
    );
}

// ---------------------------------------------------------------- Profile SecurityAccess

/// The code `diag.security_access(1)` lowers to, less the response check (a compare with the
/// negative response `constants[1]` that skips the key step), then a `Pop`. Constants: the seed
/// payload and a negative seed response.
fn security_access_program() -> Program {
    program(
        vec![
            Op::PushBytes(0),
            Op::ServiceRequest { service: 0x27 },
            Op::StoreLocal(0),
            Op::LoadLocal(0),
            Op::PushI64(0),
            Op::PushI64(1),
            Op::Slice,
            Op::PushBytes(1),
            Op::CmpEq,
            Op::Not,
            Op::JumpIfFalse(20),
            Op::PushBytes(2),
            Op::LoadLocal(0),
            Op::PushI64(2),
            Op::PushI64(i64::MAX),
            Op::Slice,
            Op::SecurityAccess { level: 1 },
            Op::Concat,
            Op::ServiceRequest { service: 0x27 },
            Op::Pop,
            Op::PushI64(0),
            Op::Pop,
        ],
        vec![vec![1], vec![0x7F], vec![2]],
    )
}

fn profile_request(event: &DryRunEvent) -> (&str, &[u8], bool, bool) {
    let DryRunEvent::Request {
        service,
        answer,
        built,
        decoded,
        ..
    } = event
    else {
        panic!("not a request: {event:?}");
    };
    (service, answer, *built, decoded.is_none())
}

#[test]
fn the_profiles_seed_and_send_key_requests_are_answered_without_a_declared_service() {
    let buf = document(vec![], vec![]);
    let script = Script::new().key(vec![0xAA]);
    let report = run(&buf, &security_access_program(), &script);
    assert_eq!(report.end, DryRunEnd::Finished, "{report:?}");
    let [seed, access, key] = &report.events[..] else {
        panic!("{report:?}");
    };
    assert_eq!(
        profile_request(seed),
        (PROFILE_SEED_REQUEST, &[0x67, 1, 1, 2, 3, 4][..], true, true)
    );
    assert_eq!(
        access,
        &DryRunEvent::SecurityAccess {
            level: 1,
            seed: vec![1, 2, 3, 4],
            key: vec![0xAA]
        }
    );
    assert_eq!(
        profile_request(key),
        (PROFILE_KEY_REQUEST, &[0x67, 2][..], true, true)
    );
    let DryRunEvent::Request { request, .. } = key else {
        panic!("{key:?}");
    };
    assert_eq!(request, &[0x27, 2, 0xAA]);
}

#[test]
fn a_scripted_negative_seed_skips_the_key_step() {
    let buf = document(vec![], vec![]);
    // No key is scripted: reaching `SecurityAccess` would end the run.
    let script = Script::new().seed(vec![0x7F, 0x27, 0x37]);
    let report = run(&buf, &security_access_program(), &script);
    assert_eq!(report.end, DryRunEnd::Finished, "{report:?}");
    let [seed] = &report.events[..] else {
        panic!("{report:?}");
    };
    assert_eq!(
        profile_request(seed),
        (PROFILE_SEED_REQUEST, &[0x7F, 0x27, 0x37][..], false, true)
    );
}

#[test]
fn a_scripted_seed_reaches_the_security_access_step() {
    let buf = document(vec![], vec![]);
    let script = Script::new().seed(vec![0x67, 1, 9, 8]).key(vec![0x55]);
    let report = run(&buf, &security_access_program(), &script);
    assert_eq!(report.end, DryRunEnd::Finished, "{report:?}");
    assert_eq!(
        report.events[1],
        DryRunEvent::SecurityAccess {
            level: 1,
            seed: vec![9, 8],
            key: vec![0x55]
        }
    );
    assert!(!profile_request(&report.events[0]).2);
}

#[test]
fn a_declared_security_access_service_still_answers_the_profiles_requests() {
    let buf = document(vec![service(7, "sec", 0x27, &[], vec![])], vec![]);
    let report = run(
        &buf,
        &security_access_program(),
        &Script::new().key(vec![0xAA]),
    );
    assert_eq!(report.end, DryRunEnd::Finished, "{report:?}");
    // The seed request's built answer carries a seed that is not zero (ADR-405); the send-key
    // request's is the declaration's own.
    for (index, expected) in [(0, &[0x67, 1, 1, 2, 3, 4][..]), (2, &[0x67][..])] {
        let DryRunEvent::Request {
            service,
            built,
            answer,
            decoded,
            ..
        } = &report.events[index]
        else {
            panic!("{report:?}");
        };
        assert_eq!((service.as_str(), *built), ("sec", true));
        assert_eq!(answer, expected);
        assert!(decoded.is_some());
    }
}

#[test]
fn an_ambiguous_profile_request_still_ends_the_run() {
    let buf = document(
        vec![
            service(7, "a", 0x27, &[], vec![]),
            service(8, "b", 0x27, &[], vec![]),
        ],
        vec![],
    );
    let report = run(
        &buf,
        &security_access_program(),
        &Script::new().key(vec![1]),
    );
    assert_eq!(
        report.end,
        DryRunEnd::Host(DryRunError::Ambiguous {
            request: vec![0x27, 1],
            services: vec!["a".into(), "b".into()],
        })
    );
}

#[test]
fn a_profile_request_without_a_sub_function_is_undeclared() {
    let buf = document(vec![], vec![]);
    // The seed payload is empty, so the request is the SID alone.
    let mut code = security_access_program();
    code.constants[0] = Vec::new();
    let report = run(&buf, &code, &Script::new().key(vec![1]));
    assert_eq!(
        report.end,
        DryRunEnd::Host(DryRunError::Undeclared {
            request: vec![0x27]
        })
    );
}

#[test]
fn an_undeclared_request_outside_a_security_access_step_ends_the_run() {
    let buf = document(vec![], vec![]);
    let alone = program(
        vec![Op::PushBytes(0), Op::ServiceRequest { service: 0x27 }],
        vec![vec![1]],
    );
    let undeclared = DryRunEnd::Host(DryRunError::Undeclared {
        request: vec![0x27, 1],
    });
    assert_eq!(run(&buf, &alone, &Script::new()).end, undeclared);

    // Another host request lies between the request and the `SecurityAccess` step.
    let buf = document(vec![service(7, "vin", 0x22, &[], vec![])], vec![]);
    let apart = program(
        vec![
            Op::PushBytes(0),
            Op::ServiceRequest { service: 0x27 },
            Op::Pop,
            Op::PushBytes(1),
            Op::SendReceive { service: 7 },
            Op::SecurityAccess { level: 1 },
            Op::Pop,
        ],
        vec![vec![1], vec![0x22]],
    );
    let report = run(&buf, &apart, &Script::new().key(vec![0xAA]));
    assert_eq!(report.end, undeclared);
    assert!(report.events.is_empty());

    // The same on the send-key side: the request after the step is not the one next to it.
    let after = program(
        vec![
            Op::PushBytes(0),
            Op::SecurityAccess { level: 1 },
            Op::PushBytes(1),
            Op::SendReceive { service: 7 },
            Op::Pop,
            Op::ServiceRequest { service: 0x27 },
        ],
        vec![vec![1], vec![0x22]],
    );
    let report = run(&buf, &after, &Script::new().key(vec![0xAA]));
    assert_eq!(
        report.end,
        DryRunEnd::Host(DryRunError::Undeclared {
            request: vec![0x27, 0xAA]
        })
    );
}

#[test]
fn the_report_stops_growing_at_its_budget() {
    let buf = document(vec![service(7, "big", 0x2E, &[], vec![])], vec![]);
    let mut request = vec![0x2E];
    request.resize(1 << 20, 0);
    // Each round reports the 1 MiB request, its 1-byte answer and the service's name.
    let program = program(
        vec![
            Op::PushBytes(0),
            Op::SendReceive { service: 7 },
            Op::Pop,
            Op::Jump(0),
        ],
        vec![request],
    );
    let report = run(&buf, &program, &Script::new());
    assert_eq!(report.end, DryRunEnd::Host(DryRunError::ReportTooLarge));
    assert_eq!(
        report.events.len(),
        MAX_REPORT_BYTES / ((1 << 20) + 1 + "big".len() + EVENT_COST)
    );
}

#[test]
fn a_repeat_too_large_to_count_is_capped() {
    let layout = LayoutT {
        id: 1,
        short_name: Some("l1".into()),
        byte_size: 0,
        fields: Some(vec![at(11, DataKind::Uint, 0, 8)]),
    };
    let field = FieldT {
        shape: ShapeT::Repeat(Box::new(RepeatT {
            layout_id: 1,
            count: RepeatCount::Fixed,
            fixed_count: u32::MAX,
            item_byte_size: u32::MAX,
            ..Default::default()
        })),
        ..next(1, DataKind::Bytes, 0)
    };
    let (answer, _) = built(vec![field, next(2, DataKind::Uint, 8)], vec![layout]);
    assert_eq!(answer.len(), crate::MAX_BYTES_LEN);
}

#[test]
fn a_number_whose_length_is_another_fields_ends_the_built_answer() {
    let fields = vec![
        next(1, DataKind::Uint, 8),
        FieldT {
            length_kind: LengthKind::FromField,
            length_field_id: 1,
            ..next(2, DataKind::Uint, 0)
        },
        next(3, DataKind::Uint, 8),
    ];
    let (answer, decoded) = built(fields, vec![]);
    // A width of zero is no number, so the answer stops before it and needs a script.
    assert_eq!(answer, [0x62, 0]);
    assert!(decoded.is_err(), "{decoded:?}");
}

#[test]
fn decoded_values_count_toward_the_budget() {
    // 4096 fields that all read the same 256 bytes: a 257-byte answer decodes to 1 MiB.
    let fields: Vec<FieldT> = (1..=4096)
        .map(|id| at(id, DataKind::Bytes, 8, 8 * 256))
        .collect();
    let buf = document(vec![service(7, "wide", 0x22, &[], fields)], vec![]);
    let program = program(
        vec![
            Op::PushBytes(0),
            Op::ServiceRequest { service: 0x22 },
            Op::Pop,
            Op::Jump(0),
        ],
        vec![vec![]],
    );
    let report = run(&buf, &program, &Script::new());
    assert_eq!(report.end, DryRunEnd::Host(DryRunError::ReportTooLarge));
    assert!(
        report.events.len() < MAX_REPORT_BYTES / (4096 * 256),
        "{} events",
        report.events.len()
    );
}

#[test]
fn a_last_log_past_the_budget_still_ends_the_run() {
    let buf = document(vec![service(7, "big", 0x2E, &[], vec![])], vec![]);
    let mut request = vec![0x2E];
    request.resize(MAX_REPORT_BYTES - 2 * EVENT_COST, 0);
    let program = program(
        vec![
            Op::PushBytes(0),
            Op::SendReceive { service: 7 },
            Op::Pop,
            Op::Log {
                level: 1,
                message: 1,
            },
        ],
        vec![request, b"a message past the budget".to_vec()],
    );
    let report = run(&buf, &program, &Script::new());
    assert_eq!(report.end, DryRunEnd::Host(DryRunError::ReportTooLarge));
    assert_eq!(report.events.len(), 1);
}

/// A log whose message is a run-time operand is charged by the text the host receives: invalid
/// UTF-8 decodes to longer text, and a message past the budget ends the run after its step.
#[test]
fn a_run_time_log_message_counts_toward_the_budget() {
    let buf = document(vec![], vec![]);
    let program = program(
        vec![
            Op::PushBytes(0),
            Op::LogFromStack { level: 2 },
            Op::PushBytes(1),
            Op::LogFromStack { level: 3 },
            Op::Wait { millis: 1 },
        ],
        vec![vec![b'o', 0xFF, b'k'], vec![0xFF; MAX_REPORT_BYTES / 2]],
    );
    let report = run(&buf, &program, &Script::new());
    // Each invalid byte becomes three bytes of text, so the second message is past the budget.
    assert_eq!(report.end, DryRunEnd::Host(DryRunError::ReportTooLarge));
    assert_eq!(
        report.events,
        vec![DryRunEvent::Log {
            level: 2,
            message: "o\u{FFFD}k".to_owned()
        }]
    );
}

#[test]
fn events_without_bytes_count_their_own_size() {
    let buf = document(vec![], vec![]);
    let program = program(vec![Op::Wait { millis: 1 }, Op::Jump(0)], Vec::new());
    let loaded = load_ecu_document(&buf).expect("test document loads");
    let report = dry_run(
        &program,
        &loaded.variant().expect("a variant"),
        &Script::new(),
        u64::MAX,
    );
    assert_eq!(report.end, DryRunEnd::Host(DryRunError::ReportTooLarge));
    assert_eq!(report.events.len(), MAX_REPORT_BYTES / EVENT_COST);
    assert!(report.events.capacity() * size_of::<DryRunEvent>() <= MAX_REPORT_BYTES);
}

#[test]
fn an_error_keeps_only_the_start_of_a_long_request() {
    let buf = document(vec![], vec![]);
    let mut request = vec![0x22];
    request.resize(1 << 20, 0xAB);
    let program = program(
        vec![Op::PushBytes(0), Op::ServiceRequest { service: 0x22 }],
        vec![request[1..].to_vec()],
    );
    let report = run(&buf, &program, &Script::new());
    assert_eq!(
        report.end,
        DryRunEnd::Host(DryRunError::Undeclared {
            request: request[..MAX_ERROR_BYTES].to_vec()
        })
    );
}

#[test]
fn an_error_keeps_only_the_start_of_a_long_service_name() {
    let name = "€".repeat(1000);
    let bare = ServiceT {
        positive: None,
        ..service(7, &name, 0x22, &[], vec![])
    };
    let buf = document(vec![bare], vec![]);
    let program = program(
        vec![Op::PushBytes(0), Op::ServiceRequest { service: 0x22 }],
        vec![vec![]],
    );
    let report = run(&buf, &program, &Script::new());
    // "€" is three bytes, so the name is cut back to the character boundary at 63 bytes.
    assert_eq!(
        report.end,
        DryRunEnd::Host(DryRunError::NoPositiveResponse {
            service: "€".repeat(MAX_ERROR_BYTES / 3)
        })
    );
}

#[test]
fn no_field_after_one_of_unknown_extent_adds_bytes() {
    let layout = LayoutT {
        id: 1,
        short_name: Some("l1".into()),
        byte_size: 0,
        fields: Some(vec![at(11, DataKind::Uint, 0, 8)]),
    };
    let fields = vec![
        next(1, DataKind::Uint, 8),
        FieldT {
            shape: ShapeT::Group(Box::new(GroupT { layout_id: 1 })),
            ..next(2, DataKind::Bytes, 0)
        },
        // Placed absolutely, it would otherwise give the group a byte to decode from.
        at(3, DataKind::Uint, 8 * 4, 8),
    ];
    let (answer, decoded) = built(fields, vec![layout]);
    assert_eq!(answer, [0x62, 0]);
    assert!(decoded.is_err(), "{decoded:?}");
}

// ---------------------------------------------------------------- FlashBlock (ADR-336 item 15)

/// A document with flash session 2 holding `segment`, and the services a plan's erase,
/// download and transfer exit send (any answer will do).
fn flash_document(segment: crate::declaration::FlashSegmentT) -> Vec<u8> {
    use crate::declaration::FlashSessionT;
    encode_ecu_document(&EcuDocumentT {
        schema_version: IR_SCHEMA_VERSION,
        definition_id: None,
        source_format: Some("csv-starlark".into()),
        source_digest: Some("00".into()),
        variant: Some(Box::new(EcuVariantT {
            id: 1,
            services: Some(vec![
                service(1, "erase", 0x31, &[], vec![]),
                service(2, "download", 0x34, &[], vec![]),
                service(3, "exit", 0x37, &[], vec![]),
            ]),
            flash_sessions: Some(vec![FlashSessionT {
                id: 2,
                segments: Some(vec![segment]),
                ..Default::default()
            }]),
            ..Default::default()
        })),
        procedure: None,
    })
}

/// A program of flash session 2 whose plan starts with `ops`, which `FlashBlock` must sit in
/// (`Program::validate`), then erases, requests the download and exits the transfer.
fn in_plan(mut ops: Vec<Op>) -> Program {
    use crate::{
        FlashRecovery, IdentitySources, NoApplication, RecoveryBoundaries, RecoveryRequired,
        RecoveryTiming, Source,
    };
    let erase = u32::try_from(ops.len()).unwrap() + 1;
    ops.extend([
        Op::PushBytes(0),
        Op::RoutineControl { routine: 1, sub: 1 },
        Op::Pop,
        Op::PushBytes(0),
        Op::ServiceRequest { service: 0x34 },
        Op::Pop,
        Op::PushBytes(0),
        Op::ServiceRequest { service: 0x37 },
        Op::Pop,
    ]);
    let mut program = program(ops, vec![vec![]]);
    let source = Some(Source::EcuService {
        target: 0,
        service_id: 1,
        field_id: 1,
    });
    program.identity = IdentitySources {
        vin: source,
        hardware_part_number: source,
        software_version: source,
    };
    program.flash.push(FlashRecovery {
        target: 0,
        flash_session: 2,
        stage: 1,
        max_resumes: 3,
        recovery_required: RecoveryRequired::Never,
        boundaries: RecoveryBoundaries {
            entry_pc: 0,
            erase_pc: erase,
            transfer_exit_pc: erase + 6,
            post_transfer_end_pc: erase + 8,
        },
        timing: RecoveryTiming {
            session_timeout_millis: 5000,
            teardown_margin_millis: 500,
            ecu_startup_millis: 2000,
            confirmation_window_millis: 10_000,
        },
        version_read_retries: 2,
        no_application: Some(NoApplication::Nrc(0x22)),
    });
    program
}

#[test]
fn a_flash_block_is_served_as_zeros_of_the_blocks_length() {
    let buf = flash_document(crate::declaration::FlashSegmentT {
        artifact_offset: 16,
        length: 10,
        block_size: 4,
        ..Default::default()
    });
    // The last block has two bytes; the log shows what the block held.
    let program = in_plan(vec![
        Op::PushI64(2),
        Op::FlashBlock {
            session: 2,
            segment: 0,
        },
        Op::LogFromStack { level: 1 },
    ]);
    let report = run(&buf, &program, &Script::new());
    assert_eq!(report.end, DryRunEnd::Finished, "{report:?}");
    assert_eq!(
        report.events.first(),
        Some(&DryRunEvent::Log {
            level: 1,
            message: "\0\0".into()
        })
    );
}

#[test]
fn a_flash_block_outside_the_declarations_ends_the_run_with_the_vms_error() {
    let buf = flash_document(crate::declaration::FlashSegmentT {
        length: 10,
        block_size: 4,
        ..Default::default()
    });
    let program = in_plan(vec![
        Op::PushI64(3),
        Op::FlashBlock {
            session: 2,
            segment: 0,
        },
    ]);
    let report = run(&buf, &program, &Script::new());
    assert_eq!(
        report.end,
        DryRunEnd::Vm(VmError::BlockOutOfRange {
            session: 2,
            segment: 0,
            index: 3,
            cause: None
        })
    );
}

#[test]
fn flash_blocks_are_not_charged_to_the_report() {
    // Eight blocks of the most one block holds are 128 MiB, twice the report's budget.
    let buf = flash_document(crate::declaration::FlashSegmentT {
        length: (crate::MAX_BYTES_LEN * 8) as u64,
        block_size: u32::try_from(crate::MAX_BYTES_LEN).unwrap(),
        ..Default::default()
    });
    let mut code = Vec::new();
    for index in 0..8 {
        code.extend([
            Op::PushI64(index),
            Op::FlashBlock {
                session: 2,
                segment: 0,
            },
            Op::Pop,
        ]);
    }
    let report = run(&buf, &in_plan(code), &Script::new());
    assert_eq!(report.end, DryRunEnd::Finished, "{report:?}");
}

#[test]
fn a_flash_transfer_event_holds_the_blocks_length_and_digest() {
    assert_eq!(block_digest(&[]), 0xcbf2_9ce4_8422_2325);
    // FNV-1a of "a", a published test vector.
    assert_eq!(block_digest(b"a"), 0xaf63_dc4c_8601_ec8c);
    let buf = document(Vec::new(), Vec::new());
    let loaded = load_ecu_document(&buf).expect("loads");
    let variant = loaded.variant().expect("a variant");
    let script = Script::new();
    let mut host = ScriptedHost {
        declarations: std::slice::from_ref(&variant),
        target: 0,
        script: &script,
        used: HashMap::new(),
        marks: HashMap::new(),
        pc: 0,
        events: Vec::new(),
        report_bytes: 0,
        over_budget: None,
    };
    host.flash_transfer(3, &[1, 2, 3]).expect("fits");
    assert_eq!(
        host.events,
        [DryRunEvent::FlashTransfer {
            block: 3,
            len: 3,
            digest: block_digest(&[1, 2, 3])
        }]
    );
    assert_eq!(host.report_bytes, EVENT_COST);
}

#[test]
fn a_log_past_the_budget_leaves_the_report_pc_on_the_log() {
    let buf = document(Vec::new(), Vec::new());
    let message = "x".repeat(crate::MAX_BYTES_LEN);
    let mut code = Vec::new();
    for _ in 0..8 {
        code.extend([Op::PushBytes(0), Op::LogFromStack { level: 1 }]);
    }
    let report = run(
        &buf,
        &program(code, vec![message.into_bytes()]),
        &Script::new(),
    );
    assert_eq!(report.end, DryRunEnd::Host(DryRunError::ReportTooLarge));
    // The over-budget log is the instruction at an odd pc.
    assert_eq!(report.pc % 2, 1, "{report:?}");
    assert_eq!(report.pc as usize, report.events.len() * 2 + 1);
}

#[test]
fn every_runtime_input_is_in_the_list_the_built_defaults_cover() {
    // A unit variant decodes from its one-byte tag; the tags that decode are the variants.
    let decoded: Vec<RuntimeInput> = (0..=255u8)
        .filter_map(|tag| postcard::from_bytes::<RuntimeInput>(&[tag]).ok())
        .collect();
    assert_eq!(decoded, ALL_INPUTS);
}

#[test]
fn a_flash_block_outside_a_plan_is_invalid() {
    let buf = flash_document(crate::declaration::FlashSegmentT {
        length: 10,
        block_size: 4,
        ..Default::default()
    });
    let program = program(
        vec![
            Op::PushI64(0),
            Op::FlashBlock {
                session: 2,
                segment: 0,
            },
        ],
        vec![],
    );
    let report = run(&buf, &program, &Script::new());
    assert_eq!(
        report.end,
        DryRunEnd::Invalid(crate::ProgramError::FlashBlockOutsidePlan { pc: 1 })
    );
}

// ---------------------------------------------------------------- ReadInput (ADR-338)

#[test]
fn a_read_input_gives_the_scripted_value_and_leaves_no_event() {
    use crate::RuntimeInput::{IgnitionOn, SupplyVoltageMillivolts};
    let buf = document(Vec::new(), Vec::new());
    let program = program(
        vec![
            Op::ReadInput {
                input: SupplyVoltageMillivolts,
            },
            Op::ReadInput { input: IgnitionOn },
            Op::CmpGt,
        ],
        Vec::new(),
    );
    let script = Script::new()
        .input(SupplyVoltageMillivolts, 12_000)
        .input(IgnitionOn, 0)
        // A later value for the same input replaces the earlier one.
        .input(SupplyVoltageMillivolts, 13_000);
    let report = run(&buf, &program, &script);
    assert_eq!(report.end, DryRunEnd::Finished);
    assert_eq!(report.events, []);
    assert_eq!(report.steps, 3);
}

#[test]
fn an_input_the_script_does_not_set_is_not_established() {
    use crate::RuntimeInput::{EngineRunning, IgnitionOn};
    let buf = document(Vec::new(), Vec::new());
    let program = program(
        vec![Op::ReadInput {
            input: EngineRunning,
        }],
        Vec::new(),
    );
    let report = run(&buf, &program, &Script::new().input(IgnitionOn, 1));
    assert_eq!(
        report.end,
        DryRunEnd::Host(DryRunError::NotScripted {
            what: "value for the runtime input"
        })
    );
    assert_eq!(report.steps, 0);
}

#[test]
fn a_decoded_form_is_charged_what_it_holds() {
    use crate::hmi::{HmiForm, HmiValue};
    let form = HmiForm {
        id: "confirm".to_owned(),
        params: (0..32)
            .map(|n| (format!("p{n}"), HmiValue::Bool(true)))
            .collect(),
    };
    let encoded = crate::hmi::encode_form(&form).unwrap().len();
    let cost = form_cost(&form);
    // Every parameter's pair counts, not just its few encoded bytes.
    assert!(cost >= 32 * size_of::<(String, HmiValue)>(), "{cost}");
    assert!(cost > 4 * encoded, "{cost} against {encoded} encoded");
    let text = HmiForm {
        id: "f".to_owned(),
        params: vec![("t".to_owned(), HmiValue::Text("x".repeat(1000)))],
    };
    assert_eq!(
        form_cost(&text),
        1 + size_of::<(String, HmiValue)>() + 1 + 1000
    );
}

// ---------------------------------------------------------------- Built defaults (ADR-391)

#[test]
fn the_built_defaults_answer_with_zeros_and_empty_positive_answers() {
    let script = Script::built_defaults();
    assert_eq!(script.keys, [vec![0u8; 4]]);
    assert_eq!(script.forms, [hmi::answered("")]);
    assert_eq!(script.records, [hmi::answered("")]);
    assert!(script.responses.is_empty() && script.seeds.is_empty());
    // Every input has the value 0, once.
    assert_eq!(script.inputs.len(), ALL_INPUTS.len());
    for input in ALL_INPUTS {
        assert!(script.inputs.contains(&(input, 0)), "{input:?}");
    }
}

#[test]
fn a_run_on_the_built_defaults_reads_every_input() {
    let buf = document(Vec::new(), Vec::new());
    let code = ALL_INPUTS
        .into_iter()
        .map(|input| Op::ReadInput { input })
        .collect::<Vec<_>>();
    let steps = code.len() as u64;
    let report = run(&buf, &program(code, Vec::new()), &Script::built_defaults());
    assert_eq!(report.end, DryRunEnd::Finished);
    assert_eq!(report.steps, steps);
    // The run ended on the instruction after the last (the pc of the finish).
    assert_eq!(u64::from(report.pc), steps);
}

#[test]
fn a_built_seed_is_never_zero_and_has_the_declared_length() {
    assert_eq!(built_seed_response(0x67, 0x01, None), [0x67, 1, 1, 2, 3, 4]);
    assert_eq!(built_seed_response(0x67, 0x01, Some(2)), [0x67, 1, 1, 2]);
    // Longer than the built seed: it repeats.
    assert_eq!(
        built_seed_response(0x67, 0x03, Some(6)),
        [0x67, 3, 1, 2, 3, 4, 1, 2]
    );
}

#[test]
fn select_target_is_accepted_by_the_dry_run() {
    let buf = document(vec![], vec![]);
    let code = vec![Op::SelectTarget { target: 0 }, Op::Wait { millis: 1 }];
    let report = run(&buf, &program(code, Vec::new()), &Script::new());
    assert_eq!(report.end, DryRunEnd::Finished, "{report:?}");
    // The target did not change, so the run records no change.
    assert_eq!(report.events, [DryRunEvent::Wait { millis: 1 }]);
    assert_eq!(report.target, 0);
}

// ---------------------------------------------------------------- Several targets (ADR-411)

/// `program` listing `count` targets, each with its own declaration hash. The VIN is read from
/// target 0, which a program of several targets requires.
fn program_with_targets(code: Vec<Op>, constants: Vec<Vec<u8>>, count: u8) -> Program {
    let mut program = program(code, constants);
    program.targets = (0..count)
        .map(|index| crate::Target {
            access: false,
            declarations: [index + 1; 32],
        })
        .collect();
    program.identity.vin = Some(crate::Source::EcuService {
        target: 0,
        service_id: 1,
        field_id: 1,
    });
    program
}

/// A dry run with one declaration part per buffer, in order.
fn run_targets(bufs: &[Vec<u8>], program: &Program, script: &Script) -> DryRunReport {
    let loaded: Vec<_> = bufs
        .iter()
        .map(|buf| load_ecu_document(buf).expect("test document loads"))
        .collect();
    let parts: Vec<_> = loaded
        .iter()
        .map(|document| document.variant().expect("a variant"))
        .collect();
    dry_run_targets(program, &parts, script, 10_000)
}

/// A document whose "read" service (0x22, prefix F1 89) has a positive response of one field of
/// `bits` bits, so the answer built from it is `1 + bits / 8` bytes.
fn read_document(bits: u32) -> Vec<u8> {
    document(
        vec![service(
            1,
            "read",
            0x22,
            &[0xF1, 0x89],
            vec![next(1, DataKind::Uint, bits)],
        )],
        vec![],
    )
}

/// The request `22 F1 89` of the "read" service, as `ServiceRequest` takes it (constant 0 holds
/// the payload), and a pop of the answer.
fn read_request() -> [Op; 3] {
    [
        Op::PushBytes(0),
        Op::ServiceRequest { service: 0x22 },
        Op::Pop,
    ]
}

fn read_constants() -> Vec<Vec<u8>> {
    vec![vec![0xF1, 0x89]]
}

/// The answers and whether they were built, of the report's `Request` events.
fn answers(report: &DryRunReport) -> Vec<(Vec<u8>, bool)> {
    report
        .events
        .iter()
        .filter_map(|event| match event {
            DryRunEvent::Request { answer, built, .. } => Some((answer.clone(), *built)),
            _ => None,
        })
        .collect()
}

#[test]
fn a_request_is_answered_from_the_current_targets_declarations() {
    // Part 0 builds a 3-byte answer to the read, part 1 an 8-byte one.
    let bufs = [read_document(16), read_document(56)];
    let mut code = Vec::new();
    code.extend(read_request());
    code.push(Op::SelectTarget { target: 1 });
    code.extend(read_request());
    code.push(Op::SelectTarget { target: 0 });
    code.extend(read_request());
    let program = program_with_targets(code, read_constants(), 2);
    // The built defaults script nothing per service, so the answers are built the same way.
    for script in [Script::new(), Script::built_defaults()] {
        let report = run_targets(&bufs, &program, &script);
        assert_eq!(report.end, DryRunEnd::Finished, "{report:?}");
        let lens: Vec<_> = answers(&report).iter().map(|(a, _)| a.len()).collect();
        assert_eq!(lens, [3, 8, 3], "{report:?}");
        let kinds: Vec<_> = report
            .events
            .iter()
            .map(|event| match event {
                DryRunEvent::Request { .. } => "request",
                DryRunEvent::SelectTarget { target: 1 } => "select 1",
                DryRunEvent::SelectTarget { target: 0 } => "select 0",
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            kinds,
            ["request", "select 1", "request", "select 0", "request"]
        );
        assert_eq!(report.target, 0);
    }
}

#[test]
fn a_program_that_never_switches_answers_from_the_primary() {
    let bufs = [read_document(16), read_document(56)];
    let mut code = Vec::new();
    code.extend(read_request());
    // Never taken: the jump over it is unconditional.
    code.push(Op::Jump(5));
    code.push(Op::SelectTarget { target: 1 });
    code.push(Op::Wait { millis: 1 });
    let program = program_with_targets(code, read_constants(), 2);
    let report = run_targets(&bufs, &program, &Script::new());
    assert_eq!(report.end, DryRunEnd::Finished, "{report:?}");
    assert_eq!(answers(&report), [(vec![0x62, 0, 0], true)]);
    assert!(
        !report
            .events
            .iter()
            .any(|event| matches!(event, DryRunEvent::SelectTarget { .. })),
        "{report:?}"
    );
    assert_eq!(report.target, 0);
}

/// Target 0 declares service 1 only. Target 1 declares service 7 (request 22, a one-byte
/// field).
fn two_distinct_parts() -> [Vec<u8>; 2] {
    [
        read_document(16),
        document(
            vec![service(
                7,
                "other",
                0x22,
                &[],
                vec![next(1, DataKind::Uint, 8)],
            )],
            vec![],
        ),
    ]
}

#[test]
fn a_field_is_decoded_through_the_current_targets_declarations() {
    let program = program_with_targets(
        vec![
            Op::SelectTarget { target: 1 },
            Op::PushBytes(0),
            Op::SendReceive { service: 7 },
            Op::DecodeField {
                service: 7,
                field: 1,
            },
            Op::Pop,
        ],
        vec![vec![0x22]],
        2,
    );
    let report = run_targets(&two_distinct_parts(), &program, &Script::new());
    assert_eq!(report.end, DryRunEnd::Finished, "{report:?}");
    assert_eq!(report.target, 1);
}

#[test]
fn a_service_only_another_target_declares_is_unknown() {
    // Service 1 is target 0's; target 1 is current.
    let program = program_with_targets(
        vec![
            Op::SelectTarget { target: 1 },
            Op::PushBytes(0),
            Op::SendReceive { service: 1 },
            Op::Pop,
        ],
        vec![vec![0x22]],
        2,
    );
    let report = run_targets(&two_distinct_parts(), &program, &Script::new());
    assert_eq!(
        report.end,
        DryRunEnd::Host(DryRunError::UnknownService { service: 1 }),
        "{report:?}"
    );
    assert_eq!(report.target, 1);
}

#[test]
fn a_part_count_other_than_the_targets_is_refused() {
    let part = read_document(16);
    let wait = vec![Op::Wait { millis: 1 }];
    let refused =
        |expected, given| DryRunEnd::Host(DryRunError::DeclarationParts { expected, given });
    // Two targets, one part; one target, two parts.
    let two = program_with_targets(wait.clone(), Vec::new(), 2);
    let report = run_targets(std::slice::from_ref(&part), &two, &Script::new());
    assert_eq!(report.end, refused(2, 1));
    assert_eq!((report.steps, report.pc, report.target), (0, 0, 0));
    assert!(report.events.is_empty());
    let one = program(wait, Vec::new());
    let report = run_targets(&[part.clone(), part.clone()], &one, &Script::new());
    assert_eq!(report.end, refused(1, 2));
    // No part at all is a mismatch too, even for a program with no target list.
    let report = run_targets(&[], &one, &Script::new());
    assert_eq!(report.end, refused(1, 0));
    // The program's own fault is reported first.
    let out_of_range = program_with_targets(vec![Op::SelectTarget { target: 2 }], Vec::new(), 2);
    let report = run_targets(&[part], &out_of_range, &Script::new());
    assert_eq!(
        report.end,
        DryRunEnd::Invalid(ProgramError::TargetOutOfRange { pc: 0, target: 2 })
    );
}

#[test]
fn a_scripted_response_addresses_one_target() {
    let bufs = [read_document(16), read_document(16)];
    let mut code = Vec::new();
    code.extend(read_request());
    code.extend(read_request());
    code.push(Op::SelectTarget { target: 1 });
    code.extend(read_request());
    code.extend(read_request());
    let program = program_with_targets(code, read_constants(), 2);
    // `response` is target 0's, so target 1 builds its answers; `response_on(1, ..)` is target
    // 1's own list, used up in its own order; an answer for target 5 is never used.
    let script = Script::new()
        .response("read", vec![0x62, 0xA1])
        .response_on(1, "read", vec![0x62, 0xB1])
        .response_on(1, "read", vec![0x62, 0xB2])
        .response_on(5, "read", vec![0x62, 0xEE]);
    let report = run_targets(&bufs, &program, &script);
    assert_eq!(report.end, DryRunEnd::Finished, "{report:?}");
    assert_eq!(
        answers(&report),
        [
            (vec![0x62, 0xA1], false),
            // Target 0's list is used up: its last answer again.
            (vec![0x62, 0xA1], false),
            (vec![0x62, 0xB1], false),
            (vec![0x62, 0xB2], false),
        ]
    );
    // Only target 0 scripted: target 1 builds.
    let report = run_targets(
        &bufs,
        &program,
        &Script::new().response("read", vec![0x62, 1]),
    );
    assert_eq!(
        answers(&report)[2..],
        [(vec![0x62, 0, 0], true), (vec![0x62, 0, 0], true)]
    );
}

/// `security_access_program`'s code with `inserted` ops put in at `at`, the jump target moved
/// with them.
fn security_access_with(at: usize, inserted: &[Op]) -> Program {
    let mut code = security_access_program().code;
    for op in &mut code {
        if let Op::JumpIfFalse(target) = op
            && *target as usize >= at
        {
            *target += u32::try_from(inserted.len()).unwrap();
        }
    }
    code.splice(at..at, inserted.iter().cloned());
    program_with_targets(code, vec![vec![1], vec![0x7F], vec![2]], 2)
}

#[test]
fn a_scripted_seed_addresses_one_target() {
    let bufs = [document(vec![], vec![]), document(vec![], vec![])];
    // The expansion on target 0, then twice on target 1.
    let first = security_access_program();
    let mut code = Vec::new();
    let expand = |code: &mut Vec<Op>| {
        let shift = u32::try_from(code.len()).unwrap();
        code.extend(first.code.iter().map(|op| match op {
            Op::JumpIfFalse(target) => Op::JumpIfFalse(target + shift),
            other => other.clone(),
        }));
    };
    expand(&mut code);
    code.push(Op::SelectTarget { target: 1 });
    expand(&mut code);
    expand(&mut code);
    let program = program_with_targets(code, first.constants.clone(), 2);
    // Target 1's list is scripted first and is negative then positive; target 0's is positive.
    // A list or a count shared by the targets would give target 0 the negative answer or
    // target 1's first call the positive one.
    let script = Script::new()
        .seed_on(1, vec![0x7F, 0x27, 0x37])
        .seed_on(1, vec![0x67, 1, 7, 6])
        .seed(vec![0x67, 1, 9, 8])
        .key(vec![0x55]);
    let report = run_targets(&bufs, &program, &script);
    assert_eq!(report.end, DryRunEnd::Finished, "{report:?}");
    let [seed0, access0, key0, select, seed1, seed2, access1, key1] = &report.events[..] else {
        panic!("{report:?}");
    };
    assert_eq!(profile_request(seed0).1, &[0x67, 1, 9, 8][..]);
    assert!(matches!(access0, DryRunEvent::SecurityAccess { .. }));
    assert_eq!(profile_request(key0).0, PROFILE_KEY_REQUEST);
    assert_eq!(select, &DryRunEvent::SelectTarget { target: 1 });
    assert_eq!(profile_request(seed1).1, &[0x7F, 0x27, 0x37][..]);
    assert_eq!(profile_request(seed2).1, &[0x67, 1, 7, 6][..]);
    assert!(matches!(
        access1,
        DryRunEvent::SecurityAccess { seed, .. } if seed == &[7, 6]
    ));
    assert_eq!(profile_request(key1).0, PROFILE_KEY_REQUEST);
    assert_eq!(report.target, 1);
}

#[test]
fn a_select_target_past_the_budget_leaves_the_report_pc_on_it() {
    let buf = document(Vec::new(), Vec::new());
    // Eight logs that leave 8 bytes of the budget, less than a change of target costs.
    let len = MAX_REPORT_BYTES / 8 - EVENT_COST - 1;
    assert!(len <= crate::MAX_BYTES_LEN);
    let message = "x".repeat(len);
    let mut code = Vec::new();
    for _ in 0..8 {
        code.extend([Op::PushBytes(0), Op::LogFromStack { level: 1 }]);
    }
    let select = u32::try_from(code.len()).unwrap();
    code.push(Op::SelectTarget { target: 1 });
    code.push(Op::Wait { millis: 1 });
    let program = program_with_targets(code, vec![message.into_bytes()], 2);
    let report = run_targets(&[buf.clone(), buf], &program, &Script::new());
    assert_eq!(report.end, DryRunEnd::Host(DryRunError::ReportTooLarge));
    // The logs fit, so the change of target is the one that goes over.
    assert_eq!(report.pc, select, "{report:?}");
    assert_eq!(report.target, 1);
    assert!(
        !matches!(report.events.last(), Some(DryRunEvent::SelectTarget { .. })),
        "{report:?}"
    );
}

#[test]
fn a_select_target_between_the_seed_and_the_access_step_ends_the_scan() {
    let bufs = [document(vec![], vec![]), document(vec![], vec![])];
    // Between the seed request (pc 1) and `SecurityAccess` (pc 16).
    let program = security_access_with(11, &[Op::SelectTarget { target: 1 }]);
    let report = run_targets(&bufs, &program, &Script::new().key(vec![1]));
    assert_eq!(
        report.end,
        DryRunEnd::Host(DryRunError::Undeclared {
            request: vec![0x27, 1]
        }),
        "{report:?}"
    );
    assert_eq!(report.pc, 1);

    // Between `SecurityAccess` and the send-key request.
    let program = security_access_with(17, &[Op::SelectTarget { target: 1 }]);
    let script = Script::new().seed(vec![0x67, 1, 9, 8]).key(vec![0x55]);
    let report = run_targets(&bufs, &program, &script);
    assert!(
        matches!(report.end, DryRunEnd::Host(DryRunError::Undeclared { .. })),
        "{report:?}"
    );
    assert_eq!(report.pc, 19, "{report:?}");
    assert_eq!(report.target, 1);
}

#[test]
fn a_select_target_before_the_expansion_leaves_it_paired() {
    let bufs = [document(vec![], vec![]), document(vec![], vec![])];
    let program = security_access_with(0, &[Op::SelectTarget { target: 1 }]);
    let report = run_targets(&bufs, &program, &Script::new().key(vec![0xAA]));
    assert_eq!(report.end, DryRunEnd::Finished, "{report:?}");
    let [select, seed, access, key] = &report.events[..] else {
        panic!("{report:?}");
    };
    assert_eq!(select, &DryRunEvent::SelectTarget { target: 1 });
    assert_eq!(profile_request(seed).0, PROFILE_SEED_REQUEST);
    assert!(matches!(access, DryRunEvent::SecurityAccess { .. }));
    assert_eq!(profile_request(key).0, PROFILE_KEY_REQUEST);
}
