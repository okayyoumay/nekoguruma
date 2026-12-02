//! IR golden tests (design 12.1): the example ECU definition with `golden/procedure.star`,
//! converted to IR, the requests its programs send answered from `golden/responses.txt`, and the
//! values its declarations decode from that file, compared with the expected files in `golden/`.
//!
//! An intended change to any of them is recorded by running the test with
//! `NGR_UPDATE_GOLDEN=1`, which rewrites the expected files; review their diff before committing
//! it.
#![expect(clippy::cast_possible_truncation, reason = "staged adoption, ADR-502")]

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use diag_frontend::convert::{lower_procedures, to_ir};
use diag_frontend::tables::{read_files, resolve};
use diag_ir::declaration::{EcuVariant, load_ecu_document};
use diag_ir::decode::decode_positive_response;
use diag_ir::hmi::{HmiForm, HmiValue, decode_form};
use diag_ir::{DiagHost, Program, StepOutcome, Vm};

fn crate_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// A text file with its line endings made `\n`, so a Windows checkout reads the same bytes.
fn read_text(path: &Path) -> String {
    std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
        .replace("\r\n", "\n")
}

/// The example definition's files with the golden procedure, by name.
fn inputs() -> Vec<(String, Vec<u8>)> {
    let dir = crate_dir().join("examples/example-ecu");
    let mut files: Vec<(String, Vec<u8>)> = std::fs::read_dir(&dir)
        .expect("example directory")
        .map(|entry| {
            let entry = entry.expect("entry");
            let name = entry.file_name().into_string().expect("UTF-8 name");
            (name, read_text(&entry.path()).into_bytes())
        })
        .collect();
    let procedure = read_text(&crate_dir().join("tests/golden/procedure.star"));
    files.push(("procedure.star".to_owned(), procedure.into_bytes()));
    files.sort();
    files
}

/// The inputs in `golden/`, which are not expected outputs.
const INPUTS: [&str; 2] = ["procedure.star", "responses.txt"];

/// Compares `actual` with the expected file `name`, or rewrites it under `NGR_UPDATE_GOLDEN`.
fn check(name: &str, actual: &str) {
    let path = crate_dir().join("tests/golden").join(name);
    if std::env::var_os("NGR_UPDATE_GOLDEN").is_some() {
        std::fs::write(&path, actual).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        return;
    }
    let expected = read_text(&path);
    if expected != actual {
        let line = expected
            .lines()
            .zip(actual.lines())
            .position(|(e, a)| e != a)
            .unwrap_or_else(|| expected.lines().count().min(actual.lines().count()));
        panic!(
            "{name} differs from the golden file from line {}:\n  expected: {:?}\n  actual:   {:?}\n\
             Run with NGR_UPDATE_GOLDEN=1 to accept an intended change.",
            line + 1,
            expected.lines().nth(line),
            actual.lines().nth(line),
        );
    }
}

/// A host that records each request and answers with the first response in `responses.txt`
/// that starts with the positive response SID and the request's first two bytes, or with just
/// those bytes, enough for the program to go on. A generic send-receive's request starts with
/// its SID, so it is matched on the positive response SID and the one byte after the SID; a
/// `RoutineControl` on the positive response SID, its sub-function and its routine identifier.
/// A seed is answered with [`GOLDEN_KEY`]. A flash transfer is served a fake artifact and
/// recorded as one line, the blocks' count, bytes and sum.
struct Recording {
    out: String,
    answers: Vec<Vec<u8>>,
    /// The blocks of a flash transfer in progress: their count, bytes and a sum of the bytes.
    transfer: Option<Transfer>,
}

/// What the recording host has been given by `flash_transfer` since its last request.
struct Transfer {
    blocks: u32,
    bytes: usize,
    /// FNV-1a (64 bits) over every byte in the order sent, so a block out of order or from a
    /// wrong offset changes it.
    hash: u64,
}

impl Default for Transfer {
    fn default() -> Self {
        Self {
            blocks: 0,
            bytes: 0,
            hash: 0xcbf2_9ce4_8422_2325,
        }
    }
}

impl Recording {
    /// Ends the transfer in progress, if any, with one line: the host sums the blocks instead of
    /// listing each, so the file stays short and still shows every byte the program sent.
    fn end_transfer(&mut self) {
        if let Some(Transfer {
            blocks,
            bytes,
            hash,
        }) = self.transfer.take()
        {
            writeln!(
                self.out,
                "flash-transfer {blocks} blocks {bytes} bytes fnv1a {hash:016x}"
            )
            .expect("a String");
        }
    }
}

/// The key the recording host gives for any seed.
const GOLDEN_KEY: [u8; 2] = [0xC0, 0xDE];

#[derive(Debug)]
struct NotSent;

