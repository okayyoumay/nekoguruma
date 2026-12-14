//! ADR-538 Decision item 2: the TP2.0 broadcast periodic of a completed
//! `PDU_COPT_STOPCOMM` whose start is still in flight is taken only under the
//! channel's `api` fence, so the stop ends whatever that start commits.
//!
//! These drive `stop_broadcast_periodic_on_stop_comm` directly on hand-built
//! state, as `hard_error_broadcast_periodic_tests` drives its sweep: the mock
//! has no hook to hold a native `PassThruStartPeriodicMsg` open, so the
//! in-flight start is stood in for by this test holding the fence and
//! committing the id itself, as the start's own bracket does under it.

use std::os::raw::c_long;

use serial_test::serial;

use super::hard_error_broadcast_periodic_tests::{
    HEBP_CHANNEL_KEY, HEBP_COP_HANDLE, HEBP_TEST_CLL, clone_ctx,
    ctx_with_a_live_broadcast_periodic, ctx_with_an_in_flight_broadcast_periodic_reservation,
};
use super::*;

const COMMITTED_ID: j2534_0404::PeriodicMessageId = j2534_0404::PeriodicMessageId(777);

#[expect(
    unsafe_code,
    reason = "loads the mock library and looks up its `__mock_*` test-control symbol; libloading's `Library::new` and `get` are unsafe (ADR-502)"
)]
fn set_stop_periodic_message_error(code: Option<c_long>) {
    let lib_path = j2534_0404_mock::mock_library_path().expect("mock cdylib should be built");
    // SAFETY: the mock cdylib exports `__mock_set_stop_periodic_message_error` with the signature
    // the `Symbol` type below declares, and `lib` stays loaded until the block ends.
    unsafe {
        let lib = j2534_0404_sys::libloading::Library::new(&lib_path)
            .expect("mock library should be loadable");
        let f: j2534_0404_sys::libloading::Symbol<unsafe extern "system" fn(c_long) -> c_long> =
            lib.get(b"__mock_set_stop_periodic_message_error\0")
                .expect("__mock_set_stop_periodic_message_error should be exported");
        f(code.unwrap_or(0));
    }
}

async fn stop(ctx: &ChannelPollCtx) -> Option<bool> {
    let mut chans = ctx.service.shared_channels.lock().await;
    stop_broadcast_periodic_on_stop_comm(
        HEBP_TEST_CLL,
        StopCommBroadcastPeriodic::InFlight(HEBP_COP_HANDLE),
        &mut chans,
        ctx,
    )
    .await
}

async fn reservation(ctx: &ChannelPollCtx) -> Option<Tp20BroadcastPeriodic> {
    ctx.logical_links.lock().await[&HEBP_TEST_CLL].tp20_broadcast_periodic
}

async fn leaked(ctx: &ChannelPollCtx) -> Vec<(j2534_0404::PeriodicMessageId, u64)> {
    ctx.service.shared_channels.lock().await[&HEBP_CHANNEL_KEY]
        .leaked_periodic_message_ids
        .clone()
}

/// While the start holds the fence, the stop leaves its reservation alone;
/// once the start has committed its id under the fence, the stop takes the
/// committed entry and stops it.
#[tokio::test]
#[serial(tp20_stop_periodic_call_counter)]
async fn a_stop_takes_an_in_flight_reservation_only_under_the_fence() {
    let ctx = ctx_with_an_in_flight_broadcast_periodic_reservation().await;
    let api = ctx.api.lock().await;
    let spawned_ctx = clone_ctx(&ctx);
    let stopping = tokio::spawn(async move { stop(&spawned_ctx).await });
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        reservation(&ctx).await.map(|p| p.message_id),
        Some(None),
        "the stop must not take the sentinel while the start holds the fence"
    );
    {
        let mut links = ctx.logical_links.lock().await;
        let periodic = links
            .get_mut(&HEBP_TEST_CLL)
            .and_then(|link| link.tp20_broadcast_periodic.as_mut())
            .expect("the sentinel is still on the link");
        periodic.message_id = Some(COMMITTED_ID);
    }
    drop(api);

    assert_eq!(
        stopping.await.expect("the stop task should not panic"),
        Some(false),
        "the stop owns the committed entry and the mock stops it"
    );
    assert_eq!(
        reservation(&ctx).await,
        None,
        "the committed entry is taken"
    );
    assert!(
        leaked(&ctx).await.is_empty(),
        "a stopped id is not leak-tracked"
    );
}

/// The stop of an id the in-flight start committed fails: the id is
/// leak-tracked on the physical channel and the failure is reported.
#[tokio::test]
#[serial(tp20_stop_periodic_call_counter)]
async fn a_failed_stop_of_an_id_an_in_flight_start_committed_is_leak_tracked() {
    let ctx = ctx_with_an_in_flight_broadcast_periodic_reservation().await;
    {
        let mut links = ctx.logical_links.lock().await;
        let periodic = links
            .get_mut(&HEBP_TEST_CLL)
            .and_then(|link| link.tp20_broadcast_periodic.as_mut())
            .expect("the sentinel is on the link");
        periodic.message_id = Some(COMMITTED_ID);
    }
    set_stop_periodic_message_error(Some(c_long::from(j2534_0404::ERR_FAILED.cast_signed())));
    let failed = stop(&ctx).await;
    set_stop_periodic_message_error(None);

    assert_eq!(failed, Some(true), "the failed native stop is reported");
    assert_eq!(reservation(&ctx).await, None, "the entry is taken");
    assert_eq!(leaked(&ctx).await, vec![(COMMITTED_ID, 0)]);
}

