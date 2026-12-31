//! The services `io_controls.csv` generates (csv-tables 4.16) and the `diag.request` calls that
//! select them.

use diag_ir::declaration::{PositiveResponse, Request, ServiceT};
use diag_ir::decode::{PhysicalValue, decode_positive_response};
use diag_ir::encode::{ParamValue, encode_request};

use super::services::appended;
use super::*;
use crate::star::StarCode;

/// The service named `name` in the first variant's document.
fn service<'d>(document: &'d EcuDocumentT, name: &str) -> Option<&'d ServiceT> {
    variant(document)
        .services
        .iter()
        .flatten()
        .find(|s| s.short_name.as_deref() == Some(name))
}

/// The example, whose `coolingFan` item has two parameters, with the items `rows` instead.
fn with_items(rows: &str) -> Vec<(String, Vec<u8>)> {
    with(
        example(),
        "io_controls.csv",
        &format!("variants,did,controls,session,security,time_limit_ms\n{rows}"),
    )
}

/// Runs `body` on the request and positive response of the service `name` of the first
/// variant's document of `files`.
fn on_service<T>(
    files: Vec<(String, Vec<u8>)>,
    name: &str,
    body: impl FnOnce(Request<'_>, PositiveResponse<'_>) -> T,
) -> T {
    let converted = convert(files);
    let document = load_ecu_document(&converted.documents[0].bytes).expect("the document loads");
    let service = document
        .variant()
        .and_then(|v| v.services())
        .and_then(|services| services.iter().find(|s| s.short_name() == Some(name)))
        .unwrap_or_else(|| panic!("no service {name}"));
    body(
        service.request().expect("a request"),
        service.positive().expect("a positive response"),
    )
}

#[test]
fn an_item_generates_return_control_and_the_controls_it_lists() {
    let documents = documents(&convert(with_items(",coolingFan,freeze,0x03,0x05,2500\n")));
    let document = &documents[0];
    for absent in ["coolingFan.reset", "coolingFan.adjust"] {
        assert!(service(document, absent).is_none(), "{absent}");
    }
    // (name, control parameter, time limit)
    for (name, parameter, limit) in [
        ("coolingFan.returnControl", 0x00, 0),
        ("coolingFan.freeze", 0x02, 2500),
    ] {
        let s = service(document, name).expect("generated");
        let request = s.request.as_deref().expect("a request");
        let positive = s.positive.as_deref().expect("a response");
        let prefix = Some(vec![0xFD, 0x08, parameter]);
        assert_eq!((request.sid, &request.prefix), (0x2F, &prefix), "{name}");
        assert_eq!((positive.sid, &positive.prefix), (0x6F, &prefix), "{name}");
        assert_eq!(
            (s.required_session, s.required_security_level),
            (3, 5),
            "{name}"
        );
        assert_eq!(s.control_time_limit_millis, limit, "{name}");
    }
    // Only the services that take control of an item carry a limit.
    let read = service(document, "coolingFan.read").expect("the DID's read");
    assert_eq!(read.control_time_limit_millis, 0);
}

#[test]
fn settling_nrcs_go_to_return_control_and_stop_only() {
    let files = with(
        example(),
        "io_controls.csv",
        "did,controls,session,time_limit_ms,released_nrcs\ncoolingFan,freeze,0x03,1000,0x31;0x33\n",
    );
    let files = with(
        files,
        "routines.csv",
        "name,rid,start,stop,results,stopped_nrcs\n\
         eraseMemory,0xFF00,yes,yes,yes,0x24\n\
         checkProgrammingDependencies,0xFF01,yes,yes,no,\n",
    );
    let converted = convert(files);
    let document = load_ecu_document(&converted.documents[0].bytes).expect("the document loads");
    let listed: Vec<(&str, Vec<u8>)> = document
        .variant()
        .and_then(|v| v.services())
        .expect("services")
        .iter()
        .filter_map(|s| Some((s.short_name()?, s.settling_nrcs()?.iter().collect())))
        .collect();
    assert_eq!(
        listed,
        [
            ("eraseMemory.stop", vec![0x24]),
            ("coolingFan.returnControl", vec![0x31, 0x33]),
        ]
    );
}

#[test]
fn every_control_is_generated_with_its_parameter() {
    let documents = documents(&convert(example()));
    for (name, parameter) in [("reset", 0x01), ("adjust", 0x03)] {
        let s = service(&documents[0], &format!("coolingFan.{name}")).expect("generated");
        let request = s.request.as_deref().expect("a request");
        assert_eq!(request.prefix, Some(vec![0xFD, 0x08, parameter]), "{name}");
        assert_eq!(s.control_time_limit_millis, 30_000, "{name}");
    }
}

#[test]
fn an_adjustment_sends_the_record_and_the_mask_and_decodes_the_record() {
    on_service(example(), "coolingFan.adjust", |request, response| {
        let values = HashMap::from([
            ("dutyCycle", ParamValue::Int(0x32)),
            ("relayOn", ParamValue::Int(1)),
            ("mask", ParamValue::Int(0x80)),
        ]);
        assert_eq!(
            encode_request(&request, &values).expect("encodes"),
            [0xFD, 0x08, 0x03, 0x32, 0x01, 0x80]
        );
        // The record starts after the control parameter, not after the identifier.
        let decoded = decode_positive_response(&response, None, &[0x6F, 0xFD, 0x08, 3, 0x32, 1])
            .expect("decodes");
        let values: Vec<(&str, PhysicalValue)> = decoded
            .iter()
            .map(|f| (f.short_name.as_str(), f.value.clone()))
            .collect();
        assert_eq!(
            values,
            [
                ("dutyCycle", PhysicalValue::Unsigned(0x32)),
                ("relayOn", PhysicalValue::Unsigned(1)),
            ]
        );
    });
}

