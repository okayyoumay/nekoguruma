//! TEMPORARY discriminating probe for the early-413 answer that a client on Windows sometimes
//! reads as nothing. Each test opens many connections, tallies how each one ended and always
//! fails with the tally, so that CI prints it. Removed before the pull request is merged.

use std::collections::BTreeMap;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::redeem::{dead, instruction_key};

struct Variant {
    body_len: usize,
    read_delay: Duration,
    nodelay: bool,
    /// Bytes held back from the first write, sent after 100 ms; the read then waits 100 ms more.
    withheld: usize,
    runs: usize,
}

fn kind(r: &std::io::Result<()>) -> String {
    match r {
        Ok(()) => "ok".to_owned(),
        Err(e) => format!("{:?}", e.kind()),
    }
}

async fn probe(v: Variant) -> ! {
    let s = dead(instruction_key()).await;
    let raw = crate::support::post_with(
        &s.host(),
        "/api/v1/agents/register",
        Some("application/json"),
        &[] as &[&str],
        &"x".repeat(v.body_len),
    );
    let raw = raw.as_bytes();
    let mut tally: BTreeMap<String, usize> = BTreeMap::new();
    for _ in 0..v.runs {
        let mut stream = TcpStream::connect(s.addr).await.expect("connect");
        if v.nodelay {
            stream.set_nodelay(true).expect("nodelay");
        }
        let (first, second) = raw.split_at(raw.len() - v.withheld);
        let w1 = stream.write_all(first).await;
        let w2 = if v.withheld > 0 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let w = stream.write_all(second).await;
            tokio::time::sleep(Duration::from_millis(100)).await;
            w
        } else {
            Ok(())
        };
        if !v.read_delay.is_zero() {
            tokio::time::sleep(v.read_delay).await;
        }
        let mut buf = Vec::new();
        let read = tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut buf))
            .await
            .map(|r| r.map(|_| ()));
        let read = match read {
            Ok(r) => kind(&r),
            Err(_) => "timeout".to_owned(),
        };
        let answered = buf.starts_with(b"HTTP/1.1 413");
        let key = format!(
            "w1={} w2={} answered={answered} bytes={} read_end={read}",
            kind(&w1),
            kind(&w2),
            buf.len().min(1),
        );
        *tally.entry(key).or_default() += 1;
    }
    s.finish().await;
    panic!(
        "PROBE body={} read_delay={:?} nodelay={} withheld={} runs={} tally={tally:#?}",
        v.body_len, v.read_delay, v.nodelay, v.withheld, v.runs
    );
}

const ZERO: Duration = Duration::ZERO;

#[tokio::test]
async fn probe_a_as_is() {
    probe(Variant {
        body_len: 65536,
        read_delay: ZERO,
        nodelay: false,
        withheld: 0,
        runs: 2000,
    })
    .await
}

#[tokio::test]
async fn probe_b_read_late() {
    probe(Variant {
        body_len: 65536,
        read_delay: Duration::from_millis(20),
        nodelay: false,
        withheld: 0,
        runs: 300,
    })
    .await
}

#[tokio::test]
async fn probe_c_one_segment() {
    probe(Variant {
        body_len: 60000,
        read_delay: ZERO,
        nodelay: false,
        withheld: 0,
        runs: 1000,
    })
    .await
}

#[tokio::test]
async fn probe_d_nodelay() {
    probe(Variant {
        body_len: 65536,
        read_delay: ZERO,
        nodelay: true,
        withheld: 0,
        runs: 1000,
    })
    .await
}

#[tokio::test]
async fn probe_e_tail_after_close() {
    probe(Variant {
        body_len: 65536,
        read_delay: ZERO,
        nodelay: false,
        withheld: 200,
        runs: 30,
    })
    .await
}

#[tokio::test]
async fn probe_f_small_body() {
    probe(Variant {
        body_len: 4097,
        read_delay: ZERO,
        nodelay: false,
        withheld: 0,
        runs: 500,
    })
    .await
}
