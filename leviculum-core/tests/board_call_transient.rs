//! What ONE core call costs a board's heap while it runs (LV-1006, the
//! byte oracle O2 and the allocator oracle O3 of its design record).
//!
//! # Why this file exists
//!
//! RAK4631, T114 and Pocket boards panicked with "memory allocation of N
//! bytes failed" where most N are multiples of one event: 1728, 3456 and
//! 6912 B match an event list doubling to 8, 16 and 32 slots, and 4752 to
//! 6696 B match an exact-size copy of 22 to 31 events. The panics name an
//! allocation inside one core call, so this file measures one core call:
//! the bytes it has live at its worst instant over what was live when it
//! was entered, and the bytes it leaves behind once its output is dropped.
//!
//! Rows, each at full tables (32 paths, 16 cached announces, the board's
//! `EmbeddedStorage` caps):
//!
//!  * `peer_up`: a BLE peer comes up and every cached announce is
//!    re-offered to it in the same call (`reoffer_stored_announces_to_peer`);
//!  * `peer_lost`: the peer every one of the 32 paths runs through is lost;
//!  * `stall_tick`: the first `handle_timeout` after thread mode stood
//!    still for 12 s (the field's `THREAD_STALL beat_age_ms=11835`);
//!  * `one_announce`: the control, one relayed announce through
//!    `handle_packet`.
//!
//! There is no byte ceiling asserted here yet: the ceiling a call may cost
//! (`CALL_TRANSIENT_BYTES`) is set from these numbers by the oversight.
//! What is asserted is what holds by construction, so the file is a pin
//! and a positive control, and it PRINTS the numbers:
//!
//!  * the instrument saw the call (a call that emitted N events has at
//!    least N `NodeEvent`s live in its output);
//!  * the replay of the peer-up call into a board pool at the field's
//!    worst free heap is printed with whether an allocation returned null;
//!    `replay_positive_control` shows that the replay and its bisection
//!    do report a null where the free tail is too small;
//!  * the stall tick, which allocates nothing, is pinned at zero.
//!
//! Host sizes are larger than the board's (8-byte pointers, a larger
//! `NodeEvent`), so a host figure is expected to be an upper bound of the
//! board's. That is reasoned, not measured on a board. The replay leaves
//! its free bytes as ONE contiguous tail, the best case a fragmented field
//! heap can offer, so `null=no` at the field's free heap does not clear a
//! call of the field panics.
//!
//! Run: `cargo test -p leviculum-core --test board_call_transient -- --nocapture`

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use embedded_alloc::LlffHeap;
use rand_core::OsRng;

use leviculum_core::constants::{MTU, TRUNCATED_HASHBYTES};
use leviculum_core::embedded_storage::EmbeddedStorage;
use leviculum_core::packet::{HeaderType, Packet, TransportType};
use leviculum_core::traits::Clock;
use leviculum_core::transport::TransportEvent;
use leviculum_core::{
    Destination, DestinationType, Direction, Identity, InterfaceId, NodeCore, NodeCoreBuilder,
    NodeEvent, TickOutput,
};

// ---------------------------------------------------------------------------
// The instrument: the attributing allocator of `board_link_budget.rs`, plus a
// trace of the ops it attributes, for the replay into a board pool.
// ---------------------------------------------------------------------------
//
// While ARMED (per thread, see `board_link_budget.rs` for why a global flag
// measures the test harness's neighbours) every block handed out is entered
// in a map with its size; a free is accounted whether or not the window is
// open, so a buffer allocated in the call and dropped by the harness later
// is still subtracted. LIVE is what the call has live, PEAK its high-water
// mark. Blocks allocated before the window are invisible, so live at entry
// is zero by construction and PEAK is "peak minus live at entry".
//
// The trace records the same ops in order: every attributed alloc and every
// free of an attributed block. A free of a block allocated BEFORE the call
// is not recorded: in the replay that block lies inside the pre-filled part
// of the pool, so dropping its free only ever makes the replay stricter.

