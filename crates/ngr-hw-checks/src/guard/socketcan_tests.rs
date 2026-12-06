use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use super::*;
use crate::profile::parse;

/// A T0 loopback of a SocketCAN end (endpoint 0) and a VCI end, both with `protocol`; `first`
/// and `second` are appended to each end's link.
fn profile_with(protocol: &str, first: &str, second: &str) -> Profile {
    parse(&format!(
        r#"
class = "T0"

[[endpoint]]
socketcan = "can0"
[endpoint.link]
protocol = "{protocol}"
baud_rate = 500000
pins = [6, 14]
request_id = 0x123
response_id = 0x124
{first}

[[endpoint]]
[endpoint.vci]
api = "j2534-0404"
library = "Vendor VCI"
module = "VCI-1"
label = "bench"
pname = "Vendor VCI 1"
firmware_version = "1.2.3"
library_version = "4.5"
[endpoint.link]
protocol = "{protocol}"
baud_rate = 500000
pins = [6, 14]
request_id = 0x124
response_id = 0x123
{second}
"#
    ))
    .unwrap()
}

fn profile() -> Profile {
    profile_with(
        "CAN",
        "id_bits = 11\naddressing = \"normal\"",
        "id_bits = 11\naddressing = \"normal\"",
    )
}

/// A bus that records what is sent and serves what a test queues.
#[derive(Clone, Default)]
struct FakeBus {
    sent: Arc<Mutex<Vec<CanFrame>>>,
    inbound: Arc<Mutex<VecDeque<CanFrame>>>,
    /// Frames served without end, as a busy bus does.
    busy: bool,
}

impl CanBus for FakeBus {
    fn send(&mut self, frame: &CanFrame) -> std::io::Result<()> {
        self.sent.lock().unwrap().push(frame.clone());
        Ok(())
    }

    fn recv(&mut self, _: Duration) -> std::io::Result<Option<CanFrame>> {
        if self.busy {
            return Ok(Some(CanFrame {
                id: 0x555,
                extended: false,
                data: vec![1],
            }));
        }
        Ok(self.inbound.lock().unwrap().pop_front())
    }
}

fn end(profile: &Profile, bus: &FakeBus) -> GuardedSocketCan {
    GuardedSocketCan::with_bus(profile, 0, Box::new(bus.clone())).unwrap()
}

#[test]
fn the_end_sends_only_its_own_single_frames() {
    let bus = FakeBus::default();
    let mut can = end(&profile(), &bus);
    assert_eq!(can.interface(), "can0");
    can.send(&[0xA0, 0xA1]).unwrap();
    assert_eq!(
        *bus.sent.lock().unwrap(),
        [CanFrame {
            id: 0x123,
            extended: false,
            data: vec![0xA0, 0xA1],
        }]
    );
    assert_eq!(
        can.frame(&[0xA0, 0xA1]).unwrap(),
        [0x00, 0x00, 0x01, 0x23, 0xA0, 0xA1]
    );
    // No empty frame, and no payload longer than a single frame takes.
    for payload in [&[][..], &[0u8; 8][..]] {
        assert!(
            matches!(can.send(payload), Err(SocketCanError::Refused(_))),
            "{payload:?}"
        );
    }
    can.send(&[0; 7]).unwrap();
    assert_eq!(bus.sent.lock().unwrap().len(), 2);
}

/// A 29-bit raw CAN end: the frame's identifier is a 29-bit one, and a received frame must be
/// one too.
#[test]
fn a_29_bit_end_sends_and_receives_29_bit_frames() {
    let bus = FakeBus::default();
    let profile = profile_with(
        "CAN",
        "id_bits = 29\naddressing = \"normal\"",
        "id_bits = 29\naddressing = \"normal\"",
    );
    let mut can = end(&profile, &bus);
    assert_eq!(can.frame(&[0xA0]).unwrap(), [0, 0, 0x01, 0x23, 0xA0]);
    can.send(&[0xA0]).unwrap();
    assert_eq!(
        *bus.sent.lock().unwrap(),
        [CanFrame {
            id: 0x123,
            extended: true,
            data: vec![0xA0],
        }]
    );
    let expected = [0, 0, 0x01, 0x24, 0xB0];
    let frame = |extended| CanFrame {
        id: 0x124,
        extended,
        data: vec![0xB0],
    };
    // An 11-bit frame with the same identifier and data is another frame.
    bus.inbound.lock().unwrap().push_back(frame(false));
    assert!(matches!(
        can.receive(&expected, Duration::from_millis(10)),
        Err(SocketCanError::NoFrame)
    ));
    bus.inbound.lock().unwrap().push_back(frame(true));
    can.receive(&expected, Duration::from_secs(1)).unwrap();
}

