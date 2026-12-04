//! The seam that carries all socket I/O of the control channel session (ADR-471).
//!
//! Production opens a TCP stream to `127.0.0.1:<port>` and nothing else: the address is a
//! literal, so no name is resolved (ADR-456, ADR-470). Tests hand the loop one end of an
//! in-memory duplex pipe instead, so the whole session runs against an in-process fake server on
//! a paused clock. A debug agent can be made to cut or slow its connections for a test
//! ([`fault`], ADR-522).

use std::future::Future;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::pin::Pin;

use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::time::Instant;

#[cfg(debug_assertions)]
pub(crate) mod fault;

/// A byte stream the session runs HTTP or WebSocket over.
pub(crate) trait AsyncStream: AsyncRead + AsyncWrite + Unpin + Send {}

impl<T> AsyncStream for T where T: AsyncRead + AsyncWrite + Unpin + Send {}

pub(crate) type Stream = Box<dyn AsyncStream>;

pub(crate) type Dialled<'a> = Pin<Box<dyn Future<Output = io::Result<Stream>> + Send + 'a>>;

/// Opens one connection to the server.
pub(crate) trait Dial: Send + Sync {
    fn dial(&self) -> Dialled<'_>;
}

/// Opens one connection to the given port of the server's host. The control channel's [`Dial`]
/// knows its port; a second caller (the uploader, whose object server has a port of its own,
/// ADR-493 item 13) names it per call.
pub(crate) trait PortDial: Send + Sync {
    fn dial_port(&self, port: u16) -> Dialled<'_>;
}

/// The production dial: a TCP stream to the loopback address and a port. The address is a
/// literal in this one place, so nothing a caller passes can leave the loopback.
pub(crate) struct LoopbackPorts;

impl PortDial for LoopbackPorts {
    fn dial_port(&self, port: u16) -> Dialled<'_> {
        // A debug agent goes through the test's fault file when one is named (ADR-522).
        #[cfg(debug_assertions)]
        let faults = fault::fault_file(&|name| std::env::var_os(name));
        #[cfg(not(debug_assertions))]
        let faults = None;
        Box::pin(dial_loopback(port, faults))
    }
}

/// [`LoopbackPorts`]'s connect, through the fault file `faults` names when there is one (always
/// none in a release build).
async fn dial_loopback(port: u16, faults: Option<std::path::PathBuf>) -> io::Result<Stream> {
    #[cfg(debug_assertions)]
    if faults
        .as_deref()
        .is_some_and(|file| fault::refuses(file, port))
    {
        return Err(io::Error::new(
            io::ErrorKind::ConnectionRefused,
            "the connection was refused by a test fault (ADR-522)",
        ));
    }
    let stream = TcpStream::connect(SocketAddr::from((Ipv4Addr::LOCALHOST, port))).await?;
    // A heartbeat is a few bytes; do not hold it back. A failure here changes nothing.
    let _ = stream.set_nodelay(true);
    match faults {
        #[cfg(debug_assertions)]
        Some(file) => Ok(Box::new(fault::FaultStream::new(
            Box::new(stream),
            file,
            port,
        ))),
        _ => Ok(Box::new(stream)),
    }
}

/// The production dial of the control channel: [`LoopbackPorts`] at the record's port.
pub(crate) struct Loopback {
    pub(crate) port: u16,
}

impl Dial for Loopback {
    fn dial(&self) -> Dialled<'_> {
        LoopbackPorts.dial_port(self.port)
    }
}

/// A [`PortDial`] fixed to one port, which is the portless [`Dial`] the exchange takes.
pub(crate) struct AtPort<'a> {
    pub(crate) dial: &'a dyn PortDial,
    pub(crate) port: u16,
}

impl Dial for AtPort<'_> {
    fn dial(&self) -> Dialled<'_> {
        self.dial.dial_port(self.port)
    }
}

/// Why no connection came.
pub(crate) enum ConnectError {
    /// The connection was refused or the address is unreachable.
    Failed,
    /// It did not finish by the connect bound.
    Timeout,
}

/// Dials, giving up at `by`.
pub(crate) async fn connect(dial: &dyn Dial, by: Instant) -> Result<Stream, ConnectError> {
    match tokio::time::timeout_at(by, dial.dial()).await {
        Err(_) => Err(ConnectError::Timeout),
        Ok(Err(_)) => Err(ConnectError::Failed),
        Ok(Ok(stream)) => Ok(stream),
    }
}
