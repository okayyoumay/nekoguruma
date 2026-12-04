//! The report built from files: which workers are available, which VCIs are loadable and why
//! not, and the bounds (ADR-521 item 2).

use std::fs;

use shared_proto::AgentMessage;

use super::*;

/// The first 64 bytes of a little-endian ELF file of `class` and `machine`.
fn elf(class: u8, machine: u16) -> Vec<u8> {
    let mut header = vec![0u8; 64];
    header[..4].copy_from_slice(b"\x7fELF");
    header[4] = class;
    header[5] = 1;
    header[18..20].copy_from_slice(&machine.to_le_bytes());
    header
}

const X86_64: (u8, u16) = (2, 62);

/// A directory with a `workers` tree, a `definitions` directory and libraries.
struct Rig {
    _tmp: tempfile::TempDir,
    root: PathBuf,
}

impl Rig {
    fn new() -> Rig {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_owned();
        fs::create_dir(root.join("definitions")).unwrap();
        Rig { _tmp: tmp, root }
    }

    fn layout(&self) -> WorkerLayout {
        WorkerLayout {
            root: self.root.join("workers"),
        }
    }

    /// Installs the worker binary of `api` for `abi`.
    fn worker(&self, api: Api, abi: Abi) {
        let path = self.layout().binary_path(service_kind(api), abi);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"worker").unwrap();
    }

    /// Writes the library `name` with `bytes`; its path.
    fn library(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.root.join(name);
        fs::write(&path, bytes).unwrap();
        path
    }

    /// Writes a J2534 definition `file` naming `vci` with `library`.
    fn define(&self, file: &str, vci: &str, library: &Path) {
        fs::write(
            self.root.join("definitions").join(file),
            format!(
                "Name = \"{vci}\"\nFunctionLibrary = '{}'\n",
                library.display()
            ),
        )
        .unwrap();
    }

    fn registrations(&self) -> Registrations {
        let mut out = Registrations::default();
        j2534_dir_registrations(&mut out, None, &self.root.join("definitions"));
        out
    }

    fn inputs(&self, mode: OperatingMode) -> Inputs {
        Inputs {
            mode,
            workers: Some(self.layout()),
            policy: trusted(),
            abis: vec![Abi::LinuxX86_64, Abi::LinuxX86],
            runtime: |abi| abi != Abi::LinuxX86,
        }
    }
}

/// The policy the tests' own files pass: the current user trusted as their owner, which only a
/// debug build can ask for (`Policy::trusting_current_user`). A release build uses the system's,
/// and the tests whose outcome needs the files to pass the check run in a debug build only.
fn trusted() -> Policy {
    #[cfg(debug_assertions)]
    return Policy::system().trusting_current_user();
    #[cfg(not(debug_assertions))]
    return Policy::system();
}

fn vci<'a>(report: &'a CapabilitiesReport, name: &str) -> &'a ReportedVci {
    report
        .vcis
        .iter()
        .find(|v| v.vci_id == name)
        .unwrap_or_else(|| panic!("{name} is reported: {:?}", report.vcis))
}

#[test]
fn a_worker_is_available_only_with_its_binary_and_its_program_loader() {
    let rig = Rig::new();
    rig.worker(Api::J2534, Abi::LinuxX86_64);
    rig.worker(Api::J2534, Abi::LinuxX86);
    let report = build(
        &rig.inputs(OperatingMode::Device),
        &Registrations::default(),
    );
    let seen: Vec<_> = report
        .workers
        .iter()
        .map(|w| (w.service, w.abi.as_str(), w.available, w.reason))
        .collect();
    assert_eq!(
        seen,
        [
            (VciApi::J2534V0404, "linux-x86_64", true, None),
            (
                VciApi::J2534V0404,
                "linux-x86",
                false,
                Some(WorkerReason::RuntimeMissing)
            ),
            (
                VciApi::Iso22900,
                "linux-x86_64",
                false,
                Some(WorkerReason::WorkerMissing)
            ),
            (
                VciApi::Iso22900,
                "linux-x86",
                false,
                Some(WorkerReason::WorkerMissing)
            ),
        ]
    );
    assert_eq!(report.ir_schema_versions, [diag_ir::IR_SCHEMA_VERSION]);
    assert!(report.vcis.is_empty());
    AgentMessage::Capabilities(report)
        .encode()
        .expect("the report is within the message's bounds");
}

