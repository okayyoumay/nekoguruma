//! ADR-536: a `CoptStopcomm` cancels nothing when it is started. The
//! primitives queued ahead of it run to their end first (the poll task's queue
//! is FIFO), and when the stop completes every other primitive of the link
//! that is still alive is cancelled: ones queued behind it and ones executing
//! between cycles alike. ISO 22900-2:2022 8.4.17.2.1 g and 8.4.17.2.2 give the
//! rule.

use serial_test::serial;
use vci_service_interface::{
    ComLogicalLinkHandle, ComPrimitiveCtrlData, ComPrimitiveHandle, EventNotification,
    ExpectedResponseData, PduComPrimitiveStatus, StartComPrimitiveRequest, event_item,
    subscribe_event_request, vci_service_client::VciServiceClient,
};

use crate::harness::*;

type Client = VciServiceClient<tonic::transport::Channel>;

const CP_P2_MAX_US: u32 = 3_000_000;
const ECU_RESPONSE_ID: u32 = 0x7E8;

/// Connects an ISO 15765 hardware link with a 3 s response window, subscribes
/// to its events and runs a `CoptStartcomm` to its end.
async fn started_link(
    server: &TestServer,
    client: &mut Client,
) -> (ComLogicalLinkHandle, tonic::Streaming<EventNotification>) {
    let cll = create_and_connect_cll(
        client,
        j2534_0404::ISO15765,
        &[
            (j2534_0404::DATA_RATE, 500_000),
            (j2534_0404::P2_MAX, CP_P2_MAX_US),
        ],
    )
    .await;
    set_unique_resp_table_and_promote(
        client,
        cll,
        vec![ecu_entry(
            1,
            vec![
                unum32_param(CP_CAN_RESP_USDT_ID, ECU_RESPONSE_ID),
                unum32_param(CP_CAN_PHYS_REQ_ID, 0x7E0),
            ],
        )],
    )
    .await;
    let mut events = client
        .subscribe_event(vci_service_interface::SubscribeEventRequest {
            handle: Some(subscribe_event_request::Handle::CllHandle(cll)),
        })
        .await
        .expect("subscribe_event should succeed")
        .into_inner();

    let start_comm = start(
        client,
        cll,
        vci_service_interface::ComOperationType::CoptStartcomm,
        vec![],
        None,
    )
    .await;
    let seen = terminals_of(&mut events, &[start_comm], 1, 2000).await;
    assert_eq!(
        seen,
        vec![(
            start_comm.cop_handle,
            PduComPrimitiveStatus::PduCopstFinished
        )],
        "the StartComm should finish"
    );
    assert_eq!(server.backdoor.written_count(MOCK_CHANNEL_ID), 0);
    (cll, events)
}

async fn start(
    client: &mut Client,
    cll: ComLogicalLinkHandle,
    cop_type: vci_service_interface::ComOperationType,
    cop_data: Vec<u8>,
    cop_ctrl_data: Option<ComPrimitiveCtrlData>,
) -> ComPrimitiveHandle {
    client
        .start_com_primitive(StartComPrimitiveRequest {
            cop_tag: None,
            cll_handle: Some(cll),
            cop_type: cop_type as i32,
            cop_data,
            cop_ctrl_data,
        })
        .await
        .expect("start_com_primitive should succeed")
        .into_inner()
        .cop_handle
        .expect("cop_handle should be present")
}

/// A send-receive of a ReadDataByIdentifier request that accepts a positive
/// answer (first byte 0x62), with the given cycle control.
async fn start_read(
    client: &mut Client,
    cll: ComLogicalLinkHandle,
    time: u32,
    num_send_cycles: i32,
    num_receive_cycles: i32,
) -> ComPrimitiveHandle {
    let expected_response_array = if num_receive_cycles == 0 {
        Vec::new()
    } else {
        vec![ExpectedResponseData {
            response_type: 0,
            acceptance_id: 5,
            mask_data: vec![0xFF],
            pattern_data: vec![0x62],
            unique_resp_ids: vec![],
        }]
    };
    start(
        client,
        cll,
        vci_service_interface::ComOperationType::CoptSendrecv,
        vec![0x22, 0xF1, 0x90],
        Some(ComPrimitiveCtrlData {
            time,
            num_send_cycles,
            num_receive_cycles,
            temp_param_update: 0,
            expected_response_array,
            tx_flag: None,
        }),
    )
    .await
}

