//! ADR-541: `StartComPrimitive` accepts a `CoptStartcomm` or a second
//! `CoptStopcomm` whatever the link's state, and what the primitive does is
//! decided when it runs. A `CoptStartcomm` that runs on a started link repeats
//! the protocol step and leaves the link started, without a second
//! `PduCllstCommStarted`; a `CoptStopcomm` that is queued behind another one is
//! cancelled when that one completes (ADR-536). A `CoptStopcomm` on a link that
//! is not started is still refused. These tests cover the CAN and K-line cases;
//! the J1939 and TP2.0 ones are in `j1939` and `tp20`.

use serial_test::serial;
use vci_service_interface::{
    CancelComPrimitiveRequest, ComLogicalLinkHandle, ComOperationType, ComPrimitiveHandle,
    ConnectComLogicalLinkRequest, StartComPrimitiveRequest, error_detail_from_status, event_item,
    get_status_request, status_response, subscribe_event_request,
    vci_service_client::VciServiceClient,
};
use vci_service_interface::{PduComLogicalLinkStatus, PduComPrimitiveStatus, PduError};

use crate::harness::*;
use crate::stopcomm_data_tx::{
    connect_sibling_cll, hold_queue_on_sibling_cll, io_ctl_cll, resolve_ioctl_id,
};

type Client = VciServiceClient<tonic::transport::Channel>;
type Events = tonic::Streaming<vci_service_interface::EventNotification>;

/// One event of the link under test, in arrival order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ev {
    Cll(i32),
    Cop(u32, i32),
    Error(Option<u32>, i32),
}

/// What an event stream delivered up to a point.
#[derive(Debug, Default)]
struct Seen(Vec<Ev>);

impl Seen {
    fn cll_count(&self, status: PduComLogicalLinkStatus) -> usize {
        self.0
            .iter()
            .filter(|ev| **ev == Ev::Cll(status as i32))
            .count()
    }

    fn position(&self, ev: Ev) -> Option<usize> {
        self.0.iter().position(|e| *e == ev)
    }

    fn cop(&self, cop: ComPrimitiveHandle, status: PduComPrimitiveStatus) -> Option<usize> {
        self.position(Ev::Cop(cop.cop_handle, status as i32))
    }

    fn cop_statuses(&self, cop: ComPrimitiveHandle) -> Vec<i32> {
        self.0
            .iter()
            .filter_map(|ev| match ev {
                Ev::Cop(handle, status) if *handle == cop.cop_handle => Some(*status),
                _ => None,
            })
            .collect()
    }

    fn errors_of(
        &self,
        cop: ComPrimitiveHandle,
        error: vci_service_interface::PduErrorEvent,
    ) -> usize {
        self.0
            .iter()
            .filter(|ev| **ev == Ev::Error(Some(cop.cop_handle), error as i32))
            .count()
    }
}

/// Reads `events` until `done` accepts what has been seen, and returns it.
async fn collect_until(
    events: &mut Events,
    what: &str,
    mut done: impl FnMut(&Seen) -> bool,
) -> Seen {
    let mut seen = Seen::default();
    let reached = wait_for_event(events, 4000, |item| {
        let cop = item.cop_handle.as_ref().map(|h| h.cop_handle);
        match &item.data {
            Some(event_item::Data::CllStatus(status)) => seen.0.push(Ev::Cll(*status)),
            Some(event_item::Data::CopStatus(status)) => {
                seen.0.push(Ev::Cop(cop.unwrap_or(0), *status));
            }
            Some(event_item::Data::ErrorData(error)) => {
                seen.0.push(Ev::Error(cop, error.error_event));
            }
            _ => {}
        }
        done(&seen)
    })
    .await;
    assert!(reached, "{what}; saw {seen:?}");
    seen
}

/// Waits until `cop` has reached `status`.
async fn collect_until_cop(
    events: &mut Events,
    cop: ComPrimitiveHandle,
    status: PduComPrimitiveStatus,
) -> Seen {
    collect_until(
        events,
        &format!("{cop:?} should reach {status:?}"),
        |seen| seen.cop(cop, status).is_some(),
    )
    .await
}

/// Issues a COP of `cop_type` on `cll_handle`, without asserting the result.
async fn try_cop(
    client: &mut Client,
    cll_handle: ComLogicalLinkHandle,
    cop_type: ComOperationType,
    cop_data: Vec<u8>,
) -> Result<ComPrimitiveHandle, tonic::Status> {
    client
        .start_com_primitive(StartComPrimitiveRequest {
            cop_tag: None,
            cll_handle: Some(cll_handle),
            cop_type: cop_type as i32,
            cop_data,
            cop_ctrl_data: None,
        })
        .await
        .map(|response| {
            response
                .into_inner()
                .cop_handle
                .expect("cop_handle should be present")
        })
}