#[test]
fn no_workers_directory_makes_every_worker_missing() {
    let rig = Rig::new();
    rig.worker(Api::J2534, Abi::LinuxX86_64);
    let inputs = Inputs {
        workers: None,
        ..rig.inputs(OperatingMode::Device)
    };
    let report = build(&inputs, &Registrations::default());
    assert!(
        report
            .workers
            .iter()
            .all(|w| w.reason == Some(WorkerReason::WorkerMissing))
    );
}

#[test]
fn a_vci_without_a_usable_library_is_not_loadable_and_says_why() {
    let rig = Rig::new();
    rig.worker(Api::J2534, Abi::LinuxX86_64);
    let text = rig.library("text.so", b"not a library");
    let x86 = rig.library("x86.so", &elf(1, 3));
    rig.define("missing.toml", "MISSING", &rig.root.join("absent.so"));
    rig.define("text.toml", "TEXT", &text);
    rig.define("x86.toml", "X86", &x86);
    let report = build(&rig.inputs(OperatingMode::Device), &rig.registrations());
    let judged = |name| {
        let v = vci(&report, name);
        (v.loadable, v.reason, v.abi.as_deref())
    };
    assert_eq!(
        judged("MISSING"),
        (false, Some(VciReason::Unresolved), None)
    );
    assert_eq!(judged("TEXT"), (false, Some(VciReason::UnknownAbi), None));
    // Its ABI is known, but its worker is not available (no program loader).
    assert_eq!(
        judged("X86"),
        (false, Some(VciReason::WorkerUnavailable), Some("linux-x86"))
    );
}

#[test]
fn a_library_of_an_abi_this_build_does_not_serve_is_an_unknown_abi() {
    let rig = Rig::new();
    let arm = rig.library("arm64.so", &elf(2, 183));
    rig.define("arm.toml", "ARM", &arm);
    let report = build(&rig.inputs(OperatingMode::Device), &rig.registrations());
    assert_eq!(vci(&report, "ARM").reason, Some(VciReason::UnknownAbi));
}

#[test]
fn a_name_defined_twice_or_by_both_apis_is_ambiguous() {
    let rig = Rig::new();
    rig.worker(Api::J2534, Abi::LinuxX86_64);
    let lib = rig.library("lib.so", &elf(X86_64.0, X86_64.1));
    rig.define("a.toml", "TWICE", &lib);
    rig.define("b.toml", "TWICE", &lib);
    rig.define("c.toml", "BOTH", &lib);
    let mut registrations = rig.registrations();
    registrations
        .names
        .insert(("BOTH".to_owned(), Api::Dpdu), Named::default());
    let report = build(&rig.inputs(OperatingMode::Device), &registrations);
    for name in ["TWICE", "BOTH"] {
        let v = vci(&report, name);
        assert_eq!((v.loadable, v.reason), (false, Some(VciReason::Ambiguous)));
    }
}

#[test]
fn an_ambiguous_source_of_one_build_leaves_the_next_build_to_load_it() {
    let rig = Rig::new();
    rig.worker(Api::J2534, Abi::LinuxX86_64);
    let lib = rig.library("lib.so", &elf(X86_64.0, X86_64.1));
    let mut registrations = Registrations::default();
    let named = Named {
        candidates: vec![
            Candidate {
                entry: Entry::Ambiguous,
                build_abi: Some(Abi::LinuxX86),
            },
            Candidate {
                entry: Entry::Library {
                    library: lib,
                    naming: Vec::new(),
                },
                build_abi: Some(Abi::LinuxX86_64),
            },
        ],
    };
    registrations
        .names
        .insert(("TWO-VIEWS".to_owned(), Api::J2534), named);
    let report = build(
        &Inputs {
            policy: trusted(),
            ..rig.inputs(OperatingMode::User)
        },
        &registrations,
    );
    let v = vci(&report, "TWO-VIEWS");
    assert_eq!(v.abi.as_deref(), Some("linux-x86_64"));
    assert_ne!(v.reason, Some(VciReason::Ambiguous));
}