#[derive(Clone, Copy)]
enum Op {
    Alloc {
        ptr: usize,
        size: usize,
        align: usize,
    },
    Dealloc {
        ptr: usize,
    },
}

struct AttributingAlloc;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static BLOCKS: Mutex<Option<HashMap<usize, usize>>> = Mutex::new(None);
static TRACE: Mutex<Vec<Op>> = Mutex::new(Vec::new());

thread_local! {
    static IN_TRACKER: Cell<bool> = const { Cell::new(false) };
    static ARMED: Cell<bool> = const { Cell::new(false) };
}

fn is_armed() -> bool {
    ARMED.try_with(|f| f.get()).unwrap_or(false)
}

fn set_armed(on: bool) {
    let _ = ARMED.try_with(|f| f.set(on));
}

/// Run `f` inside the bookkeeping guard, so the map's and the trace's own
/// allocations cannot recurse into the instrument.
fn tracked<T>(f: impl FnOnce() -> T) -> Option<T> {
    IN_TRACKER.with(|flag| {
        if flag.get() {
            return None;
        }
        flag.set(true);
        let out = f();
        flag.set(false);
        Some(out)
    })
}

// SAFETY: every op forwards to System with the layout it was handed; the
// bookkeeping only reads the returned address as an integer. `realloc` is
// not overridden, so it reaches here as a recorded alloc plus a dealloc,
// which is also what a first-fit board heap sees.
unsafe impl GlobalAlloc for AttributingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = System.alloc(layout);
        if !ptr.is_null() && is_armed() {
            let size = layout.size();
            tracked(|| {
                let Ok(mut guard) = BLOCKS.lock() else {
                    return;
                };
                if guard
                    .get_or_insert_with(HashMap::new)
                    .insert(ptr as usize, size)
                    .is_none()
                {
                    let live = LIVE.fetch_add(size, Ordering::Relaxed) + size;
                    PEAK.fetch_max(live, Ordering::Relaxed);
                    drop(guard);
                    if let Ok(mut trace) = TRACE.lock() {
                        trace.push(Op::Alloc {
                            ptr: ptr as usize,
                            size,
                            align: layout.align(),
                        });
                    }
                }
            });
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        tracked(|| {
            let Ok(mut guard) = BLOCKS.lock() else {
                return;
            };
            if let Some(size) = guard
                .get_or_insert_with(HashMap::new)
                .remove(&(ptr as usize))
            {
                LIVE.fetch_sub(size, Ordering::Relaxed);
                drop(guard);
                if let Ok(mut trace) = TRACE.lock() {
                    trace.push(Op::Dealloc { ptr: ptr as usize });
                }
            }
        });
        System.dealloc(ptr, layout);
    }
}

#[global_allocator]
static ALLOC: AttributingAlloc = AttributingAlloc;

/// One instrument per process; tests in this binary run on parallel
/// threads, so each holds this for its whole body.
static INSTRUMENT: Mutex<()> = Mutex::new(());

fn take_instrument() -> std::sync::MutexGuard<'static, ()> {
    INSTRUMENT.lock().unwrap_or_else(|e| e.into_inner())
}

fn tracker_reset() {
    set_armed(false);
    LIVE.store(0, Ordering::Relaxed);
    PEAK.store(0, Ordering::Relaxed);
    tracked(|| {
        if let Ok(mut g) = BLOCKS.lock() {
            g.get_or_insert_with(HashMap::new).clear();
        }
        if let Ok(mut t) = TRACE.lock() {
            t.clear();
        }
    });
}

/// What one call cost, as the oracle reports it.
struct CallCost {
    /// Peak live bytes during the call minus live at entry.
    peak: usize,
    /// Live bytes once the call's output is dropped, minus live at entry.
    after_drop: usize,
    /// Events in the call's output.
    events: usize,
    /// Actions in the call's output.
    actions: usize,
    /// The ops the call made, in order.
    trace: Vec<Op>,
}

