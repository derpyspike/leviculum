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
/// connect's way whatever the kernel does; this test holds the
/// [`HELD_IN_THE_WAY`] even numbers right ahead of where the connects to one
/// target are going, by [`HeldPort::at`], and makes [`DRAWS`] of them. With the
/// holds dropped and their numbers kept, this test is red
/// (`a_connect_onto_a_held_number_is_red`). It also asserts that the holds
/// were in the way (see [`connects_skip_the_holds`]): on a kernel that picked
/// ports elsewhere the test would prove nothing
/// (`holds_out_of_the_way_are_red`).
///
/// The held numbers wrap at the end of the ephemeral range as the connects
/// do. The gate's red at cab93b38 (window 53364..=54390, a connect landed
/// past the window with no held number taken) is not explained by any cell
/// here; see order 2163's report.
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

/// A foreign process that connects to one fixed address while a cell runs
/// moves the cursor the first target's connects scan from (LV-1151: the land
/// gate on 6df02d61 was red with "outgoing connect 0 landed 19790 past the
/// one before"). Here the stranger connects [`FOREIGN_CONNECTS`] times to the
/// first target right before draw 0 of every attempt: the first attempt is
/// spoiled with exactly the gate's message, a later one, on a fresh target,
/// is not, and the cell is green. Three runs per setup, nine in a row.
/// Later attempts may be spoiled too, by jumps this test does not make (see
/// [`ATTEMPTS`]); the stranger never reaches their targets.
#[test]
fn a_foreign_flow_beside_the_first_target_does_not_decide_the_cell() {
    for setup in [
        Setup::AsTheKernelPicks,
        Setup::AtTheRangeEnd,
        Setup::StrangerPastTheWindow,
    ] {
        for run in 0..3 {
            let first = TcpListener::bind("127.0.0.1:0").expect("the first target");
            let mut stranger = Stranger::at(&first);
            let spoiled = connects_skip_the_holds_with(
                setup,
                Some(first),
                &mut |_: &TcpListener| stranger.connect(FOREIGN_CONNECTS),
                Fault::None,
            );
            assert!(
                spoiled
                    .first()
                    .is_some_and(|first| first.starts_with("attempt 0: outgoing connect 0 landed")),
                "run {run}: the stranger did not spoil the first attempt: {spoiled:?}"
            );
            assert!(
                spoiled[0].contains("outgoing connect 0 landed")
                    && spoiled[0].contains("the kernel did not scan forward"),
                "run {run}: the first attempt was spoiled for another reason: {}",
                spoiled[0]
            );
        }
    }
}

/// The counter-test to the one above: a stranger that follows the cell to
/// every target it tries spoils every attempt, and the cell is red. A kernel
/// that does not scan forward from the last connect spoils every attempt the
/// same way, so the jump check can still fail a cell.
#[test]
fn a_cursor_moved_in_every_attempt_is_red() {
    let message = red_message(|| {
        connects_skip_the_holds_with(
            Setup::AsTheKernelPicks,
            None,
            &mut |target: &TcpListener| Stranger::at(target).connect(FOREIGN_CONNECTS),
            Fault::None,
        );
    });
    assert!(
        message.contains(&format!("all {ATTEMPTS} attempts"))
            && message.contains("the kernel did not scan forward"),
        "red for another reason: {message}"
    );
}

/// The defect the cells exist to catch: a connect that gets a held number.
/// The holds are dropped and their numbers kept, so the kernel hands the
/// next connect the first of them; the cell is red at once, without another
/// attempt.
#[test]
fn a_connect_onto_a_held_number_is_red() {
    let message = red_message(|| {
        connects_skip_the_holds_with(
            Setup::AsTheKernelPicks,
            None,
            &mut |_: &TcpListener| {},
            Fault::HoldsDroppedNumbersKept,
        );
    });
    assert!(
        message.contains("got the held port"),
        "red for another reason: {message}"
    );
}

/// The earlier proof that the holds were in the way still fails a cell: a
/// window held 2 048 numbers behind the connects, where [`DRAWS`] steps of at
/// most [`SLACK`] never reach, is
/// red, without another attempt.
#[test]
fn holds_out_of_the_way_are_red() {
    let message = red_message(|| {
        connects_skip_the_holds_with(
            Setup::AsTheKernelPicks,
            None,
            &mut |_: &TcpListener| {},
            Fault::WindowBehindTheConnects,
        );
    });
    assert!(
        message.contains("the holds were not in their way"),
        "red for another reason: {message}"
    );
}

/// The text a cell panicked with; panics itself if the cell was green.
fn red_message(cell: impl FnOnce()) -> String {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(cell)) {
        Ok(()) => panic!("the cell was green"),
        Err(payload) => panic_message(payload.as_ref()),
    }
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

