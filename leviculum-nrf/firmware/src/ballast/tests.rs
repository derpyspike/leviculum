extern crate std;

use super::*;
use leviculum_core::envelope;
use std::string::{String, ToString};
use std::vec::Vec;

/// A heap of its own for each test, over a buffer the test keeps alive:
/// the board's `HEAP` static is one per test binary and `heap.rs`'s own
/// test takes it.
struct TestHeap {
    heap: Heap,
    _pool: Vec<u64>,
}

fn test_heap(bytes: usize) -> TestHeap {
    let mut pool = std::vec![0u64; bytes / 8];
    let heap = Heap::empty();
    // SAFETY: the pool lives as long as the heap (both in the returned
    // value, the Vec's buffer never moves) and nothing else touches it.
    unsafe { heap.init(pool.as_mut_ptr() as usize, bytes) };
    TestHeap { heap, _pool: pool }
}

const POOL: usize = 64 * 1024;

#[test]
fn a_hold_takes_the_bytes_from_the_heap_and_reports_them() {
    let t = test_heap(POOL);
    let free0 = t.heap.free();
    let mut ballast = Ballast::new();
    let outcome = ballast.set(&t.heap, 20_000);
    let Outcome::Held(report) = outcome else {
        panic!("20 000 B of a 64 KiB heap is held: {outcome:?}");
    };
    assert_eq!(report.held, 20_000);
    assert_eq!(ballast.held(), 20_000);
    assert_eq!(report.free, t.heap.free(), "the report reads the heap");
    assert!(
        report.free <= free0 - 20_000 && report.free + 64 >= free0 - 20_000,
        "the heap lost the ballast and no more than rounding: {free0} -> {}",
        report.free
    );
    assert!(report.largest <= report.free);
    assert!(
        report.largest + 64 >= report.free - 64,
        "one hole left: {report:?}"
    );
    // More than one block: a ballast is not limited to the largest hole.
    assert!(ballast.blocks() > 1, "{} blocks", ballast.blocks());
}

#[test]
fn a_release_gives_every_byte_back() {
    let t = test_heap(POOL);
    let free0 = t.heap.free();
    let mut ballast = Ballast::new();
    assert!(matches!(ballast.set(&t.heap, 30_001), Outcome::Held(_)));
    let outcome = ballast.set(&t.heap, 0);
    let Outcome::Held(report) = outcome else {
        panic!("a release is never refused: {outcome:?}");
    };
    assert_eq!(report.held, 0);
    assert_eq!(ballast.held(), 0);
    assert_eq!(ballast.blocks(), 0);
    assert_eq!(t.heap.free(), free0);
    assert_eq!(report.free, free0);
}

#[test]
fn a_new_size_replaces_the_old_ballast() {
    let t = test_heap(POOL);
    let free0 = t.heap.free();
    let mut ballast = Ballast::new();
    assert!(matches!(ballast.set(&t.heap, 10_000), Outcome::Held(_)));
    assert!(matches!(ballast.set(&t.heap, 30_000), Outcome::Held(_)));
    assert_eq!(ballast.held(), 30_000);
    let free = t.heap.free();
    assert!(
        free <= free0 - 30_000 && free + 64 >= free0 - 30_000,
        "{free0} -> {free}"
    );
    assert!(matches!(ballast.set(&t.heap, 5_000), Outcome::Held(_)));
    assert_eq!(ballast.held(), 5_000);
    let free = t.heap.free();
    assert!(
        free <= free0 - 5_000 && free + 64 >= free0 - 5_000,
        "{free0} -> {free}"
    );
}

#[test]
fn a_hold_down_to_the_floor_is_taken_and_one_byte_more_is_refused() {
    let t = test_heap(POOL);
    let free0 = t.heap.free();
    let mut ballast = Ballast::new();

    let too_much = free0 - FLOOR_BYTES + 1;
    let outcome = ballast.set(&t.heap, too_much);
    let Outcome::Refused { asked, report } = outcome else {
        panic!("{too_much} B would leave less than the floor: {outcome:?}");
    };
    assert_eq!(asked, too_much);
    assert_eq!(report.held, 0, "a refused hold holds nothing");
    assert_eq!(ballast.held(), 0);
    assert_eq!(t.heap.free(), free0, "nothing allocated on a refusal");

    // Exactly the floor left: a multiple of the allocator's granule so the
    // rounding cannot take the last bytes below it.
    let to_floor = (free0 - FLOOR_BYTES) / 16 * 16;
    let outcome = ballast.set(&t.heap, to_floor);
    let Outcome::Held(report) = outcome else {
        panic!("{to_floor} B leaves the floor: {outcome:?}");
    };
    assert!(report.free >= FLOOR_BYTES, "{report:?}");
    assert!(report.free < FLOOR_BYTES + 64, "{report:?}");
}