/// A `CoptStopcomm`, with a final request and a wait for its answer (0xC2) when
/// `hold_for_answer` is set, so that it is still executing until the test
/// injects that answer.
async fn start_stop(
    client: &mut Client,
    cll: ComLogicalLinkHandle,
    hold_for_answer: bool,
) -> ComPrimitiveHandle {
    if !hold_for_answer {
        return start(
            client,
            cll,
            vci_service_interface::ComOperationType::CoptStopcomm,
            vec![],
            None,
        )
        .await;
    }
    start(
        client,
        cll,
        vci_service_interface::ComOperationType::CoptStopcomm,
        vec![0x82, 0xF1, 0x01],
        Some(ComPrimitiveCtrlData {
            time: 0,
            num_send_cycles: 0,
            num_receive_cycles: 1,
            temp_param_update: 0,
            expected_response_array: vec![ExpectedResponseData {
                response_type: 0,
                acceptance_id: 7,
                mask_data: vec![0xFF],
                pattern_data: vec![0xC2],
                unique_resp_ids: vec![],
            }],
            tx_flag: None,
        }),
    )
    .await
}

fn inject_answer(server: &TestServer, first_byte: u8) {
    server.backdoor.inject_rx(
        MOCK_CHANNEL_ID,
        &can_frame(ECU_RESPONSE_ID, &[first_byte, 0xF1, 0x90, 0x01]),
        j2534_0404::ISO15765,
    );
}

/// The terminal statuses of the primitives in `only`, in the order the stream
/// yields them, until `count` have arrived or `within_ms` have passed.
async fn terminals_of(
    events: &mut tonic::Streaming<EventNotification>,
    only: &[ComPrimitiveHandle],
    count: usize,
    within_ms: u64,
) -> Vec<(u32, PduComPrimitiveStatus)> {
    let mut seen = Vec::new();
    wait_for_event(events, within_ms, |item| {
        if let Some(event_item::Data::CopStatus(status)) = item.data
            && let Some(handle) = item.cop_handle.as_ref()
            && only.iter().any(|c| c.cop_handle == handle.cop_handle)
            && (status == PduComPrimitiveStatus::PduCopstFinished as i32
                || status == PduComPrimitiveStatus::PduCopstCancelled as i32)
        {
            seen.push((
                handle.cop_handle,
                PduComPrimitiveStatus::try_from(status).expect("a known status"),
            ));
        }
        seen.len() >= count
    })
    .await;
    seen
}

/// A send-receive queued ahead of the stop is sent, answered and finished
/// before the stop runs: it is not cancelled by the stop's start.
#[tokio::test]
#[serial]
async fn a_send_receive_queued_ahead_of_the_stop_finishes_before_the_stop() {
    let server = TestServer::start().await;
    let mut client = server.client().await;
    let (cll, mut events) = started_link(&server, &mut client).await;

    let read = start_read(&mut client, cll, 0, 1, 1).await;
    let stop = start_stop(&mut client, cll, false).await;
    wait_for_written_count(&server, MOCK_CHANNEL_ID, 1).await;
    inject_answer(&server, 0x62);

    let seen = terminals_of(&mut events, &[read, stop], 2, 3000).await;
    assert_eq!(
        seen,
        vec![
            (read.cop_handle, PduComPrimitiveStatus::PduCopstFinished),
            (stop.cop_handle, PduComPrimitiveStatus::PduCopstFinished),
        ],
        "the read must finish normally, then the stop"
    );
    assert_eq!(server.backdoor.written_count(MOCK_CHANNEL_ID), 1);

    drop(events);
    server.shutdown().await;
}

/// A send-receive started while the stop is executing is cancelled when the
/// stop completes, and never writes.
#[tokio::test]
#[serial]
async fn a_send_receive_started_after_the_stop_is_cancelled_when_it_completes() {
    let server = TestServer::start().await;
    let mut client = server.client().await;
    let (cll, mut events) = started_link(&server, &mut client).await;

    let stop = start_stop(&mut client, cll, true).await;
    wait_for_written_count(&server, MOCK_CHANNEL_ID, 1).await;
    let read = start_read(&mut client, cll, 0, 1, 1).await;
    inject_answer(&server, 0xC2);

    let seen = terminals_of(&mut events, &[read, stop], 2, 3000).await;
    assert_eq!(
        seen,
        vec![
            (stop.cop_handle, PduComPrimitiveStatus::PduCopstFinished),
            (read.cop_handle, PduComPrimitiveStatus::PduCopstCancelled),
        ],
        "the stop finishes, then the read queued behind it is cancelled"
    );
    let later = terminals_of(&mut events, &[read, stop], 1, 300).await;
    assert!(
        later.is_empty(),
        "each primitive must have one terminal status, then also got {later:?}"
    );
    assert_eq!(
        server.backdoor.written_count(MOCK_CHANNEL_ID),
        1,
        "only the stop's final request is written; the cancelled read never is"
    );

    drop(events);
    server.shutdown().await;
}

