use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::*;
use crate::control::dial::dial_loopback;

#[test]
fn the_file_names_cuts_and_delays_per_port_and_for_every_port() {
    let text = "# comment\n\n7 cut\n8 delay 50\n* delay 20\n8 delay 30\n";
    assert_eq!(
        parse(text, 7),
        Fault {
            cut: true,
            delay: Duration::from_millis(20)
        }
    );
    assert_eq!(
        parse(text, 8),
        Fault {
            cut: false,
            delay: Duration::from_millis(50)
        },
        "the longest delay for the port counts"
    );
    assert_eq!(
        parse(text, 9),
        Fault {
            cut: false,
            delay: Duration::from_millis(20)
        }
    );
    assert!(parse("* cut", 1).cut);
    assert_eq!(parse("", 1), Fault::default());
}

#[test]
fn a_line_that_is_not_understood_is_ignored() {
    for text in ["x cut", "7 cut now", "7 delay soon", "7 drop", "70000 cut"] {
        assert_eq!(parse(text, 7), Fault::default(), "{text}");
    }
    assert!(
        parse(
            "x cut
7 cut",
            7
        )
        .cut,
        "the other lines still count"
    );
}

#[test]
fn only_a_non_empty_variable_names_a_file() {
    assert_eq!(fault_file(&|_| None), None);
    assert_eq!(fault_file(&|_| Some(OsString::new())), None);
    assert_eq!(
        fault_file(&|name| (name == FAULT_FILE_VAR).then(|| OsString::from("/t/faults"))),
        Some(PathBuf::from("/t/faults"))
    );
}

/// A listener that echoes what each connection sends.
async fn echo() -> u16 {
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 64];
                while let Ok(n) = socket.read(&mut buf).await {
                    if n == 0 || socket.write_all(&buf[..n]).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    port
}

async fn connect(port: u16, file: &Path) -> io::Result<FaultStream> {
    if refuses(file, port) {
        return Err(io::ErrorKind::ConnectionRefused.into());
    }
    let stream = tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).await?;
    Ok(FaultStream::new(Box::new(stream), file.to_owned(), port))
}

async fn round_trip(stream: &mut FaultStream) -> io::Result<()> {
    stream.write_all(b"ping").await?;
    let mut buf = [0u8; 4];
    stream.read_exact(&mut buf).await?;
    assert_eq!(&buf, b"ping");
    Ok(())
}

#[tokio::test]
async fn without_a_fault_the_connection_passes_everything() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("faults");
    let port = echo().await;
    let mut stream = connect(port, &file).await.unwrap();
    round_trip(&mut stream).await.unwrap();
    std::fs::write(&file, format!("{} cut\n", port.wrapping_add(1))).unwrap();
    tokio::time::sleep(REREAD * 2).await;
    round_trip(&mut stream).await.unwrap();
}

#[tokio::test]
async fn a_cut_resets_the_open_connection_for_good_and_refuses_new_ones_until_it_is_lifted() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("faults");
    let port = echo().await;
    let mut stream = connect(port, &file).await.unwrap();
    round_trip(&mut stream).await.unwrap();
    std::fs::write(&file, format!("{port} cut\n")).unwrap();
    tokio::time::sleep(REREAD * 2).await;
    let error = round_trip(&mut stream).await.unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
    assert!(
        connect(port, &file).await.is_err(),
        "a new connection is refused"
    );
    std::fs::write(&file, "").unwrap();
    tokio::time::sleep(REREAD * 2).await;
    let error = round_trip(&mut stream).await.unwrap_err();
    assert_eq!(
        error.kind(),
        io::ErrorKind::ConnectionReset,
        "the cut connection stays cut"
    );
    let mut fresh = connect(port, &file).await.unwrap();
    round_trip(&mut fresh).await.unwrap();
}