/// Measure one call: the window opens right before it and closes right
/// after its output is dropped.
fn measure(call: impl FnOnce() -> TickOutput) -> CallCost {
    tracker_reset();
    set_armed(true);
    let out = call();
    let events = out.events.len();
    let actions = out.actions.len();
    drop(out);
    set_armed(false);
    let peak = PEAK.load(Ordering::Relaxed);
    let after_drop = LIVE.load(Ordering::Relaxed);
    let trace = tracked(|| {
        TRACE
            .lock()
            .map(|mut t| std::mem::take(&mut *t))
            .unwrap_or_default()
    })
    .unwrap_or_default();
    CallCost {
        peak,
        after_drop,
        events,
        actions,
        trace,
    }
}

// ---------------------------------------------------------------------------
// The fixture: a board-shaped node at full tables
// ---------------------------------------------------------------------------

const START_MS: u64 = 1_000_000;
const SERIAL: usize = 0;
const LORA: usize = 1;
const BLE: usize = 2;
/// The board's path table (`EmbeddedStorage`, `path_table` cap 32).
const PATH_CAP: usize = 32;
const P1: [u8; TRUNCATED_HASHBYTES] = [0x11; TRUNCATED_HASHBYTES];
const P2: [u8; TRUNCATED_HASHBYTES] = [0x22; TRUNCATED_HASHBYTES];

#[derive(Clone)]
struct StepClock(Rc<Cell<u64>>);

impl StepClock {
    fn advance(&self, ms: u64) {
        self.0.set(self.0.get() + ms);
    }
}

impl Clock for StepClock {
    fn now_ms(&self) -> u64 {
        self.0.get()
    }
}

type Board = NodeCore<OsRng, StepClock, EmbeddedStorage>;

/// The boards' shape: transport on, `EmbeddedStorage`, serial, LoRa and
/// BLE named as the firmware names them.
fn make_board() -> (Box<Board>, StepClock) {
    let clock = StepClock(Rc::new(Cell::new(START_MS)));
    let mut node = NodeCoreBuilder::new().enable_transport(true).build_boxed(
        OsRng,
        clock.clone(),
        EmbeddedStorage::new(),
    );
    node.set_interface_name(SERIAL, "serial".into());
    node.set_interface_name(LORA, "lora_sx1262".into());
    node.set_interface_name(BLE, "ble_nrf".into());
    (node, clock)
}

/// A relayed announce of a fresh destination: Header 2, wire hops 1, the
/// shape a Python transport instance forwards it in.
fn relayed_announce(now_ms: u64) -> Vec<u8> {
    let identity = Identity::generate(&mut OsRng);
    let mut dest = Destination::new(
        Some(identity),
        Direction::In,
        DestinationType::Single,
        "lxmf",
        &["delivery"],
    )
    .expect("destination");
    let ann = dest
        .announce(None, &mut OsRng, now_ms, now_ms / 1000)
        .expect("announce");
    let mut buf = [0u8; MTU];
    let len = ann.pack(&mut buf).expect("pack");
    let mut p = Packet::unpack(&buf[..len]).expect("unpack");
    p.flags.header_type = HeaderType::Type2;
    p.flags.transport_type = TransportType::Transport;
    p.transport_id = Some([0x5a; TRUNCATED_HASHBYTES]);
    p.hops = 1;
    let len = p.pack(&mut buf).expect("repack");
    buf[..len].to_vec()
}

/// Run the clock forward until every relay ladder has fired and retired.
fn drain_ladders(node: &mut Board, clock: &StepClock) {
    for _ in 0..120 {
        clock.advance(500);
        drop(node.handle_timeout());
    }
}

