//! A loopback port a test keeps for itself between two listeners (2055).
//!
//! A test that brings a peer up on a port, takes it down and brings it up
//! again on the same port used to bind `127.0.0.1:0`, read the number, drop
//! the listener and bind the number again later. Between the drop and the
//! second bind the port is free, and anything on the host may take it: a
//! parallel test's listener, or an outgoing connection's ephemeral port.
//! The workspace run at 26902649 lost `home_reach_a_late_entry_hears_the_
//! delivery_announce` that way, and the facade's restart cells before it
//! (2010), both with `AddrInUse` on the second bind.
//!
//! [`HeldPort`] keeps the number bound for the test's whole life on a socket
//! that never listens, so a dial in the meantime is refused exactly as on a
//! free port. [`HeldPort::listen`] brings a listener up beside it on the same
//! number, as often as the test brings its peer up.
//!
//! Both sockets carry `SO_REUSEPORT` and the hold does not carry
//! `SO_REUSEADDR`. On Linux two `SO_REUSEADDR` sockets may share a port as
//! long as neither listens, and std's `TcpListener::bind` sets
//! `SO_REUSEADDR`: a stranger's plain bind would get the held number while
//! the peer is down, and the peer's next `listen` would then fail. With
//! `SO_REUSEPORT` only on the hold, a socket without it is refused
//! (`loquax-android/tests/held_port.rs`, red with `SO_REUSEADDR` on the
//! hold). Port-0 binds and outgoing connections are kept off a bound number
//! by the kernel's bind table, as they are off any listener's: measured by
//! `port_zero_binds_never_get_a_held_number` and
//! `outgoing_connects_never_get_a_held_number` in the same test file.
//!
//! `SO_REUSEPORT` would also let a second listener come up beside one from
//! the peer's previous life that is still open, and the kernel would split
//! the dials between them. [`HeldPort::listen`] therefore dials the port
//! first and refuses to listen while anything there still accepts.

// Each including test binary uses a part of it.
#![allow(dead_code)]

use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream};
use std::time::{Duration, Instant};

use socket2::{Domain, Protocol, SockAddr, Socket, Type};

/// A loopback TCP port bound and kept, listening only through [`listen`].
///
/// [`listen`]: HeldPort::listen
pub struct HeldPort {
    _hold: Socket,
    addr: SocketAddr,
}

impl HeldPort {
    /// A port the kernel picks, held from this call on.
    pub fn new() -> Self {
        let hold = socket();
        hold.bind(&SockAddr::from(SocketAddr::V4(SocketAddrV4::new(
            Ipv4Addr::LOCALHOST,
            0,
        ))))
        .expect("bind the held port");
        let addr = hold
            .local_addr()
            .expect("the held port's address")
            .as_socket()
            .expect("an inet address");
        Self { _hold: hold, addr }
    }

    /// The given port, held from this call on, or `None` when it is taken.
    pub fn at(port: u16) -> Option<Self> {
        let hold = socket();
        let addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port));
        hold.bind(&SockAddr::from(addr)).ok()?;
        Some(Self { _hold: hold, addr })
    }

    /// The held address, `127.0.0.1:<port>`.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// The held port's number.
    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    /// A listener on the held port. The hold stays, so when the listener is
    /// dropped the port is still this test's and dials are refused again.
    ///
    /// Panics with "the previous listener still listens" when a listener
    /// from the peer's previous life is still open on the port after
    /// [`PREVIOUS_LISTENER_GRACE`]: a node's accept task drops its listener
    /// asynchronously after the node stopped
    /// (`leviculum-std/src/interfaces/tcp.rs`, the `new_interface_tx.closed()`
    /// arm), so a short wait is the normal case, a long one a listener that
    /// outlived its node.
    ///
    /// The wait ends no later than [`PREVIOUS_LISTENER_GRACE`] plus one
    /// [`DIAL_TIMEOUT`]: the pause between two dials never runs past the
    /// grace period, so the last dial starts when it ends at the latest, and
    /// each dial gives up after [`DIAL_TIMEOUT`].
    pub fn listen(&self) -> TcpListener {
        self.wait_for_no_listener();
        let listener = socket();
        // The listener may share the port with connections in TIME_WAIT from
        // the previous listener's life.
        listener
            .set_reuse_address(true)
            .expect("SO_REUSEADDR on the listener");
        listener
            .bind(&SockAddr::from(self.addr))
            .expect("bind beside the hold");
        listener.listen(128).expect("listen on the held port");
        listener.into()
    }

    /// Wait until a dial to the held port is refused, or panic.
    ///
    /// A live listener answers a dial in one of these ways, and each counts
    /// as "the previous listener still listens": it accepts, or, once its
    /// accept queue is full and the kernel drops the SYN, the dial times out
    /// (`TimedOut`, `WouldBlock`), or the kernel resets it (`ConnectionReset`,
    /// `ConnectionAborted`). Any other error cannot come from a live listener
    /// (for instance `AddrNotAvailable` when the host ran out of ephemeral
    /// ports) and panics at once with the error, since a dial that fails that
    /// way says nothing about the port.
    fn wait_for_no_listener(&self) {
        let started = Instant::now();
        let deadline = started + PREVIOUS_LISTENER_GRACE;
        loop {
            let last = match TcpStream::connect_timeout(&self.addr, DIAL_TIMEOUT) {
                Err(e) if e.kind() == ErrorKind::ConnectionRefused => return,
                Ok(_) => "accepted".to_string(),
                Err(e) if from_a_live_listener(e.kind()) => e.to_string(),
                Err(e) => panic!(
                    "held port {}: a dial before listening failed with {e}, which says \
                     nothing about a listener",
                    self.addr.port()
                ),
            };
            let now = Instant::now();
            if now >= deadline {
                panic!(
                    "held port {}: the previous listener still listens after {:?} \
                     (last dial: {last})",
                    self.addr.port(),
                    now - started
                );
            }
            // Never pause past the deadline: the last dial starts by then.
            std::thread::sleep(DIAL_PAUSE.min(deadline - now));
        }
    }
}

/// Whether a dial error is one a live listener on the port can cause: a full
/// accept queue drops the SYN, so the dial times out, or resets it when the
/// host aborts on overflow.
fn from_a_live_listener(kind: ErrorKind) -> bool {
    matches!(
        kind,
        ErrorKind::TimedOut
            | ErrorKind::WouldBlock
            | ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
    )
}

/// How long one dial of [`HeldPort::listen`]'s wait may take.
pub const DIAL_TIMEOUT: Duration = Duration::from_secs(1);

/// The pause between two dials of [`HeldPort::listen`]'s wait.
const DIAL_PAUSE: Duration = Duration::from_millis(20);

/// How long [`HeldPort::listen`] waits for a previous listener to close.
pub const PREVIOUS_LISTENER_GRACE: Duration = Duration::from_secs(5);

fn socket() -> Socket {
    let socket =
        Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP)).expect("a TCP socket");
    socket
        .set_reuse_port(true)
        .expect("SO_REUSEPORT on the held port");
    socket
}
