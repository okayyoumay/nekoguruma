//! The design 7.2 pre-load checks at startup, and what the operating mode makes of a failed one
//! (ADR-281 Decision item 2): `J2534Service::new` resolves the library through a test
//! registration definition (the debug-only `NGR_J2534_DEFINITION_DIR` override, ADR-282) and
//! checks it before loading. A copy of the mock that regular users can write fails the
//! writability check (as does anything a non-system owner holds, which is every test file on
//! CI): device mode refuses it, user mode reports the findings and loads it. `preload.rs`'s unit
//! tests trust the test user and show a clean library accepted in device mode.
//!
//! The name the service is started with is also the key of its per-library settings: a test
//! resolves a definition and reads that library's `modules` under the same name. The settings
//! are read only when the launcher's verdict on the configuration file allows it (ADR-285).

#![cfg(debug_assertions)]

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use j2534_0404_service::service::J2534Service;
use serial_test::serial;
use tonic::{Code, Status};
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Metadata, span};
use vci_service_interface::{GetModuleIdsRequest, vci_service_server::VciService};
use vci_service_launcher::{ConfigFile, vci_server::VciServer};

/// Contains a space and upper-case letters, so a lookup that changed the name would miss it.
const LIBRARY_NAME: &str = "Preload Test VCI";

/// A copy of the mock cdylib in a fresh directory, a registration definition naming it and a
/// configuration file holding `config_toml`. The overrides point at them.
struct TestLibrary {
    _dir: tempfile::TempDir,
    library: PathBuf,
}

impl TestLibrary {
    #[expect(
        unsafe_code,
        reason = "`std::env::set_var`/`remove_var` are unsafe (edition 2024) and have no safe form (ADR-502)"
    )]
    fn new(config_toml: &str) -> Self {
        let dir = tempfile::tempdir().expect("create temp dir");
        let mock = j2534_0404_mock::mock_library_path()
            .expect("mock cdylib should be discoverable after build");
        let library = dir
            .path()
            .join(mock.file_name().expect("mock library file name"));
        std::fs::copy(&mock, &library).expect("copy the mock library");
        let definitions = dir.path().join("definitions");
        std::fs::create_dir(&definitions).expect("create the definition directory");
        j2534_0404_mock::write_definition(&definitions, LIBRARY_NAME, &library)
            .expect("definition file should be writable");
        let config = dir.path().join("config.toml");
        std::fs::write(&config, config_toml).expect("config file should be writable");
        // SAFETY: every test here is `#[serial]`, so nothing reads the environment meanwhile.
        unsafe {
            std::env::set_var("NGR_J2534_DEFINITION_DIR", &definitions);
            std::env::set_var("VCI_CONFIG_PATH", &config);
        }
        Self { _dir: dir, library }
    }
}

#[cfg(unix)]
fn make_writable_by_regular_users(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o666))
        .expect("make the library world-writable");
}

#[cfg(windows)]
fn make_writable_by_regular_users(path: &Path) {
    // BUILTIN\Users gets write access to the file.
    let status = std::process::Command::new("icacls")
        .arg(path)
        .arg("/grant")
        .arg("*S-1-5-32-545:(W)")
        .status()
        .expect("run icacls");
    assert!(status.success(), "icacls failed: {status}");
}

async fn start(mode: &str) -> Result<J2534Service, Box<dyn std::error::Error>> {
    start_with(mode, ConfigFile::Checked).await
}

/// [`start`] with the launcher's verdict on the configuration file passed in.
async fn start_with(
    mode: &str,
    config_file: ConfigFile,
) -> Result<J2534Service, Box<dyn std::error::Error>> {
    let config = J2534Service::get_startup_config([
        "j2534-0404-service".to_owned(),
        format!("j2534-0404:{LIBRARY_NAME}?mode={mode}"),
    ])
    .expect("startup config");
    J2534Service::new(config, config_file, tokio::sync::watch::channel(false).1).await
}

/// The fields of each warning logged while this subscriber is installed.
#[derive(Clone, Default)]
struct Warnings(Arc<Mutex<Vec<BTreeMap<&'static str, String>>>>);

struct Fields(BTreeMap<&'static str, String>);

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        self.0.insert(field.name(), format!("{value:?}"));
    }
}

