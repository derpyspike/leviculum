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

/// The one jump a cell forgives: the kernel re-salts the hash behind the
/// connects' cursor at a [`resalt_epoch`] boundary, and here the first
/// attempt waits right before draw 0 until one has passed. That attempt is
/// set aside with the resalt as its reason, the next one is clean, and the
/// cell is green. One setup, the range end, whose attempt re-reads the epoch
/// on every dial towards its start: each crossing costs a wait of up to ten
/// seconds, and the other setups set aside through the same code.
#[test]
fn a_resalt_inside_an_attempt_is_forgiven() {
    let setup = Setup::AtTheRangeEnd;
    let mut waited = false;
    let set_aside = connects_skip_the_holds_with(
        &one_connect_cell(),
        setup,
        None,
        &mut |_: &TcpListener| {
            if !waited {
                waited = true;
                wait_for_a_resalt();
            }
        },
        Fault::None,
    );
    assert_eq!(
        set_aside.len(),
        1,
        "one attempt set aside, the one a resalt fell into: {set_aside:?}"
    );
    assert!(
        set_aside[0].starts_with("attempt 0: ") && set_aside[0].contains("resalt epoch"),
        "the attempt was set aside for another reason: {}",
        set_aside[0]
    );
}

/// A jump off a resalt boundary is red at once, whoever made it. Here a
/// stranger connects [`FOREIGN_CONNECTS`] times to the first target right
/// before draw 0 (the flow and the count of LV-1151's measurement, which made
/// every setup red with the land gate's message on 6df02d61): draw 0 lands
/// far past the one before, no resalt epoch boundary lies between the two,
/// and the cell is red in attempt 0 without trying another target. The run
/// starts at least [`CLEAR_OF_A_RESALT_SECS`] before the next boundary, so the
/// stranger's connects cannot meet one.
#[test]
fn a_jump_off_a_resalt_boundary_is_red() {
    for setup in [
        Setup::AsTheKernelPicks,
        Setup::AtTheRangeEnd,
        Setup::StrangerPastTheWindow,
    ] {
        let one = one_connect_cell();
        wait_until_clear_of_a_resalt();
        let began = std::time::Instant::now();
        let first = TcpListener::bind("127.0.0.1:0").expect("the first target");
        let mut stranger = Stranger::at(&first);
        let message = red_message(|| {
            connects_skip_the_holds_with(
                &one,
                setup,
                Some(first),
                &mut |_: &TcpListener| stranger.connect(FOREIGN_CONNECTS),
                Fault::None,
            );
        });
        eprintln!("{setup:?}: red after {:?}", began.elapsed());
        assert!(
            message.contains("attempt 0: outgoing connect 0 landed")
                && message.contains("not on a resalt boundary"),
            "{setup:?}: red for another reason: {message}"
        );
    }
}

