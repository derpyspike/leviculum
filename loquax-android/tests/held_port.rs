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
/// connect's way whatever the kernel does; this test holds the even numbers
/// right ahead of where the connects to one target are going, by
/// [`HeldPort::at`], and makes 1 000 of them. With the holds dropped and
/// their numbers kept, this test is red. It also asserts that some connect
/// landed inside the held window (`start ..= start + 1026`): on a kernel
/// that picked ports elsewhere the holds were never in the way and the test
/// would prove nothing.
#[test]
fn outgoing_connects_never_get_a_held_number() {
    use std::collections::HashSet;
    let target = TcpListener::bind("127.0.0.1:0").expect("a dial target");
    let to = target.local_addr().expect("addr");
    let probe = TcpStream::connect(to).expect("a probe dial");
    let start = probe.local_addr().expect("addr").port();
    drop(target.accept().expect("accept the probe"));
    drop(probe);
    let held: Vec<HeldPort> = (1..=512u16)
        .filter_map(|step| start.checked_add(2 * step))
        .filter_map(HeldPort::at)
        .collect();
    assert!(held.len() >= 64, "only {} ports held", held.len());
    let numbers: HashSet<u16> = held.iter().map(HeldPort::port).collect();
    let window = u32::from(start)..=u32::from(start) + 1026;
    let mut in_window = 0u32;
    for draw in 0..1_000 {
        let dial = TcpStream::connect(to).expect("a dial");
        let port = dial.local_addr().expect("addr").port();
        assert!(
            !numbers.contains(&port),
            "outgoing connect {draw} got the held port {port}"
        );
        if window.contains(&u32::from(port)) {
            in_window += 1;
        }
        drop(target.accept().expect("accept"));
        drop(dial);
    }
    assert!(
        in_window > 0,
        "no outgoing connect landed in the held window {window:?}: the holds were never in the way"
    );
}