async fn cop(
    client: &mut Client,
    cll_handle: ComLogicalLinkHandle,
    cop_type: ComOperationType,
    cop_data: Vec<u8>,
) -> ComPrimitiveHandle {
    try_cop(client, cll_handle, cop_type, cop_data)
        .await
        .unwrap_or_else(|status| panic!("{cop_type:?} should be accepted: {status}"))
}

async fn cll_status(client: &mut Client, cll_handle: ComLogicalLinkHandle) -> i32 {
    match client
        .get_status(vci_service_interface::GetStatusRequest {
            handle: Some(get_status_request::Handle::CllHandle(cll_handle)),
        })
        .await
        .expect("get_status(cll) should succeed")
        .into_inner()
        .status
    {
        Some(status_response::Status::CllStatus(status)) => status,
        other => panic!("expected a link status, got {other:?}"),
    }
}

async fn subscribe(client: &mut Client, cll_handle: ComLogicalLinkHandle) -> Events {
    client
        .subscribe_event(vci_service_interface::SubscribeEventRequest {
            handle: Some(subscribe_event_request::Handle::CllHandle(cll_handle)),
        })
        .await
        .expect("subscribe_event should succeed")
        .into_inner()
}

/// A CAN link with physical request id 0x7E0, a sibling link on the same
/// physical channel (to hold the shared queue) and a subscription to the
/// link's events.
async fn can_link(
    server: &TestServer,
    client: &mut Client,
) -> (ComLogicalLinkHandle, ComLogicalLinkHandle, Events) {
    let cll_handle =
        create_and_connect_cll(client, j2534_0404::CAN, &[(j2534_0404::DATA_RATE, 500_000)]).await;
    set_can_phys_req_id_and_promote(client, cll_handle, 0x7E0).await;
    let sibling = connect_sibling_cll(server, client).await;
    let events = subscribe(client, cll_handle).await;
    (cll_handle, sibling, events)
}

/// Starts communication on `cll_handle` and waits until it is started.
async fn started(client: &mut Client, events: &mut Events, cll_handle: ComLogicalLinkHandle) {
    let first = cop(client, cll_handle, ComOperationType::CoptStartcomm, vec![]).await;
    collect_until_cop(events, first, PduComPrimitiveStatus::PduCopstFinished).await;
}

/// The frame a CAN link with request id 0x7E0 writes for `payload`.
fn frame_0x7e0(payload: &[u8]) -> Vec<u8> {
    let mut frame = 0x7E0_u32.to_be_bytes().to_vec();
    frame.extend_from_slice(payload);
    frame
}

const MESSAGE: [u8; 2] = [0x81, 0x01];

/// A2, B2: a `CoptStartcomm` on a started link is accepted, sends its
/// optional message, finishes and leaves the link started without reporting
/// `PduCllstCommStarted` again.
#[tokio::test]
#[serial]
async fn startcomm_on_a_started_link_sends_its_message_and_reports_no_second_comm_started() {
    let server = TestServer::start().await;
    let mut client = server.client().await;
    let (cll_handle, _sibling, mut events) = can_link(&server, &mut client).await;
    started(&mut client, &mut events, cll_handle).await;
    assert_eq!(server.backdoor.written_count(MOCK_CHANNEL_ID), 0);

    let again = cop(
        &mut client,
        cll_handle,
        ComOperationType::CoptStartcomm,
        MESSAGE.to_vec(),
    )
    .await;
    let seen = collect_until_cop(&mut events, again, PduComPrimitiveStatus::PduCopstFinished).await;

    assert_eq!(
        seen.cop_statuses(again),
        vec![
            PduComPrimitiveStatus::PduCopstExecuting as i32,
            PduComPrimitiveStatus::PduCopstFinished as i32
        ]
    );
    assert_eq!(
        seen.cll_count(PduComLogicalLinkStatus::PduCllstCommStarted),
        0
    );
    assert_eq!(server.backdoor.written_count(MOCK_CHANNEL_ID), 1);
    assert_eq!(
        server.backdoor.written_data(MOCK_CHANNEL_ID, 0),
        frame_0x7e0(&MESSAGE)
    );
    assert_eq!(
        cll_status(&mut client, cll_handle).await,
        PduComLogicalLinkStatus::PduCllstCommStarted as i32
    );

    drop(events);
    server.shutdown().await;
}

