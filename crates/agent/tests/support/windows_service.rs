//! What the tests that create a Windows service share, included through `#[path]`
//! (`crates/agent/tests/windows_service_connect.rs` and `windows_service_register.rs`): the gate,
//! running a program, a service directory only the service's account and the administrators may
//! use, and the cleanup.

// Not `expect`: each including test package uses a different part of this file, and an `expect`
// would be unfulfilled in the ones that use all of it.
#![allow(
    dead_code,
    reason = "each including test package uses a different part of the helper"
)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// The variable that turns the tests on. They then fail, rather than skip, when the service
/// cannot be created or started.
pub const GATE: &str = "NGR_TEST_WINDOWS_SERVICE_ACCOUNT";

pub fn enabled() -> bool {
    std::env::var_os(GATE).is_some_and(|value| value == "1")
}

/// Runs `program` and returns its exit code and output text, with a spawn failure as a panic.
pub fn run(program: &str, args: &[&str]) -> (Option<i32>, String) {
    let output = Command::new(program)
        .args(args)
        .output()
        .unwrap_or_else(|error| panic!("{program} cannot run: {error}"));
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    (output.status.code(), text)
}

/// Deletes the service and the directory when dropped, also after a failed assertion.
pub struct Cleanup {
    pub service: String,
    /// The directories removed once the service is gone.
    pub dirs: Vec<PathBuf>,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = Command::new("sc.exe")
            .args(["stop", &self.service])
            .output();
        // A running executable cannot be removed with its directory: wait for the stop.
        let deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < deadline {
            let stopped = Command::new("sc.exe")
                .args(["query", &self.service])
                .output()
                .map(|output| String::from_utf8_lossy(&output.stdout).contains("STOPPED"))
                .unwrap_or(false);
            if stopped {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        let _ = Command::new("sc.exe")
            .args(["delete", &self.service])
            .output();
        for dir in &self.dirs {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

/// Makes `dir` as the debug agent's installation check wants it (design 7.2): only SYSTEM, the
/// administrators and `account` may own or write it, which replaces the drive root's inherited
/// ACL, and the administrators own it, the files in it too. The service must exist, or the account
/// does not resolve. Files made in it afterwards inherit the ACL.
pub fn secure_dir(dir: &Path, account: &str) {
    let dir_text = dir.to_string_lossy().into_owned();
    let service_grant = format!("{account}:(OI)(CI)F");
    let (code, text) = run(
        "icacls.exe",
        &[
            &dir_text,
            "/inheritance:r",
            "/grant:r",
            "*S-1-5-18:(OI)(CI)F",
            "*S-1-5-32-544:(OI)(CI)F",
            &service_grant,
        ],
    );
    assert_eq!(code, Some(0), "icacls grant: {text}");
    let (code, text) = run(
        "icacls.exe",
        &[&dir_text, "/setowner", "*S-1-5-32-544", "/T"],
    );
    assert_eq!(code, Some(0), "icacls setowner: {text}");
}

/// Makes `dir` changeable by SYSTEM and the administrators only, with no inherited entries, and
/// gives it and everything in it the administrators as owner, so that an elevated account's agent
/// trusts the files in it. Files made in it later inherit its entries; call it again after making
/// them to set their owner.
pub fn admin_only_dir(dir: &Path) {
    let dir_text = dir.to_string_lossy().into_owned();
    let (code, text) = run(
        "icacls.exe",
        &[
            &dir_text,
            "/inheritance:r",
            "/grant:r",
            "*S-1-5-18:(OI)(CI)F",
            "*S-1-5-32-544:(OI)(CI)F",
        ],
    );
    assert_eq!(code, Some(0), "icacls grant: {text}");
    let (code, text) = run(
        "icacls.exe",
        &[&dir_text, "/setowner", "*S-1-5-32-544", "/T"],
    );
    assert_eq!(code, Some(0), "icacls setowner: {text}");
}

/// Prints the names and sizes under `dir`, recursively, and the tail of each file under a `logs`
/// directory; a directory that cannot be read prints the error.
pub fn print_tree(dir: &Path, in_logs: bool) {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => {
            println!("--- {}: cannot be listed: {error}", dir.display());
            return;
        }
    };
    for entry in entries.flatten() {
        let path = entry.path();
        match entry.metadata() {
            Ok(meta) if meta.is_dir() => {
                println!("    {} (dir)", path.display());
                let logs = in_logs || entry.file_name() == "logs";
                print_tree(&path, logs);
            }
            Ok(meta) => {
                println!("    {} ({} bytes)", path.display(), meta.len());
                if in_logs {
                    match fs::read(&path) {
                        Ok(bytes) => {
                            let text = String::from_utf8_lossy(&bytes);
                            let lines: Vec<&str> = text.lines().collect();
                            let tail = &lines[lines.len().saturating_sub(60)..];
                            println!("--- tail of {}\n{}", path.display(), tail.join("\n"));
                        }
                        Err(error) => println!("--- {}: cannot be read: {error}", path.display()),
                    }
                }
            }
            Err(error) => println!("    {}: no metadata: {error}", path.display()),
        }
    }
}
