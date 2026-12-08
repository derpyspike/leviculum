//! The allocation instrument of the board heap tests, in one place.
//!
//! `board_link_budget.rs`, `board_call_transient.rs` and
//! `heap_fragmentation.rs` measure what the core holds on a board heap.
//! They share the attributing allocator, its trace of ops, and the replay
//! of that trace into an `embedded_alloc::LlffHeap` the size of a board
//! pool. Until LV-1006 order 1's follow-up each binary carried its own
//! copy, and a fix to one copy's accounting (the per-thread `ARMED` below)
//! did not reach the others.
//!
//! Each binary declares only its own allocator static:
//!
//! ```ignore
//! mod common;
//! use common::alloc_instrument::*;
//! #[global_allocator]
//! static ALLOC: AttributingAlloc = AttributingAlloc;
//! ```
//!
//! # The attributing allocator
//!
//! It forwards to System and, while ARMED, remembers the size of every
//! block it hands out and appends the op to a trace. A free is accounted
//! whether or not the allocator is armed, because a buffer allocated inside
//! a window is routinely dropped by the harness outside one (the packets a
//! node hands back). Counting the alloc and dropping the free on the floor
//! would make the instrument drift upwards for the length of the run, which
//! is the failure mode that makes a heap instrument worse than none.
//!
//! Blocks allocated while disarmed are never entered in the map, so the
//! harness's own allocations are invisible: `peak()` is the high-water mark
//! of what the window has live, and live at entry is zero by construction.
//! The trace holds every attributed alloc and every free of an attributed
//! block, in order. A free of a block allocated before the window is not
//! recorded: in a replay that block lies outside the replayed ops, so
//! dropping its free only ever makes the replay stricter.
//!
//! ARMED is per-thread, and that is the whole of what makes the number the
//! measured code's. A global flag arms the allocator for EVERY thread in
//! the process, and the libtest harness has several that allocate for as
//! long as the run lasts, so the window measured whatever they happened to
//! be doing beside it. Under an idle binary that is nothing; under `cargo
//! test --workspace`, with the host busy, the 2 KiB resource cap measured
//! 15383 B against 5703 B alone (2026-09-23), failed its assertion, and
//! passed again the moment the binary ran by itself. That is a measurement
//! reporting its neighbours, the same defect c4d429d7 took out of
//! `leviculum-std/tests/mvr/main.rs`, and the same remedy: the flag is a
//! `const`-initialised, `Drop`-free thread-local read through `try_with`,
//! so a thread allocating after its locals are gone gets a false rather
//! than a panic out of the global allocator.
//!
//! LIVE, PEAK, the block map and the trace stay global on purpose: with
//! ARMED thread-local exactly one thread ever enters a block, and a free of
//! such a block from another thread must still find it to be subtracted.
//!
//! # The observer
//!
//! A binary that needs a census the instrument does not keep itself (the
//! overlapping large buffers of `link_packet_memory.rs`) installs one
//! `Observer` with `set_observer`. It is called on every attributed insert
//! and every removal of an attributed block, with the block map as it
//! stands after the op, inside the bookkeeping guard: what the observer
//! allocates is not attributed, and it must not take `BLOCKS` itself.
//!
//! `realloc` and `alloc_zeroed` are not overridden, so the default impls
//! reach `alloc`/`dealloc` and a realloc is recorded as an alloc plus a
//! dealloc, which is also what a first-fit board heap sees.
//!
//! # The replay
//!
//! `replay` feeds a trace, in order, to a fresh `LlffHeap` over a pool of
//! the given size, optionally pre-filled with one block so that a given
//! number of bytes stays free as ONE contiguous tail at the end: the best
//! case a fragmented field heap can offer. A map ties each recorded address
//! to the block the pool returned. System never hands a live address out
//! twice, so keying by recorded address is sound.

// Each binary uses a subset of the instrument.
#![allow(dead_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};

use embedded_alloc::LlffHeap;

/// One allocator op, as the trace records it.
#[derive(Clone, Copy)]
pub enum Op {
    Alloc {
        ptr: usize,
        size: usize,
        align: usize,
    },
    Dealloc {
        ptr: usize,
    },
}

/// What happened to an attributed block, as the observer is told.
#[derive(Clone, Copy, Debug)]
pub enum BlockEvent {
    /// A block of `size` bytes entered the map.
    Insert { size: usize },
    /// A block of `size` bytes left the map.
    Remove { size: usize },
}

/// A per-binary census hook; see "The observer" above.
pub type Observer = fn(BlockEvent, &HashMap<usize, usize>);

static OBSERVER: OnceLock<Observer> = OnceLock::new();

/// Install the binary's observer. One per binary: a second, different
/// observer is refused with `false`.
pub fn set_observer(observer: Observer) -> bool {
    let installed = *OBSERVER.get_or_init(|| observer);
    std::ptr::fn_addr_eq(installed, observer)
}