/// A1, C1, B2: a second `CoptStartcomm` accepted while the first is still
/// queued runs after it, as a start on a started link.
#[tokio::test]
#[serial]
async fn a_second_startcomm_while_the_first_is_queued_runs_after_it_on_the_started_link() {
    let server = TestServer::start().await;
    let mut client = server.client().await;
    let (cll_handle, sibling, mut events) = can_link(&server, &mut client).await;

    hold_queue_on_sibling_cll(&mut client, sibling).await;
    let first = cop(
        &mut client,
        cll_handle,
        ComOperationType::CoptStartcomm,
        vec![],
    )
    .await;
    let second = cop(
        &mut client,
        cll_handle,
        ComOperationType::CoptStartcomm,
        MESSAGE.to_vec(),
    )
    .await;
    let seen =
        collect_until_cop(&mut events, second, PduComPrimitiveStatus::PduCopstFinished).await;

    let first_finished = seen
        .cop(first, PduComPrimitiveStatus::PduCopstFinished)
        .expect("the first start should finish");
    let second_executing = seen
        .cop(second, PduComPrimitiveStatus::PduCopstExecuting)
        .expect("the second start should execute");
    assert!(
        first_finished < second_executing,
        "the second start runs after the first: {seen:?}"
    );
    assert_eq!(
        seen.cll_count(PduComLogicalLinkStatus::PduCllstCommStarted),
        1,
        "only the first start changes the link's state"
    );
    assert_eq!(
        server.backdoor.written_data(MOCK_CHANNEL_ID, 0),
        frame_0x7e0(&MESSAGE),
        "the second start's message goes out although the link is already started"
    );

    drop(events);
    server.shutdown().await;
}

/// C2: when the first of two queued starts is cancelled, the second runs as a
/// start on a link that is not started and reports `PduCllstCommStarted`.
#[tokio::test]
#[serial]
async fn a_queued_startcomm_runs_as_the_first_start_when_the_one_ahead_is_cancelled() {
    let server = TestServer::start().await;
    let mut client = server.client().await;
    let (cll_handle, sibling, mut events) = can_link(&server, &mut client).await;

    hold_queue_on_sibling_cll(&mut client, sibling).await;
    let first = cop(
        &mut client,
        cll_handle,
        ComOperationType::CoptStartcomm,
        vec![],
    )
    .await;
    let second = cop(
        &mut client,
        cll_handle,
        ComOperationType::CoptStartcomm,
        vec![],
    )
    .await;
    client
        .cancel_com_primitive(CancelComPrimitiveRequest {
            cop_handle: Some(first),
        })
        .await
        .expect("cancel_com_primitive should succeed");
    let seen =
        collect_until_cop(&mut events, second, PduComPrimitiveStatus::PduCopstFinished).await;

    assert!(
        seen.cop(first, PduComPrimitiveStatus::PduCopstCancelled)
            .is_some()
    );
    assert_eq!(
        seen.cll_count(PduComLogicalLinkStatus::PduCllstCommStarted),
        1
    );
    assert_eq!(
        cll_status(&mut client, cll_handle).await,
        PduComLogicalLinkStatus::PduCllstCommStarted as i32
    );

    drop(events);
    server.shutdown().await;
}

/// A4: a `CoptStopcomm` is refused with `PDU_ERR_CLL_NOT_STARTED` on a link
/// that is not started, also while a start for it is queued; the queued start
/// is unaffected.
#[tokio::test]
#[serial]
async fn stopcomm_is_refused_while_no_start_has_completed_even_if_one_is_queued() {
    let server = TestServer::start().await;
    let mut client = server.client().await;
    let (cll_handle, sibling, mut events) = can_link(&server, &mut client).await;

    let status = try_cop(
        &mut client,
        cll_handle,
        ComOperationType::CoptStopcomm,
        vec![],
    )
    .await
    .expect_err("a stop on a link that was never started is refused");
    assert_eq!(status.code(), tonic::Code::FailedPrecondition);
    assert_eq!(
        error_detail_from_status(&status)
            .expect("the refusal carries an ErrorDetail")
            .pdu_error,
        PduError::PduErrCllNotStarted as i32
    );

    hold_queue_on_sibling_cll(&mut client, sibling).await;
    let start = cop(
        &mut client,
        cll_handle,
        ComOperationType::CoptStartcomm,
        vec![],
    )
    .await;
    let status = try_cop(
        &mut client,
        cll_handle,
        ComOperationType::CoptStopcomm,
        vec![],
    )
    .await
    .expect_err("a stop is refused while the start is only queued");
    assert_eq!(
        error_detail_from_status(&status)
            .expect("the refusal carries an ErrorDetail")
            .pdu_error,
        PduError::PduErrCllNotStarted as i32
    );
    collect_until_cop(&mut events, start, PduComPrimitiveStatus::PduCopstFinished).await;

    drop(events);
    server.shutdown().await;
}

