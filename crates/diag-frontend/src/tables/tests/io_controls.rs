//! `io_controls.csv` (csv-tables 4.16) and the rules it adds to other tables.

use super::*;

const HEADER: &str = "variants,did,controls,session,security,time_limit_ms";

/// The resolve errors of the example with these `io_controls.csv` rows.
fn rows(rows: &[&str]) -> Vec<(ErrorCode, String, Option<u32>, Option<String>)> {
    resolved_with("io_controls.csv", HEADER, rows)
}

/// The errors of a definition whose one item is on the DID `item`, with these rows added to
/// `fields.csv`: the item's `controls` are as given.
fn record(
    controls: &str,
    fields: &[&str],
) -> Vec<(ErrorCode, String, Option<u32>, Option<String>)> {
    let appended = |file: &str, added: &[String]| {
        let (_, contents) = example()
            .into_iter()
            .find(|(name, _)| name == file)
            .expect("a table of the example");
        let mut contents = String::from_utf8(contents).expect("UTF-8");
        for row in added {
            contents.push_str(row);
            contents.push('\n');
        }
        contents
    };
    let fields: Vec<String> = fields.iter().map(|f| format!("did:item,{f}")).collect();
    let dids = appended("dids.csv", &[",item,0x2000,yes,no,,,".to_owned()]);
    let fields = appended("fields.csv", &fields);
    let io = format!("{HEADER}\n,item,{controls},0x03,,1000\n");
    let mut files = with("io_controls.csv", &io);
    files.retain(|(n, _)| n != "dids.csv" && n != "fields.csv");
    files.push(("dids.csv".into(), dids.into_bytes()));
    files.push(("fields.csv".into(), fields.into_bytes()));
    resolved(files)
}

/// The errors of `record`, as (code, file, column).
fn record_errors(controls: &str, fields: &[&str]) -> Vec<(ErrorCode, String, Option<String>)> {
    record(controls, fields)
        .into_iter()
        .map(|(code, file, _, column)| (code, file, column))
        .collect()
}

/// One `fields.csv` error at `column`.
fn field_error(code: ErrorCode, column: &str) -> Vec<(ErrorCode, String, Option<String>)> {
    vec![(code, "fields.csv".to_owned(), Some(column.to_owned()))]
}

/// A `uint` field row of the item, at the end of the record so far.
const BYTE: &str = "a,,,uint,8,,,,,,,,,";

#[test]
fn an_item_names_a_did_of_its_variants() {
    assert_eq!(
        rows(&[",nothing,freeze,0x03,,1000"]),
        [at(
            UnknownReference,
            "io_controls.csv",
            Some(2),
            Some("did")
        )]
    );
    // supplyVoltage is only in the second variant.
    assert_eq!(
        rows(&[",supplyVoltage,freeze,0x03,,1000"]),
        [at(
            UnknownReference,
            "io_controls.csv",
            Some(2),
            Some("did")
        )]
    );
    assert_eq!(rows(&["exampleEcuV2,supplyVoltage,freeze,0x03,,1000"]), []);
}

#[test]
fn a_did_has_one_item_in_each_variant() {
    assert_eq!(
        rows(&[
            ",coolingFan,freeze,0x03,,1000",
            "exampleEcuV2,coolingFan,reset,0x03,,1000",
        ]),
        [at(Duplicate, "io_controls.csv", Some(3), Some("did"))]
    );
    assert_eq!(
        rows(&[
            "exampleEcuV1,coolingFan,freeze,0x03,,1000",
            "exampleEcuV2,coolingFan,reset,0x03,,1000",
        ]),
        []
    );
}

#[test]
fn an_item_states_its_controls_session_and_time_limit() {
    let cases = [
        (",coolingFan,,0x03,,1000", MissingColumn, "controls"),
        (",coolingFan,hold,0x03,,1000", BadValue, "controls"),
        (",coolingFan,freeze;freeze,0x03,,1000", BadValue, "controls"),
        (",coolingFan,freeze,,,1000", MissingColumn, "session"),
        (",coolingFan,freeze,0,,1000", BadValue, "session"),
        (",coolingFan,freeze,0x01,,1000", BadValue, "session"),
        (",coolingFan,freeze,0x03,,", MissingColumn, "time_limit_ms"),
        (",coolingFan,freeze,0x03,,0", BadValue, "time_limit_ms"),
    ];
    for (row, code, column) in cases {
        assert_eq!(
            table_errors("io_controls.csv", HEADER, &[row]),
            [cell(code, 2, column)],
            "{row}"
        );
    }
    // Leaving the column out of the header is refused too.
    assert_eq!(
        table_errors(
            "io_controls.csv",
            "did,controls,session",
            &["coolingFan,freeze,0x03"]
        ),
        [cell(MissingColumn, 1, "time_limit_ms")]
    );
}

