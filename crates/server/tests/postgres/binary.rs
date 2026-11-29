//! `ngr-server` as a process: usage and start failures, health over TCP against a throwaway
//! PostgreSQL, a start that the database refuses, and the signal stop.

#[cfg(unix)]
use std::io::Write;
#[cfg(unix)]
use std::net::TcpStream;
use std::net::{Ipv4Addr, TcpListener};
use std::path::Path;
#[cfg(unix)]
use std::process::Command;
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

use ngr_server_harness::ports::free_port;
use ngr_server_harness::postgres::{TestPostgres, random_password};
use ngr_server_harness::process::{log_tail, wait_exit, wait_output};

use crate::support::{binaries, refused_url};

/// Runs `sql` on the cluster from a synchronous test.
fn execute(pg: &TestPostgres, sql: &'static str) {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(pg.execute(sql));
}

#[test]
fn no_config_argument_is_a_usage_error() {
    let status = wait_exit(
        &mut binaries().command(&[]).spawn().unwrap(),
        Duration::from_secs(20),
    );
    assert_eq!(status.code(), Some(2));
}

#[test]
fn an_unknown_argument_is_a_usage_error() {
    let status = wait_exit(
        &mut binaries()
            .command(&["--config", "x.toml", "--port", "1"])
            .spawn()
            .unwrap(),
        Duration::from_secs(20),
    );
    assert_eq!(status.code(), Some(2));
}

#[test]
fn an_unreadable_config_exits_1() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing.toml");
    let status = wait_exit(
        &mut binaries()
            .command(&["--config", missing.to_str().unwrap()])
            .spawn()
            .unwrap(),
        Duration::from_secs(20),
    );
    assert_eq!(status.code(), Some(1));
}

#[test]
fn an_invalid_config_exits_1() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bad.toml");
    std::fs::write(&path, "[http]\nport = 0\n").unwrap();
    let status = wait_exit(
        &mut binaries()
            .command(&["--config", path.to_str().unwrap()])
            .spawn()
            .unwrap(),
        Duration::from_secs(20),
    );
    assert_eq!(status.code(), Some(1));
}

#[test]
fn a_taken_port_exits_1() {
    let pg = TestPostgres::start();
    let holder = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = holder.local_addr().unwrap().port();
    let dir = tempfile::tempdir().unwrap();
    let path = binaries().write_config(dir.path(), port, &pg.url());
    let status = wait_exit(
        &mut binaries()
            .command(&["--config", path.to_str().unwrap()])
            .spawn()
            .unwrap(),
        Duration::from_secs(20),
    );
    assert_eq!(status.code(), Some(1));
}

/// Starts the server on a port that was free a moment ago. Another process may take the port
/// before the child binds it; the child then exits 1, and the start is tried again with a new
/// port. The reply must be the server's own, so a stranger on the port cannot pass for it.
fn start_server(dir: &Path, pg: &TestPostgres) -> (Child, u16, String) {
    binaries().start_with(dir, pg, Duration::from_secs(30), |_| {})
}

#[test]
fn it_serves_health_and_stops_on_sigterm() {
    let pg = TestPostgres::start();
    let dir = tempfile::tempdir().unwrap();
    let (mut child, _port, reply) = start_server(dir.path(), &pg);
    assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");

    #[cfg(unix)]
    {
        let sent = Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status()
            .unwrap();
        assert!(sent.success());
        let status = wait_exit(&mut child, Duration::from_secs(10));
        assert_eq!(status.code(), Some(0));
    }
    #[cfg(not(unix))]
    {
        let _ = child.kill();
        let _ = child.wait();
    }
}

#[cfg(unix)]
#[test]
fn a_second_signal_during_the_grace_period_stops_it_at_once() {
    let pg = TestPostgres::start();
    let dir = tempfile::tempdir().unwrap();
    // The configured grace period is 2 s; the connection below holds the stop for that long.
    let (mut child, port, _) = start_server(dir.path(), &pg);
    let mut held = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    held.write_all(b"GET /api/v1/health HTTP/1.1\r\n").unwrap();
    let pid = child.id().to_string();
    // Two different signals: a second SIGTERM sent before the first is taken would be merged
    // with it by the kernel, which delivers one pending signal of a kind, and the stop would
    // then wait out the grace period.
    for signal in ["-TERM", "-INT"] {
        let sent = Command::new("kill").args([signal, &pid]).status().unwrap();
        assert!(sent.success());
    }
    let started = Instant::now();
    let status = wait_exit(&mut child, Duration::from_secs(10));
    assert_eq!(status.code(), Some(0));
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn a_refused_database_exits_1_within_the_connect_timeout_and_never_listens() {
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    // A value made at run time, so the test holds no fixed secret.
    let secret = random_password();
    let (_closed, url) = refused_url(&secret);
    let path = binaries().write_config(dir.path(), port, &url);
    let mut command = binaries().command(&["--config", path.to_str().unwrap()]);
    command.stderr(Stdio::piped());
    let child = command.spawn().unwrap();
    let started = Instant::now();
    let output = wait_output(child, Duration::from_secs(30));
    assert_eq!(output.status.code(), Some(1));
    // The configured timeout is 2 s; the rest is process start.
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "{:?}",
        started.elapsed()
    );
    let log = String::from_utf8_lossy(&output.stderr);
    // The server never got as far as listening (the port itself may belong to anyone by now).
    assert!(!log.contains("listening"), "{log}");
    assert!(log.contains("cannot connect to the database"), "{log}");
    assert!(!log.contains(&secret), "the log shows the password: {log}");
}

