//! ADR-519: the worker calls its vendor library from one dedicated thread, and
//! a handler's body runs to completion even when its client gives up.
//!
//! The tests hold a `PassThruConnect` in the mock (`arm_connect_hold`), which
//! blocks the calling thread inside the library the way a slow device would.
//! They run on the default current-thread test runtime, the worst case: the
//! service's tasks, the client and the timers all share the one thread that a
//! held call would otherwise block.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use serial_test::serial;
use tonic::transport::Channel;
use vci_service_interface::vci_service_client::VciServiceClient;
use vci_service_interface::{
    ComLogicalLinkHandle, ConnectComLogicalLinkRequest, DisconnectComLogicalLinkRequest,
    GetTimestampRequest, ModuleHandle,
};

use crate::harness::*;

/// How long the watchdog waits before it releases a hold the test never released.
const WATCHDOG_LIMIT: Duration = Duration::from_secs(10);

/// Releases the connect hold from its own thread when a test has not done so
/// within [`WATCHDOG_LIMIT`], or when the test unwinds without calling
/// [`Self::finish`], so a regression that blocks the test's own thread fails
/// the test instead of hanging it.
struct HoldWatchdog {
    done: mpsc::Sender<()>,
    fired: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<()>,
}

impl HoldWatchdog {
    fn start() -> Self {
        let (done, wait) = mpsc::channel::<()>();
        let fired = Arc::new(AtomicBool::new(false));
        let fired_in_thread = Arc::clone(&fired);
        let thread = std::thread::spawn(move || match wait.recv_timeout(WATCHDOG_LIMIT) {
            Ok(()) => {}
            Err(mpsc::RecvTimeoutError::Timeout) => {
                fired_in_thread.store(true, Ordering::SeqCst);
                MockBackdoor::open().release_connect_hold();
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                MockBackdoor::open().release_connect_hold();
            }
        });
        Self {
            done,
            fired,
            thread,
        }
    }

    /// Stops the watchdog and reports whether it had to release the hold.
    fn finish(self) -> bool {
        // A watchdog that already fired has ended and dropped its receiver.
        let _ = self.done.send(());
        self.thread
            .join()
            .expect("the watchdog thread should not panic");
        self.fired.load(Ordering::SeqCst)
    }
}

/// Creates a 500 kbit/s ISO 15765 link, ready to connect.
async fn staged_link(client: &mut VciServiceClient<Channel>) -> ComLogicalLinkHandle {
    let cll = create_cll(client, j2534_0404::ISO15765, 1).await;
    set_com_param_unum32(client, cll, j2534_0404::DATA_RATE, 500_000).await;
    cll
}

async fn connect(
    client: &mut VciServiceClient<Channel>,
    cll: ComLogicalLinkHandle,
) -> Result<(), tonic::Status> {
    client
        .connect_com_logical_link(ConnectComLogicalLinkRequest {
            cll_handle: Some(cll),
        })
        .await
        .map(|_| ())
}

/// Waits, on the runtime's own timer, until the mock reports a connect blocked
/// in the hold. A runtime whose only thread is blocked in the library never
/// gets here.
async fn wait_for_hold(server: &TestServer) {
    for _ in 0..500 {
        if server.backdoor.connect_hold_engaged() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the connect never reached the hold");
}

/// A connect blocked inside the library leaves the runtime free: a request that
/// takes no locks and a timer both complete while it is held, and the connect
/// then succeeds.
#[tokio::test]
#[serial]
async fn held_native_call_does_not_stall_other_requests_or_timers() {
    let server = TestServer::start().await;
    let mut client = server.client().await;
    let mut connect_client = server.client().await;
    let cll = staged_link(&mut client).await;

    let watchdog = HoldWatchdog::start();
    server.backdoor.arm_connect_hold(0);
    let connect_task = tokio::spawn(async move { connect(&mut connect_client, cll).await });
    wait_for_hold(&server).await;

    // `GetTimestamp` reads no service state behind a lock and makes no native call.
    let timestamp = client
        .get_timestamp(GetTimestampRequest {
            module_handle: Some(ModuleHandle {
                module_handle: MOCK_MODULE_HANDLE,
            }),
        })
        .await
        .expect("get_timestamp should complete while a connect is held")
        .into_inner();
    assert!(timestamp.timestamp > 0);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !connect_task.is_finished(),
        "the connect finished although the hold was still engaged"
    );

    server.backdoor.release_connect_hold();
    connect_task
        .await
        .expect("the connect task")
        .expect("the held connect succeeds once released");
    assert_eq!(server.backdoor.connect_count(), 1);
    assert!(
        !watchdog.finish(),
        "the watchdog had to release the hold: the held call stalled the runtime"
    );

    server.shutdown().await;
}

/// A client that drops its connect while the library call is still running does
/// not cut the handler: the connect completes and is recorded, so a later
/// disconnect finds the channel and closes it, and stopping the service closes
/// the device.
#[tokio::test]
#[serial]
async fn cancelled_client_call_still_completes_and_the_device_closes_at_stop() {
    let server = TestServer::start().await;
    let mut client = server.client().await;
    let mut connect_client = server.client().await;
    // Shares `connect_client`'s connection, which orders the probe below after the cancel.
    let mut probe_client = connect_client.clone();
    let cll = staged_link(&mut client).await;
    let backdoor = MockBackdoor::open();

    let watchdog = HoldWatchdog::start();
    server.backdoor.arm_connect_hold(0);
    let connect_task = tokio::spawn(async move { connect(&mut connect_client, cll).await });
    wait_for_hold(&server).await;

    connect_task.abort();
    assert!(
        connect_task
            .await
            .expect_err("the client task was aborted")
            .is_cancelled(),
        "the client side of the connect should be cancelled"
    );
    // The cancel is a stream reset on the connection `connect_client` uses. A request sent on
    // the same connection afterwards is read by the server after that reset, so once the probe
    // is answered the server has seen the cancel. The mock holds only the connect.
    probe_client
        .get_timestamp(GetTimestampRequest {
            module_handle: Some(ModuleHandle {
                module_handle: MOCK_MODULE_HANDLE,
            }),
        })
        .await
        .expect("the probe on the cancelled call's connection should be answered");
    server.backdoor.release_connect_hold();

    for _ in 0..500 {
        if backdoor.connect_count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(backdoor.connect_count(), 1, "the held connect completes");

    // The disconnect closes the channel only when the connect's bookkeeping
    // was finished after the client had gone.
    client
        .disconnect_com_logical_link(DisconnectComLogicalLinkRequest {
            cll_handle: Some(cll),
        })
        .await
        .expect("the link is connected, so it disconnects");
    assert_eq!(backdoor.disconnect_count(), 1);
    assert!(!watchdog.finish(), "the watchdog had to release the hold");

    assert_eq!(
        backdoor.close_count(),
        0,
        "the device is open until the stop"
    );
    server.shutdown().await;
    for _ in 0..500 {
        if backdoor.close_count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        backdoor.close_count(),
        1,
        "stopping the service closes the device"
    );
}
