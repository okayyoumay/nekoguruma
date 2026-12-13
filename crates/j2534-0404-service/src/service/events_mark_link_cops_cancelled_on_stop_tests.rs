use super::drain_cancelled_cop_if_finalized_tests::{cop_entry, minimal_link};
use super::*;

const LINK: u32 = 1;
const SIBLING_LINK: u32 = 2;
const STOP: u32 = 100;

/// The mark covers queued and dispatched primitives of the link alike and
/// nothing else: not the stop, not the TP2.0 broadcast periodic, not another
/// link's primitives.
#[test]
fn marks_the_links_queued_and_dispatched_primitives_only() {
    let mut link = minimal_link();
    link.tp20_broadcast_periodic = Some(Tp20BroadcastPeriodic {
        cop_handle: 103,
        message_id: Some(j2534_0404::PeriodicMessageId(9)),
        started_epoch: 1,
        pending_clear_generation: 0,
    });
    let mut queued = cop_entry(LINK);
    queued.dispatched = false;
    let prims = HashMap::from([
        (STOP, cop_entry(LINK)),
        (101, queued),
        (102, cop_entry(LINK)),
        (103, cop_entry(LINK)),
        (200, cop_entry(SIBLING_LINK)),
    ]);

    mark_link_cops_cancelled_on_stop(&mut link, &prims, LINK, STOP);

    assert_eq!(link.cancelled_cops, HashSet::from([101, 102]));
}

/// A link whose only primitive is the stop gets no mark at all.
#[test]
fn marks_nothing_when_the_stop_is_the_only_primitive() {
    let mut link = minimal_link();
    let prims = HashMap::from([(STOP, cop_entry(LINK))]);

    mark_link_cops_cancelled_on_stop(&mut link, &prims, LINK, STOP);

    assert!(link.cancelled_cops.is_empty());
}

/// Marks already present (a client's earlier cancel) are kept.
#[test]
fn keeps_marks_that_were_already_set() {
    let mut link = minimal_link();
    link.cancelled_cops.insert(300);
    let prims = HashMap::from([(STOP, cop_entry(LINK)), (101, cop_entry(LINK))]);

    mark_link_cops_cancelled_on_stop(&mut link, &prims, LINK, STOP);

    assert_eq!(link.cancelled_cops, HashSet::from([300, 101]));
}

fn held_delay(cop_handle: u32) -> TxItem {
    TxItem::Delay {
        cop_handle,
        cll_handle: LINK,
        delay_ms: 10,
        connect_generation: 7,
    }
}

/// Swept items parked in `tx_held` are taken out and returned in order; a held
/// item that is not in the swept set (not in `primitives`) stays held.
#[test]
fn takes_the_swept_held_items_out_of_the_held_queue() {
    let mut link = minimal_link();
    link.tx_held = VecDeque::from([held_delay(101), held_delay(150), held_delay(102)]);
    let prims = HashMap::from([
        (STOP, cop_entry(LINK)),
        (101, cop_entry(LINK)),
        (102, cop_entry(LINK)),
    ]);

    let held = mark_link_cops_cancelled_on_stop(&mut link, &prims, LINK, STOP);

    assert_eq!(held, vec![101, 102]);
    assert_eq!(
        link.tx_held
            .iter()
            .map(|i| i.handles().0)
            .collect::<Vec<_>>(),
        vec![150]
    );
}
