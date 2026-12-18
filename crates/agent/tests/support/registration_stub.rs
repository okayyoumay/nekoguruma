//! A stub of the server's registration endpoint for the tests that run `ngr-agent register`
//! (design 6.4, ADR-470), shared through `#[path]`: `crates/agent/tests/register.rs` and
//! `windows_service_register.rs`. It serves at most one connection on a loopback port and answers
//! as the test says; [`honest`] signs the answer an honest server gives with a key the test makes.

// Not `expect`: each including test package uses a different part of this file, and an `expect`
// would be unfulfilled in the ones that use all of it.
#![allow(
    dead_code,
    reason = "each including test package uses a different part of the helper"
)]

use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use shared_crypto::registration::{Preset, RegistrationCode, ResponseTranscript, sign_response};
use shared_crypto::{PublicKey, Signer, SigningKey};

/// The agent ID an honest stub answers.
pub const AGENT_ID: &str = "0194f0a2-7c3e-7d11-8a52-3f6f9b1c2d4e";
/// The owner ID an honest stub answers.
pub const OWNER_ID: &str = "7b1d0c2e-4a5f-4c6d-9e8f-0a1b2c3d4e5f";

/// What the stub read of the one request it served.
pub struct Seen {
    pub head: String,
    pub body: Vec<u8>,
}

impl Seen {
    pub fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).unwrap()
    }
}

/// Serves at most one connection: reads the request, calls `respond` with it and the stream, and
/// returns what it read. [`Stub::finish`] says whether a connection came at all.
pub struct Stub {
    pub port: u16,
    stop: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<Option<Seen>>,
}

impl Stub {
    pub fn start(respond: impl FnOnce(&Seen, &mut TcpStream) + Send + 'static) -> Stub {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(_) if flag.load(Ordering::SeqCst) => return None,
                    Err(_) => std::thread::sleep(Duration::from_millis(5)),
                }
            };
            stream.set_nonblocking(false).unwrap();
            let _ = stream.set_read_timeout(Some(Duration::from_secs(20)));
            let mut raw = Vec::new();
            let mut byte = [0u8; 1];
            while !raw.ends_with(b"\r\n\r\n") {
                if stream.read(&mut byte).unwrap_or(0) == 0 {
                    return None;
                }
                raw.push(byte[0]);
            }
            let head = String::from_utf8_lossy(&raw).into_owned();
            let length = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())?
                })
                .unwrap_or(0);
            let mut body = vec![0u8; length];
            stream.read_exact(&mut body).unwrap();
            let seen = Seen { head, body };
            respond(&seen, &mut stream);
            Some(seen)
        });
        Stub { port, stop, thread }
    }

    /// Answers every request with `bytes`.
    pub fn raw(bytes: Vec<u8>) -> Stub {
        Stub::start(move |_, stream| {
            let _ = stream.write_all(&bytes);
        })
    }

    /// Ends the stub: what it read, or `None` when nothing connected.
    pub fn finish(self) -> Option<Seen> {
        self.stop.store(true, Ordering::SeqCst);
        self.thread.join().unwrap()
    }
}

/// A listener nothing connects to, for the no-connection checks.
pub fn silent() -> Stub {
    Stub::start(|_, _| panic!("nothing should connect"))
}

pub fn http(status: u16, headers: &[&str], body: &[u8]) -> Vec<u8> {
    let mut out = format!("HTTP/1.1 {status} X\r\n").into_bytes();
    for header in headers {
        out.extend_from_slice(header.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(
        format!(
            "Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .as_bytes(),
    );
    out.extend_from_slice(body);
    out
}

/// The answer an honest server gives to `seen`, as a JSON value, signed by `server`.
pub fn answer(seen: &Seen, server: &SigningKey) -> serde_json::Value {
    let request = seen.json();
    let code = RegistrationCode::parse(request["code"].as_str().unwrap()).unwrap();
    let agent = PublicKey::from_spki_pem(request["publicKey"].as_str().unwrap()).unwrap();
    let transcript =
        ResponseTranscript::new(&code, &agent, AGENT_ID, OWNER_ID, Preset::Personal, false)
            .unwrap();
    let signature = sign_response(server, &transcript).unwrap();
    let key = server.public_key();
    serde_json::json!({
        "agentId": AGENT_ID,
        "ownerId": OWNER_ID,
        "preset": "personal",
        "allowRemote": false,
        "instructionKey": key.to_spki_pem(),
        "instructionKeyId": key.fingerprint_hex(),
        "signature": STANDARD.encode(signature.to_bytes()),
    })
}

pub fn created(value: &serde_json::Value) -> Vec<u8> {
    http(
        201,
        &["Content-Type: application/json"],
        value.to_string().as_bytes(),
    )
}

/// A stub that answers 201 with what `change` makes of the honest answer.
pub fn honest(
    server: &Arc<SigningKey>,
    change: impl FnOnce(&mut serde_json::Value) + Send + 'static,
) -> Stub {
    let server = Arc::clone(server);
    Stub::start(move |seen, stream| {
        let mut value = answer(seen, &server);
        change(&mut value);
        let _ = stream.write_all(&created(&value));
    })
}

pub fn new_server() -> Arc<SigningKey> {
    Arc::new(SigningKey::generate().unwrap())
}

pub fn key_id(server: &SigningKey) -> String {
    server.public_key().fingerprint_hex()
}