/// An ISO 15765 end is refused: the VCI's channel frames each payload with the transport's
/// protocol control byte, which the SocketCAN end does not build.
#[test]
fn an_iso_15765_socketcan_end_is_refused() {
    let profile = profile_with(
        "ISO15765",
        "id_bits = 11\naddressing = \"normal\"",
        "id_bits = 11\naddressing = \"normal\"",
    );
    let refused = GuardedSocketCan::with_bus(&profile, 0, Box::new(FakeBus::default()));
    assert!(
        matches!(&refused, Err(SocketCanError::Refused(why)) if why.contains("raw CAN frames only")),
        "{refused:?}"
    );
    assert!(matches!(
        GuardedSocketCan::open(&profile, 0),
        Err(SocketCanError::Refused(_))
    ));
}

#[test]
fn the_end_receives_the_other_end_s_frame_exactly() {
    let bus = FakeBus::default();
    let mut can = end(&profile(), &bus);
    let expected = [0x00, 0x00, 0x01, 0x24, 0xB0, 0xB1];
    {
        let mut inbound = bus.inbound.lock().unwrap();
        // Unrelated traffic first, then a near miss, then the frame.
        inbound.push_back(CanFrame {
            id: 0x555,
            extended: false,
            data: vec![0xB0, 0xB1],
        });
        inbound.push_back(CanFrame {
            id: 0x124,
            extended: false,
            data: vec![0xB0],
        });
        inbound.push_back(CanFrame {
            id: 0x124,
            extended: false,
            data: vec![0xB0, 0xB1],
        });
    }
    can.receive(&expected, Duration::from_secs(1)).unwrap();
    assert!(matches!(
        can.receive(&expected, Duration::from_millis(10)),
        Err(SocketCanError::NoFrame)
    ));
}

#[test]
fn a_drain_empties_a_quiet_bus_and_gives_up_on_a_busy_one() {
    let bus = FakeBus::default();
    bus.inbound.lock().unwrap().push_back(CanFrame {
        id: 0x124,
        extended: false,
        data: vec![1],
    });
    let mut can = end(&profile(), &bus);
    can.drain().unwrap();
    assert!(bus.inbound.lock().unwrap().is_empty());
    // A burst well past what one quiet window would allow, then quiet: the bus went quiet in
    // time, so the drain succeeds.
    for at in 0..200u32 {
        bus.inbound.lock().unwrap().push_back(CanFrame {
            id: at,
            extended: false,
            data: vec![1],
        });
    }
    can.drain().unwrap();
    assert!(bus.inbound.lock().unwrap().is_empty());
    let busy = FakeBus {
        busy: true,
        ..FakeBus::default()
    };
    let mut can = end(&profile(), &busy);
    assert!(matches!(can.drain(), Err(SocketCanError::NotQuiet)));
}

/// A clock on which this thread is held off the processor for longer than the quiet window
/// between any two readings of the time.
fn stalling_clock() -> impl FnMut() -> Instant {
    let mut at = Instant::now();
    move || {
        at += Duration::from_millis(60);
        at
    }
}

#[test]
fn a_drain_held_off_past_its_window_still_reads_before_it_calls_the_bus_quiet() {
    let busy = FakeBus {
        busy: true,
        ..FakeBus::default()
    };
    let mut can = end(&profile(), &busy);
    assert!(matches!(
        can.drain_by(stalling_clock()),
        Err(SocketCanError::NotQuiet)
    ));
    let bus = FakeBus::default();
    for at in 0..3u32 {
        bus.inbound.lock().unwrap().push_back(CanFrame {
            id: at,
            extended: false,
            data: vec![1],
        });
    }
    let mut can = end(&profile(), &bus);
    can.drain_by(stalling_clock()).unwrap();
    assert!(bus.inbound.lock().unwrap().is_empty());
}

/// A bus on a test clock: it answers from `script` first, then with a frame on every read while
/// the clock is before `frames_until`, then with nothing.
struct TimedBus {
    now: Arc<Mutex<Instant>>,
    script: Arc<Mutex<VecDeque<Option<CanFrame>>>>,
    frames_until: Option<Instant>,
}