/// A cyclic send-receive that is already running when the stop is started is
/// not cancelled while the stop is still pending (here, waiting for its
/// answer); it ends cancelled only once the stop has finished, and writes
/// nothing more.
#[tokio::test]
#[serial]
async fn a_cyclic_send_receive_is_cancelled_when_the_stop_completes() {
    let server = TestServer::start().await;
    let mut client = server.client().await;
    let (cll, mut events) = started_link(&server, &mut client).await;

    let cyclic = start_read(&mut client, cll, 100, -1, 0).await;
    wait_for_written_count(&server, MOCK_CHANNEL_ID, 2).await;
    let stop = start_stop(&mut client, cll, true).await;

    let early = terminals_of(&mut events, &[cyclic, stop], 1, 400).await;
    assert!(
        early.is_empty(),
        "nothing may end while the stop waits for its answer, got {early:?}"
    );
    inject_answer(&server, 0xC2);

    let seen = terminals_of(&mut events, &[cyclic, stop], 2, 3000).await;
    assert_eq!(
        seen,
        vec![
            (stop.cop_handle, PduComPrimitiveStatus::PduCopstFinished),
            (cyclic.cop_handle, PduComPrimitiveStatus::PduCopstCancelled),
        ],
        "the stop finishes, then the cyclic send is cancelled"
    );

    let written_at_end = server.backdoor.written_count(MOCK_CHANNEL_ID);
    let later = terminals_of(&mut events, &[cyclic, stop], 1, 500).await;
    assert!(
        later.is_empty(),
        "each primitive must have one terminal status, then also got {later:?}"
    );
    assert_eq!(
        server.backdoor.written_count(MOCK_CHANNEL_ID),
        written_at_end,
        "the cancelled cyclic send must write nothing after it ended"
    );

    drop(events);
    server.shutdown().await;
}

/// A cyclic send-receive with no cycle time is put back in the queue after
/// each cycle, so it sits behind the stop; it ends cancelled when the stop has
/// completed, and writes nothing after that.
#[tokio::test]
#[serial]
async fn a_cyclic_send_receive_without_cycle_time_is_cancelled_behind_the_stop() {
    let server = TestServer::start().await;
    let mut client = server.client().await;
    let (cll, mut events) = started_link(&server, &mut client).await;

    let cyclic = start_read(&mut client, cll, 0, -1, 0).await;
    wait_for_written_count(&server, MOCK_CHANNEL_ID, 2).await;
    let stop = start_stop(&mut client, cll, false).await;

    let seen = terminals_of(&mut events, &[cyclic, stop], 2, 3000).await;
    assert_eq!(
        seen,
        vec![
            (stop.cop_handle, PduComPrimitiveStatus::PduCopstFinished),
            (cyclic.cop_handle, PduComPrimitiveStatus::PduCopstCancelled),
        ],
        "the stop finishes, then the re-queued cyclic send is cancelled"
    );
    let written_at_end = server.backdoor.written_count(MOCK_CHANNEL_ID);
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(
        server.backdoor.written_count(MOCK_CHANNEL_ID),
        written_at_end,
        "the cancelled cyclic send must write nothing after it ended"
    );

    drop(events);
    server.shutdown().await;
}

/// A detached receive-only IS-CYCLIC primitive delivers answers until the stop
/// completes, ends cancelled right after the stop's `Finished` (ISO
/// 22900-2:2022 Table 8 orders the cancellations after the stop), and delivers
/// no `ResultData` after it.
#[tokio::test]
#[serial]
async fn a_receive_only_cyclic_registrant_is_cancelled_when_the_stop_completes() {
    let server = TestServer::start().await;
    let mut client = server.client().await;
    let (cll, mut events) = started_link(&server, &mut client).await;

    let monitor = start_read(&mut client, cll, 0, 0, -1).await;
    // The poll task takes the primitive up and detaches it as a registrant.
    let mut executing = false;
    for _ in 0..200 {
        executing = client
            .get_status(vci_service_interface::GetStatusRequest {
                handle: Some(vci_service_interface::get_status_request::Handle::CopHandle(monitor)),
            })
            .await
            .expect("get_status should succeed")
            .into_inner()
            .status
            == Some(vci_service_interface::status_response::Status::CopStatus(
                PduComPrimitiveStatus::PduCopstExecuting as i32,
            ));
        if executing {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(executing, "the receive-only primitive should be executing");

    inject_answer(&server, 0x62);
    assert!(
        wait_for_event(&mut events, 2000, |item| matches!(
            item.data,
            Some(event_item::Data::ResultData(_))
        ))
        .await,
        "an answer before the stop is delivered"
    );

    let stop = start_stop(&mut client, cll, false).await;
    let seen = terminals_of(&mut events, &[monitor, stop], 2, 3000).await;
    assert_eq!(
        seen,
        vec![
            (stop.cop_handle, PduComPrimitiveStatus::PduCopstFinished),
            (monitor.cop_handle, PduComPrimitiveStatus::PduCopstCancelled),
        ],
        "the registrant is cancelled when the stop completes, after its Finished"
    );

    inject_answer(&server, 0x62);
    assert!(
        !wait_for_event(&mut events, 400, |item| matches!(
            item.data,
            Some(event_item::Data::ResultData(_))
        ))
        .await,
        "no ResultData may reach the cancelled registrant after the stop"
    );

    drop(events);
    server.shutdown().await;
}