/// Spans are not followed: only the events are looked at.
impl tracing::Subscriber for Warnings {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(1)
    }

    fn record(&self, _: &span::Id, _: &span::Record<'_>) {}

    fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}

    fn event(&self, event: &Event<'_>) {
        if *event.metadata().level() == Level::WARN {
            let mut fields = Fields(BTreeMap::new());
            event.record(&mut fields);
            self.0.lock().expect("warnings").push(fields.0);
        }
    }

    fn enter(&self, _: &span::Id) {}

    fn exit(&self, _: &span::Id) {}
}

#[tokio::test]
#[serial]
async fn device_mode_refuses_a_library_that_fails_a_check() {
    let test_library = TestLibrary::new("");
    make_writable_by_regular_users(&test_library.library);
    let error = start("device")
        .await
        .expect_err("device mode should refuse the library");
    let status = error
        .downcast_ref::<Status>()
        .expect("the refusal is a gRPC status");
    assert_eq!(status.code(), Code::FailedPrecondition, "{status}");
    assert!(
        status.message().contains("pre-load checks"),
        "{}",
        status.message()
    );
    // The client message names no local path (ADR-089).
    assert!(
        !status
            .message()
            .contains(&*test_library.library.to_string_lossy()),
        "{}",
        status.message()
    );
}

#[tokio::test]
#[serial]
async fn user_mode_reports_and_loads_a_library_that_fails_a_check() {
    let test_library = TestLibrary::new("");
    make_writable_by_regular_users(&test_library.library);
    let warnings = Warnings::default();
    // The test's runtime is single-threaded, so the startup logs on this thread.
    let _guard = tracing::subscriber::set_default(warnings.clone());
    start("user")
        .await
        .expect("user mode should load the library despite the findings");

    let warnings = warnings.0.lock().expect("warnings");
    let report = warnings
        .iter()
        .find(|fields| {
            fields.get("message").is_some_and(|m| {
                m == "loading the library in user mode although it failed the pre-load checks"
            })
        })
        .unwrap_or_else(|| panic!("no report of the failed checks in {warnings:?}"));
    let name = test_library.library.file_name().expect("library file name");
    let finding = format!(
        "{} (library): writable by regular users",
        name.to_string_lossy()
    );
    assert!(
        report.get("findings").is_some_and(|f| f.contains(&finding)),
        "{report:?}"
    );
}

#[tokio::test]
#[serial]
async fn the_resolved_name_is_the_key_of_the_library_settings() {
    let _test_library = TestLibrary::new(&format!(
        "[[config.apis.j2534-0404.libs.{LIBRARY_NAME:?}.modules]]\n\
         label = \"Bench 1\"\n\
         pname = \"USB:1\"\n"
    ));
    let service = start("user").await.expect("the library should load");
    let rows = module_rows(&service).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].vendor_module_name, "Bench 1");
    assert_eq!(rows[0].vendor_additional_info, LIBRARY_NAME);
}

/// Modules listed for the library, read through `GetModuleIds`.
async fn module_rows(service: &J2534Service) -> Vec<vci_service_interface::ModuleData> {
    service
        .get_module_ids(tonic::Request::new(GetModuleIdsRequest {}))
        .await
        .expect("get_module_ids should succeed")
        .into_inner()
        .module_id_list
        .expect("module list")
        .module_data
}

/// A configuration file the launcher found absent passed no check (ADR-285): the settings of a
/// file that is there by the time the service starts are not used.
#[tokio::test]
#[serial]
async fn settings_are_not_taken_from_a_file_the_launcher_found_absent() {
    let _test_library = TestLibrary::new(&format!(
        "[[config.apis.j2534-0404.libs.{LIBRARY_NAME:?}.modules]]\n\
         label = \"Bench 1\"\n\
         pname = \"USB:1\"\n"
    ));
    let service = start_with("user", ConfigFile::Absent)
        .await
        .expect("the library should load");
    let rows = module_rows(&service).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_ne!(rows[0].vendor_module_name, "Bench 1");
}