/// A defect a counter-test puts into an attempt.
#[derive(Clone, Copy, PartialEq)]
enum Fault {
    /// The attempt as the cells run it.
    None,
    /// The held sockets are closed before the first draw and their numbers
    /// kept: the connects land on them.
    HoldsDroppedNumbersKept,
    /// The window is held 2 048 numbers behind the first connect, where the
    /// connects do not go.
    WindowBehindTheConnects,
}

/// How many even numbers ahead of the connects a cell holds.
const HELD_IN_THE_WAY: u32 = 256;

/// How far a connect may land past the one before it beyond the numbers it
/// had to skip. The kernel moves a target's next connect on by 2 to 16 when
/// nothing is in the way (`__inet_hash_connect`:
/// `max(i, get_random_u32_below(8) * step) + step`), and by 2 more for each
/// number bound in between: 64 leaves room for 24 strangers' binds in one
/// step besides the held numbers, which are counted exactly.
const SLACK: u32 = 64;

/// How many connects an attempt makes. The first one after the holds passes
/// the whole window, so the held numbers are all passed by draw 0 unless a
/// hold failed; the rest show that the connects keep scanning forward. A
/// random pick makes a short step in about 200, never 128 in a row.
const DRAWS: u32 = 128;

/// How many fresh targets a cell tries before a jump past [`SLACK`] fails
/// it; see [`connects_skip_the_holds`]. Besides the foreign connects the
/// cells are built to tolerate, this pass saw targets nobody else dialed
/// jump by 2 700 to 25 000 in the middle of an attempt, about once in 600
/// draws, while the host ran slowly (a 55 s run of this binary instead of
/// 6 s; cause not found, LV-1151). With [`DRAWS`] per attempt such a period
/// spoils about one attempt in five, and all eight in about one cell in
/// 600 000.
const ATTEMPTS: usize = 8;

/// How many times the stranger of the foreign-flow cells connects before
/// draw 0. Each connect moves the cursor by at least 2 after the first has
/// passed the window, so 64 put draw 0 at least 642 past the start, beyond
/// the 576 the check allows there.
const FOREIGN_CONNECTS: usize = 64;

/// One cell of `connects_skip_the_holds` runs at a time: each holds up to
/// [`HELD_IN_THE_WAY`] + 1 sockets, and the binary's descriptors must fit a
/// limit of 1024 with every test running in parallel (the harness's
/// `just complete` ran out at 10d738e9 with three cells of 513 each).
static ONE_CONNECT_CELL_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());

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

/// Someone outside a cell's own sequence who connects to one fixed address,
/// as another process on the host does. It keeps its own handle on the
/// listener there, so the address stays taken after the cell dropped its
/// own, and accepts what it dials.
struct Stranger {
    listener: TcpListener,
    to: std::net::SocketAddr,
}

impl Stranger {
    /// A stranger that connects to `target`'s address.
    fn at(target: &TcpListener) -> Self {
        Self {
            listener: target.try_clone().expect("the stranger's listener"),
            to: target.local_addr().expect("addr"),
        }
    }

    /// `n` connects, each accepted and closed.
    fn connect(&mut self, n: usize) {
        for _ in 0..n {
            dial(&self.listener, self.to);
        }
    }
}

/// Hold the even numbers ahead of a target's connects and dial it [`DRAWS`]
/// times: no connect gets a held number, and the holds were in the way.
///
/// "In the way" is checked so that a kernel picking connect ports at random
/// fails it. Each connect must land past the one before it (the connect
/// before the holds, for the first) by at most [`SLACK`] plus two for each
/// held number in between: the kernel scans forward from the last connect
/// and skips what is bound. And the connects together must pass over every
/// held number. A random pick makes one short step in about 200, never
/// [`DRAWS`] in a row. Something else on the host may already use a number in the
/// window (a connect or a TIME_WAIT from another process: the nightly's
/// Python daemons leave thousands), so the hold there fails and a connect
/// may land in that gap; the check does not mind where the connects land,
/// only how far they jump.
///
/// The cursor the kernel scans from is not the target's alone. It is one
/// entry of `table_perturb`, a table of 65 536 shared by every network
/// namespace and picked by a hash of the destination: every connect anyone
/// on the host makes to the same address, or to one of the other addresses
/// that hash to the same entry, moves it on by 2 to 16 (measured for LV-1151:
/// a flow found to share the entry, connected to 2 000 times before draw 0,
/// made every setup red with "landed 18 278 past"; 2 000 connects to unrelated
/// addresses moved it not at all). A cell cannot see those connects, so a
/// jump past the bound spoils only its attempt: the cell tries again on a
/// fresh target, whose entry a given foreign flow shares with a chance of
/// one in 65 536, and is red only when all [`ATTEMPTS`] are spoiled, as on a
/// kernel that does not scan forward. A held number taken, or a window the
/// connects never passed in short steps, fails the cell at once: nobody
/// else's connects can bring either about.
///
/// Descriptor budget: [`ONE_CONNECT_CELL_AT_A_TIME`] lets one cell hold
/// sockets at a time, at most [`HELD_IN_THE_WAY`] + 1 (the stranger) plus
/// the target and one dial, 259; `port_zero_binds_never_get_a_held_number`
/// holds 64 beside it and every other test of the binary one or two, so the
/// binary peaks near 330 sockets, well under a limit of 1024.
fn connects_skip_the_holds(setup: Setup) {
    connects_skip_the_holds_with(setup, None, &mut |_: &TcpListener| {}, Fault::None);
}

