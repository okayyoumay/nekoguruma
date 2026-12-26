//! What the tests that create a Windows service share, included through `#[path]`
//! (`crates/agent/tests/windows_service_account.rs`, `windows_service_connect.rs`,
//! `windows_service_register.rs` and `windows_installer.rs`): the gate, the file name of the
//! service tests' copy of the agent, running a program, a service directory only the service's
//! account and the administrators may use, and the cleanup.

// Not `expect`: each including test package uses a different part of this file, and an `expect`
// would be unfulfilled in the ones that use all of it.
#![allow(
    dead_code,
    reason = "each including test package uses a different part of the helper"
)]

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// The variable that turns the tests on. They then fail, rather than skip, when the service
/// cannot be created or started.
pub const GATE: &str = "NGR_TEST_WINDOWS_SERVICE_ACCOUNT";

pub fn enabled() -> bool {
    std::env::var_os(GATE).is_some_and(|value| value == "1")
}

/// The file name the service tests other than `windows_installer.rs` give their copy of the
/// agent. CI runs those tests beside `windows_installer.rs`, whose `-Uninstall` refuses while a
/// process named `ngr-agent.exe` runs from the installed binary, and counts one whose path it
/// cannot read as such: a copy of these tests by that name, starting or ending as the uninstall
/// looks, made it refuse.
pub const AGENT_COPY: &str = "ngr-agent-under-test.exe";

/// How long `run` waits before it says which call it is still waiting on, and how often after.
const STILL_WAITING: Duration = Duration::from_secs(30);

/// Runs `program` and returns its exit code and output text, with a spawn failure as a panic.
///
/// The call is not bounded: some installer calls wait minutes for a service by design. A call
/// that takes longer than `STILL_WAITING` prints a line every `STILL_WAITING` naming the call
/// and saying whether the program has exited, so the output nextest shows for a test that timed
/// out names the call it hung in. A program that has exited while its output is still open means
/// a process it started holds the inherited pipes.
pub fn run(program: &str, args: &[&str]) -> (Option<i32>, String) {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|error| panic!("{program} cannot run: {error}"));
    let stdout = read_all(child.stdout.take());
    let stderr = read_all(child.stderr.take());
    let started = Instant::now();
    let mut next_report = STILL_WAITING;
    let mut status = None;
    while status.is_none() || !stdout.is_finished() || !stderr.is_finished() {
        if status.is_none() {
            status = child
                .try_wait()
                .unwrap_or_else(|error| panic!("{program} {args:?} cannot be waited on: {error}"));
        }
        let waited = started.elapsed();
        if waited >= next_report {
            let state = match status {
                None => format!("has not exited (process {})", child.id()),
                Some(status) => {
                    format!("exited with {status} and a process it started holds its output")
                }
            };
            println!(
                "--- still waiting after {}s on {program} {args:?}: it {state}",
                waited.as_secs()
            );
            next_report += STILL_WAITING;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    // Returns at once: `try_wait` has seen the exit.
    let status = child
        .wait()
        .unwrap_or_else(|error| panic!("{program} {args:?} cannot be waited on: {error}"));
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&joined(stdout, program)),
        String::from_utf8_lossy(&joined(stderr, program))
    );
    (status.code(), text)
}

/// Reads a child's pipe to its end on a thread of its own.
fn read_all(pipe: Option<impl Read + Send + 'static>) -> JoinHandle<Vec<u8>> {
    let mut pipe = pipe.expect("run pipes the child's stdout and stderr");
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        // A read error ends the text where it stopped; the exit code still says how the call went.
        let _ = pipe.read_to_end(&mut bytes);
        bytes
    })
}

fn joined(reader: JoinHandle<Vec<u8>>, program: &str) -> Vec<u8> {
    reader
        .join()
        .unwrap_or_else(|_| panic!("the thread reading {program}'s output panicked"))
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