fn notify(event: BlockEvent, blocks: &HashMap<usize, usize>) {
    if let Some(observer) = OBSERVER.get() {
        observer(event, blocks);
    }
}

/// The global allocator every board heap test binary installs.
pub struct AttributingAlloc;

pub static LIVE: AtomicUsize = AtomicUsize::new(0);
pub static PEAK: AtomicUsize = AtomicUsize::new(0);
pub static BLOCKS: Mutex<Option<HashMap<usize, usize>>> = Mutex::new(None);
static TRACE: Mutex<Vec<Op>> = Mutex::new(Vec::new());

thread_local! {
    // Set while we are inside the bookkeeping, so the map's and the trace's
    // own allocations cannot recurse into it. const-init: no allocation on
    // first touch.
    pub static IN_TRACKER: Cell<bool> = const { Cell::new(false) };

    // Set on the measuring thread while a window is open. const-init for the
    // same reason, and read through `try_with` so a thread whose locals are
    // already torn down reads "not armed" instead of panicking inside the
    // global allocator.
    pub static ARMED: Cell<bool> = const { Cell::new(false) };
}

/// Is the calling thread inside a measurement window?
pub fn is_armed() -> bool {
    ARMED.try_with(|f| f.get()).unwrap_or(false)
}

/// Open or close the window on the calling thread.
pub fn set_armed(on: bool) {
    let _ = ARMED.try_with(|f| f.set(on));
}

/// Run `f` inside the bookkeeping guard. `None` when the calling thread is
/// already inside it, which is how the instrument's own allocations stay
/// out of the books.
pub fn tracked<T>(f: impl FnOnce() -> T) -> Option<T> {
    IN_TRACKER
        .try_with(|flag| {
            if flag.get() {
                return None;
            }
            flag.set(true);
            let out = f();
            flag.set(false);
            Some(out)
        })
        .ok()
        .flatten()
}

// SAFETY: every op forwards to System with the layout it was handed; the
// bookkeeping only reads the returned address as an integer and never
// touches the memory.
unsafe impl GlobalAlloc for AttributingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = System.alloc(layout);
        if !ptr.is_null() && is_armed() {
            let size = layout.size();
            tracked(|| {
                let Ok(mut guard) = BLOCKS.lock() else {
                    return;
                };
                let blocks = guard.get_or_insert_with(HashMap::new);
                if blocks.insert(ptr as usize, size).is_none() {
                    let live = LIVE.fetch_add(size, Ordering::Relaxed) + size;
                    PEAK.fetch_max(live, Ordering::Relaxed);
                    notify(BlockEvent::Insert { size }, blocks);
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
            let blocks = guard.get_or_insert_with(HashMap::new);
            if let Some(size) = blocks.remove(&(ptr as usize)) {
                LIVE.fetch_sub(size, Ordering::Relaxed);
                notify(BlockEvent::Remove { size }, blocks);
                drop(guard);
                if let Ok(mut trace) = TRACE.lock() {
                    trace.push(Op::Dealloc { ptr: ptr as usize });
                }
            }
        });
        System.dealloc(ptr, layout);
    }
}

/// The instrument is one global, and `cargo test` runs the tests of a
/// binary on parallel threads. A second test resetting `PEAK` while the
/// first is measuring is not a flake to be lived with, it is a zero
/// reported as a measurement. Each test holds this for its whole body.
static INSTRUMENT: Mutex<()> = Mutex::new(());

/// Take the instrument. Poisoning is ignored deliberately: a panicking test
/// has already failed and the next one wants a working instrument, not a
/// second failure about the first one.
pub fn take_instrument() -> MutexGuard<'static, ()> {
    INSTRUMENT.lock().unwrap_or_else(|e| e.into_inner())
}

