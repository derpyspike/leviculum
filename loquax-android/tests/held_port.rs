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