#[test]
fn a_refused_hold_drops_the_old_ballast_too() {
    let t = test_heap(POOL);
    let free0 = t.heap.free();
    let mut ballast = Ballast::new();
    assert!(matches!(ballast.set(&t.heap, 10_000), Outcome::Held(_)));
    assert!(matches!(
        ballast.set(&t.heap, u32::MAX as usize),
        Outcome::Refused { .. }
    ));
    assert_eq!(ballast.held(), 0);
    assert_eq!(t.heap.free(), free0);
}

#[test]
fn a_heap_whose_holes_cannot_hold_a_block_is_refused_and_left_as_it_was() {
    // Free bytes well above the ask, but the heap in pieces: the ballast
    // asks for whole blocks and gives back what it took when one fails.
    let t = test_heap(POOL);
    let mut pins = Vec::new();
    let mut gaps = Vec::new();
    let pin = Layout::from_size_align(1024, 8).unwrap();
    let gap = Layout::from_size_align(BLOCK_BYTES - 512, 8).unwrap();
    loop {
        // SAFETY: non-zero layouts; a null return ends the loop, and every
        // block is freed with its own layout below.
        let g = unsafe { t.heap.alloc(gap) };
        if g.is_null() {
            break;
        }
        gaps.push(g);
        // SAFETY: as above.
        let p = unsafe { t.heap.alloc(pin) };
        if p.is_null() {
            break;
        }
        pins.push(p);
    }
    for g in gaps {
        // SAFETY: each gap came from this heap with `gap`; its neighbours
        // are pins, so the hole it leaves stays smaller than a block.
        unsafe { t.heap.dealloc(g, gap) };
    }
    let free0 = t.heap.free();
    assert!(free0 > FLOOR_BYTES + 2 * BLOCK_BYTES, "{free0}");
    let mut ballast = Ballast::new();
    let ask = free0 - FLOOR_BYTES - BLOCK_BYTES;
    assert!(matches!(ballast.set(&t.heap, ask), Outcome::Refused { .. }));
    assert_eq!(ballast.held(), 0);
    assert_eq!(t.heap.free(), free0);
    for p in pins {
        // SAFETY: each pin came from this heap with `pin`.
        unsafe { t.heap.dealloc(p, pin) };
    }
}

#[test]
fn the_report_line_names_what_is_held_and_the_heap_left() {
    let held = Outcome::Held(Report {
        held: 20_000,
        free: 19_828,
        largest: 19_776,
    });
    assert_eq!(held.to_string(), "held=20000 free=19828 largest=19776");
    let refused = Outcome::Refused {
        asked: 50_000,
        report: Report {
            held: 0,
            free: 35_560,
            largest: 35_500,
        },
    };
    assert_eq!(
        refused.to_string(),
        std::format!("held=0 free=35560 largest=35500 refused=50000 floor={FLOOR_BYTES}")
    );
}

#[test]
fn the_envelope_answer_acks_a_hold_and_refuses_what_it_does_not_take() {
    let t = test_heap(POOL);
    let free0 = t.heap.free();
    let mut ballast = Ballast::new();
    let mut line = String::new();

    let (answer, outcome) = answer_on(&mut ballast, &t.heap, &20_000u32.to_be_bytes());
    assert_eq!(answer, envelope::encode_ack(envelope::TYPE_HEAP_BALLAST));
    assert!(matches!(outcome, Some(Outcome::Held(_))));
    assert_eq!(ballast.held(), 20_000);

    let (answer, outcome) = answer_on(&mut ballast, &t.heap, &[1, 2, 3]);
    assert_eq!(
        answer,
        envelope::encode_refusal(envelope::TYPE_HEAP_BALLAST, envelope::REFUSE_MALFORMED)
    );
    assert_eq!(outcome, None, "a malformed frame changes nothing");
    assert_eq!(ballast.held(), 20_000);

    let (answer, outcome) = answer_on(&mut ballast, &t.heap, &u32::MAX.to_be_bytes());
    assert_eq!(
        answer,
        envelope::encode_refusal(envelope::TYPE_HEAP_BALLAST, envelope::REFUSE_VALUE)
    );
    let outcome = outcome.expect("a refusal is reported");
    assert!(matches!(outcome, Outcome::Refused { .. }));
    core::fmt::write(&mut line, format_args!("{outcome}")).unwrap();
    assert!(line.starts_with("held=0 "), "{line}");

    let (answer, _) = answer_on(&mut ballast, &t.heap, &0u32.to_be_bytes());
    assert_eq!(answer, envelope::encode_ack(envelope::TYPE_HEAP_BALLAST));
    assert_eq!(t.heap.free(), free0);
}

#[test]
fn the_floor_is_the_serve_margin_and_the_slots_cover_the_whole_heap() {
    assert_eq!(FLOOR_BYTES, leviculum_heap_budget::SERVE_MARGIN_BYTES);
    const { assert!(MAX_BLOCKS * BLOCK_BYTES >= leviculum_heap_budget::HEAP_SIZE) };
}