/// A3, C7: a second `CoptStopcomm` is accepted while the first is pending and
/// is cancelled after the first's `PduCllstOnline` and `PduCopstFinished`.
#[tokio::test]
#[serial]
async fn a_second_stopcomm_while_the_first_is_pending_is_accepted_and_cancelled_when_it_completes()
{
    let server = TestServer::start().await;
    let mut client = server.client().await;
    let (cll_handle, sibling, mut events) = can_link(&server, &mut client).await;
    started(&mut client, &mut events, cll_handle).await;

    hold_queue_on_sibling_cll(&mut client, sibling).await;
    let first = cop(
        &mut client,
        cll_handle,
        ComOperationType::CoptStopcomm,
        vec![],
    )
    .await;
    let second = cop(
        &mut client,
        cll_handle,
        ComOperationType::CoptStopcomm,
        vec![],
    )
    .await;
    let seen = collect_until_cop(
        &mut events,
        second,
        PduComPrimitiveStatus::PduCopstCancelled,
    )
    .await;

    let finished = seen
        .cop(first, PduComPrimitiveStatus::PduCopstFinished)
        .expect("the first stop finishes");
    let cancelled = seen
        .cop(second, PduComPrimitiveStatus::PduCopstCancelled)
        .unwrap();
    assert!(finished < cancelled, "{seen:?}");
    assert_eq!(
        seen.cop_statuses(second),
        vec![PduComPrimitiveStatus::PduCopstCancelled as i32],
        "the second stop never runs"
    );
    assert_eq!(seen.cll_count(PduComLogicalLinkStatus::PduCllstOnline), 1);
    assert_eq!(
        cll_status(&mut client, cll_handle).await,
        PduComLogicalLinkStatus::PduCllstOnline as i32
    );

    drop(events);
    server.shutdown().await;
}

/// C8 (queued): when the first of two queued stops is cancelled, the second
/// runs normally.
#[tokio::test]
#[serial]
async fn a_queued_stopcomm_runs_when_the_stop_ahead_of_it_is_cancelled() {
    let server = TestServer::start().await;
    let mut client = server.client().await;
    let (cll_handle, sibling, mut events) = can_link(&server, &mut client).await;
    started(&mut client, &mut events, cll_handle).await;

    hold_queue_on_sibling_cll(&mut client, sibling).await;
    let first = cop(
        &mut client,
        cll_handle,
        ComOperationType::CoptStopcomm,
        vec![],
    )
    .await;
    let second = cop(
        &mut client,
        cll_handle,
        ComOperationType::CoptStopcomm,
        vec![],
    )
    .await;
    client
        .cancel_com_primitive(CancelComPrimitiveRequest {
            cop_handle: Some(first),
        })
        .await
        .expect("cancel_com_primitive should succeed");
    let seen =
        collect_until_cop(&mut events, second, PduComPrimitiveStatus::PduCopstFinished).await;

    assert!(
        seen.cop(first, PduComPrimitiveStatus::PduCopstCancelled)
            .is_some()
    );
    assert_eq!(seen.cll_count(PduComLogicalLinkStatus::PduCllstOnline), 1);
    assert_eq!(
        cll_status(&mut client, cll_handle).await,
        PduComLogicalLinkStatus::PduCllstOnline as i32
    );

    drop(events);
    server.shutdown().await;
}

/// C8 (held): the same with both stops parked in the held queue of a
/// suspended link; cancelling the first completes synchronously and the
/// second runs once the queue resumes.
#[tokio::test]
#[serial]
async fn a_held_stopcomm_runs_when_the_held_stop_ahead_of_it_is_cancelled() {
    let server = TestServer::start().await;
    let mut client = server.client().await;
    let (cll_handle, _sibling, mut events) = can_link(&server, &mut client).await;
    started(&mut client, &mut events, cll_handle).await;

    let suspend = resolve_ioctl_id(&mut client, "PDU_IOCTL_SUSPEND_TX_QUEUE").await;
    io_ctl_cll(&mut client, cll_handle, suspend)
        .await
        .expect("PDU_IOCTL_SUSPEND_TX_QUEUE should succeed");
    let first = cop(
        &mut client,
        cll_handle,
        ComOperationType::CoptStopcomm,
        vec![],
    )
    .await;
    let second = cop(
        &mut client,
        cll_handle,
        ComOperationType::CoptStopcomm,
        vec![],
    )
    .await;
    client
        .cancel_com_primitive(CancelComPrimitiveRequest {
            cop_handle: Some(first),
        })
        .await
        .expect("cancel_com_primitive should succeed");
    collect_until_cop(&mut events, first, PduComPrimitiveStatus::PduCopstCancelled).await;

    let resume = resolve_ioctl_id(&mut client, "PDU_IOCTL_RESUME_TX_QUEUE").await;
    io_ctl_cll(&mut client, cll_handle, resume)
        .await
        .expect("PDU_IOCTL_RESUME_TX_QUEUE should succeed");
    let seen =
        collect_until_cop(&mut events, second, PduComPrimitiveStatus::PduCopstFinished).await;
    assert_eq!(seen.cll_count(PduComLogicalLinkStatus::PduCllstOnline), 1);

    drop(events);
    server.shutdown().await;
}