impl CanBus for TimedBus {
    fn send(&mut self, _: &CanFrame) -> std::io::Result<()> {
        Ok(())
    }

    fn recv(&mut self, _: Duration) -> std::io::Result<Option<CanFrame>> {
        if let Some(answer) = self.script.lock().unwrap().pop_front() {
            return Ok(answer);
        }
        let now = *self.now.lock().unwrap();
        Ok(self
            .frames_until
            .filter(|until| now < *until)
            .map(|_| CanFrame {
                id: 0x555,
                extended: false,
                data: vec![1],
            }))
    }
}

/// A test clock that moves on by `step` at each reading, and the time it shows.
fn stepping_clock(step: Duration) -> (impl FnMut() -> Instant, Arc<Mutex<Instant>>) {
    let now = Arc::new(Mutex::new(Instant::now()));
    let clock = Arc::clone(&now);
    let read = move || {
        let mut at = clock.lock().unwrap();
        *at += step;
        *at
    };
    (read, now)
}

fn frame(id: u32) -> CanFrame {
    CanFrame {
        id,
        extended: false,
        data: vec![1],
    }
}

#[test]
fn an_empty_read_that_ends_before_the_window_does_not_make_the_bus_quiet() {
    let (clock, now) = stepping_clock(Duration::from_millis(10));
    let script = Arc::new(Mutex::new(VecDeque::from([None, Some(frame(0x124))])));
    let bus = TimedBus {
        now,
        script: Arc::clone(&script),
        frames_until: None,
    };
    let mut can = GuardedSocketCan::with_bus(&profile(), 0, Box::new(bus)).unwrap();
    can.drain_by(clock).unwrap();
    assert!(
        script.lock().unwrap().is_empty(),
        "the drain ended quiet before it read the frame that came inside the window"
    );
}

#[test]
fn a_quiet_window_that_would_end_after_the_limit_is_not_quiet() {
    let (clock, now) = stepping_clock(Duration::from_millis(10));
    let start = *now.lock().unwrap();
    let bus = TimedBus {
        now,
        script: Arc::default(),
        // The last frame comes 30 ms before the 2 s limit, so its window would end after it.
        frames_until: Some(start + Duration::from_millis(1970)),
    };
    let mut can = GuardedSocketCan::with_bus(&profile(), 0, Box::new(bus)).unwrap();
    assert!(matches!(can.drain_by(clock), Err(SocketCanError::NotQuiet)));
}

#[test]
fn a_drain_held_off_past_the_limit_after_its_window_ended_reads_once_and_ends_quiet() {
    let bus = FakeBus::default();
    let mut can = end(&profile(), &bus);
    let start = Instant::now();
    let mut readings = [start, start + Duration::from_millis(2010)].into_iter();
    let mut last = start;
    let clock = move || {
        last = readings.next().unwrap_or(last + Duration::from_millis(10));
        last
    };
    can.drain_by(clock).unwrap();
}

/// Only a T0 profile's SocketCAN endpoint gets a guard.
#[test]
fn only_a_t0_socketcan_endpoint_gets_a_guard() {
    let bus = FakeBus::default();
    let profile = profile();
    for endpoint in [1, 2] {
        assert!(
            matches!(
                GuardedSocketCan::with_bus(&profile, endpoint, Box::new(bus.clone())),
                Err(SocketCanError::Refused(_))
            ),
            "{endpoint}"
        );
    }
    let mut t1 = profile;
    t1.class = Class::T1;
    assert!(matches!(
        GuardedSocketCan::with_bus(&t1, 0, Box::new(bus)),
        Err(SocketCanError::Refused(_))
    ));
}

/// Opening fails on an interface that does not exist on Linux, and is refused everywhere else,
/// before anything is sent.
#[test]
fn an_unknown_interface_does_not_open() {
    let mut profile = profile();
    let Setup::Loopback(ends) = &mut profile.setup else {
        unreachable!()
    };
    ends[0].socketcan = Some("ngr-no-such-can".to_owned());
    let opened = GuardedSocketCan::open(&profile, 0);
    #[cfg(target_os = "linux")]
    assert!(
        matches!(opened, Err(SocketCanError::Io { .. })),
        "{opened:?}"
    );
    #[cfg(not(target_os = "linux"))]
    assert!(
        matches!(opened, Err(SocketCanError::Refused(_))),
        "{opened:?}"
    );
}