/// Forget everything the instrument holds and start from zero.
pub fn tracker_reset() {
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

/// Run `f` with its allocations attributed to the window.
pub fn armed<T>(f: impl FnOnce() -> T) -> T {
    set_armed(true);
    let out = f();
    set_armed(false);
    out
}

/// The high-water mark of live attributed bytes since the last reset.
pub fn peak() -> usize {
    PEAK.load(Ordering::Relaxed)
}

/// Attributed bytes live now.
pub fn live() -> usize {
    LIVE.load(Ordering::Relaxed)
}

/// Take the recorded ops out of the instrument, leaving it empty.
pub fn take_trace() -> Vec<Op> {
    tracked(|| {
        TRACE
            .lock()
            .map(|mut t| std::mem::take(&mut *t))
            .unwrap_or_default()
    })
    .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// The replay into a board pool
// ---------------------------------------------------------------------------

/// The first request of a replay that returned null.
#[derive(Clone, Copy, Debug)]
pub struct NullAt {
    /// Index of the op in the trace.
    pub op: usize,
    /// The bytes it asked for.
    pub size: usize,
    /// The pool's free bytes when it failed.
    pub free: usize,
}

/// What a replay saw.
pub struct Replay {
    /// Free bytes the pool started the trace with.
    pub free_at_entry: usize,
    /// The first request that returned null; the replay stops there.
    pub null_at: Option<NullAt>,
    /// Peak bytes the trace had in use in the pool, over the pre-fill.
    pub peak_in_pool: usize,
    /// Pool bytes in use when the replay ended, the pre-fill included.
    pub final_used: usize,
    /// Pool bytes free when the replay ended.
    pub final_free: usize,
    /// The largest block still allocatable when the replay ended.
    pub final_largest_block: usize,
}

/// Largest block still allocatable on `heap` (align 8), by binary search
/// up to `limit`. Each probe allocs and frees at once, so it does not
/// perturb the heap.
pub fn largest_block(heap: &LlffHeap, limit: usize) -> usize {
    let (mut lo, mut hi) = (0usize, limit);
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let Ok(probe) = Layout::from_size_align(mid, 8) else {
            hi = mid - 1;
            continue;
        };
        // SAFETY: probe alloc on this heap; freed at once with its layout.
        let p = unsafe { GlobalAlloc::alloc(heap, probe) };
        if p.is_null() {
            hi = mid - 1;
        } else {
            // SAFETY: exactly what this heap returned, with its layout.
            unsafe { GlobalAlloc::dealloc(heap, p, probe) };
            lo = mid;
        }
    }
    lo
}

/// Replay `trace` into an `LlffHeap` of `pool_size` bytes. With
/// `leave_free`, the pool is first pre-filled with one block so that
/// `leave_free` bytes (at least 64) remain, contiguous at the end.
pub fn replay(trace: &[Op], pool_size: usize, leave_free: Option<usize>) -> Replay {
    replay_sampled(trace, pool_size, leave_free, |_, _| {})
}

/// `replay`, calling `sample(index, heap)` after every op the pool took.
pub fn replay_sampled(
    trace: &[Op],
    pool_size: usize,
    leave_free: Option<usize>,
    mut sample: impl FnMut(usize, &LlffHeap),
) -> Replay {
    // The region lives on System; the instrument is disarmed here, so this
    // allocation is not part of any trace.
    let region_layout = Layout::from_size_align(pool_size, 4096).expect("region layout");
    // SAFETY: non-zero size, freed at the end with the same layout; the
    // memory is handed to the heap and never touched here.
    let region = unsafe { System.alloc(region_layout) };
    assert!(!region.is_null(), "replay region of {pool_size} B");
    let heap = LlffHeap::empty();
    // SAFETY: `region` is valid for `pool_size` bytes; init exactly once.
    unsafe { heap.init(region as usize, pool_size) };

    let filler = leave_free.map(|free| {
        let layout = Layout::from_size_align(pool_size - free.max(64), 8).expect("filler layout");
        // SAFETY: allocation on the replay heap, freed below.
        let ptr = unsafe { GlobalAlloc::alloc(&heap, layout) };
        assert!(!ptr.is_null(), "pre-fill");
        (ptr, layout)
    });
    let free_at_entry = heap.free();
    let base_used = heap.used();

    let mut live: HashMap<usize, (*mut u8, Layout)> = HashMap::new();
    let mut null_at = None;
    let mut peak_in_pool = 0usize;
    for (i, op) in trace.iter().enumerate() {
        match *op {
            Op::Alloc { ptr, size, align } => {
                let Ok(layout) = Layout::from_size_align(size, align) else {
                    continue;
                };
                // SAFETY: allocation on the replay heap, tracked for dealloc.
                let got = unsafe { GlobalAlloc::alloc(&heap, layout) };
                if got.is_null() {
                    null_at = Some(NullAt {
                        op: i,
                        size,
                        free: heap.free(),
                    });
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
        sample(i, &heap);
    }

    let final_used = heap.used();
    let final_free = heap.free();
    let final_largest_block = largest_block(&heap, pool_size);

    for (_, (got, layout)) in live.drain() {
        // SAFETY: exactly what this heap returned.
        unsafe { GlobalAlloc::dealloc(&heap, got, layout) };
    }
    // SAFETY: the filler and the region, with the layouts they were made with.
    unsafe {
        if let Some((ptr, layout)) = filler {
            GlobalAlloc::dealloc(&heap, ptr, layout);
        }
        System.dealloc(region, region_layout);
    }
    Replay {
        free_at_entry,
        null_at,
        peak_in_pool,
        final_used,
        final_free,
        final_largest_block,
    }
}