impl std::fmt::Display for NotSent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("not sent by the golden procedure")
    }
}

impl std::error::Error for NotSent {}

/// A form as one line: its id, then each param as `name=value`, in the order given.
fn describe(form: &HmiForm) -> String {
    let mut line = form.id.clone();
    for (name, value) in &form.params {
        match value {
            HmiValue::Int(n) => write!(line, " {name}={n}"),
            HmiValue::Bool(b) => write!(line, " {name}={b}"),
            HmiValue::Text(text) => write!(line, " {name}={text:?}"),
        }
        .expect("a String");
    }
    line
}

fn hex(bytes: &[u8]) -> String {
    let parts: Vec<String> = bytes.iter().map(|b| format!("{b:02X}")).collect();
    parts.join(" ")
}

impl DiagHost for Recording {
    type Error = NotSent;

    fn service_request(&mut self, service: u16, payload: &[u8]) -> Result<Vec<u8>, NotSent> {
        self.end_transfer();
        let sid = u8::try_from(service).expect("a one-byte SID");
        writeln!(self.out, "request {sid:02X} {}", hex(payload)).expect("a String");
        let mut response = vec![sid + 0x40];
        // A RequestDownload's response does not echo its request, so it is matched on its SID;
        // a SecurityAccess response echoes the sub-function only (a send-key request goes on with
        // the key).
        let echoed = match sid {
            0x34 => 0,
            0x27 => 1,
            _ => 2,
        };
        response.extend(payload.iter().take(echoed));
        Ok(self
            .answers
            .iter()
            .find(|answer| answer.starts_with(&response))
            .cloned()
            .unwrap_or(response))
    }
    fn send_receive(&mut self, service: u32, request: &[u8]) -> Result<Vec<u8>, NotSent> {
        self.end_transfer();
        writeln!(self.out, "send-receive {service} {}", hex(request)).expect("a String");
        let (&sid, rest) = request.split_first().ok_or(NotSent)?;
        let mut response = vec![sid + 0x40];
        response.extend(rest.iter().take(1));
        Ok(self
            .answers
            .iter()
            .find(|answer| answer.starts_with(&response))
            .cloned()
            .unwrap_or(response))
    }
    fn read_dtc(&mut self, _: u8) -> Result<Vec<u8>, NotSent> {
        Err(NotSent)
    }
    fn routine_control(
        &mut self,
        routine: u16,
        sub: u8,
        payload: &[u8],
    ) -> Result<Vec<u8>, NotSent> {
        self.end_transfer();
        let payload = if payload.is_empty() {
            String::new()
        } else {
            format!(" {}", hex(payload))
        };
        writeln!(self.out, "routine {routine:04X} {sub:02X}{payload}").expect("a String");
        let mut response = vec![0x71, sub];
        response.extend(routine.to_be_bytes());
        Ok(self
            .answers
            .iter()
            .find(|answer| answer.starts_with(&response))
            .cloned()
            .unwrap_or(response))
    }
    fn security_access(
        &mut self,
        _: u64,
        level: u8,
        seed: &[u8],
    ) -> Result<Option<Vec<u8>>, NotSent> {
        self.end_transfer();
        writeln!(self.out, "security-access {level:02X} {}", hex(seed)).expect("a String");
        Ok(Some(GOLDEN_KEY.to_vec()))
    }
    fn flash_transfer(&mut self, _: u32, data: &[u8]) -> Result<(), NotSent> {
        let transfer = self.transfer.get_or_insert_with(Transfer::default);
        transfer.blocks += 1;
        transfer.bytes += data.len();
        for &byte in data {
            transfer.hash = (transfer.hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
        }
        Ok(())
    }
    fn wait(&mut self, _: u64, millis: u32) -> Result<bool, NotSent> {
        self.end_transfer();
        writeln!(self.out, "wait {millis}").expect("a String");
        Ok(true)
    }
    /// The operator confirms every form (ADR-340 item 3), with no text.
    fn hmi_request(&mut self, _: u64, form: &[u8]) -> Result<Option<Vec<u8>>, NotSent> {
        self.end_transfer();
        let form = decode_form(form).expect("a form");
        writeln!(self.out, "hmi {}", describe(&form)).expect("a String");
        Ok(Some(diag_ir::hmi::answered("")))
    }
    /// The record passes its criteria: its judgment is `ok`.
    fn record_input(&mut self, _: u64, template: &[u8]) -> Result<Option<Vec<u8>>, NotSent> {
        self.end_transfer();
        let form = decode_form(template).expect("a form");
        writeln!(self.out, "record {}", describe(&form)).expect("a String");
        Ok(Some(diag_ir::hmi::answered("ok")))
    }
    fn monitor_capture(&mut self, _: u32) -> Result<(), NotSent> {
        Err(NotSent)
    }
    /// A fake artifact: the byte at offset `n` is `n % 251`, so a block read from a wrong
    /// offset changes the sum.
    fn artifact_bytes(&mut self, offset: u64, len: u32) -> Result<Vec<u8>, NotSent> {
        Ok((offset..offset + u64::from(len))
            .map(|at| (at % 251) as u8)
            .collect())
    }
    fn runtime_input(&mut self, _: diag_ir::RuntimeInput) -> Result<i64, NotSent> {
        Err(NotSent)
    }
    fn log(&mut self, level: u8, message: &str) {
        self.end_transfer();
        writeln!(self.out, "log {level} {message}").expect("a String");
    }
}

/// The lowering's sections (ADR-332): sorted and either disjoint or nested, one over each
/// diagnostic primitive alone, the rest `CheckState` pieces that share their neighbours'
/// interruptibility and expected duration, so each section function's copy is covered without a
/// gap. A section function a flash plan calls is expanded in place with its pieces inside the
/// plan's (ADR-336 item 3), so a primitive there has a one-instruction section of each.
fn assert_sections_split(program: &Program) {
    let primitive = |pc: u32| program.code[pc as usize].is_diagnostic_primitive();
    let contains = |a: &diag_ir::Section, b: &diag_ir::Section| {
        a.start_pc <= b.start_pc && b.end_pc <= a.end_pc
    };
    for pair in program.sections.windows(2) {
        assert!(pair[0].start_pc <= pair[1].start_pc, "{pair:?}");
    }
    for (i, a) in program.sections.iter().enumerate() {
        for b in &program.sections[i + 1..] {
            let disjoint = a.end_pc <= b.start_pc || b.end_pc <= a.start_pc;
            assert!(disjoint || contains(a, b) || contains(b, a), "{a:?} {b:?}");
        }
    }
    let mut primitives = 0;
    for pc in 0..program.code.len() as u32 {
        if primitive(pc) {
            primitives += 1;
            let covering: Vec<_> = program
                .sections
                .iter()
                .filter(|s| (s.start_pc..s.end_pc).contains(&pc))
                .collect();
            assert!(!covering.is_empty(), "the primitive at {pc}");
            assert!(
                covering.iter().all(|s| s.end_pc == s.start_pc + 1),
                "the primitive at {pc}: {covering:?}"
            );
        }
    }
    assert!(primitives > 0);
    let is_piece = |s: &diag_ir::Section| !(s.start_pc..s.end_pc).any(primitive);
    for section in &program.sections {
        if is_piece(section) {
            assert!(matches!(
                section.idempotency,
                diag_ir::Idempotency::CheckState
            ));
        } else {
            assert_eq!(section.end_pc, section.start_pc + 1, "{section:?}");
        }
    }
    // The outermost layer: sections no longer section contains. An expanded section function's
    // pieces, and the second one-instruction section of a primitive in it, lie inside it.
    let mut outer: Vec<&diag_ir::Section> = Vec::new();
    for section in &program.sections {
        let inside = program.sections.iter().any(|other| {
            contains(other, section)
                && other.end_pc - other.start_pc > section.end_pc - section.start_pc
        });
        let repeated = outer
            .iter()
            .any(|kept| (kept.start_pc, kept.end_pc) == (section.start_pc, section.end_pc));
        if !inside && !repeated {
            outer.push(section);
        }
    }
    // A flash plan's expansion is laid in `main` between its own entry and end, with sections of
    // its own, so the code around it may differ in interruptibility (ADR-336 item 4).
    let plan_edges: Vec<u32> = program
        .flash
        .iter()
        .flat_map(|plan| {
            [
                plan.boundaries.entry_pc,
                plan.boundaries.post_transfer_end_pc,
            ]
        })
        .collect();
    for pair in outer.windows(2) {
        if pair[0].end_pc == pair[1].start_pc
            && (is_piece(pair[0]) || is_piece(pair[1]))
            && !plan_edges.contains(&pair[1].start_pc)
        {
            assert_eq!(
                (
                    format!("{:?}", pair[0].interruptible),
                    pair[0].expected_millis
                ),
                (
                    format!("{:?}", pair[1].interruptible),
                    pair[1].expected_millis
                ),
                "{pair:?}"
            );
        }
    }
    assert!(program.sections.iter().any(is_piece), "a section function");
    // The plan's expansion holds the section function it calls (`reset_ecu`), nested in it.
    assert!(
        program.sections.iter().any(|s| s.expected_millis == 500
            && is_piece(s)
            && program.flash.iter().any(|plan| {
                plan.boundaries.entry_pc <= s.start_pc
                    && s.end_pc <= plan.boundaries.post_transfer_end_pc
            })),
        "the plan's section function"
    );
}

/// The requests and logs `program` produces with the declarations of `variant`, answered from
/// `answers`, then how it ends.
fn run(program: &Program, variant: &EcuVariant<'_>, answers: Vec<Vec<u8>>) -> String {
    let mut vm = Vm::new(program);
    let mut host = Recording {
        out: String::new(),
        answers,
        transfer: None,
    };
    for _ in 0..100_000 {
        match vm.step_with_declarations(program, Some(variant), &mut host) {
            Ok(StepOutcome::Continue) => {}
            Ok(StepOutcome::Finished) => {
                host.end_transfer();
                host.out.push_str("finished\n");
                return host.out;
            }
            other => panic!("the golden procedure stopped: {other:?}"),
        }
    }
    panic!("the golden procedure did not end")
}

#[test]
fn the_example_ecu_converts_runs_and_decodes_as_recorded() {
    let tables = read_files(inputs()).unwrap_or_else(|e| panic!("does not read: {e:?}"));
    let definition = resolve(tables).unwrap_or_else(|e| panic!("does not resolve: {e:?}"));
    let procedures =
        lower_procedures(&definition).unwrap_or_else(|e| panic!("does not lower: {e:?}"));
    let converted = to_ir(&definition, &procedures);

    let mut catalogs = String::new();
    for entry in &converted.texts {
        writeln!(catalogs, "text {} {:?}", entry.id, entry.text).expect("a String");
    }
    for entry in &converted.units {
        writeln!(catalogs, "unit {} {:?}", entry.id, entry.text).expect("a String");
    }
    let mut produced = vec!["catalogs.txt".to_owned()];
    check("catalogs.txt", &catalogs);

    let responses = read_text(&crate_dir().join("tests/golden/responses.txt"));
    for document in &converted.documents {
        let variant_name = &document.name;
        // One document per variant and procedure file, so both name the expected files.
        let procedure = document.procedure.as_deref().expect("a procedure");
        let name = format!(
            "{variant_name}.{}",
            procedure.strip_suffix(".star").unwrap_or(procedure)
        );
        let loaded = load_ecu_document(&document.bytes).expect("the document loads");
        let program: Program =
            postcard::from_bytes(loaded.procedure().expect("a procedure").bytes())
                .expect("a program");
        program.validate().expect("the program is valid");
        assert_sections_split(&program);

        // The declaration part and the program, the procedure's bytes shown as the program.
        let mut unpacked = loaded.unpack();
        unpacked.procedure = None;
        produced.push(format!("{name}.ir.txt"));
        check(
            &format!("{name}.ir.txt"),
            &format!("{unpacked:#?}\n{program:#?}\n"),
        );

        let variant = loaded.variant().expect("a variant");
        let services = variant.services().expect("services");
        let mut answers = Vec::new();
        let mut decoded = String::new();
        for line in responses.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut words = line.split_whitespace();
            let (Some(scope), Some(service)) = (words.next(), words.next()) else {
                panic!("responses.txt: {line}");
            };
            if scope != "*" && scope != variant_name {
                continue;
            }
            let bytes: Vec<u8> = words
                .map(|b| u8::from_str_radix(b, 16).unwrap_or_else(|_| panic!("hex: {line}")))
                .collect();
            let positive = services
                .iter()
                .find(|s| s.short_name() == Some(service))
                .and_then(|s| s.positive())
                .unwrap_or_else(|| panic!("{name} has no positive response for {service}"));
            let result = decode_positive_response(&positive, variant.layouts(), &bytes);
            writeln!(decoded, "{service} [{}]\n{result:#?}", hex(&bytes)).expect("a String");
            answers.push(bytes);
        }
        produced.push(format!("{name}.decoded.txt"));
        check(&format!("{name}.decoded.txt"), &decoded);

        produced.push(format!("{name}.run.txt"));
        check(
            &format!("{name}.run.txt"),
            &run(&program, &variant, answers),
        );
    }

    // Every expected file belongs to an output, so a variant or procedure that stops being
    // converted fails here instead of leaving its files unread.
    let dir = crate_dir().join("tests/golden");
    let mut stale: Vec<String> = std::fs::read_dir(&dir)
        .expect("the golden directory")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .into_string()
                .expect("UTF-8")
        })
        .filter(|file| !INPUTS.contains(&file.as_str()) && !produced.contains(file))
        .collect();
    stale.sort();
    if std::env::var_os("NGR_UPDATE_GOLDEN").is_some() {
        for file in &stale {
            std::fs::remove_file(dir.join(file)).expect("a stale golden file removed");
        }
    } else {
        assert!(
            stale.is_empty(),
            "golden files no output produces: {stale:?}; run with NGR_UPDATE_GOLDEN=1 to remove them"
        );
    }
}