/// A board with its path table full: `PATH_CAP` relayed paths, either
/// through the serial port (`via = None`) or all through one BLE peer.
fn full_board(via: Option<[u8; TRUNCATED_HASHBYTES]>) -> (Box<Board>, StepClock) {
    let (mut node, clock) = make_board();
    for _ in 0..PATH_CAP {
        let raw = relayed_announce(clock.now_ms());
        let out = match via {
            None => node.handle_packet(InterfaceId(SERIAL), &raw),
            Some(peer) => node.handle_packet_from_peer(InterfaceId(BLE), peer, &raw),
        };
        drop(out);
        // 2 Hz, under the 3 Hz ingress burst threshold of a new
        // interface: every announce is installed, none is held.
        clock.advance(500);
    }
    drain_ladders(&mut node, &clock);
    assert_eq!(
        node.path_count(),
        PATH_CAP,
        "premise: the path table is full"
    );
    (node, clock)
}

fn print_row(row: &str, c: &CallCost) {
    let mut sizes: HashMap<usize, usize> = HashMap::new();
    for op in &c.trace {
        if let Op::Alloc { size, .. } = *op {
            *sizes.entry(size).or_insert(0) += 1;
        }
    }
    let mut largest: Vec<(usize, usize)> = sizes.into_iter().collect();
    largest.sort_by_key(|entry| std::cmp::Reverse(entry.0));
    let top: Vec<String> = largest
        .iter()
        .take(6)
        .map(|(size, n)| format!("{size}x{n}"))
        .collect();
    println!(
        "CALL_TRANSIENT row={row} peak_minus_entry={} after_drop_minus_entry={} \
         events={} actions={} ops={} largest_requests={}",
        c.peak,
        c.after_drop,
        c.events,
        c.actions,
        c.trace.len(),
        top.join(","),
    );
}

/// The instrument saw the call: an output of `events` events holds at
/// least that many `NodeEvent`s, all allocated inside the window.
fn assert_saw_the_call(row: &str, c: &CallCost) {
    assert!(
        c.peak >= c.events * std::mem::size_of::<NodeEvent>(),
        "{row}: peak {} B is below the {} events the output alone holds; the \
         window did not see the call",
        c.peak,
        c.events,
    );
}

// ---------------------------------------------------------------------------
// O3: the replay into a board pool at the field's worst free heap
// ---------------------------------------------------------------------------

/// The board's heap (`leviculum-nrf/heap-budget`, `HEAP_SIZE`).
const BOARD_HEAP_SIZE: usize = 96 * 1024;
/// The recorded worst free heap: the field T114 44 s before its 6912 B
/// panic (`[HEAP] used=71268 free=27036`, LV-1006).
const FIELD_WORST_FREE: usize = 27_036;

struct Replay {
    /// Free bytes the pool started the call with.
    free_at_entry: usize,
    /// The first request that returned null, with the free bytes then.
    null_at: Option<(usize, usize)>,
    /// Peak bytes the call had in use in the pool.
    peak_in_pool: usize,
}

