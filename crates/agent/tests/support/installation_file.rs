//! The agent's installation file `agent.toml` for the tests that start `ngr-agent` (design 6.7,
//! ADR-494), shared through `#[path]`: `crates/agent/tests/installation.rs`, `identity.rs`,
//! `register.rs`, `connect.rs` and `cli.rs`, the server's
//! `crates/server/tests/postgres/agent_register.rs` and `agent_connect.rs`, and the worker crates'
//! tests that run the agent binary (`crates/j2534-0404-service/tests/ngr_agent_end_to_end.rs`,
//! `crates/iso22900-service/tests/ngr_agent_*.rs`), and `ngr-server-harness` (`agent`).
//!
//! A debug `ngr-agent` reads the file where `NGR_AGENT_INSTALLATION_FILE` points and then trusts
//! the user it runs as to own it, so a test writes the file in a temporary directory it owns.
//! A release `ngr-agent` ignores the variable and reads `/etc/nekoguruma/agent.toml`
//! (`%ProgramData%\nekoguruma\agent.toml`), which a test machine does not have: every command
//! that needs the file exits 1 there, so the tests that go on past it run in debug builds only.

// Not `expect`: each including test package uses a different part of this file, and an `expect`
// would be unfulfilled in the ones that use all of it.
#![allow(
    dead_code,
    reason = "each including test package uses a different part of the helper"
)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The variable that moves the file in a debug build.
pub const VAR: &str = "NGR_AGENT_INSTALLATION_FILE";

/// A P-256 public key in SPKI PEM form, the distribution root of the fixtures.
pub const ROOT_PEM: &str = "-----BEGIN PUBLIC KEY-----\n\
MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAExLXdhtCUjjaq8kjf/fUG8XOSJd4E\n\
dc8H7X7vfRj2bz8YsntyWK78zZpqNeKMW11GF6o1CoOFXy10hm6T5evbaw==\n\
-----END PUBLIC KEY-----\n";

/// A valid file's text: `mode` (`device` or `user`) and `server_url`, with the fixture root key.
pub fn text(mode: &str, server_url: &str) -> String {
    format!(
        "mode = \"{mode}\"\nserver_url = \"{server_url}\"\n\
         distribution_root_pem = \"\"\"\n{ROOT_PEM}\"\"\"\n"
    )
}

/// `value` as a TOML basic string: quotes, backslashes and control characters escaped, anything
/// else (a non-ASCII path included) as it is, which TOML reads as UTF-8.
pub fn toml_string(value: &str) -> String {
    let mut out = String::from("\"");
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// A valid file's text as [`text`] gives it, with `lock_dir` (ADR-532).
pub fn text_with_lock_dir(mode: &str, server_url: &str, lock_dir: &Path) -> String {
    format!(
        "{}lock_dir = {}\n",
        text(mode, server_url),
        toml_string(lock_dir.to_str().expect("a UTF-8 lock directory"))
    )
}

/// Makes `dir` as the installer does: an existing directory only its owner may write. A
/// directory a test makes takes its mode from the umask, and one that is group-writable without
/// the sticky bit (0775 under a umask of 0002) is refused by the guards.
pub fn make_installer_dir(dir: &Path) {
    std::fs::create_dir(dir).expect("the installer's lock directory");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// Writes `contents` as `agent.toml` in `dir`, readable by everyone and writable by its owner
/// alone, and returns the path. The file is written aside and renamed into place, so a process
/// that reads it while a test writes it again never sees half of it.
///
/// The agent refuses a file in a directory that others may write to (design 7.2), and a
/// directory a test creates takes its mode from the umask (`tempfile` and `create_dir_all`
/// alike; 0775 under a umask of 0002), so `dir` loses its group and other write bits here.
pub fn write(dir: &Path, contents: &str) -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir).unwrap().permissions().mode();
        if mode & 0o022 != 0 {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode & !0o022)).unwrap();
        }
    }
    let path = dir.join("agent.toml");
    let aside = dir.join(format!(
        "agent.toml.{}.{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&aside, contents).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&aside, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    std::fs::rename(&aside, &path).unwrap();
    path
}

/// Points `command` at the installation file `path`.
pub fn point(command: &mut Command, path: &Path) {
    command.env(VAR, path);
}

/// Writes a valid file for `mode` and `server_url` in `dir` and points `command` at it.
pub fn install(command: &mut Command, dir: &Path, mode: &str, server_url: &str) -> PathBuf {
    let path = write(dir, &text(mode, server_url));
    point(command, &path);
    path
}
