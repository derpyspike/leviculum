//! The heap ballast of a test board (LV-1006): hold N bytes of the heap on
//! the host's word, so a rig cell can put a board at the heap floor a busy
//! field board reached (free=19 828 after 49 minutes of a full room, which
//! no cell reaches by traffic alone: four held links leave 35 560 B).
//!
//! The host sends [`envelope::TYPE_HEAP_BALLAST`] with a byte count; the
//! board releases what it held, takes the new count in blocks of
//! [`BLOCK_BYTES`], acks and says `HEAP_BALLAST held=<n> free=<f>
//! largest=<l>`. A count of 0 releases and is always acked, even when
//! the board's own use leaves less than the floor; a reboot releases too.
//! A positive count that would leave less than [`FLOOR_BYTES`] free, or
//! that the heap cannot serve in blocks, is refused and holds nothing:
//! the line then adds `refused=<n> floor=<floor>`.
//!
//! Only an image built with `leviculum-nrf`'s `test-hooks` feature carries
//! this module (and this crate's host tests); a release image has none of
//! it, and its classifier refuses the frame as an unknown type.

extern crate alloc;

use alloc::vec::Vec;
use core::alloc::{GlobalAlloc, Layout};
use core::cell::RefCell;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::blocking_mutex::Mutex;
use embedded_alloc::LlffHeap as Heap;
use leviculum_core::envelope;

/// The size of one ballast block. Blocks rather than one allocation, so a
/// ballast is not limited to the largest hole; 2 KiB so the slot table
/// over the whole heap stays a few hundred bytes.
pub const BLOCK_BYTES: usize = 2048;

/// Slots for a ballast as large as the whole heap.
pub const MAX_BLOCKS: usize = leviculum_heap_budget::HEAP_SIZE.div_ceil(BLOCK_BYTES);

/// The free heap a ballast must leave: the transients the board may start
/// while it serves (`SERVE_MARGIN_BYTES`, the firmware's own margin). A
/// board held at it serves nothing, which is the state the cell judges; a
/// board held below it could fail an allocation the census already
/// prices, and that panic would be the ballast's, not the board's.
pub const FLOOR_BYTES: usize = leviculum_heap_budget::SERVE_MARGIN_BYTES;

/// What the heap looks like after a ballast command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Report {
    /// Bytes the ballast holds.
    pub held: usize,
    /// Free heap.
    pub free: usize,
    /// The largest block the heap can still serve.
    pub largest: usize,
}

/// The outcome of one ballast command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The ballast holds what was asked (0 after a release).
    Held(Report),
    /// The ask would have left less than [`FLOOR_BYTES`], or the heap
    /// could not serve it in blocks; nothing is held.
    Refused {
        /// Bytes the command asked for.
        asked: usize,
        /// The heap after the refusal.
        report: Report,
    },
}

impl core::fmt::Display for Report {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "held={} free={} largest={}",
            self.held, self.free, self.largest
        )
    }
}

impl core::fmt::Display for Outcome {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Outcome::Held(report) => write!(f, "{report}"),
            Outcome::Refused { asked, report } => {
                write!(f, "{report} refused={asked} floor={FLOOR_BYTES}")
            }
        }
    }
}

/// The blocks a ballast holds: address and size, no allocation of its own.
pub struct Ballast {
    blocks: [(usize, usize); MAX_BLOCKS],
    count: usize,
}

impl Default for Ballast {
    fn default() -> Self {
        Self::new()
    }
}

impl Ballast {
    /// A ballast that holds nothing.
    pub const fn new() -> Self {
        Self {
            blocks: [(0, 0); MAX_BLOCKS],
            count: 0,
        }
    }

    /// Bytes held.
    pub fn held(&self) -> usize {
        self.blocks[..self.count]
            .iter()
            .map(|&(_, size)| size)
            .sum()
    }

    /// Blocks held.
    pub fn blocks(&self) -> usize {
        self.count
    }