/// C10: a second stop that is rejected after the first one was admitted (its
/// final message is too long) leaves the first one alone: it still sends its
/// message once and completes.
#[tokio::test]
#[serial]
async fn a_rejected_second_stopcomm_leaves_the_pending_first_one_alone() {
    let server = TestServer::start().await;
    let mut client = server.client().await;
    let (cll_handle, sibling, mut events) = can_link(&server, &mut client).await;
    started(&mut client, &mut events, cll_handle).await;

    let payload = vec![0x82, 0xF1, 0x01];
    hold_queue_on_sibling_cll(&mut client, sibling).await;
    let first = cop(
        &mut client,
        cll_handle,
        ComOperationType::CoptStopcomm,
        payload.clone(),
    )
    .await;
    let status = try_cop(
        &mut client,
        cll_handle,
        ComOperationType::CoptStopcomm,
        vec![0; 9],
    )
    .await
    .expect_err("an oversized final message is rejected");
    assert_eq!(status.code(), tonic::Code::InvalidArgument);
    let seen = collect_until_cop(&mut events, first, PduComPrimitiveStatus::PduCopstFinished).await;

    assert_eq!(seen.cll_count(PduComLogicalLinkStatus::PduCllstOnline), 1);
    assert_eq!(server.backdoor.written_count(MOCK_CHANNEL_ID), 1);
    assert_eq!(
        server.backdoor.written_data(MOCK_CHANNEL_ID, 0),
        frame_0x7e0(&payload)
    );

    drop(events);
    server.shutdown().await;
}

/// C4: a start queued behind a stop is cancelled after the stop's
/// `PduCllstOnline` and `PduCopstFinished`, without running; the link ends
/// online.
#[tokio::test]
#[serial]
async fn a_startcomm_queued_behind_a_stopcomm_is_cancelled_when_the_stop_completes() {
    let server = TestServer::start().await;
    let mut client = server.client().await;
    let (cll_handle, sibling, mut events) = can_link(&server, &mut client).await;
    started(&mut client, &mut events, cll_handle).await;

    hold_queue_on_sibling_cll(&mut client, sibling).await;
    let stop = cop(
        &mut client,
        cll_handle,
        ComOperationType::CoptStopcomm,
        vec![],
    )
    .await;
    let start = cop(
        &mut client,
        cll_handle,
        ComOperationType::CoptStartcomm,
        MESSAGE.to_vec(),
    )
    .await;
    let seen =
        collect_until_cop(&mut events, start, PduComPrimitiveStatus::PduCopstCancelled).await;

    let stop_finished = seen
        .cop(stop, PduComPrimitiveStatus::PduCopstFinished)
        .expect("the stop finishes");
    let start_cancelled = seen
        .cop(start, PduComPrimitiveStatus::PduCopstCancelled)
        .unwrap();
    assert!(stop_finished < start_cancelled, "{seen:?}");
    assert_eq!(
        seen.cop_statuses(start),
        vec![PduComPrimitiveStatus::PduCopstCancelled as i32]
    );
    assert_eq!(
        seen.cll_count(PduComLogicalLinkStatus::PduCllstCommStarted),
        0
    );
    assert_eq!(server.backdoor.written_count(MOCK_CHANNEL_ID), 0);
    assert_eq!(
        cll_status(&mut client, cll_handle).await,
        PduComLogicalLinkStatus::PduCllstOnline as i32
    );

    drop(events);
    server.shutdown().await;
}