/// A reservation another terminator took first is left to it to end, and the
/// primitive is marked so that terminator does not restore it after a failed
/// native stop of its own; a primitive already ended is not marked.
#[tokio::test]
#[serial(tp20_stop_periodic_call_counter)]
async fn a_reservation_another_terminator_took_is_left_to_it_with_the_primitive_marked() {
    let ctx = ctx_with_an_in_flight_broadcast_periodic_reservation().await;
    ctx.logical_links
        .lock()
        .await
        .get_mut(&HEBP_TEST_CLL)
        .expect("the link exists")
        .tp20_broadcast_periodic = None;

    assert_eq!(
        stop(&ctx).await,
        None,
        "the terminator that took the reservation owns ending the primitive"
    );
    assert!(
        ctx.logical_links.lock().await[&HEBP_TEST_CLL]
            .cancelled_cops
            .contains(&HEBP_COP_HANDLE),
        "a live primitive whose reservation is gone is marked"
    );

    ctx.logical_links
        .lock()
        .await
        .get_mut(&HEBP_TEST_CLL)
        .expect("the link exists")
        .cancelled_cops
        .clear();
    ctx.primitives.lock().await.remove(&HEBP_COP_HANDLE);
    assert_eq!(stop(&ctx).await, None);
    assert!(
        !ctx.logical_links.lock().await[&HEBP_TEST_CLL]
            .cancelled_cops
            .contains(&HEBP_COP_HANDLE),
        "an ended primitive is not marked"
    );
}

/// A broadcast-periodic start the stop marked before its reservation hands its
/// end to the stop while the stop is still running (the reservation's
/// `CancelledByTheStop`); the stop ends it after its own `PduCopstFinished`,
/// as it ends the periodic it took.
#[tokio::test]
#[serial(tp20_stop_periodic_call_counter)]
async fn a_start_handed_to_the_stop_ends_after_the_stops_finished() {
    const STOP_COP: u32 = 900;
    const START_COP: u32 = 901;
    let ctx = ctx_with_a_live_broadcast_periodic().await;
    {
        let mut prims = ctx.primitives.lock().await;
        for cop in [STOP_COP, START_COP] {
            prims.insert(
                cop,
                CopEntry {
                    cll_handle: HEBP_TEST_CLL,
                    dispatched: cop == STOP_COP,
                    transmits: true,
                    is_send_recv: false,
                    start_comm: false,
                    cop_tag: None,
                },
            );
        }
    }
    let connect_generation = ctx.logical_links.lock().await[&HEBP_TEST_CLL].connect_generation;

    // Held, the fence parks the stop at its native periodic stop, after the
    // critical section that marks the start and before its end events.
    let api = ctx.api.lock().await;
    let spawned_ctx = clone_ctx(&ctx);
    let stopping = tokio::spawn(async move {
        handle_stop_comm(
            STOP_COP,
            HEBP_TEST_CLL,
            j2534_0404::CAN,
            None,
            connect_generation,
            &spawned_ctx,
        )
        .await;
    });
    let mut marked = false;
    for _ in 0..64 {
        tokio::task::yield_now().await;
        let links = ctx.logical_links.lock().await;
        let link = &links[&HEBP_TEST_CLL];
        if link.stop_comm_deferred_cancels.is_some() {
            assert!(
                link.cancelled_cops.contains(&START_COP),
                "the stop's sweep marks the unreserved start"
            );
            marked = true;
            break;
        }
    }
    assert!(marked, "the stop should reach its critical section");
    // What the start's reservation does when it finds itself marked.
    ctx.logical_links
        .lock()
        .await
        .get_mut(&HEBP_TEST_CLL)
        .and_then(|link| link.stop_comm_deferred_cancels.as_mut())
        .expect("the stop is still ending")
        .push(START_COP);
    drop(api);
    stopping.await.expect("the stop should not panic");

    let link_queue = {
        let links = ctx.logical_links.lock().await;
        Arc::clone(&links[&HEBP_TEST_CLL].rx_buf)
    };
    let statuses: Vec<(u32, PduComPrimitiveStatus)> = link_queue
        .lock()
        .await
        .items
        .iter()
        .filter_map(|item| match item {
            CllQueueItem::Status(TrackedStatus {
                event:
                    StatusEvent::Cop {
                        cop_handle, status, ..
                    },
                ..
            }) => Some((*cop_handle, *status)),
            _ => None,
        })
        .collect();
    let position = |cop, status| {
        statuses
            .iter()
            .position(|&entry| entry == (cop, status))
            .unwrap_or_else(|| panic!("no {status:?} for COP {cop} in {statuses:?}"))
    };
    let finished = position(STOP_COP, PduComPrimitiveStatus::PduCopstFinished);
    assert!(position(START_COP, PduComPrimitiveStatus::PduCopstCancelled) > finished);
    assert!(position(HEBP_COP_HANDLE, PduComPrimitiveStatus::PduCopstCancelled) > finished);
    assert_eq!(
        ctx.logical_links.lock().await[&HEBP_TEST_CLL].stop_comm_deferred_cancels,
        None,
        "the stop clears the list once it has ended what it held"
    );
}