#[test]
fn a_release_is_acked_when_the_boards_own_use_leaves_less_than_the_floor() {
    // The board's own use (here one pin) leaves less than the floor free
    // before any ballast; a release asks for nothing and is never refused.
    let t = test_heap(POOL);
    let own = t.heap.free() - FLOOR_BYTES + 1024;
    let pin = Layout::from_size_align(own, 8).unwrap();
    // SAFETY: a non-zero layout, freed with the same layout below.
    let p = unsafe { t.heap.alloc(pin) };
    assert!(!p.is_null());
    let free0 = t.heap.free();
    assert!(free0 < FLOOR_BYTES, "{free0}");

    let mut ballast = Ballast::new();
    let outcome = ballast.set(&t.heap, 0);
    let Outcome::Held(report) = outcome else {
        panic!("a release below the floor is still a release: {outcome:?}");
    };
    assert_eq!(report.held, 0);
    assert_eq!(report.free, free0);
    assert_eq!(t.heap.free(), free0);

    let (answer, outcome) = answer_on(&mut ballast, &t.heap, &0u32.to_be_bytes());
    assert_eq!(answer, envelope::encode_ack(envelope::TYPE_HEAP_BALLAST));
    assert!(matches!(outcome, Some(Outcome::Held(_))), "{outcome:?}");

    // SAFETY: `p` came from this heap with `pin`.
    unsafe { t.heap.dealloc(p, pin) };
}

#[test]
fn a_positive_count_below_the_floor_is_refused_and_holds_nothing() {
    // The board's own use leaves less than the floor free. The doc of
    // `TYPE_HEAP_BALLAST` says a positive count is then refused
    // `REFUSE_VALUE` and holds nothing, while a count of 0 is acked.
    let t = test_heap(POOL);
    let own = t.heap.free() - FLOOR_BYTES + 1024;
    let pin = Layout::from_size_align(own, 8).unwrap();
    // SAFETY: a non-zero layout, freed with the same layout below.
    let p = unsafe { t.heap.alloc(pin) };
    assert!(!p.is_null());
    let free0 = t.heap.free();
    assert!(free0 < FLOOR_BYTES, "{free0}");

    let mut ballast = Ballast::new();
    for asked in [1u32, 4, BLOCK_BYTES as u32, u32::MAX] {
        let (answer, outcome) = answer_on(&mut ballast, &t.heap, &asked.to_be_bytes());
        assert_eq!(
            answer,
            envelope::encode_refusal(envelope::TYPE_HEAP_BALLAST, envelope::REFUSE_VALUE),
            "asked={asked}"
        );
        assert!(
            matches!(outcome, Some(Outcome::Refused { .. })),
            "asked={asked}: {outcome:?}"
        );
        assert_eq!(ballast.held(), 0, "asked={asked}: a refusal holds nothing");
        assert_eq!(ballast.blocks(), 0, "asked={asked}");
        assert_eq!(t.heap.free(), free0, "asked={asked}: every byte is back");
    }

    // The release in the same state is acked.
    let (answer, outcome) = answer_on(&mut ballast, &t.heap, &0u32.to_be_bytes());
    assert_eq!(answer, envelope::encode_ack(envelope::TYPE_HEAP_BALLAST));
    assert!(matches!(outcome, Some(Outcome::Held(_))), "{outcome:?}");
    assert_eq!(t.heap.free(), free0);

    // SAFETY: `p` came from this heap with `pin`.
    unsafe { t.heap.dealloc(p, pin) };
}

#[test]
fn every_payload_length_but_four_is_malformed_and_changes_nothing() {
    let t = test_heap(POOL);
    let mut ballast = Ballast::new();
    let (answer, _) = answer_on(&mut ballast, &t.heap, &10_000u32.to_be_bytes());
    assert_eq!(answer, envelope::encode_ack(envelope::TYPE_HEAP_BALLAST));
    let held = ballast.held();
    let free = t.heap.free();
    assert_eq!(held, 10_000);

    // Zero counts padded to other lengths: none of them may release.
    let hostile: [&[u8]; 6] = [
        &[],
        &[0],
        &[0, 0, 0],
        &[0, 0, 0, 0, 0],
        &[0xff; 8],
        &[0u8; 256],
    ];
    for payload in hostile {
        let len = payload.len();
        let (answer, outcome) = answer_on(&mut ballast, &t.heap, payload);
        assert_eq!(
            answer,
            envelope::encode_refusal(envelope::TYPE_HEAP_BALLAST, envelope::REFUSE_MALFORMED),
            "len={len}"
        );
        assert_eq!(outcome, None, "len={len}");
        assert_eq!(ballast.held(), held, "len={len}");
        assert_eq!(t.heap.free(), free, "len={len}");
    }
    assert_eq!(
        envelope::decode_heap_ballast_payload(&[0, 0, 0, 0]),
        Some(0)
    );
    assert_eq!(
        envelope::decode_heap_ballast_payload(&[0xff; 4]),
        Some(u32::MAX)
    );
}