/// C11: a start and a stop queued behind a stop are both cancelled when it
/// completes.
#[tokio::test]
#[serial]
async fn a_startcomm_and_a_stopcomm_queued_behind_a_stopcomm_are_both_cancelled() {
    let server = TestServer::start().await;
    let mut client = server.client().await;
    let (cll_handle, sibling, mut events) = can_link(&server, &mut client).await;
    started(&mut client, &mut events, cll_handle).await;

    hold_queue_on_sibling_cll(&mut client, sibling).await;
    let first = cop(
        &mut client,
        cll_handle,
        ComOperationType::CoptStopcomm,
        vec![],
    )
    .await;
    let start = cop(
        &mut client,
        cll_handle,
        ComOperationType::CoptStartcomm,
        vec![],
    )
    .await;
    let last = cop(
        &mut client,
        cll_handle,
        ComOperationType::CoptStopcomm,
        vec![],
    )
    .await;
    let seen = collect_until(
        &mut events,
        "both queued COPs should be cancelled",
        |seen| {
            seen.cop(start, PduComPrimitiveStatus::PduCopstCancelled)
                .is_some()
                && seen
                    .cop(last, PduComPrimitiveStatus::PduCopstCancelled)
                    .is_some()
        },
    )
    .await;

    let first_finished = seen
        .cop(first, PduComPrimitiveStatus::PduCopstFinished)
        .expect("the first stop finishes");
    for queued in [start, last] {
        assert!(
            first_finished
                < seen
                    .cop(queued, PduComPrimitiveStatus::PduCopstCancelled)
                    .unwrap(),
            "{seen:?}"
        );
        assert_eq!(
            seen.cop_statuses(queued),
            vec![PduComPrimitiveStatus::PduCopstCancelled as i32]
        );
    }
    assert_eq!(seen.cll_count(PduComLogicalLinkStatus::PduCllstOnline), 1);
    assert_eq!(
        seen.cll_count(PduComLogicalLinkStatus::PduCllstCommStarted),
        0
    );

    drop(events);
    server.shutdown().await;
}

/// C5: a start queued behind a stop that is cancelled while queued runs as a
/// start on a started link: its message goes out, and the link stays started
/// with no second `PduCllstCommStarted`.
#[tokio::test]
#[serial]
async fn a_startcomm_queued_behind_a_cancelled_stopcomm_runs_on_the_started_link() {
    let server = TestServer::start().await;
    let mut client = server.client().await;
    let (cll_handle, sibling, mut events) = can_link(&server, &mut client).await;
    started(&mut client, &mut events, cll_handle).await;

    hold_queue_on_sibling_cll(&mut client, sibling).await;
    let stop = cop(
        &mut client,
        cll_handle,
        ComOperationType::CoptStopcomm,
        vec![],
    )
    .await;
    let start = cop(
        &mut client,
        cll_handle,
        ComOperationType::CoptStartcomm,
        MESSAGE.to_vec(),
    )
    .await;
    client
        .cancel_com_primitive(CancelComPrimitiveRequest {
            cop_handle: Some(stop),
        })
        .await
        .expect("cancel_com_primitive should succeed");
    let seen = collect_until_cop(&mut events, start, PduComPrimitiveStatus::PduCopstFinished).await;

    assert!(
        seen.cop(stop, PduComPrimitiveStatus::PduCopstCancelled)
            .is_some()
    );
    assert_eq!(seen.cll_count(PduComLogicalLinkStatus::PduCllstOnline), 0);
    assert_eq!(
        seen.cll_count(PduComLogicalLinkStatus::PduCllstCommStarted),
        0
    );
    assert_eq!(
        server.backdoor.written_data(MOCK_CHANNEL_ID, 0),
        frame_0x7e0(&MESSAGE)
    );
    assert_eq!(
        cll_status(&mut client, cll_handle).await,
        PduComLogicalLinkStatus::PduCllstCommStarted as i32
    );

    drop(events);
    server.shutdown().await;
}

/// C6: a start queued ahead of a stop runs again on the started link (its
/// message goes out), and then the stop ends the session.
#[tokio::test]
#[serial]
async fn a_startcomm_queued_ahead_of_a_stopcomm_runs_before_the_stop_ends_the_session() {
    let server = TestServer::start().await;
    let mut client = server.client().await;
    let (cll_handle, sibling, mut events) = can_link(&server, &mut client).await;
    started(&mut client, &mut events, cll_handle).await;

    hold_queue_on_sibling_cll(&mut client, sibling).await;
    let start = cop(
        &mut client,
        cll_handle,
        ComOperationType::CoptStartcomm,
        MESSAGE.to_vec(),
    )
    .await;
    let stop = cop(
        &mut client,
        cll_handle,
        ComOperationType::CoptStopcomm,
        vec![],
    )
    .await;
    let seen = collect_until_cop(&mut events, stop, PduComPrimitiveStatus::PduCopstFinished).await;

    let start_finished = seen
        .cop(start, PduComPrimitiveStatus::PduCopstFinished)
        .expect("the start finishes");
    let online = seen
        .position(Ev::Cll(PduComLogicalLinkStatus::PduCllstOnline as i32))
        .expect("the stop reports online");
    assert!(start_finished < online, "{seen:?}");
    assert_eq!(
        server.backdoor.written_data(MOCK_CHANNEL_ID, 0),
        frame_0x7e0(&MESSAGE)
    );

    drop(events);
    server.shutdown().await;
}

