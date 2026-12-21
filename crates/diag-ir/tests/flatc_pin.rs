//! The committed bindings in `src/generated/ir_generated.rs` call the `flatbuffers` runtime, so
//! the `flatc` that generates them must be the runtime's own release (`schema/README.md`). The
//! build script pins that `flatc` (`FLATC_VERSION`, with its release-asset hashes); this test
//! fails when the workspace's lock file resolves `flatbuffers` to any other version, so an
//! update of the runtime alone, such as one from Dependabot, cannot pass CI with stale bindings
//! (ADR-554).

use std::path::Path;

/// Every version of the package `name` that the lock file `lock` resolves.
fn locked_versions<'a>(lock: &'a str, name: &str) -> Vec<&'a str> {
    let quoted = format!("\"{name}\"");
    lock.split("[[package]]")
        .filter(|entry| {
            entry
                .lines()
                .any(|line| line.trim().strip_prefix("name = ") == Some(quoted.as_str()))
        })
        .filter_map(|entry| {
            entry.lines().find_map(|line| {
                line.trim()
                    .strip_prefix("version = \"")
                    .and_then(|rest| rest.strip_suffix('"'))
            })
        })
        .collect()
}

#[test]
fn the_pinned_flatc_is_the_locked_flatbuffers_runtime() {
    let pin = env!("NGR_FLATC_VERSION");
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.lock");
    let lock = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
    let versions = locked_versions(&lock, "flatbuffers");

    assert!(
        !versions.is_empty(),
        "{} resolves no `flatbuffers` package",
        path.display()
    );
    assert!(
        versions.iter().all(|version| *version == pin),
        "{} resolves `flatbuffers` {versions:?}, but `crates/diag-ir/build.rs` pins flatc {pin}: \
         move `FLATC_VERSION` and its release-asset hashes to the runtime's version, regenerate \
         the bindings with `cargo build -p diag-ir --features download-flatc`, and update \
         `fuzz/Cargo.lock` (`crates/diag-ir/schema/README.md`)",
        path.display()
    );
}

#[test]
fn locked_versions_reads_each_entry_of_the_named_package_only() {
    let lock = r#"
[[package]]
name = "flatbuffers"
version = "1.2.3"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "flatbuffers-extra"
version = "9.9.9"

[[package]]
name = "other"
version = "4.5.6"
dependencies = [
 "flatbuffers",
]

[[package]]
name = "flatbuffers"
version = "2.0.0"
"#;
    assert_eq!(locked_versions(lock, "flatbuffers"), ["1.2.3", "2.0.0"]);
}