#[test]
fn a_changed_migration_exits_1_and_never_listens() {
    let pg = TestPostgres::start();
    let dir = tempfile::tempdir().unwrap();
    let (mut child, _port, _) = start_server(dir.path(), &pg);
    let _ = child.kill();
    let _ = child.wait();

    execute(
        &pg,
        "UPDATE _sqlx_migrations SET checksum = decode('00', 'hex') WHERE version = 1",
    );
    let port = free_port();
    let path = binaries().write_config(dir.path(), port, &pg.url());
    let mut command = binaries().command(&["--config", path.to_str().unwrap()]);
    command.stderr(Stdio::piped());
    let output = wait_output(command.spawn().unwrap(), Duration::from_secs(30));
    assert_eq!(output.status.code(), Some(1));
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(!log.contains("listening"), "{log}");
    assert!(log.contains("modified"), "{log}");
}

#[test]
fn a_url_with_a_parameter_is_refused_without_showing_it() {
    let dir = tempfile::tempdir().unwrap();
    let secret = random_password();
    for parameter in ["sslpassword", "pasword"] {
        let url = format!("postgres://ngr:pw@127.0.0.1:5432/db?{parameter}={secret}");
        let path = binaries().write_config(dir.path(), free_port(), &url);
        let mut command = binaries().command(&["--config", path.to_str().unwrap()]);
        command.stderr(Stdio::piped());
        let output = wait_output(command.spawn().unwrap(), Duration::from_secs(30));
        assert_eq!(output.status.code(), Some(1));
        let log = String::from_utf8_lossy(&output.stderr);
        assert!(log.contains("database.url is not a"), "{log}");
        assert!(!log.contains(&secret), "the log shows the value: {log}");
    }
}

#[test]
fn a_refused_instruction_key_exits_1_and_never_listens() {
    let pg = TestPostgres::start();
    let dir = tempfile::tempdir().unwrap();
    // Two ways a key path is refused on every platform: a directory, and a file that is no key.
    let as_dir = dir.path().join("a-directory");
    std::fs::create_dir(&as_dir).unwrap();
    let as_file = dir.path().join("not-a-key");
    std::fs::write(&as_file, b"not a key").unwrap();
    #[cfg(unix)]
    {
        // Owner-only, so that the refusal is about the content and not the mode.
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&as_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    for key in [as_dir, as_file.clone()] {
        let path = binaries().write_config_with(dir.path(), free_port(), &pg.url(), &key);
        let mut command = binaries().command(&["--config", path.to_str().unwrap()]);
        command.stderr(Stdio::piped());
        let output = wait_output(command.spawn().unwrap(), Duration::from_secs(30));
        assert_eq!(output.status.code(), Some(1));
        let log = String::from_utf8_lossy(&output.stderr);
        assert!(!log.contains("listening"), "{log}");
        assert!(log.contains("instruction key"), "{log}");
        // The process has exited, so nothing of it listens; the port is not probed, since a
        // port that was free a moment ago may belong to another test's server.
    }
    assert_eq!(std::fs::read(&as_file).unwrap(), b"not a key");
}

/// A bucket the object server refuses (the fake answers 403) ends the start with exit 1 before
/// anything listens.
#[test]
fn a_refused_object_store_exits_1_and_never_listens() {
    let pg = TestPostgres::start();
    let dir = tempfile::tempdir().unwrap();
    // The fake reads its steering file from the data directory, which the server creates only
    // later; make it here, owner-only as the server wants.
    let data = dir.path().join("object-server");
    std::fs::create_dir(&data).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    std::fs::write(data.join("fake-object-server.cfg"), "s3_status 403\n").unwrap();
    // A port lost to another process ends the server with exit 1 as well; the log tells them
    // apart, and the run is repeated with new ports.
    let mut attempt = 1;
    let output = loop {
        let path = binaries().write_config(dir.path(), free_port(), &pg.url());
        let mut command = binaries().command(&["--config", path.to_str().unwrap()]);
        command.stderr(Stdio::piped());
        let output = wait_output(command.spawn().unwrap(), Duration::from_secs(30));
        let log = String::from_utf8_lossy(&output.stderr).into_owned();
        if attempt < ngr_server_harness::ports::PORT_ATTEMPTS
            && ngr_server_harness::ports::log_shows_lost_port(&log)
        {
            eprintln!(
                "a port was lost (attempt {attempt}); trying new ports:\n{}",
                log_tail(&log)
            );
            attempt += 1;
            continue;
        }
        break output;
    };
    assert_eq!(output.status.code(), Some(1));
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(!log.contains("listening"), "{log}");
    assert!(log.contains("object server refused"), "{log}");
}