/// [`connects_skip_the_holds`] with what the tests of the check put in: the
/// first attempt's target (a fresh one when `None`), what happens beside the
/// cell right before draw 0 of each attempt, given that attempt's target, and
/// a fault. Returns the messages of the spoiled attempts of a green cell.
fn connects_skip_the_holds_with(
    setup: Setup,
    mut first: Option<TcpListener>,
    beside: &mut dyn FnMut(&TcpListener),
    fault: Fault,
) -> Vec<String> {
    let _one = ONE_CONNECT_CELL_AT_A_TIME
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut spoiled = Vec::new();
    for attempt in 0..ATTEMPTS {
        let target = match first.take() {
            Some(target) => target,
            None => TcpListener::bind("127.0.0.1:0").expect("a dial target"),
        };
        match connects_skip_the_holds_once(setup, &target, beside, fault) {
            Ok(()) => return spoiled,
            Err(jump) => spoiled.push(format!("attempt {attempt}: {jump}")),
        }
    }
    panic!(
        "all {ATTEMPTS} attempts, each on a fresh target, had a connect jump past the bound: \
         {spoiled:#?}"
    );
}

/// One attempt of [`connects_skip_the_holds`] on `target`: `Err` with the
/// message when a connect jumped further than the check allows, a panic when
/// a connect got a held number or the holds were not in the way.
fn connects_skip_the_holds_once(
    setup: Setup,
    target: &TcpListener,
    beside: &mut dyn FnMut(&TcpListener),
    fault: Fault,
) -> Result<(), String> {
    use std::collections::HashSet;
    let (low, high) = ephemeral_range();
    // The kernel scans `low..=high` rounded down to an even count of numbers
    // (`__inet_hash_connect`), and wraps there.
    let span = (u32::from(high) + 1 - u32::from(low)) & !1;
    let offset = |port: u16| (u32::from(port) + span - u32::from(low)) % span;
    let port_at =
        |offset: u32| u16::try_from(u32::from(low) + offset % span).expect("a port in the range");
    // How far `to` lies after `from`, counting forward through the wrap.
    let ahead = |from: u16, to: u16| (offset(to) + span - offset(from)) % span;
    let to = target.local_addr().expect("addr");
    let mut start = dial(target, to);
    if setup == Setup::AtTheRangeEnd {
        let mut dials = 0u32;
        while offset(start) < span - 256 {
            dials += 1;
            assert!(dials < 30_000, "the connects never reached the range end");
            start = dial(target, to);
        }
    }
    let window = match fault {
        Fault::WindowBehindTheConnects => offset(start) + span - 2_048,
        Fault::None | Fault::HoldsDroppedNumbersKept => offset(start),
    };
    let mut held: Vec<HeldPort> = (1..=HELD_IN_THE_WAY)
        .map(|step| port_at(window + 2 * step))
        .filter_map(HeldPort::at)
        .collect();
    assert!(held.len() >= 64, "only {} ports held", held.len());
    let _stranger = (setup == Setup::StrangerPastTheWindow)
        .then(|| HeldPort::at(port_at(window + 2 * (HELD_IN_THE_WAY + 1))))
        .flatten();
    let numbers: HashSet<u16> = held.iter().map(HeldPort::port).collect();
    if fault == Fault::HoldsDroppedNumbersKept {
        held.clear();
    }
    let mut passed: HashSet<u16> = HashSet::new();
    let mut previous = start;
    beside(target);
    for draw in 0..DRAWS {
        let port = dial(target, to);
        assert!(
            !numbers.contains(&port),
            "outgoing connect {draw} got the held port {port}"
        );
        let step = ahead(previous, port);
        let skipped: Vec<u16> = numbers
            .iter()
            .copied()
            .filter(|&n| ahead(previous, n) < step && n != previous)
            .collect();
        let allowed = SLACK + 2 * u32::try_from(skipped.len()).expect("a count");
        if step == 0 || step > allowed {
            return Err(format!(
                "outgoing connect {draw} landed {step} past the one before ({previous} to {port}, \
                 {} held numbers between, at most {allowed} allowed): the kernel did not scan \
                 forward from the last connect",
                skipped.len()
            ));
        }
        passed.extend(skipped);
        previous = port;
    }
    assert_eq!(
        passed.len(),
        numbers.len(),
        "the connects passed over {} of the {} held numbers (window from {start}, range \
         {low}..={high}): the holds were not in their way",
        passed.len(),
        numbers.len()
    );
    Ok(())
}