/// Replay `trace` into an `LlffHeap` of `BOARD_HEAP_SIZE`, pre-filled with
/// one block so that `leave_free` bytes remain, contiguous at the end of
/// the pool: the best case a fragmented field heap can offer.
fn replay(trace: &[Op], leave_free: usize) -> Replay {
    let region_layout = Layout::from_size_align(BOARD_HEAP_SIZE, 4096).expect("layout");
    // SAFETY: non-zero size, freed at the end with the same layout; the
    // memory is handed to the heap and never touched here.
    let region = unsafe { System.alloc(region_layout) };
    assert!(!region.is_null(), "replay region");
    let heap = LlffHeap::empty();
    // SAFETY: `region` is valid for BOARD_HEAP_SIZE bytes; init once.
    unsafe { heap.init(region as usize, BOARD_HEAP_SIZE) };

    let filler_layout =
        Layout::from_size_align(BOARD_HEAP_SIZE - leave_free.max(64), 8).expect("filler layout");
    // SAFETY: allocation on the replay heap, freed below.
    let filler = unsafe { GlobalAlloc::alloc(&heap, filler_layout) };
    assert!(!filler.is_null(), "pre-fill");
    let free_at_entry = heap.free();
    let base_used = heap.used();

    let mut live: HashMap<usize, (*mut u8, Layout)> = HashMap::new();
    let mut null_at = None;
    let mut peak_in_pool = 0usize;
    for op in trace {
        match *op {
            Op::Alloc { ptr, size, align } => {
                let Ok(layout) = Layout::from_size_align(size, align) else {
                    continue;
                };
                // SAFETY: allocation on the replay heap, tracked for dealloc.
                let got = unsafe { GlobalAlloc::alloc(&heap, layout) };
                if got.is_null() {
                    null_at = Some((size, heap.free()));
                    break;
                }
                live.insert(ptr, (got, layout));
                peak_in_pool = peak_in_pool.max(heap.used() - base_used);
            }
            Op::Dealloc { ptr } => {
                if let Some((got, layout)) = live.remove(&ptr) {
                    // SAFETY: exactly what this heap returned.
                    unsafe { GlobalAlloc::dealloc(&heap, got, layout) };
                }
            }
        }
    }
    for (_, (got, layout)) in live.drain() {
        // SAFETY: exactly what this heap returned.
        unsafe { GlobalAlloc::dealloc(&heap, got, layout) };
    }
    // SAFETY: the filler and the region, with the layouts they were made with.
    unsafe {
        GlobalAlloc::dealloc(&heap, filler, filler_layout);
        System.dealloc(region, region_layout);
    }
    Replay {
        free_at_entry,
        null_at,
        peak_in_pool,
    }
}