    fn release(&mut self, heap: &Heap) {
        for &(addr, size) in &self.blocks[..self.count] {
            if let Ok(layout) = Layout::from_size_align(size, 4) {
                // SAFETY: `addr` came from `heap` with this layout in
                // `take`, and is returned exactly once (count drops to 0).
                unsafe { heap.dealloc(addr as *mut u8, layout) };
            }
        }
        self.count = 0;
    }

    fn report(&self, heap: &Heap) -> Report {
        Report {
            held: self.held(),
            free: heap.free(),
            largest: crate::heap::largest_servable(heap),
        }
    }

    /// Release what is held, then hold `bytes` of `heap`: the whole of it
    /// or, refused, nothing.
    pub fn set(&mut self, heap: &Heap, bytes: usize) -> Outcome {
        self.release(heap);
        if self.take(heap, bytes) {
            Outcome::Held(self.report(heap))
        } else {
            self.release(heap);
            Outcome::Refused {
                asked: bytes,
                report: self.report(heap),
            }
        }
    }

    fn take(&mut self, heap: &Heap, bytes: usize) -> bool {
        // A request of 0 is a release: nothing is asked, so no floor
        // applies, even on a board whose own use already sits below it.
        if bytes == 0 {
            return true;
        }
        if heap.free() < bytes.saturating_add(FLOOR_BYTES) {
            return false;
        }
        let mut left = bytes;
        while left > 0 {
            let size = left.min(BLOCK_BYTES);
            let Some(slot) = self.blocks.get_mut(self.count) else {
                return false;
            };
            let Ok(layout) = Layout::from_size_align(size, 4) else {
                return false;
            };
            // SAFETY: a non-zero layout; a null return is the refusal.
            let ptr = unsafe { heap.alloc(layout) };
            if ptr.is_null() {
                return false;
            }
            *slot = (ptr as usize, size);
            self.count += 1;
            left -= size;
        }
        // The allocator rounds each block; the floor holds after it.
        heap.free() >= FLOOR_BYTES
    }
}

/// Answer one [`envelope::TYPE_HEAP_BALLAST`] payload on `heap`: the
/// envelope answer, and the outcome to report (`None` for a malformed
/// payload, which changes nothing).
pub fn answer_on(ballast: &mut Ballast, heap: &Heap, payload: &[u8]) -> (Vec<u8>, Option<Outcome>) {
    let Some(bytes) = envelope::decode_heap_ballast_payload(payload) else {
        return (
            envelope::encode_refusal(envelope::TYPE_HEAP_BALLAST, envelope::REFUSE_MALFORMED),
            None,
        );
    };
    let outcome = ballast.set(heap, bytes as usize);
    let answer = match outcome {
        Outcome::Held(_) => envelope::encode_ack(envelope::TYPE_HEAP_BALLAST),
        Outcome::Refused { .. } => {
            envelope::encode_refusal(envelope::TYPE_HEAP_BALLAST, envelope::REFUSE_VALUE)
        }
    };
    (answer, Some(outcome))
}

/// The board's one ballast.
static BALLAST: Mutex<CriticalSectionRawMutex, RefCell<Ballast>> =
    Mutex::new(RefCell::new(Ballast::new()));

/// Answer a [`envelope::TYPE_HEAP_BALLAST`] payload on the board's heap
/// and say the outcome on the debug log. For the serial task.
pub fn answer(payload: &[u8]) -> Vec<u8> {
    let (answer, outcome) = BALLAST.lock(|ballast| {
        answer_on(
            &mut ballast.borrow_mut(),
            crate::heap::board_heap(),
            payload,
        )
    });
    match outcome {
        Some(outcome) => crate::log::log_fmt("HEAP_BALLAST ", format_args!("{outcome}")),
        None => crate::log::log_fmt("HEAP_BALLAST ", format_args!("malformed")),
    }
    answer
}

#[cfg(test)]
mod tests;
