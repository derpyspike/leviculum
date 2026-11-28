//! The contract of `HeldPort` (2055, `loquax/tests/support/held_port.rs`):
//! a stranger cannot take the number while the test's peer is down, a dial
//! meanwhile is refused as on a free port, and the peer comes up on it as
//! often as the test asks.

use std::io::ErrorKind;
use std::net::{TcpListener, TcpStream};

#[path = "../../loquax/tests/support/held_port.rs"]
mod held_port;

use held_port::HeldPort;

/// The window the order closes: the port is free between the peer's two
/// lives in the old shape, and a stranger's plain bind takes it. Held, the
/// stranger is refused before the first life, between two lives and after.
#[test]
fn a_stranger_cannot_take_a_held_port() {
    let held = HeldPort::new();
    let refused = |when: &str| {
        let stranger = TcpListener::bind(held.addr());
        assert_eq!(
            stranger.as_ref().map(|_| ()).map_err(|e| e.kind()),
            Err(ErrorKind::AddrInUse),
            "a stranger bound the held port {when}"
        );
    };
    refused("before the peer came up");
    let peer = held.listen();
    refused("while the peer listened");
    drop(peer);
    refused("between the peer's two lives");
    let again = held.listen();
    drop(again);
    refused("after the second life");
}

/// While the peer is down a dial finds nobody, as on a port nobody holds:
/// the hold does not listen.
#[test]
fn a_dial_to_a_held_port_without_a_peer_is_refused() {
    let held = HeldPort::new();
    let dial = TcpStream::connect(held.addr());
    assert_eq!(
        dial.map(|_| ()).map_err(|e| e.kind()),
        Err(ErrorKind::ConnectionRefused),
        "a dial before the peer came up"
    );
    let peer = held.listen();
    drop(peer);
    let dial = TcpStream::connect(held.addr());
    assert_eq!(
        dial.map(|_| ()).map_err(|e| e.kind()),
        Err(ErrorKind::ConnectionRefused),
        "a dial after the peer went down"
    );
}

/// The peer comes up on the held port twice, and each life accepts. The
/// first life closes an accepted connection from its own side, so its
/// TIME_WAIT is on the port when the second life binds.
#[test]
fn the_peer_comes_up_on_a_held_port_twice() {
    let held = HeldPort::new();
    for life in ["first", "second"] {
        let peer = held.listen();
        assert_eq!(peer.local_addr().expect("addr"), held.addr(), "{life}");
        let _dial = TcpStream::connect(held.addr()).expect(life);
        let (accepted, _) = peer.accept().expect(life);
        drop(accepted);
        drop(peer);
    }
}

/// A peer whose previous listener is still open must not get a second
/// listener on the held port beside it: with `SO_REUSEPORT` the kernel
/// would split the dials between the dying socket and the new one, and a
/// stop that returns before its listener closes would hide as a timing
/// flake (audit of 2055, finding 1).
#[test]
fn a_second_listener_while_the_first_lives_is_refused() {
    let held = HeldPort::new();
    let first = held.listen();
    let second = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| held.listen()));
    let payload = match second {
        Ok(_) => {
            panic!("a second listener came up on the held port while the first still listened")
        }
        Err(payload) => payload,
    };
    let message = panic_message(payload.as_ref());
    assert!(
        message.contains("still listens"),
        "the panic names another cause: {message}"
    );
    drop(first);
}

/// A panic payload's text: `panic!` with arguments carries a `String`, a
/// literal `panic!` a `&str`.
fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
        .unwrap_or_default()
}

/// The panic for a previous listener that still lives must say so ("still
/// listens"), not a dial error, even when that listener never accepts and its
/// accept queue fills during the grace period, so that later dials time out
/// instead of being accepted (audit of 2061, its requested test).
#[test]
fn a_live_previous_listener_is_named_as_still_listening() {
    let held = HeldPort::new();
    let first = held.listen();
    let second = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| held.listen()));
    let payload = match second {
        Ok(_) => panic!("a second listener came up beside the first"),
        Err(payload) => payload,
    };
    let message = panic_message(payload.as_ref());
    assert!(
        message.contains("still listens"),
        "the panic names another cause: {message}"
    );
    drop(first);
}

/// The twin: once the first listener is dropped, the next `listen` comes up
/// at once and accepts.
#[test]
fn a_listener_right_after_the_first_is_dropped_comes_up() {
    let held = HeldPort::new();
    let first = held.listen();
    drop(first);
    let second = held.listen();
    let _dial = TcpStream::connect(held.addr()).expect("a dial to the second listener");
    second.accept().expect("the second listener accepts");
}

/// The module doc's claim, measured for port-0 binds: with 64 ports held,
/// 10 000 binds to `127.0.0.1:0` never get a held number. Unprotected the
/// draws hit one by chance (about 64 / 28 000 per draw on Linux's default
/// range; with the holds dropped and their numbers kept, this test is red
/// within the first hundred draws).
#[test]
fn port_zero_binds_never_get_a_held_number() {
    use std::collections::HashSet;
    let held: Vec<HeldPort> = (0..64).map(|_| HeldPort::new()).collect();
    let numbers: HashSet<u16> = held.iter().map(HeldPort::port).collect();
    for draw in 0..10_000 {
        let bound = TcpListener::bind("127.0.0.1:0").expect("a port-0 bind");
        let port = bound.local_addr().expect("addr").port();
        assert!(
            !numbers.contains(&port),
            "port-0 bind {draw} got the held port {port}"
        );
    }
}