/// The least contiguous free heap the trace replays through without a
/// null, by bisection over the pre-fill.
fn least_free_that_fits(trace: &[Op]) -> usize {
    let (mut lo, mut hi) = (64usize, BOARD_HEAP_SIZE - 64);
    while lo < hi {
        let mid = (lo + hi) / 2;
        if replay(trace, mid).null_at.is_none() {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    lo
}

fn report_replay(row: &str, c: &CallCost) {
    let r = replay(&c.trace, FIELD_WORST_FREE);
    let least = least_free_that_fits(&c.trace);
    match r.null_at {
        Some((size, free)) => println!(
            "CALL_REPLAY row={row} pool={BOARD_HEAP_SIZE} free_at_entry={} null=yes \
             null_request={size} free_at_null={free} least_free_that_fits={least}",
            r.free_at_entry,
        ),
        None => println!(
            "CALL_REPLAY row={row} pool={BOARD_HEAP_SIZE} free_at_entry={} null=no \
             peak_in_pool={} least_free_that_fits={least}",
            r.free_at_entry, r.peak_in_pool,
        ),
    }
}

// ---------------------------------------------------------------------------
// The rows
// ---------------------------------------------------------------------------

/// A measurement, not a check: it prints the event sizes of the target
/// the suite runs on, so a host figure above can be set against the
/// board's (32-bit pointers, a smaller `NodeEvent`). It asserts nothing
/// and cannot fail on a product change; no oracle in this file relies on
/// a relation between the two sizes.
#[test]
fn measure_event_sizes_on_this_target() {
    println!(
        "EVENT_SIZE target_pointer_width={} node_event={} transport_event={}",
        usize::BITS,
        std::mem::size_of::<NodeEvent>(),
        std::mem::size_of::<TransportEvent>(),
    );
}

/// O2 + O3, row `peer_up`: a BLE peer comes up at full tables.
#[test]
fn peer_up_at_full_tables() {
    let _instrument = take_instrument();
    let (mut node, clock) = full_board(None);
    clock.advance(1_000);
    let cost = measure(|| node.handle_interface_peer_up(InterfaceId(BLE), P2));
    print_row("peer_up", &cost);
    report_replay("peer_up", &cost);
    // Pin: the re-offer emits one event per cached announce, all in this
    // one call (O1 counts the same in-crate).
    assert_eq!(cost.events, 16, "one event per cached announce");
    assert_saw_the_call("peer_up", &cost);
}

/// O2 + O3, row `peer_lost`: the peer all 32 paths run through is lost.
#[test]
fn peer_lost_with_every_path() {
    let _instrument = take_instrument();
    let (mut node, clock) = full_board(Some(P1));
    clock.advance(1_000);
    let cost = measure(|| node.handle_interface_peer_lost(InterfaceId(BLE), P1));
    print_row("peer_lost", &cost);
    report_replay("peer_lost", &cost);
    assert_eq!(cost.events, PATH_CAP, "one PathLost per path");
    assert_eq!(node.path_count(), 0, "premise: every path ran via P1");
    assert_saw_the_call("peer_lost", &cost);
}

/// O2 + O3, row `stall_tick`: the first tick after a 12 s stall.
///
/// Pin: at full tables with every relay ladder drained, nothing falls due
/// 12 s later (paths expire after days, the announce cache after its own
/// lifetime, and no ladder is left), so the stall tick emits no event and
/// allocates nothing; an empty output `Vec` does not allocate. The tick is
/// therefore not one of the calls the field panics name. A change that
/// makes this tick emit events or allocate (a catch-up burst after a
/// stall, say) turns this red and has to be looked at as a new transient.
#[test]
fn tick_after_a_stall_at_full_tables() {
    let _instrument = take_instrument();
    let (mut node, clock) = full_board(None);
    clock.advance(12_000);
    let cost = measure(|| node.handle_timeout());
    print_row("stall_tick", &cost);
    report_replay("stall_tick", &cost);
    assert_eq!(cost.events, 0, "the stall tick emits no event");
    assert_eq!(cost.actions, 0, "the stall tick emits no action");
    assert_eq!(
        cost.peak, 0,
        "the stall tick allocates nothing at drained full tables"
    );
    assert_saw_the_call("stall_tick", &cost);
}

/// O2 control, row `one_announce`: one relayed announce at full tables.
#[test]
fn one_announce_at_full_tables() {
    let _instrument = take_instrument();
    let (mut node, clock) = full_board(None);
    clock.advance(1_000);
    let raw = relayed_announce(clock.now_ms());
    let cost = measure(|| node.handle_packet(InterfaceId(SERIAL), &raw));
    print_row("one_announce", &cost);
    report_replay("one_announce", &cost);
    assert!(cost.events >= 1, "the announce was seen");
    assert_saw_the_call("one_announce", &cost);
}

/// Positive control of O3: the replay and its bisection can report a null.
///
/// Without it every `CALL_REPLAY` line could read `null=no` because the
/// pre-fill took no space, and every row would stay green. A synthetic
/// 8192 B request must fail with 4096 B left free and fit with 16384 B;
/// on the recorded peer-up trace the bisection's answer must be a true
/// edge, clean at `least` and null one byte below it.
#[test]
fn replay_positive_control() {
    let _instrument = take_instrument();
    let big = [Op::Alloc {
        ptr: 0x1000,
        size: 8192,
        align: 8,
    }];
    assert!(
        replay(&big, 4096).null_at.is_some(),
        "replay must report a null when the request exceeds the free tail"
    );
    assert!(
        replay(&big, 16_384).null_at.is_none(),
        "replay must not report a null when the request fits"
    );

    let (mut node, clock) = full_board(None);
    clock.advance(1_000);
    let cost = measure(|| node.handle_interface_peer_up(InterfaceId(BLE), P2));
    let least = least_free_that_fits(&cost.trace);
    println!(
        "REPLAY_CONTROL row=peer_up least_free_that_fits={least} ops={}",
        cost.trace.len()
    );
    assert!(least > 64, "the trace needs more than the floor: {least}");
    assert!(
        replay(&cost.trace, least).null_at.is_none(),
        "the least fit must replay without a null"
    );
    assert!(
        replay(&cost.trace, least - 1).null_at.is_some(),
        "one byte less than the least fit must give a null"
    );
}