#[test]
fn an_unreadable_source_of_the_other_api_leaves_every_name_unresolved() {
    let rig = Rig::new();
    rig.worker(Api::J2534, Abi::LinuxX86_64);
    let lib = rig.library("lib.so", &elf(X86_64.0, X86_64.1));
    rig.define("ok.toml", "OK", &lib);
    let mut registrations = rig.registrations();
    registrations.unreadable(Api::Dpdu);
    let report = build(&rig.inputs(OperatingMode::User), &registrations);
    let v = vci(&report, "OK");
    assert_eq!((v.loadable, v.reason), (false, Some(VciReason::Unresolved)));
    // Its own API's source being unreadable in another build changes nothing.
    let mut registrations = rig.registrations();
    registrations.unreadable(Api::J2534);
    let report = build(&rig.inputs(OperatingMode::User), &registrations);
    assert_ne!(vci(&report, "OK").reason, Some(VciReason::Unresolved));
}

#[test]
fn an_unreadable_definition_directory_is_recorded() {
    let rig = Rig::new();
    let not_a_dir = rig.library("file", b"x");
    let mut registrations = Registrations::default();
    j2534_dir_registrations(&mut registrations, None, &not_a_dir);
    assert_eq!(registrations.unreadable, [Api::J2534]);
}

#[test]
fn the_report_lists_at_most_its_bound_of_vcis_by_name() {
    let rig = Rig::new();
    let mut registrations = Registrations::default();
    for n in 0..MAX_CAPABILITY_VCIS + 6 {
        registrations
            .names
            .insert((format!("VCI-{n:03}"), Api::J2534), Named::default());
    }
    registrations.names.insert(
        ("X".repeat(MAX_CAPABILITY_TEXT_LEN + 1), Api::J2534),
        Named::default(),
    );
    let report = build(&rig.inputs(OperatingMode::Device), &registrations);
    assert_eq!(report.vcis.len(), MAX_CAPABILITY_VCIS);
    assert_eq!(report.vcis[0].vci_id, "VCI-000");
    assert_eq!(
        report.vcis[MAX_CAPABILITY_VCIS - 1].vci_id,
        format!("VCI-{:03}", MAX_CAPABILITY_VCIS - 1)
    );
    AgentMessage::Capabilities(report)
        .encode()
        .expect("the report is within the message's bounds");
}

#[test]
fn the_host_machine_names_map_to_rust_names() {
    for (machine, arch) in [
        ("x86_64", "x86_64"),
        ("amd64", "x86_64"),
        ("i686", "x86"),
        ("aarch64", "aarch64"),
        ("arm64", "aarch64"),
        ("armv7l", "arm"),
        ("riscv64", "riscv64"),
    ] {
        assert_eq!(normalize_machine(machine), arch, "{machine}");
    }
}

/// The pre-load check on real files: Unix modes decide writability. The files are the test's
/// own, which pass the check only with the current user trusted (a debug build).
#[cfg(all(unix, debug_assertions))]
mod unix {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn a_vci_whose_library_passes_the_check_is_loadable() {
        let rig = Rig::new();
        rig.worker(Api::J2534, Abi::LinuxX86_64);
        let lib = rig.library("lib.so", &elf(X86_64.0, X86_64.1));
        rig.define("ok.toml", "OK", &lib);
        let report = build(&rig.inputs(OperatingMode::Device), &rig.registrations());
        let v = vci(&report, "OK");
        assert_eq!(
            (
                v.standard,
                v.abi.as_deref(),
                v.abi_interpretation,
                v.loadable,
                v.reason
            ),
            (
                VciApi::J2534V0404,
                Some("linux-x86_64"),
                Some(AbiInterpretation::ProductDefined),
                true,
                None
            )
        );
        assert_eq!(v.signer, None, "no signature check off Windows");
    }

    #[test]
    fn a_writable_library_is_refused_in_device_mode_and_loaded_with_a_reason_in_user_mode() {
        let rig = Rig::new();
        rig.worker(Api::J2534, Abi::LinuxX86_64);
        let lib = rig.library("lib.so", &elf(X86_64.0, X86_64.1));
        fs::set_permissions(&lib, fs::Permissions::from_mode(0o666)).unwrap();
        rig.define("w.toml", "W", &lib);
        for (mode, loadable) in [(OperatingMode::Device, false), (OperatingMode::User, true)] {
            let report = build(&rig.inputs(mode), &rig.registrations());
            let v = vci(&report, "W");
            assert_eq!(
                (v.loadable, v.reason),
                (loadable, Some(VciReason::Writable)),
                "{mode:?}"
            );
        }
    }