#[tokio::test]
async fn a_delay_holds_back_each_read_and_write() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("faults");
    let port = echo().await;
    std::fs::write(&file, "* delay 100\n").unwrap();
    let mut stream = connect(port, &file).await.unwrap();
    let start = std::time::Instant::now();
    round_trip(&mut stream).await.unwrap();
    // One write and at least one read, each held back.
    assert!(
        start.elapsed() >= Duration::from_millis(200),
        "{:?}",
        start.elapsed()
    );
    // A delay no test outlasts: a round trip ends only once it is lifted, so the check below
    // bounds no wall-clock time, which a loaded runner can stretch at any point.
    std::fs::write(&file, "* delay 3600000\n").unwrap();
    tokio::time::sleep(REREAD * 2).await;
    assert!(
        tokio::time::timeout(REREAD * 5, round_trip(&mut stream))
            .await
            .is_err(),
        "the hour's delay holds the round trip back"
    );
    std::fs::write(&file, "").unwrap();
    // The held write has sent nothing yet, so this round trip starts on a clean stream and ends
    // only if the delay no longer applies.
    round_trip(&mut stream).await.unwrap();
}

// The production dial's connect: a cut port is refused before any connect, and a connection it
// opens obeys the file.
#[tokio::test]
async fn the_loopback_dial_follows_the_fault_file() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("faults");
    let port = echo().await;
    std::fs::write(&file, format!("{port} cut\n")).unwrap();
    let refused = dial_loopback(port, Some(file.clone())).await;
    assert_eq!(
        refused.err().map(|e| e.kind()),
        Some(io::ErrorKind::ConnectionRefused)
    );
    std::fs::write(&file, "").unwrap();
    let mut opened = dial_loopback(port, Some(file.clone())).await.unwrap();
    opened.write_all(b"ping").await.unwrap();
    let mut buf = [0u8; 4];
    opened.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"ping");
    std::fs::write(&file, format!("{port} cut\n")).unwrap();
    tokio::time::sleep(REREAD * 2).await;
    assert_eq!(
        opened.write_all(b"ping").await.unwrap_err().kind(),
        io::ErrorKind::ConnectionReset
    );
}

// A connection that only waits for the peer, as the control channel does between heartbeats,
// sees a cut without sending or receiving anything.
#[tokio::test]
async fn a_cut_reaches_a_read_that_waits_on_a_silent_peer() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("faults");
    let port = echo().await;
    let mut stream = connect(port, &file).await.unwrap();
    let reader = tokio::spawn(async move {
        let mut buf = [0u8; 4];
        stream.read(&mut buf).await
    });
    tokio::time::sleep(REREAD * 3).await;
    assert!(!reader.is_finished(), "the read waits on the peer");
    std::fs::write(&file, format!("{port} cut\n")).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(5), reader)
        .await
        .expect("the cut ends the read")
        .unwrap();
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::ConnectionReset);
}

// A delay lifted, or a cut written, while an operation already waits applies to that operation.
#[tokio::test]
async fn a_change_reaches_an_operation_that_already_waits_out_a_delay() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("faults");
    let port = echo().await;
    std::fs::write(&file, "* delay 60000\n").unwrap();
    let mut stream = connect(port, &file).await.unwrap();
    let writer = tokio::spawn(async move {
        stream.write_all(b"ping").await?;
        let mut buf = [0u8; 4];
        stream.read_exact(&mut buf).await?;
        Ok::<_, io::Error>((stream, buf))
    });
    tokio::time::sleep(REREAD * 3).await;
    assert!(!writer.is_finished(), "the write waits out the delay");
    std::fs::write(&file, "").unwrap();
    let (mut stream, buf) = tokio::time::timeout(Duration::from_secs(5), writer)
        .await
        .expect("lifting the delay lets the write go")
        .unwrap()
        .unwrap();
    assert_eq!(&buf, b"ping");

    std::fs::write(&file, "* delay 60000\n").unwrap();
    tokio::time::sleep(REREAD * 2).await;
    let writer = tokio::spawn(async move { stream.write_all(b"ping").await });
    tokio::time::sleep(REREAD * 3).await;
    std::fs::write(&file, format!("{port} cut\n")).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(5), writer)
        .await
        .expect("the cut ends the waiting write")
        .unwrap();
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::ConnectionReset);
}