/// B2: a `CoptStartcomm` on a started link re-arms the tester-present at once:
/// its first frame goes out again, and no due-triggered frame is mixed in
/// (the interval is far longer than the test).
#[tokio::test]
#[serial]
async fn startcomm_on_a_started_link_rearms_tester_present_with_a_frame_at_once() {
    let server = TestServer::start().await;
    let mut client = server.client().await;

    let cll_handle = create_and_connect_cll(
        &mut client,
        j2534_0404::ISO15765,
        &[(j2534_0404::DATA_RATE, 500_000)],
    )
    .await;
    set_com_param_unum32(&mut client, cll_handle, CP_REQUEST_ADDR_MODE, 2).await;
    set_com_param_unum32(&mut client, cll_handle, CP_TESTER_PRESENT_ADDR_MODE, 1).await;
    set_com_param_unum32(&mut client, cll_handle, CP_CAN_FUNC_REQ_ID, 0x7DF).await;
    set_com_param_bytes(
        &mut client,
        cll_handle,
        CP_TESTER_PRESENT_MESSAGE,
        vec![0x3E],
    )
    .await;
    set_com_param_unum32(&mut client, cll_handle, CP_TESTER_PRESENT_TIME, 60_000_000).await;
    set_com_param_unum32(&mut client, cll_handle, CP_TESTER_PRESENT_HANDLING, 1).await;
    promote_via_update_param(&mut client, cll_handle).await;
    let mut events = subscribe(&mut client, cll_handle).await;

    started(&mut client, &mut events, cll_handle).await;
    assert_eq!(server.backdoor.written_count(MOCK_CHANNEL_ID), 1);

    let again = cop(
        &mut client,
        cll_handle,
        ComOperationType::CoptStartcomm,
        vec![],
    )
    .await;
    let seen = collect_until_cop(&mut events, again, PduComPrimitiveStatus::PduCopstFinished).await;

    let mut expected = 0x7DF_u32.to_be_bytes().to_vec();
    expected.push(0x3E);
    assert_eq!(server.backdoor.written_count(MOCK_CHANNEL_ID), 2);
    assert_eq!(server.backdoor.written_data(MOCK_CHANNEL_ID, 0), expected);
    assert_eq!(server.backdoor.written_data(MOCK_CHANNEL_ID, 1), expected);
    assert_eq!(
        seen.cll_count(PduComLogicalLinkStatus::PduCllstCommStarted),
        0
    );

    drop(events);
    server.shutdown().await;
}

/// A K-line (ISO 14230) link with fast initialisation, connected.
async fn fast_init_link(client: &mut Client) -> ComLogicalLinkHandle {
    let cll_handle = create_cll(client, j2534_0404::ISO14230, 1).await;
    set_com_param_unum32(client, cll_handle, j2534_0404::DATA_RATE, 10_400).await;
    set_com_param_unum32(client, cll_handle, CP_INIT_SETTINGS, 2).await;
    client
        .connect_com_logical_link(ConnectComLogicalLinkRequest {
            cll_handle: Some(cll_handle),
        })
        .await
        .expect("connect_com_logical_link should succeed");
    cll_handle
}

/// B3: a `CoptStartcomm` on a started K-line link initialises again and
/// leaves the link started, without a second `PduCllstCommStarted`.
#[tokio::test]
#[serial]
async fn startcomm_on_a_started_kline_link_initialises_again() {
    let server = TestServer::start().await;
    let mut client = server.client().await;
    let cll_handle = fast_init_link(&mut client).await;
    let mut events = subscribe(&mut client, cll_handle).await;

    let first = cop(
        &mut client,
        cll_handle,
        ComOperationType::CoptStartcomm,
        vec![0x33],
    )
    .await;
    collect_until_cop(&mut events, first, PduComPrimitiveStatus::PduCopstFinished).await;
    assert_eq!(server.backdoor.fast_init_count(), 1);

    let again = cop(
        &mut client,
        cll_handle,
        ComOperationType::CoptStartcomm,
        vec![0x33],
    )
    .await;
    let seen = collect_until_cop(&mut events, again, PduComPrimitiveStatus::PduCopstFinished).await;

    assert_eq!(server.backdoor.fast_init_count(), 2);
    assert_eq!(
        seen.cll_count(PduComLogicalLinkStatus::PduCllstCommStarted),
        0
    );
    assert_eq!(
        cll_status(&mut client, cll_handle).await,
        PduComLogicalLinkStatus::PduCllstCommStarted as i32
    );

    drop(events);
    server.shutdown().await;
}