/// The same for outgoing connects. Linux gives `bind(0)` odd numbers and
/// `connect` even ones, so ports held by [`HeldPort::new`] are never in a
/// connect's way whatever the kernel does; this test holds the 512 even
/// numbers right ahead of where the connects to one target are going, by
/// [`HeldPort::at`], and makes 1 000 of them. With the holds dropped and
/// their numbers kept, this test is red. It also asserts that some connect
/// passed over a held number on its way from the previous one: on a kernel
/// that picked ports elsewhere the holds were never in the way and the test
/// would prove nothing.
///
/// The held numbers wrap at the end of the ephemeral range as the connects
/// do, and the check does not ask for a landing inside the window: the only
/// even number a connect from the window's start could land on inside it is
/// the window's last one, and a stranger's bind there or a window past the
/// range's end turned this test red at cab93b38 with no held number taken.
#[test]
fn outgoing_connects_never_get_a_held_number() {
    connects_skip_the_holds(Setup::AsTheKernelPicks);
}

/// The window ahead of the connects runs past the end of the ephemeral
/// range: the kernel wraps the connects to its start, so the holds must
/// follow them there (red at cab93b38 three times in 25 runs, each with the
/// window's start within 1 026 of 60 999).
#[test]
fn outgoing_connects_never_get_a_held_number_at_the_range_end() {
    connects_skip_the_holds(Setup::AtTheRangeEnd);
}

/// A stranger holds the first number past the held window, the one even
/// number a connect from inside the window would otherwise land on: the
/// connects land further on, and they still passed over the holds.
#[test]
fn outgoing_connects_never_get_a_held_number_past_a_strangers_bind() {
    connects_skip_the_holds(Setup::StrangerPastTheWindow);
}

/// Where the held window starts, and what else holds a port.
#[derive(Clone, Copy, PartialEq)]
enum Setup {
    /// Where the kernel puts the first connect to a fresh target.
    AsTheKernelPicks,
    /// Within 256 numbers of the ephemeral range's end, reached by dialing
    /// the target until its connects get there.
    AtTheRangeEnd,
    /// As the kernel picks, with the number right past the window bound by
    /// someone else.
    StrangerPastTheWindow,
}

/// Linux's ephemeral range as `ip_local_port_range` gives it, both ends
/// inclusive.
fn ephemeral_range() -> (u16, u16) {
    let text = std::fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range")
        .expect("ip_local_port_range");
    let mut ends = text
        .split_whitespace()
        .map(|n| n.parse::<u16>().expect("a port"));
    let low = ends.next().expect("the low end");
    let high = ends.next().expect("the high end");
    (low, high)
}

/// One dial to `to`, accepted and closed; the dial's local port.
fn dial(target: &TcpListener, to: std::net::SocketAddr) -> u16 {
    let dial = TcpStream::connect(to).expect("a dial");
    let port = dial.local_addr().expect("addr").port();
    drop(target.accept().expect("accept"));
    drop(dial);
    port
}

fn connects_skip_the_holds(setup: Setup) {
    use std::collections::HashSet;
    let (low, high) = ephemeral_range();
    // The kernel scans `low..=high` rounded down to an even count of numbers
    // (`__inet_hash_connect`), and wraps there.
    let span = (u32::from(high) + 1 - u32::from(low)) & !1;
    let offset = |port: u16| (u32::from(port) + span - u32::from(low)) % span;
    let port_at =
        |offset: u32| u16::try_from(u32::from(low) + offset % span).expect("a port in the range");
    let target = TcpListener::bind("127.0.0.1:0").expect("a dial target");
    let to = target.local_addr().expect("addr");
    let mut start = dial(&target, to);
    if setup == Setup::AtTheRangeEnd {
        let mut dials = 0u32;
        while offset(start) < span - 256 {
            dials += 1;
            assert!(dials < 30_000, "the connects never reached the range end");
            start = dial(&target, to);
        }
    }
    let held: Vec<HeldPort> = (1..=512u32)
        .map(|step| port_at(offset(start) + 2 * step))
        .filter_map(HeldPort::at)
        .collect();
    assert!(held.len() >= 64, "only {} ports held", held.len());
    let _stranger = (setup == Setup::StrangerPastTheWindow)
        .then(|| HeldPort::at(port_at(offset(start) + 2 * 513)))
        .flatten();
    let numbers: HashSet<u16> = held.iter().map(HeldPort::port).collect();
    // A held number lies on the way from `from` to `to` when it comes after
    // `from` and before `to`, counting forward through the range's wrap.
    let passes_a_hold = |from: u16, to: u16| {
        let way = (offset(to) + span - offset(from)) % span;
        numbers.iter().any(|&n| {
            let at = (offset(n) + span - offset(from)) % span;
            at > 0 && at < way
        })
    };
    let mut previous = start;
    let mut passed = 0u32;
    for draw in 0..1_000 {
        let port = dial(&target, to);
        assert!(
            !numbers.contains(&port),
            "outgoing connect {draw} got the held port {port}"
        );
        if passes_a_hold(previous, port) {
            passed += 1;
        }
        previous = port;
    }
    assert!(
        passed > 0,
        "no outgoing connect passed over a held number (window from {start}, range \
         {low}..={high}): the holds were never in the way"
    );
}