/// A stranger that follows the cell to every target spoils the first
/// attempt that no resalt falls into, and the cell is red there: a kernel
/// that does not scan forward from the last connect looks the same, so the
/// jump check can still fail a cell however its attempts fall.
#[test]
fn a_cursor_moved_in_every_attempt_is_red() {
    let one = one_connect_cell();
    let message = red_message(|| {
        connects_skip_the_holds_with(
            &one,
            Setup::AsTheKernelPicks,
            None,
            &mut |target: &TcpListener| Stranger::at(target).connect(FOREIGN_CONNECTS),
            Fault::None,
        );
    });
    assert!(
        message.contains("not on a resalt boundary")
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
    let one = one_connect_cell();
    let message = red_message(|| {
        connects_skip_the_holds_with(
            &one,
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
/// most [`SLACK`] never reach, is red, without another attempt unless a
/// resalt fell into the attempt.
#[test]
fn holds_out_of_the_way_are_red() {
    let one = one_connect_cell();
    let message = red_message(|| {
        connects_skip_the_holds_with(
            &one,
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

/// A resalt that no jump shows still sets its attempt aside: the connects
/// after it scan from a start the holds were not put for. The epoch moves
/// by [`Fault::EpochMovedWithoutAJump`], since a real boundary shows no jump
/// too seldom to wait for; the cell starts clear of a real one.
#[test]
fn a_resalt_without_a_jump_sets_its_attempt_aside() {
    let one = one_connect_cell();
    wait_until_clear_of_a_resalt();
    let set_aside = connects_skip_the_holds_with(
        &one,
        Setup::AsTheKernelPicks,
        None,
        &mut |_: &TcpListener| {},
        Fault::EpochMovedWithoutAJump,
    );
    assert_eq!(
        set_aside.len(),
        1,
        "one attempt set aside, the one the epoch moved in: {set_aside:?}"
    );
    assert!(
        set_aside[0].starts_with("attempt 0: ")
            && set_aside[0].contains("without a jump past the bound"),
        "the attempt was set aside for another reason: {}",
        set_aside[0]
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
#[derive(Clone, Copy, Debug, PartialEq)]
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
    /// The first attempt reads the resalt epoch one higher from the middle
    /// of its draws on, as when a boundary falls between two connects and
    /// the kernel's new start lies, by chance, within the bound of the last
    /// connect: no jump shows it. The bound is [`SLACK`] in 28 232 numbers
    /// between two later draws, one re-salt in about 440, and 576 at draw 0,
    /// one in about 50.
    EpochMovedWithoutAJump,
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

/// How many attempts a cell makes before it is red because every one was
/// set aside. An attempt is set aside for one reason only, measured inside
/// it: a [`resalt_epoch`] boundary fell between its first connect and its
/// last. Any other jump, a held number taken, or holds never passed is red
/// at once.
///
/// Two attempts are enough, and a third would only hide a defect. The
/// boundaries are [`resalt_period_ticks`] (ten seconds) apart. An attempt set
/// aside saw boundary `k`; the next starts after `k`, so a boundary falls
/// into it only if it runs on to `k + 1`, ten seconds after a point inside
/// the attempt before it: the two together last ten seconds or more. One
/// green attempt here took 5.7 to 6.4 ms for the setups that start where the
/// kernel picks and 17.4 to 77.3 ms for the range end over six runs, and at
/// most 246.6 ms under a 25 % CPU quota over two (debug build on the coder
/// host, 2026-12-07, `--nocapture` prints each; figures cut to 0.1 ms, logs
/// `followup-2382/nocapture-*.log` in the order's keep directory), so both
/// attempts set aside means one attempt of five seconds or more, twenty
/// times the slowest of those, and that is worth a red.
const ATTEMPTS: usize = 2;

/// How many times a stranger connects before draw 0 in the cells that check
/// the jump check. LV-1151's measurement used 2 000 connects onto the target
/// flow; each moves the cursor by at least 2 after the first, so draw 0
/// lands at least 4 000 past the start, far beyond the 576 the check allows
/// there.
const FOREIGN_CONNECTS: usize = 2_000;

/// How far before the next resalt a cell that must see none starts: three
/// seconds. `a_jump_off_a_resalt_boundary_is_red`'s attempts, with the
/// stranger's 2 000 connects, were red after 54.5 to 113.3 ms over six runs
/// and 127.5 to 399.7 ms under a 25 % CPU quota over two (measured as for
/// [`ATTEMPTS`]).
const CLEAR_OF_A_RESALT_SECS: i64 = 3;

/// One cell of `connects_skip_the_holds` runs at a time: each holds up to
/// [`HELD_IN_THE_WAY`] + 1 sockets, and the binary's descriptors must fit a
/// limit of 1024 with every test running in parallel (the harness's
/// `just complete` ran out at 10d738e9 with three cells of 513 each).
static ONE_CONNECT_CELL_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A cell's hold on [`ONE_CONNECT_CELL_AT_A_TIME`]. The caller takes it, so
/// a test that must start its cell clear of a resalt waits for that after it
/// holds the lock, not before a wait for another cell.
type OneConnectCell = std::sync::MutexGuard<'static, ()>;

/// Takes [`ONE_CONNECT_CELL_AT_A_TIME`]; a cell that panicked in another
/// test does not poison it for the rest.
fn one_connect_cell() -> OneConnectCell {
    ONE_CONNECT_CELL_AT_A_TIME
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `sysconf(_SC_CLK_TCK)`, the unit `times()` counts in (100 on Linux).
fn clock_ticks_per_second() -> i64 {
    const SC_CLK_TCK: std::os::raw::c_int = 2;
    extern "C" {
        fn sysconf(name: std::os::raw::c_int) -> std::os::raw::c_long;
    }
    // SAFETY: sysconf takes a plain integer and touches no memory of ours.
    // `c_long` is `i64` here but 32 bits on 32-bit targets.
    #[allow(clippy::useless_conversion)]
    let ticks = i64::from(unsafe { sysconf(SC_CLK_TCK) });
    assert!(ticks > 0, "sysconf(_SC_CLK_TCK) gave {ticks}");
    ticks
}

/// The kernel's period between two re-salts of the connects' cursor, in
/// `times()` ticks: `EPHEMERAL_PORT_SHUFFLE_PERIOD` is `10 * HZ` jiffies
/// (`net/core/secure_seq.c`), ten seconds, and `times()` counts
/// [`clock_ticks_per_second`] ticks a second.
fn resalt_period_ticks() -> i64 {
    10 * clock_ticks_per_second()
}

/// `times()`: the kernel's jiffies counter in clock ticks
/// (`jiffies_64_to_clock_t(get_jiffies_64())`), not the monotonic clock, and
/// not shifted by a time namespace.
fn jiffies_in_ticks() -> i64 {
    #[repr(C)]
    struct Tms {
        utime: std::os::raw::c_long,
        stime: std::os::raw::c_long,
        cutime: std::os::raw::c_long,
        cstime: std::os::raw::c_long,
    }
    extern "C" {
        fn times(buf: *mut Tms) -> std::os::raw::c_long;
    }
    let mut buf = Tms {
        utime: 0,
        stime: 0,
        cutime: 0,
        cstime: 0,
    };
    // SAFETY: `buf` is a valid, writable `struct tms` for the whole call.
    // `c_long` is `i64` here but 32 bits on 32-bit targets.
    #[allow(clippy::useless_conversion)]
    let ticks = i64::from(unsafe { times(&mut buf) });
    ticks
}

/// The kernel's resalt epoch for the connects' cursor, as the kernel itself
/// counts it: `jiffies / EPHEMERAL_PORT_SHUFFLE_PERIOD`.
///
/// Linux 6.12.101 (`net/core/secure_seq.c`) picks the cursor's
/// `table_perturb` entry and offset for a connect by
/// `secure_ipv4_port_ephemeral(saddr, daddr, dport)`, which mixes
/// `jiffies / EPHEMERAL_PORT_SHUFFLE_PERIOD` into the siphash, with
/// `#define EPHEMERAL_PORT_SHUFFLE_PERIOD (10 * HZ)`; the IPv6 variant mixes
/// the same value in as `.timeseed`. When the quotient moves on, every flow
/// gets another entry and another start: a jump nobody's connect made.
/// Measured for LV-1151 on the coder host (6.12.101+deb13-amd64) with one
/// flow and no other connects: four jumps in 36 s, at 2.869, 12.869, 22.869
/// and 32.869 s, 9.9998 to 10.0002 s apart, each on the first connect after
/// `times()` crossed a boundary (1.3 million connects, 27 us each in a
/// release build), and none in two 9 s runs between two boundaries.
///
/// With `HZ` 100, 250 or 1000, `jiffies_64_to_clock_t` is an exact floor of
/// `jiffies * USER_HZ / HZ`, and `10 * HZ` jiffies are exactly `10 * USER_HZ`
/// ticks, so the quotient here moves on the very jiffy the kernel's does.
/// Two reads that agree bracket a span in which no connect saw a resalt.
fn resalt_epoch() -> i64 {
    jiffies_in_ticks().div_euclid(resalt_period_ticks())
}

/// Blocks until the resalt epoch has moved on, at most a period and a
/// second.
fn wait_for_a_resalt() {
    let from = resalt_epoch();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(11);
    while resalt_epoch() == from {
        assert!(
            std::time::Instant::now() < deadline,
            "the resalt epoch stood at {from} for 11 s, longer than its period"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// Blocks until the next resalt is at least [`CLEAR_OF_A_RESALT_SECS`]
/// away.
fn wait_until_clear_of_a_resalt() {
    let period = resalt_period_ticks();
    let now = jiffies_in_ticks();
    let left = period - now.rem_euclid(period);
    if left < CLEAR_OF_A_RESALT_SECS * clock_ticks_per_second() {
        wait_for_a_resalt();
    }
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
/// The cursor the kernel scans from belongs to the flow (source address,
/// destination address and port), and it moves for two reasons only. Every
/// connect on a flow sharing its `table_perturb` entry moves it on by 2 to
/// 16; a cell cannot see a foreign one, and does not forgive it: on the
/// target's own flow it took LV-1151 2 000 connects to give the land gate's
/// red on 6df02d61, which says another process on the host dialed that
/// address while the cell ran, and the cell says so. And at every
/// [`resalt_epoch`] boundary the kernel hashes the flow afresh, which a cell
/// measures: an attempt that a boundary fell into is set aside with that
/// reason and the cell tries a fresh target, at most [`ATTEMPTS`] in all.
/// A jump with no boundary between its two connects, a held number taken, or
/// a window the connects never passed in an attempt no boundary fell into
/// fails the cell at once.
///
/// Every attempt set aside is written to stderr with its setup and reason,
/// so a gate log shows how many each cell lost and why.
///
/// Descriptor budget: [`ONE_CONNECT_CELL_AT_A_TIME`] lets one cell hold
/// sockets at a time, at most [`HELD_IN_THE_WAY`] + 1 (the stranger) plus
/// the target and one dial, 259; `port_zero_binds_never_get_a_held_number`
/// holds 64 beside it and every other test of the binary one or two, so the
/// binary peaks near 330 sockets, well under a limit of 1024.
fn connects_skip_the_holds(setup: Setup) {
    connects_skip_the_holds_with(
        &one_connect_cell(),
        setup,
        None,
        &mut |_: &TcpListener| {},
        Fault::None,
    );
}

/// [`connects_skip_the_holds`] with what the tests of the check put in: the
/// proof that the caller holds [`ONE_CONNECT_CELL_AT_A_TIME`], the first
/// attempt's target (a fresh one when `None`), what happens beside the
/// cell right before draw 0 of each attempt, given that attempt's target, and
/// a fault. Returns the reasons of the attempts a green cell set aside.
fn connects_skip_the_holds_with(
    _one: &OneConnectCell,
    setup: Setup,
    mut first: Option<TcpListener>,
    beside: &mut dyn FnMut(&TcpListener),
    fault: Fault,
) -> Vec<String> {
    let mut set_aside = Vec::new();
    for attempt in 0..ATTEMPTS {
        let target = match first.take() {
            Some(target) => target,
            None => TcpListener::bind("127.0.0.1:0").expect("a dial target"),
        };
        let began = std::time::Instant::now();
        let outcome = connects_skip_the_holds_once(setup, attempt, &target, beside, fault);
        let took = began.elapsed();
        match outcome {
            Ok(()) => {
                eprintln!("{setup:?}: attempt {attempt} green in {took:?}");
                return set_aside;
            }
            Err(resalt) => {
                eprintln!("{setup:?}: set aside after {took:?}: {resalt}");
                set_aside.push(resalt);
            }
        }
    }
    panic!(
        "all {ATTEMPTS} attempts, each on a fresh target, had a resalt boundary fall into \
         them, so together they lasted a resalt period or more: {set_aside:#?}"
    );
}

/// One attempt of [`connects_skip_the_holds`] on `target`: `Err` with the
/// reason when a resalt boundary fell into it, a panic when a connect got a
/// held number, jumped off a boundary, or the holds were not in the way.
fn connects_skip_the_holds_once(
    setup: Setup,
    attempt: usize,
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
    // The resalt epoch read before the connect that gave `start`, and later
    // `previous`: a jump to the next connect is the kernel's own only if the
    // epoch read after that one differs.
    let mut first_epoch = resalt_epoch();
    let mut start = dial(target, to);
    if setup == Setup::AtTheRangeEnd {
        let mut dials = 0u32;
        while offset(start) < span - 256 {
            dials += 1;
            assert!(dials < 30_000, "the connects never reached the range end");
            first_epoch = resalt_epoch();
            start = dial(target, to);
        }
    }
    let window = match fault {
        Fault::WindowBehindTheConnects => offset(start) + span - 2_048,
        Fault::None | Fault::HoldsDroppedNumbersKept | Fault::EpochMovedWithoutAJump => {
            offset(start)
        }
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
    let mut previous_epoch = first_epoch;
    let mut moved = 0;
    beside(target);
    for draw in 0..DRAWS {
        if fault == Fault::EpochMovedWithoutAJump && attempt == 0 && draw == DRAWS / 2 {
            moved = 1;
        }
        let epoch_before = resalt_epoch() + moved;
        let port = dial(target, to);
        let epoch_after = resalt_epoch() + moved;
        assert!(
            !numbers.contains(&port),
            "attempt {attempt}: outgoing connect {draw} got the held port {port}"
        );
        let step = ahead(previous, port);
        let skipped: Vec<u16> = numbers
            .iter()
            .copied()
            .filter(|&n| ahead(previous, n) < step && n != previous)
            .collect();
        let allowed = SLACK + 2 * u32::try_from(skipped.len()).expect("a count");
        if step == 0 || step > allowed {
            let jump = format!(
                "attempt {attempt}: outgoing connect {draw} landed {step} past the one before \
                 ({previous} to {port}, {} held numbers between, at most {allowed} allowed)",
                skipped.len()
            );
            if previous_epoch != epoch_after {
                return Err(format!(
                    "{jump}: the kernel re-salted the flow between the two connects (resalt \
                     epoch {previous_epoch} to {epoch_after})"
                ));
            }
            panic!(
                "{jump}, not on a resalt boundary (resalt epoch {epoch_after} throughout): \
                 the kernel did not scan forward from the last connect, or another process \
                 connected to {to} meanwhile"
            );
        }
        passed.extend(skipped);
        previous = port;
        previous_epoch = epoch_before;
    }
    let last_epoch = resalt_epoch() + moved;
    if last_epoch != first_epoch {
        return Err(format!(
            "attempt {attempt}: a resalt boundary fell into it without a jump past the bound \
             (resalt epoch {first_epoch} to {last_epoch}), so its later connects did not scan \
             from where its holds were put"
        ));
    }
    assert_eq!(
        passed.len(),
        numbers.len(),
        "attempt {attempt}: the connects passed over {} of the {} held numbers (window from \
         {start}, range {low}..={high}): the holds were not in their way",
        passed.len(),
        numbers.len()
    );
    Ok(())
}