/// B3 (failure), decision 5: a re-run start whose initialisation fails reports
/// the init error and finishes, and the link stays started.
#[tokio::test]
#[serial]
async fn a_failed_startcomm_on_a_started_kline_link_leaves_the_link_started() {
    let server = TestServer::start().await;
    let mut client = server.client().await;
    let cll_handle = fast_init_link(&mut client).await;
    let mut events = subscribe(&mut client, cll_handle).await;

    let first = cop(
        &mut client,
        cll_handle,
        ComOperationType::CoptStartcomm,
        vec![0x33],
    )
    .await;
    collect_until_cop(&mut events, first, PduComPrimitiveStatus::PduCopstFinished).await;

    server.backdoor.set_fast_init_error(Some(
        j2534_0404::ERR_FAILED.cast_signed() as std::os::raw::c_long
    ));
    let again = cop(
        &mut client,
        cll_handle,
        ComOperationType::CoptStartcomm,
        vec![0x33],
    )
    .await;
    let seen = collect_until_cop(&mut events, again, PduComPrimitiveStatus::PduCopstFinished).await;
    server.backdoor.set_fast_init_error(None);

    assert_eq!(
        seen.errors_of(
            again,
            vci_service_interface::PduErrorEvent::PduErrEvtInitError
        ),
        1
    );
    assert_eq!(
        cll_status(&mut client, cll_handle).await,
        PduComLogicalLinkStatus::PduCllstCommStarted as i32
    );
    let stop = cop(
        &mut client,
        cll_handle,
        ComOperationType::CoptStopcomm,
        vec![],
    )
    .await;
    collect_until_cop(&mut events, stop, PduComPrimitiveStatus::PduCopstFinished).await;

    drop(events);
    server.shutdown().await;
}

/// Decision 5: after a K-line re-run whose initialisation failed, the earlier
/// start's tester-present keeps firing (frames keep arriving on the bus).
#[tokio::test]
#[serial]
async fn a_failed_startcomm_rerun_leaves_the_earlier_tester_present_firing() {
    let server = TestServer::start().await;
    let mut client = server.client().await;

    let cll_handle = create_cll(&mut client, j2534_0404::ISO14230, 1).await;
    set_com_param_unum32(&mut client, cll_handle, j2534_0404::DATA_RATE, 10_400).await;
    set_com_param_unum32(&mut client, cll_handle, CP_INIT_SETTINGS, 2).await;
    set_com_param_bytes(
        &mut client,
        cll_handle,
        CP_TESTER_PRESENT_MESSAGE,
        vec![0x3E],
    )
    .await;
    set_com_param_unum32(&mut client, cll_handle, CP_TESTER_PRESENT_TIME, 100_000).await;
    set_com_param_unum32(&mut client, cll_handle, CP_TESTER_PRESENT_HANDLING, 1).await;
    client
        .connect_com_logical_link(ConnectComLogicalLinkRequest {
            cll_handle: Some(cll_handle),
        })
        .await
        .expect("connect_com_logical_link should succeed");
    let mut events = subscribe(&mut client, cll_handle).await;

    let first = cop(
        &mut client,
        cll_handle,
        ComOperationType::CoptStartcomm,
        vec![0x33],
    )
    .await;
    collect_until_cop(&mut events, first, PduComPrimitiveStatus::PduCopstFinished).await;
    assert!(
        server.backdoor.written_count(MOCK_CHANNEL_ID) >= 1,
        "the first start arms the tester-present with a frame at once"
    );

    server.backdoor.set_fast_init_error(Some(
        j2534_0404::ERR_FAILED.cast_signed() as std::os::raw::c_long
    ));
    let again = cop(
        &mut client,
        cll_handle,
        ComOperationType::CoptStartcomm,
        vec![0x33],
    )
    .await;
    let seen = collect_until_cop(&mut events, again, PduComPrimitiveStatus::PduCopstFinished).await;
    server.backdoor.set_fast_init_error(None);
    assert_eq!(
        seen.errors_of(
            again,
            vci_service_interface::PduErrorEvent::PduErrEvtInitError
        ),
        1
    );

    let after_failure = server.backdoor.written_count(MOCK_CHANNEL_ID);
    wait_for_written_count(&server, MOCK_CHANNEL_ID, after_failure + 2).await;

    drop(events);
    server.shutdown().await;
}
