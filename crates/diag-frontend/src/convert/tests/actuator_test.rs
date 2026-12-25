//! The procedure's declaration that it is an actuator test (subset 4.9, ADR-558).

use super::*;
use crate::star::StarCode;

/// The example with one IO control item, whose `freeze` service takes no parameter.
fn with_io_control() -> Vec<(String, Vec<u8>)> {
    with(
        example(),
        "io_controls.csv",
        "did,controls,session,time_limit_ms\nactiveSession,freeze,0x03,1000\n",
    )
}

/// The program of each variant `source` lowers to.
fn programs_of(source: &str) -> Vec<diag_ir::Program> {
    let converted = convert(with(with_io_control(), "main.star", source));
    converted
        .documents
        .iter()
        .map(|converted| {
            let document = load_ecu_document(&converted.bytes).expect("the document loads");
            let bytes = document.procedure().expect("a program");
            postcard::from_bytes(bytes.bytes()).expect("a program")
        })
        .collect()
}

/// Whether the program of every variant is marked as an actuator test.
fn marks_of(source: &str) -> Vec<bool> {
    programs_of(source)
        .iter()
        .map(|program| program.actuator_test)
        .collect()
}

/// The line and hint of each error `source` is rejected with, all of them bad annotations.
fn refused(source: &str) -> Vec<(u32, String)> {
    let rejected = procedures(with(example(), "main.star", source)).expect_err("refused");
    rejected
        .errors
        .iter()
        .map(|e| {
            assert_eq!(e.code, StarCode::BadAnnotation, "{e:?}");
            (e.line, e.hint.clone())
        })
        .collect()
}

#[test]
fn a_declared_procedure_is_marked() {
    let source = "# @actuatorTest\ndef main():\n    diag.log(1, \"run\")\n";
    assert_eq!(marks_of(source), [true, true]);
}

#[test]
fn an_undeclared_procedure_is_not_marked_when_it_controls_an_output() {
    let source = "def main():\n    diag.request(0x2F, {\"did\": 0xF186, \"control\": 0x02})\n";
    let programs = programs_of(source);
    // Each program does send the IO control request.
    assert!(programs.iter().all(|p| {
        p.code
            .iter()
            .any(|op| matches!(op, diag_ir::Op::ServiceRequest { service: 0x2F, .. }))
    }));
    assert_eq!(marks_of(source), [false, false]);
}

#[test]
fn the_declaration_and_the_preconditions_stand_before_main_in_either_order() {
    for header in [
        "# @actuatorTest\n# @preconditions voltage\n",
        "# @preconditions voltage\n\n# The pump runs.\n# @actuatorTest\n",
    ] {
        let source = format!(
            "{header}def main():\n    diag.request(0x2F, {{\"did\": 0xF186, \"control\": 0x02}})\n"
        );
        for program in programs_of(&source) {
            assert!(program.actuator_test, "{header}");
            assert!(program.preconditions.voltage_mv.is_some(), "{header}");
        }
    }
}

#[test]
fn a_section_of_main_may_stand_between_the_declaration_and_main() {
    for header in [
        "# @actuatorTest\n# @section uninterruptible\n",
        "# @section uninterruptible\n# @actuatorTest\n",
    ] {
        let source = format!(
            "{header}def main():\n    diag.request(0x2F, {{\"did\": 0xF186, \"control\": 0x02}})\n"
        );
        for program in programs_of(&source) {
            assert!(program.actuator_test, "{header}");
            assert!(!program.sections.is_empty(), "{header}");
        }
    }
}

#[test]
fn a_misused_declaration_is_refused_at_its_line() {
    let cases = [
        // An argument.
        ("# @actuatorTest pump\ndef main():\n    pass\n", 1),
        // Twice.
        (
            "# @actuatorTest\n# @actuatorTest\ndef main():\n    pass\n",
            2,
        ),
        // Before another function.
        (
            "# @actuatorTest\ndef step():\n    pass\n\ndef main():\n    step()\n",
            1,
        ),
        // Inside the body.
        ("def main():\n    # @actuatorTest\n    pass\n", 2),
        // After code on the same line.
        ("LIMIT = 1  # @actuatorTest\ndef main():\n    pass\n", 1),
        // A trailing comment reads as arguments.
        ("# @actuatorTest # the pump\ndef main():\n    pass\n", 1),
    ];
    for (source, line) in cases {
        let found = refused(source);
        let [(at, hint)] = &found[..] else {
            panic!("one error for {source:?}: {found:?}");
        };
        assert_eq!(*at, line, "{source:?}");
        assert!(hint.contains("`@actuatorTest`"), "{hint}");
    }
}