#[test]
fn a_request_that_takes_no_state_sends_only_the_mask() {
    on_service(example(), "coolingFan.returnControl", |request, _| {
        let values = HashMap::from([("mask", ParamValue::Int(0xC0))]);
        assert_eq!(
            encode_request(&request, &values).expect("encodes"),
            [0xFD, 0x08, 0x00, 0xC0]
        );
    });
}

#[test]
fn the_mask_has_a_bit_for_each_field_in_whole_bytes() {
    // Parameters of the record, and the mask bytes that follow it.
    for (parameters, mask_bytes) in [(1, 0), (2, 1), (8, 1), (9, 2), (56, 7)] {
        let fields: Vec<String> = (0..parameters)
            .map(|i| format!("did:item,f{i},,,uint,8,,,,,,,,,"))
            .collect();
        let fields: Vec<&str> = fields.iter().map(String::as_str).collect();
        let files = appended(
            with_items(",item,adjust,0x03,,1000\n"),
            "fields.csv",
            &fields,
        );
        let files = appended(files, "dids.csv", &[",item,0x2000,yes,no,,,"]);
        on_service(files, "item.adjust", |request, _| {
            let names: Vec<String> = (0..parameters).map(|i| format!("f{i}")).collect();
            let mut values: HashMap<&str, ParamValue<'_>> = names
                .iter()
                .map(|n| (n.as_str(), ParamValue::Int(0)))
                .collect();
            if mask_bytes > 0 {
                // Every bit of the mask's width.
                let all = (1_i64 << (8 * mask_bytes)) - 1;
                values.insert("mask", ParamValue::Int(all));
            }
            let operand = encode_request(&request, &values).expect("encodes");
            assert_eq!(operand.len(), 3 + parameters + mask_bytes, "{parameters}");
            assert!(operand[3 + parameters..].iter().all(|&b| b == 0xFF));
        });
    }
}

#[test]
fn items_of_one_did_in_different_variants_keep_their_own_services() {
    let documents = documents(&convert(with_items(
        "exampleEcuV1,coolingFan,freeze,0x03,,1000\n\
         exampleEcuV2,coolingFan,freeze,0x40,,2000\n",
    )));
    let freeze = |d: usize| service(&documents[d], "coolingFan.freeze").expect("generated");
    assert_ne!(freeze(0).id, freeze(1).id);
    assert_eq!(
        (freeze(0).required_session, freeze(1).required_session),
        (3, 0x40)
    );
    for document in &documents {
        let mut ids: Vec<u32> = variant(document)
            .services
            .iter()
            .flatten()
            .map(|s| s.id)
            .collect();
        let all = ids.len();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), all, "service ids are unique in a document");
    }
}

const CONTROL_THE_FAN: &str = "\
def main():
    diag.request(0x2F, {\"did\": 0xFD08, \"control\": 3, \"dutyCycle\": 80, \"relayOn\": 1, \"mask\": 0xC0})
    diag.request(0x2F, {\"did\": 0xFD08, \"control\": 2, \"mask\": 0x80})
    diag.request(0x2F, {\"did\": 0xFD08, \"control\": 0, \"mask\": 0xC0})
";

#[test]
fn a_procedure_controls_an_item_with_diag_request() {
    // The conversion, its dry run included, accepts the procedure.
    let sent = requests_sent(CONTROL_THE_FAN);
    assert_eq!(
        sent[0].1,
        [
            (0x2F, vec![0xFD, 0x08, 0x03, 80, 1, 0xC0]),
            (0x2F, vec![0xFD, 0x08, 0x02, 0x80]),
            (0x2F, vec![0xFD, 0x08, 0x00, 0xC0]),
        ]
    );
}

#[test]
fn a_procedure_reads_the_record_from_an_adjustment_s_response() {
    let source = "def main():\n    \
                  on = diag.request(0x2F, {\"did\": 0xFD08, \"control\": 3, \"dutyCycle\": 80, \
                  \"relayOn\": 1, \"mask\": 0xC0})\n    \
                  if on[\"ok\"] and on[\"fields\"][\"dutyCycle\"] == 70:\n        \
                  diag.log(1, \"reported\")\n";
    assert_eq!(
        answered(source, &[&[0x6F, 0xFD, 0x08, 0x03, 70, 1]]).expect("runs"),
        ["reported"]
    );
}

#[test]
fn a_call_that_names_no_generated_control_is_refused() {
    for params in [
        // Without the mask of a record of two parameters.
        "{\"did\": 0xFD08, \"control\": 2}",
        // A parameter only `adjust` takes.
        "{\"did\": 0xFD08, \"control\": 2, \"mask\": 0x80, \"dutyCycle\": 1}",
        // Not a control the item lists or has.
        "{\"did\": 0xFD08, \"control\": 4, \"mask\": 0x80}",
    ] {
        let source = format!("def main():\n    diag.request(0x2F, {params})\n");
        let codes: Vec<StarCode> = request_errors(&source).into_iter().map(|e| e.0).collect();
        assert_eq!(codes, [StarCode::UnknownService], "{params}");
    }
}