#[test]
fn the_nrcs_that_settle_a_control_or_a_stop_are_not_transient() {
    let header = format!("{HEADER},released_nrcs");
    for (list, accepted) in [
        ("", true),
        ("0x31;0x33", true),
        ("0x21", false),
        ("0x31;0x78", false),
        ("120", false),
        ("0", false),
        ("0x31;0x31", false),
        ("0x31;49", false),
    ] {
        let row = format!(",coolingFan,freeze,0x03,,1000,{list}");
        let expected = if accepted {
            vec![]
        } else {
            vec![cell(BadValue, 2, "released_nrcs")]
        };
        assert_eq!(
            table_errors("io_controls.csv", &header, &[&row]),
            expected,
            "{list}"
        );
    }
    let header = "name,rid,start,stop,stopped_nrcs";
    for (row, accepted) in [
        ("lamp,0x0601,yes,yes,0x24;0x33", true),
        ("lamp,0x0601,yes,no,", true),
        ("lamp,0x0601,yes,yes,0x21", false),
        ("lamp,0x0601,yes,yes,0x78", false),
        // A routine with no stop has nothing for the list to settle.
        ("lamp,0x0601,yes,no,0x24", false),
    ] {
        let expected = if accepted {
            vec![]
        } else {
            vec![cell(BadValue, 2, "stopped_nrcs")]
        };
        assert_eq!(
            table_errors("routines.csv", header, &[row]),
            expected,
            "{row}"
        );
    }
}

#[test]
fn services_csv_does_not_declare_an_io_control() {
    assert_eq!(
        table_errors("services.csv", "name,sid", &["ioControl,0x2F"]),
        [cell(Unsupported, 2, "sid")]
    );
}

#[test]
fn an_item_s_record_holds_only_values_the_requests_can_send() {
    assert_eq!(record_errors("adjust", &[BYTE]), []);
    assert_eq!(
        record_errors("freeze", &["a,,,uint,8,,,,,,0x01,,,"]),
        field_error(Unsupported, "const")
    );
    for name in ["control", "mask"] {
        let field = format!("{name},,,uint,8,,,,,,,,,");
        assert_eq!(
            record_errors("freeze", &[&field]),
            field_error(Duplicate, "name"),
            "{name}"
        );
    }
    // A DID that is not written is still held to the request rules (5.5).
    assert_eq!(
        record_errors("freeze", &["a,,,uint,4,,,,,,,,,"]),
        field_error(Unsupported, "bits")
    );
}

#[test]
fn an_enable_mask_cannot_follow_a_value_that_runs_to_the_end() {
    let open = "text,,,ascii,,terminated,,,,,,,,";
    // Alone there is no mask, and without `adjust` the record is never sent.
    assert_eq!(record_errors("adjust", &[open]), []);
    assert_eq!(record_errors("freeze", &[BYTE, open]), []);
    assert_eq!(
        record_errors("adjust", &[BYTE, open]),
        field_error(Unsupported, "length")
    );
}

#[test]
fn an_item_s_record_has_no_more_fields_than_a_mask_has_bits() {
    let fields: Vec<String> = (0..57).map(|i| format!("f{i},,,uint,8,,,,,,,,,")).collect();
    let fields: Vec<&str> = fields.iter().map(String::as_str).collect();
    assert_eq!(record_errors("freeze", &fields[..56]), []);
    assert_eq!(
        record_errors("freeze", &fields),
        field_error(Unsupported, "name")
    );
}

#[test]
fn a_routine_service_row_that_only_differs_in_what_is_ignored_is_refused() {
    // The example's routines and one more, `lamp`.
    let example = example_text("routines.csv");
    let columns = example.lines().next().expect("header").split(',').count();
    let lamp = format!("lamp,0x0210,yes,yes{}", ",".repeat(columns - 4));
    let routines = format!("{}\n{lamp}\n", example.trim_end());
    // Constants beside the stop service of `lamp`: the suppressPosRspMsgIndicationBit set, and
    // a further constant after the routine identifier.
    for (constants, refused) in [
        (&["0x82", "0x0210"][..], true),
        (&["0x02", "0x0210", "0x00"], true),
        (&["0x02", "0x0211"], false),
    ] {
        let rows: Vec<String> = constants
            .iter()
            .enumerate()
            .map(|(i, constant)| {
                let (byte, bits) = if i == 0 { (0, 8) } else { (2 * i - 1, 16) };
                let bits = if i == 2 { 8 } else { bits };
                format!("request:twin,c{i},{byte},,uint,{bits},,,,,,{constant},,,,,")
            })
            .collect();
        let rows: Vec<&str> = rows.iter().map(String::as_str).collect();
        let (mut files, _) = with_fields(&rows, &[",twin,0x31"]);
        files.retain(|(name, _)| name != "routines.csv");
        files.push(("routines.csv".into(), routines.clone().into_bytes()));
        let found: Vec<(ErrorCode, String)> = resolved(files)
            .into_iter()
            .map(|(code, file, ..)| (code, file))
            .collect();
        let expected = if refused {
            vec![(Duplicate, "services.csv".to_owned())]
        } else {
            vec![]
        };
        assert_eq!(found, expected, "{constants:?}");
    }
}