    #[test]
    fn a_dpdu_root_file_entry_is_judged_like_a_j2534_definition() {
        let rig = Rig::new();
        rig.worker(Api::Dpdu, Abi::LinuxX86_64);
        let lib = rig.library("pdu.so", &elf(X86_64.0, X86_64.1));
        let root = rig.root.join("pdu_api_root.xml");
        fs::write(
            &root,
            format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<MVCI_PDU_API_ROOT>\
                 <MVCI_PDU_API><SHORT_NAME>PDU</SHORT_NAME>\
                 <LIBRARY_FILE URI=\"file://{}\"/></MVCI_PDU_API>\
                 <MVCI_PDU_API><SHORT_NAME>BROKEN</SHORT_NAME></MVCI_PDU_API>\
                 </MVCI_PDU_API_ROOT>",
                lib.display()
            ),
        )
        .unwrap();
        let mut registrations = Registrations::default();
        dpdu_registrations(&mut registrations, None, &root);
        let report = build(&rig.inputs(OperatingMode::Device), &registrations);
        let pdu = vci(&report, "PDU");
        assert_eq!(
            (pdu.standard, pdu.loadable, pdu.reason),
            (VciApi::Iso22900, true, None)
        );
        let broken = vci(&report, "BROKEN");
        assert_eq!(
            (broken.loadable, broken.reason),
            (false, Some(VciReason::Unresolved))
        );
    }
}

/// The reporter rebuilds at each job end and on its period, and publishes only a changed report.
mod reporter {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    fn counting(builds: &Arc<AtomicU64>, version: &Arc<AtomicU64>) -> Reporter {
        let (builds, version) = (Arc::clone(builds), Arc::clone(version));
        // No job ends: the period alone rebuilds it.
        let ends = watch::channel(0).1;
        let make = Arc::new(move || {
            builds.fetch_add(1, Ordering::SeqCst);
            let mut report = sample();
            report.agent_version = version.load(Ordering::SeqCst).to_string();
            report
        });
        Reporter::spawn(make, ends, Duration::from_secs(300))
    }

    fn sample() -> CapabilitiesReport {
        build(
            &Inputs {
                mode: OperatingMode::User,
                workers: None,
                policy: Policy::system(),
                abis: Vec::new(),
                runtime: |_| true,
            },
            &Registrations::default(),
        )
    }

    async fn latest(reporter: &Reporter) -> String {
        let mut rx = reporter.subscribe();
        let report = rx.wait_for(Option::is_some).await.unwrap();
        report.as_ref().unwrap().agent_version.clone()
    }

    #[tokio::test(start_paused = true)]
    async fn it_rebuilds_on_its_period_and_publishes_only_a_change() {
        let builds = Arc::new(AtomicU64::new(0));
        let version = Arc::new(AtomicU64::new(1));
        let reporter = counting(&builds, &version);
        assert_eq!(latest(&reporter).await, "1");
        let mut rx = reporter.subscribe();
        rx.borrow_and_update();
        tokio::time::sleep(Duration::from_secs(301)).await;
        // Let the blocking build finish.
        while builds.load(Ordering::SeqCst) < 2 {
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert!(
            !rx.has_changed().unwrap(),
            "the same report is not published again"
        );
        version.store(2, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(300)).await;
        rx.changed().await.unwrap();
        assert_eq!(rx.borrow().as_ref().unwrap().agent_version, "2");
    }

    #[tokio::test(start_paused = true)]
    async fn it_rebuilds_when_a_job_ends() {
        let version = Arc::new(AtomicU64::new(1));
        let v = Arc::clone(&version);
        let (ends_tx, ends) = watch::channel(0u64);
        let make = Arc::new(move || {
            let mut report = sample();
            report.agent_version = v.load(Ordering::SeqCst).to_string();
            report
        });
        let reporter = Reporter::spawn(make, ends, Duration::from_secs(300));
        assert_eq!(latest(&reporter).await, "1");
        let mut rx = reporter.subscribe();
        rx.borrow_and_update();
        version.store(2, Ordering::SeqCst);
        ends_tx.send_modify(|n| *n += 1);
        // Well before the period.
        tokio::time::timeout(Duration::from_secs(10), rx.changed())
            .await
            .expect("the end rebuilt the report")
            .unwrap();
        assert_eq!(rx.borrow().as_ref().unwrap().agent_version, "2");
    }
}
