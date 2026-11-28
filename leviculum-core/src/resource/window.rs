//! Receiver-side resource sliding-window state and adaptation policy.
//!
//! Codeberg #85: the window adaptation logic is extracted out of
//! `IncomingResource` into a swappable
//! [`WindowPolicy`] so candidate algorithms can be benchmarked against each
//! other in the same harness. [`WindowPolicy::Current`] reproduces the
//! historical behavior exactly; [`WindowPolicy::PythonLike`] mirrors the
//! Python-RNS reference algorithm as the baseline to beat.
//!
//! No policy here can defend itself against a part timeout that is shorter
//! than the sender's pace. `lora_window_ab_pythonlike`, 50 KB run 3 of the
//! night run on 2026-09-23 (commit 1599dc72), is the run that showed it: a
//! link established at rtt 1173 ms over an SF7/BW62.5 carrier whose interface
//! priced ONE part frame at up to 2586 ms, so the last part of every window
//! timed out while it was still on the air. `WindowState::timeout_pythonlike`
//! then did exactly what the reference does — step the window down and pull
//! window_max after it — and at `window_min` the transfer locked: 261 part
//! frames for 51 distinct parts, 39 B/s, no RF loss at -39 dBm. The fix is
//! not in this file: `IncomingResource::part_timeout_ms` floors the timeout
//! at what the interface says the window costs on the air (Codeberg
//! #36/#374), and the policies below are then asked only the question they
//! can actually answer.

use crate::constants::{
    RESOURCE_WINDOW_INITIAL, RESOURCE_WINDOW_MAX_FAST, RESOURCE_WINDOW_MAX_SLOW,
    RESOURCE_WINDOW_MIN,
};
use crate::resource::{
    FAST_RATE_THRESHOLD, RESOURCE_WINDOW_FLEXIBILITY, RESOURCE_WINDOW_MAX_VERY_SLOW,
    SLOW_RATE_THRESHOLD, VERY_SLOW_RATE_THRESHOLD,
};

/// Python Resource.RATE_FAST: (50 * 1000) / 8 B/s. Round goodput above this
/// counts toward the fast tier.
const RATE_FAST: u64 = 50 * 1000 / 8;

/// Python Resource.RATE_VERY_SLOW: (2 * 1000) / 8 B/s. Round goodput below
/// this counts toward the very-slow tier.
const RATE_VERY_SLOW: u64 = 2 * 1000 / 8;

/// Python Resource.FAST_RATE_THRESHOLD = WINDOW_MAX_SLOW - WINDOW - 2: rounds
/// of sustained fast rate before window_max opens to WINDOW_MAX_FAST.
const FAST_RATE_ROUNDS: usize = RESOURCE_WINDOW_MAX_SLOW - RESOURCE_WINDOW_INITIAL - 2;

/// Python Resource.VERY_SLOW_RATE_THRESHOLD: rounds of sustained very slow
/// rate before window_max is capped to WINDOW_MAX_VERY_SLOW.
const VERY_SLOW_RATE_ROUNDS: u8 = 2;

/// Receiver-side rate measurements for one completed window round.
///
/// `first_part_rate` is the classic eifr quantity: bytes_per_part * 1000 /
/// elapsed_ms between sending the REQ and the first part of the window
/// arriving. `round_rate` is the whole-round goodput: total bytes received in
/// this window divided by the round's elapsed time. Policies choose which
/// measurement to react to; [`WindowPolicy::Current`] uses `first_part_rate`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateSample {
    /// bytes_per_part * 1000 / ms from REQ to the window's first part (B/s).
    pub first_part_rate: u64,
    /// Bytes received this window * 1000 / round elapsed ms (B/s).
    pub round_rate: u64,
}

/// Selects the receive-window adaptation algorithm (Codeberg #85).
///
/// Candidate algorithms are added as further variants and selected via the
/// `LEVICULUM_RESOURCE_WINDOW_POLICY` environment variable in `lnsd` and
/// `lncp`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WindowPolicy {
    /// The historical algorithm: grow the window by 1 once
    /// `window + FLEXIBILITY` consecutive rounds completed, pick the
    /// window_max tier from the first-part rate, clamp down on tier drop.
    /// Timeouts never touch the window.
    #[default]
    Current,
    /// Mirror of the Python-RNS reference algorithm (Resource.py): grow the
    /// window by 1 every completed round (with window_min creep), pick the
    /// window_max tier from the whole-round goodput with round-count
    /// hysteresis, shrink window and window_max on receiver timeout.
    PythonLike,
    /// PythonLike growth and rate tiering plus Current's very-slow cap on the
    /// first-part rate. The cap follows the latest first-part rate the way
    /// Current's does: it holds while the rate is below the threshold and
    /// lifts back to the round-goodput tier (SLOW, or FAST once opened) on
    /// the first sample at or above it. The timeout response shrinks only the
    /// in-flight window toward window_min (never below the cap while it
    /// holds) and leaves the tier intact, so neither a transient loss nor a
    /// single slow first part permanently lowers the ceiling the window can
    /// re-grow to.
    Adaptive,
}

impl WindowPolicy {
    /// Parse a policy name as used by `LEVICULUM_RESOURCE_WINDOW_POLICY`.
    /// Returns `None` for unknown names so callers can warn and fall back.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "current" => Some(Self::Current),
            "pythonlike" => Some(Self::PythonLike),
            "adaptive" => Some(Self::Adaptive),
            _ => None,
        }
    }
}

/// The receive-window state moved out of `IncomingResource`.
///
/// All mutation of the window happens here, driven by the owning
/// `IncomingResource` at three points: parts arriving (`record_part`), the
/// round completing (`on_round_complete`), and the request timing out
/// (`on_timeout`).
pub(crate) struct WindowState {
    /// Current window size: number of parts requested per REQ.
    window: usize,
    /// Ceiling the window may grow to, selected by rate tier.
    window_max: usize,
    /// Parts received since the current REQ was built.
    parts_received_this_window: usize,
    /// Bytes received since the current REQ was built (for round_rate).
    bytes_received_this_window: u64,
    /// Rounds completed since the window last grew.
    consecutive_completed_windows: usize,
    /// Total completed rounds over the transfer (observability only).
    rounds_completed: usize,
    /// Floor the window may shrink to; creeps up as the window grows
    /// (Python's window_min). PythonLike and Adaptive use it, Current
    /// ignores it. Never above `window` once the very-slow cap clamped the
    /// window (`apply_very_slow_cap`, `timeout_adaptive`).
    window_min: usize,
    /// Rounds with round goodput above RATE_FAST (tier hysteresis).
    /// Only PythonLike uses it, Current ignores it.
    fast_rate_rounds: usize,
    /// Rounds with round goodput below RATE_VERY_SLOW (tier hysteresis).
    /// Only PythonLike uses it, Current ignores it. A `u8` (it never exceeds
    /// VERY_SLOW_RATE_ROUNDS) so that `very_slow_capped` fits in the same
    /// word: the board's heap census pins `Link`, which holds this state.
    very_slow_rate_rounds: u8,
    /// The latest first-part rate was below VERY_SLOW_RATE_THRESHOLD, so the
    /// effective window_max is RESOURCE_WINDOW_MAX_VERY_SLOW whatever tier
    /// `window_max` holds. Kept apart from the tier so the cap lifts back to
    /// it once the rate recovers. Written by [`Self::apply_very_slow_cap`]
    /// at every Current and Adaptive round, and by
    /// [`Self::on_first_part_rate`] for Adaptive within a round.
    very_slow_capped: bool,
}

impl WindowState {
    pub(crate) fn new() -> Self {
        Self {
            window: RESOURCE_WINDOW_INITIAL,
            window_max: RESOURCE_WINDOW_MAX_SLOW,
            parts_received_this_window: 0,
            bytes_received_this_window: 0,
            consecutive_completed_windows: 0,
            rounds_completed: 0,
            window_min: RESOURCE_WINDOW_MIN,
            fast_rate_rounds: 0,
            very_slow_rate_rounds: 0,
            very_slow_capped: false,
        }
    }

    pub(crate) fn window(&self) -> usize {
        self.window
    }

    /// The effective ceiling: the rate tier, lowered to the very-slow cap
    /// while the latest first-part rate is below its threshold.
    pub(crate) fn window_max(&self) -> usize {
        if self.very_slow_capped {
            self.window_max.min(RESOURCE_WINDOW_MAX_VERY_SLOW)
        } else {
            self.window_max
        }
    }

    pub(crate) fn parts_received_this_window(&self) -> usize {
        self.parts_received_this_window
    }

    pub(crate) fn bytes_received_this_window(&self) -> u64 {
        self.bytes_received_this_window
    }

    pub(crate) fn rounds_completed(&self) -> usize {
        self.rounds_completed
    }

    /// A part of the current window arrived.
    pub(crate) fn record_part(&mut self, bytes: usize) {
        self.parts_received_this_window += 1;
        self.bytes_received_this_window += bytes as u64;
    }

    /// A new REQ was built: the per-round counters restart.
    pub(crate) fn start_round(&mut self) {
        self.parts_received_this_window = 0;
        self.bytes_received_this_window = 0;
    }

    /// All outstanding parts of the current window arrived.
    pub(crate) fn on_round_complete(&mut self, policy: WindowPolicy, sample: RateSample) {
        self.rounds_completed += 1;
        match policy {
            WindowPolicy::Current => self.round_complete_current(sample.first_part_rate),
            WindowPolicy::PythonLike => self.round_complete_pythonlike(sample.round_rate),
            WindowPolicy::Adaptive => self.round_complete_adaptive(sample),
        }
    }

    /// The first part of a window arrived and measured `first_part_rate`
    /// (the eifr). Adaptive lets the very-slow cap follow it at once, so a
    /// part timeout before the round completes already sees the cap; the
    /// window itself is clamped only when the round completes. The other
    /// policies react to the rate only at round completion.
    pub(crate) fn on_first_part_rate(&mut self, policy: WindowPolicy, first_part_rate: u64) {
        if policy == WindowPolicy::Adaptive {
            self.very_slow_capped = first_part_rate < VERY_SLOW_RATE_THRESHOLD;
        }
    }

    /// The very-slow cap rule shared by Current and Adaptive: a first-part
    /// rate below VERY_SLOW_RATE_THRESHOLD caps the effective window_max to
    /// RESOURCE_WINDOW_MAX_VERY_SLOW, clamps the window down to it and keeps
    /// window_min at or below the window; a rate at or above the threshold
    /// lifts the cap. Returns whether the cap holds.
    fn apply_very_slow_cap(&mut self, first_part_rate: u64) -> bool {
        self.very_slow_capped = first_part_rate < VERY_SLOW_RATE_THRESHOLD;
        if self.very_slow_capped {
            self.window = self.window.min(RESOURCE_WINDOW_MAX_VERY_SLOW);
            self.window_min = self.window_min.min(self.window);
        }
        self.very_slow_capped
    }

    /// The part request timed out and is being retransmitted.
    pub(crate) fn on_timeout(&mut self, policy: WindowPolicy) {
        match policy {
            // The historical logic never touches the window on timeout.
            WindowPolicy::Current => {}
            WindowPolicy::PythonLike => self.timeout_pythonlike(),
            WindowPolicy::Adaptive => self.timeout_adaptive(),
        }
    }

    /// The historical round-complete logic, verbatim: bump the completed-round
    /// counter, grow the window by 1 once it reaches window + FLEXIBILITY,
    /// then pick the window_max tier from the first-part rate, clamping the
    /// window down if it exceeds a lowered window_max.
    fn round_complete_current(&mut self, rate: u64) {
        self.consecutive_completed_windows += 1;

        if self.consecutive_completed_windows >= self.window + RESOURCE_WINDOW_FLEXIBILITY {
            if self.window < self.window_max {
                self.window += 1;
            }
            self.consecutive_completed_windows = 0;
        }

        let capped = self.apply_very_slow_cap(rate);
        if rate > FAST_RATE_THRESHOLD {
            self.window_max = RESOURCE_WINDOW_MAX_FAST;
        } else if capped {
            // Current keeps the cap in its tier as well: a later mid-rate
            // sample in [SLOW_RATE_THRESHOLD, FAST_RATE_THRESHOLD] leaves the
            // tier where it is, so the historical behaviour stays verbatim.
            self.window_max = RESOURCE_WINDOW_MAX_VERY_SLOW;
        } else if rate < SLOW_RATE_THRESHOLD {
            self.window_max = RESOURCE_WINDOW_MAX_SLOW;
            if self.window > self.window_max {
                self.window = self.window_max;
            }
        }
    }

    /// Python's round-complete logic (Resource.py receive_part, outstanding
    /// == 0 branch): grow the window by 1 every round while below window_max,
    /// creeping window_min up behind it, THEN update the tier counters from
    /// the whole-round goodput. Growth precedes the tier update, exactly as
    /// in the reference, so the round that opens a tier only grows the window
    /// from the next round on. Python never clamps the window down when the
    /// very-slow cap engages; neither does this mirror.
    fn round_complete_pythonlike(&mut self, round_rate: u64) {
        if self.window < self.window_max() {
            self.window += 1;
            if self.window.saturating_sub(self.window_min) > (RESOURCE_WINDOW_FLEXIBILITY - 1) {
                self.window_min += 1;
            }
        }

        if round_rate > RATE_FAST && self.fast_rate_rounds < FAST_RATE_ROUNDS {
            self.fast_rate_rounds += 1;
            if self.fast_rate_rounds == FAST_RATE_ROUNDS {
                self.window_max = RESOURCE_WINDOW_MAX_FAST;
            }
        }

        if self.fast_rate_rounds == 0
            && round_rate < RATE_VERY_SLOW
            && self.very_slow_rate_rounds < VERY_SLOW_RATE_ROUNDS
        {
            self.very_slow_rate_rounds += 1;
            if self.very_slow_rate_rounds == VERY_SLOW_RATE_ROUNDS {
                self.window_max = RESOURCE_WINDOW_MAX_VERY_SLOW;
            }
        }
    }

    /// Adaptive's round-complete logic: PythonLike's round-goodput tiering,
    /// then Current's very-slow cap keyed on the first-part rate.
    ///
    /// Round goodput alone does not see SF10: the first-part rate sits below
    /// VERY_SLOW_RATE_THRESHOLD while the round goodput stays above
    /// RATE_VERY_SLOW, so PythonLike's cap never trips, the window grows to
    /// SLOW, and the large rounds wedged the half-duplex rig (the A/B behind
    /// a85753ac3). Current is reliable there because it caps on the first-part
    /// rate; Adaptive applies the same rule (`apply_very_slow_cap`), so it
    /// sits at VERY_SLOW in every round whose first-part rate is below the
    /// threshold. The cap is kept apart from PythonLike's tier: the first
    /// sample at or above the threshold lifts it, and window_max is again the
    /// tier the round goodput earned (SLOW, or FAST once opened). Unlike
    /// Current, Adaptive's tier never drops to VERY_SLOW through the
    /// first-part rate, so it does not need a mid-rate sample to climb back.
    fn round_complete_adaptive(&mut self, sample: RateSample) {
        self.round_complete_pythonlike(sample.round_rate);
        self.apply_very_slow_cap(sample.first_part_rate);
    }

    /// Python's receiver-timeout shrink (Resource.py:616-621): step the
    /// window down toward window_min and pull window_max down with it, twice
    /// if the max-to-window gap exceeds the flexibility.
    fn timeout_pythonlike(&mut self) {
        if self.window > self.window_min {
            self.window -= 1;
            if self.window_max > self.window_min {
                self.window_max -= 1;
                // The window may sit above window_max (the very-slow cap lowers
                // window_max without clamping the window, mirroring Python).
                // Python compares a float that simply goes negative here; use a
                // saturating diff so `window > window_max` yields 0 (no double
                // step) rather than a usize underflow panic.
                if self.window_max.saturating_sub(self.window) > (RESOURCE_WINDOW_FLEXIBILITY - 1) {
                    self.window_max -= 1;
                }
            }
        }
    }

    /// Adaptive's timeout response: step the in-flight window down toward
    /// window_min to relieve burst pressure on a lossy half-duplex channel,
    /// but leave window_max alone so the window re-grows to the full ceiling
    /// as soon as the loss passes. Contrast timeout_pythonlike, which drags
    /// window_max down with the window and permanently throttles recovery.
    ///
    /// At the very-slow tier the floor is the cap itself, which is Current's
    /// no-op once the window sits there: every round below the cap is one more
    /// REQ turnaround on a half-duplex carrier, which invites the stall the
    /// shrink meant to relieve. A window left above a lowered cap still steps
    /// down to it. The cap counts from the first part of a window on
    /// (`on_first_part_rate`), so a part lost in the very first window at
    /// SF10, before any round completed, holds the window at 4 as well
    /// instead of shrinking it to 3.
    fn timeout_adaptive(&mut self) {
        let window_max = self.window_max();
        let floor = if window_max <= RESOURCE_WINDOW_MAX_VERY_SLOW {
            window_max
        } else {
            self.window_min
        };
        if self.window > floor {
            self.window -= 1;
        }
        self.window_min = self.window_min.min(self.window);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(first_part_rate: u64) -> RateSample {
        RateSample {
            first_part_rate,
            round_rate: 0,
        }
    }

    #[test]
    fn test_initial_state() {
        let ws = WindowState::new();
        assert_eq!(ws.window(), RESOURCE_WINDOW_INITIAL);
        assert_eq!(ws.window_max(), RESOURCE_WINDOW_MAX_SLOW);
        assert_eq!(ws.parts_received_this_window(), 0);
        assert_eq!(ws.rounds_completed(), 0);
    }

    #[test]
    fn test_current_growth_cadence() {
        // window grows by 1 after window + FLEXIBILITY completed rounds.
        let mut ws = WindowState::new();
        let rate = SLOW_RATE_THRESHOLD; // mid tier: window_max untouched
        for _ in 0..(RESOURCE_WINDOW_INITIAL + RESOURCE_WINDOW_FLEXIBILITY - 1) {
            ws.on_round_complete(WindowPolicy::Current, sample(rate));
            assert_eq!(ws.window(), RESOURCE_WINDOW_INITIAL);
        }
        ws.on_round_complete(WindowPolicy::Current, sample(rate));
        assert_eq!(ws.window(), RESOURCE_WINDOW_INITIAL + 1);
    }

    #[test]
    fn test_current_tier_selection_and_clamp() {
        let mut ws = WindowState::new();
        ws.on_round_complete(WindowPolicy::Current, sample(FAST_RATE_THRESHOLD + 1));
        assert_eq!(ws.window_max(), RESOURCE_WINDOW_MAX_FAST);
        // Grow the window past the very-slow ceiling, then drop the tier.
        while ws.window() <= RESOURCE_WINDOW_MAX_VERY_SLOW {
            ws.on_round_complete(WindowPolicy::Current, sample(FAST_RATE_THRESHOLD + 1));
        }
        ws.on_round_complete(WindowPolicy::Current, sample(VERY_SLOW_RATE_THRESHOLD - 1));
        assert_eq!(ws.window_max(), RESOURCE_WINDOW_MAX_VERY_SLOW);
        assert_eq!(ws.window(), RESOURCE_WINDOW_MAX_VERY_SLOW);
    }

    #[test]
    fn test_current_boundaries_are_strict() {
        // A first-part rate exactly at the fast threshold does not open FAST.
        let mut ws = WindowState::new();
        ws.on_round_complete(WindowPolicy::Current, sample(FAST_RATE_THRESHOLD));
        assert_eq!(ws.window_max(), RESOURCE_WINDOW_MAX_SLOW);
        // Growth stops at window_max: the mid tier never lets it pass SLOW.
        for _ in 0..120 {
            ws.on_round_complete(WindowPolicy::Current, sample(SLOW_RATE_THRESHOLD));
            assert!(
                ws.window() <= RESOURCE_WINDOW_MAX_SLOW,
                "window {}",
                ws.window()
            );
        }
        assert_eq!(ws.window(), RESOURCE_WINDOW_MAX_SLOW);
        // A window grown past SLOW under FAST is clamped back to SLOW when a
        // rate between the very-slow and slow thresholds drops the tier.
        let mut ws = WindowState::new();
        while ws.window() <= RESOURCE_WINDOW_MAX_SLOW {
            ws.on_round_complete(WindowPolicy::Current, sample(FAST_RATE_THRESHOLD + 1));
        }
        ws.on_round_complete(WindowPolicy::Current, sample(VERY_SLOW_RATE_THRESHOLD));
        assert_eq!(ws.window_max(), RESOURCE_WINDOW_MAX_SLOW);
        assert_eq!(ws.window(), RESOURCE_WINDOW_MAX_SLOW);
    }

    #[test]
    fn test_current_mid_tier_keeps_window_max() {
        let mut ws = WindowState::new();
        ws.on_round_complete(WindowPolicy::Current, sample(FAST_RATE_THRESHOLD + 1));
        assert_eq!(ws.window_max(), RESOURCE_WINDOW_MAX_FAST);
        // Between SLOW and FAST thresholds the tier is left as-is.
        ws.on_round_complete(WindowPolicy::Current, sample(SLOW_RATE_THRESHOLD));
        assert_eq!(ws.window_max(), RESOURCE_WINDOW_MAX_FAST);
    }

    #[test]
    fn test_current_timeout_is_noop() {
        let mut ws = WindowState::new();
        ws.on_round_complete(WindowPolicy::Current, sample(FAST_RATE_THRESHOLD + 1));
        let (w, m) = (ws.window(), ws.window_max());
        ws.on_timeout(WindowPolicy::Current);
        assert_eq!((ws.window(), ws.window_max()), (w, m));
    }

    #[test]
    fn test_round_counters() {
        let mut ws = WindowState::new();
        ws.record_part(464);
        ws.record_part(464);
        assert_eq!(ws.parts_received_this_window(), 2);
        assert_eq!(ws.bytes_received_this_window(), 928);
        ws.start_round();
        assert_eq!(ws.parts_received_this_window(), 0);
        assert_eq!(ws.bytes_received_this_window(), 0);
    }

    #[test]
    fn test_policy_parse() {
        assert_eq!(WindowPolicy::parse("current"), Some(WindowPolicy::Current));
        assert_eq!(
            WindowPolicy::parse(" Current "),
            Some(WindowPolicy::Current)
        );
        assert_eq!(
            WindowPolicy::parse("pythonlike"),
            Some(WindowPolicy::PythonLike)
        );
        assert_eq!(
            WindowPolicy::parse(" PythonLike "),
            Some(WindowPolicy::PythonLike)
        );
        assert_eq!(
            WindowPolicy::parse("adaptive"),
            Some(WindowPolicy::Adaptive)
        );
        assert_eq!(
            WindowPolicy::parse(" Adaptive "),
            Some(WindowPolicy::Adaptive)
        );
        assert_eq!(WindowPolicy::parse("bogus"), None);
        assert_eq!(WindowPolicy::parse(""), None);
    }

    #[test]
    fn test_default_policy_is_current() {
        assert_eq!(WindowPolicy::default(), WindowPolicy::Current);
    }

    fn round_sample(round_rate: u64) -> RateSample {
        RateSample {
            first_part_rate: 0,
            round_rate,
        }
    }

    /// An Adaptive sample whose first-part rate sits at (not below) the
    /// very-slow threshold, so only the round-goodput tiering acts.
    /// `round_sample` sets first_part_rate = 0, which is the SF10 regime.
    fn adaptive_sample(round_rate: u64) -> RateSample {
        RateSample {
            first_part_rate: VERY_SLOW_RATE_THRESHOLD,
            round_rate,
        }
    }

    /// A mid rate: neither fast nor very slow, window_max stays SLOW.
    const MID_RATE: u64 = RATE_VERY_SLOW + 1;

    #[test]
    fn test_pythonlike_grows_every_round_with_window_min_creep() {
        let mut ws = WindowState::new();
        for round in 1..=(RESOURCE_WINDOW_MAX_SLOW - RESOURCE_WINDOW_INITIAL) {
            ws.on_round_complete(WindowPolicy::PythonLike, round_sample(MID_RATE));
            assert_eq!(ws.window(), RESOURCE_WINDOW_INITIAL + round);
            // window_min trails the window at flexibility - 1 behind, once
            // the window has moved that far from WINDOW_MIN.
            let expected_min = RESOURCE_WINDOW_MIN
                .max(ws.window().saturating_sub(RESOURCE_WINDOW_FLEXIBILITY - 1));
            assert_eq!(ws.window_min, expected_min);
        }
        assert_eq!(ws.window(), RESOURCE_WINDOW_MAX_SLOW);
        assert_eq!(ws.window_max(), RESOURCE_WINDOW_MAX_SLOW);
        // At the SLOW ceiling the window stops growing.
        ws.on_round_complete(WindowPolicy::PythonLike, round_sample(MID_RATE));
        assert_eq!(ws.window(), RESOURCE_WINDOW_MAX_SLOW);
    }

    #[test]
    fn test_pythonlike_fast_tier_needs_sustained_rounds() {
        let mut ws = WindowState::new();
        for _ in 0..(FAST_RATE_ROUNDS - 1) {
            ws.on_round_complete(WindowPolicy::PythonLike, round_sample(RATE_FAST + 1));
            assert_eq!(ws.window_max(), RESOURCE_WINDOW_MAX_SLOW);
        }
        ws.on_round_complete(WindowPolicy::PythonLike, round_sample(RATE_FAST + 1));
        assert_eq!(ws.window_max(), RESOURCE_WINDOW_MAX_FAST);
        // A rate exactly at the threshold must not count (strict >).
        let mut ws = WindowState::new();
        for _ in 0..(FAST_RATE_ROUNDS + 1) {
            ws.on_round_complete(WindowPolicy::PythonLike, round_sample(RATE_FAST));
        }
        assert_eq!(ws.window_max(), RESOURCE_WINDOW_MAX_SLOW);
    }

    #[test]
    fn test_pythonlike_very_slow_tier_caps_after_two_rounds() {
        let mut ws = WindowState::new();
        ws.on_round_complete(WindowPolicy::PythonLike, round_sample(RATE_VERY_SLOW - 1));
        assert_eq!(ws.window_max(), RESOURCE_WINDOW_MAX_SLOW);
        ws.on_round_complete(WindowPolicy::PythonLike, round_sample(RATE_VERY_SLOW - 1));
        assert_eq!(ws.window_max(), RESOURCE_WINDOW_MAX_VERY_SLOW);
        // Python leaves the already grown window untouched (no clamp): two
        // growth rounds happened before the cap engaged.
        assert_eq!(ws.window(), RESOURCE_WINDOW_INITIAL + 2);
        // Capped below the window, it can no longer grow.
        ws.on_round_complete(WindowPolicy::PythonLike, round_sample(RATE_VERY_SLOW - 1));
        assert_eq!(ws.window(), RESOURCE_WINDOW_INITIAL + 2);
    }

    #[test]
    fn test_pythonlike_very_slow_tier_is_strict() {
        // Round goodput exactly at RATE_VERY_SLOW does not count toward the
        // very-slow tier.
        let mut ws = WindowState::new();
        for _ in 0..(VERY_SLOW_RATE_ROUNDS + 2) {
            ws.on_round_complete(WindowPolicy::PythonLike, round_sample(RATE_VERY_SLOW));
        }
        assert_eq!(ws.window_max(), RESOURCE_WINDOW_MAX_SLOW);
    }

    #[test]
    fn test_pythonlike_fast_history_blocks_very_slow_cap() {
        let mut ws = WindowState::new();
        ws.on_round_complete(WindowPolicy::PythonLike, round_sample(RATE_FAST + 1));
        // fast_rate_rounds > 0: very slow rounds no longer count.
        for _ in 0..(VERY_SLOW_RATE_ROUNDS + 2) {
            ws.on_round_complete(WindowPolicy::PythonLike, round_sample(RATE_VERY_SLOW - 1));
        }
        assert_eq!(ws.window_max(), RESOURCE_WINDOW_MAX_SLOW);
    }

    #[test]
    fn test_pythonlike_timeout_shrinks_window_and_max() {
        let mut ws = WindowState::new();
        // Grow to the SLOW ceiling first.
        for _ in 0..(RESOURCE_WINDOW_MAX_SLOW - RESOURCE_WINDOW_INITIAL) {
            ws.on_round_complete(WindowPolicy::PythonLike, round_sample(MID_RATE));
        }
        assert_eq!((ws.window(), ws.window_max()), (10, 10));
        ws.on_timeout(WindowPolicy::PythonLike);
        // window 10 -> 9, window_max 10 -> 9 (gap 0, no second step).
        assert_eq!((ws.window(), ws.window_max()), (9, 9));
        // Shrink to the floor: window never drops below window_min.
        for _ in 0..20 {
            ws.on_timeout(WindowPolicy::PythonLike);
        }
        assert_eq!(ws.window(), ws.window_min);
        assert!(ws.window_max() >= ws.window_min);
        ws.on_timeout(WindowPolicy::PythonLike);
        assert_eq!(ws.window(), ws.window_min);
    }

    #[test]
    fn test_adaptive_round_complete_matches_pythonlike() {
        // With the first-part rate at the threshold the very-slow cap stays
        // disengaged and Adaptive's round-complete logic is PythonLike's:
        // identical state after any round sequence spanning all tiers.
        let mut py = WindowState::new();
        let mut ad = WindowState::new();
        let rates = [
            MID_RATE,
            RATE_FAST + 1,
            RATE_VERY_SLOW - 1,
            MID_RATE,
            RATE_VERY_SLOW - 1,
            RATE_FAST + 1,
        ];
        for rate in rates {
            py.on_round_complete(WindowPolicy::PythonLike, round_sample(rate));
            ad.on_round_complete(WindowPolicy::Adaptive, adaptive_sample(rate));
            assert_eq!(
                (py.window(), py.window_max(), py.window_min),
                (ad.window(), ad.window_max(), ad.window_min)
            );
        }
    }

    #[test]
    fn test_adaptive_timeout_shrinks_window_but_keeps_window_max() {
        let mut ws = WindowState::new();
        for _ in 0..(RESOURCE_WINDOW_MAX_SLOW - RESOURCE_WINDOW_INITIAL) {
            ws.on_round_complete(WindowPolicy::Adaptive, adaptive_sample(MID_RATE));
        }
        assert_eq!((ws.window(), ws.window_max()), (10, 10));
        ws.on_timeout(WindowPolicy::Adaptive);
        // window 10 -> 9, window_max untouched (contrast timeout_pythonlike).
        assert_eq!((ws.window(), ws.window_max()), (9, 10));
        // Shrink to the floor: window stops at window_min, ceiling intact.
        for _ in 0..20 {
            ws.on_timeout(WindowPolicy::Adaptive);
        }
        assert_eq!(ws.window(), ws.window_min);
        assert_eq!(ws.window_max(), RESOURCE_WINDOW_MAX_SLOW);
        // After the loss passes the window re-grows to the full ceiling.
        while ws.window() < ws.window_max() {
            ws.on_round_complete(WindowPolicy::Adaptive, adaptive_sample(MID_RATE));
        }
        assert_eq!(ws.window(), RESOURCE_WINDOW_MAX_SLOW);
    }

    /// The SF10 regime: the first-part rate sits below
    /// VERY_SLOW_RATE_THRESHOLD while the whole-round goodput stays above
    /// RATE_VERY_SLOW, so PythonLike's round-goodput cap never trips.
    fn sf10_sample() -> RateSample {
        RateSample {
            first_part_rate: VERY_SLOW_RATE_THRESHOLD - 1,
            round_rate: RATE_VERY_SLOW + 1,
        }
    }

    #[test]
    fn adaptive_caps_to_very_slow_when_first_part_rate_slow() {
        let mut ws = WindowState::new();
        for _ in 0..(RESOURCE_WINDOW_MAX_SLOW - RESOURCE_WINDOW_INITIAL + 5) {
            ws.on_round_complete(WindowPolicy::Adaptive, sf10_sample());
            assert!(
                ws.window() <= RESOURCE_WINDOW_MAX_VERY_SLOW,
                "Adaptive window escaped the very-slow cap: {} (max {})",
                ws.window(),
                ws.window_max()
            );
        }
        assert_eq!(ws.window_max(), RESOURCE_WINDOW_MAX_VERY_SLOW);
    }

    #[test]
    fn adaptive_grows_when_first_part_rate_at_threshold() {
        // The cap is strict (<): a first-part rate exactly at the threshold
        // leaves PythonLike's growth to SLOW intact.
        let mut ws = WindowState::new();
        for _ in 0..(RESOURCE_WINDOW_MAX_SLOW - RESOURCE_WINDOW_INITIAL) {
            ws.on_round_complete(WindowPolicy::Adaptive, adaptive_sample(MID_RATE));
        }
        assert_eq!(ws.window(), RESOURCE_WINDOW_MAX_SLOW);
        assert_eq!(ws.window_max(), RESOURCE_WINDOW_MAX_SLOW);
    }

    #[test]
    fn adaptive_timeout_floor_is_the_cap_at_very_slow_tier() {
        // Reach the very-slow tier through the policy itself, then time out:
        // the window stays at the cap, as Current's no-op does. A shrink below
        // the cap on a half-duplex channel only adds REQ turnarounds.
        let mut ws = WindowState::new();
        for _ in 0..(RESOURCE_WINDOW_MAX_SLOW - RESOURCE_WINDOW_INITIAL + 5) {
            ws.on_round_complete(WindowPolicy::Adaptive, sf10_sample());
        }
        let w = ws.window();
        for _ in 0..20 {
            ws.on_timeout(WindowPolicy::Adaptive);
            assert_eq!(ws.window(), w, "timeout shrank the window below the cap");
        }
        assert_eq!(ws.window_max(), RESOURCE_WINDOW_MAX_VERY_SLOW);
    }

    #[test]
    fn adaptive_timeout_clamps_from_above_at_very_slow() {
        // A window left above a lowered window_max steps down to the cap and
        // stops there, never below.
        let mut ws = WindowState::new();
        ws.window_max = RESOURCE_WINDOW_MAX_VERY_SLOW;
        ws.window = RESOURCE_WINDOW_MAX_VERY_SLOW + 2;
        ws.on_timeout(WindowPolicy::Adaptive);
        assert_eq!(ws.window(), RESOURCE_WINDOW_MAX_VERY_SLOW + 1);
        for _ in 0..10 {
            ws.on_timeout(WindowPolicy::Adaptive);
            assert_eq!(ws.window(), RESOURCE_WINDOW_MAX_VERY_SLOW);
        }
    }

    #[test]
    fn audit_adaptive_lifts_the_very_slow_cap_when_the_first_part_rate_recovers() {
        // One slow first-part sample, then a sustained mid first-part rate.
        // Current returns to SLOW; Adaptive's cap follows the first-part rate
        // the same way, so it must return to SLOW too.
        let slow = RateSample {
            first_part_rate: VERY_SLOW_RATE_THRESHOLD - 1,
            round_rate: RATE_VERY_SLOW + 1,
        };
        let mid = RateSample {
            first_part_rate: SLOW_RATE_THRESHOLD - 1,
            round_rate: RATE_VERY_SLOW + 1,
        };
        let mut cur = WindowState::new();
        let mut ad = WindowState::new();
        cur.on_round_complete(WindowPolicy::Current, slow);
        ad.on_round_complete(WindowPolicy::Adaptive, slow);
        assert_eq!(cur.window_max(), RESOURCE_WINDOW_MAX_VERY_SLOW);
        assert_eq!(ad.window_max(), RESOURCE_WINDOW_MAX_VERY_SLOW);
        for _ in 0..20 {
            cur.on_round_complete(WindowPolicy::Current, mid);
            ad.on_round_complete(WindowPolicy::Adaptive, mid);
        }
        assert_eq!(cur.window_max(), RESOURCE_WINDOW_MAX_SLOW);
        assert_eq!(
            ad.window_max(),
            RESOURCE_WINDOW_MAX_SLOW,
            "Adaptive kept the very-slow cap after the first-part rate recovered (window {})",
            ad.window()
        );
    }

    #[test]
    fn audit_adaptive_reopens_fast_after_one_slow_first_part() {
        // Fast tier open, then one slow first part (a delayed REQ), then the
        // link is fast again: Current is back at FAST; Adaptive must not stay
        // at the very-slow cap for the rest of the transfer.
        let fast = RateSample {
            first_part_rate: FAST_RATE_THRESHOLD + 1,
            round_rate: RATE_FAST + 1,
        };
        let slow = RateSample {
            first_part_rate: VERY_SLOW_RATE_THRESHOLD - 1,
            round_rate: RATE_FAST + 1,
        };
        let mut cur = WindowState::new();
        let mut ad = WindowState::new();
        for _ in 0..FAST_RATE_ROUNDS {
            cur.on_round_complete(WindowPolicy::Current, fast);
            ad.on_round_complete(WindowPolicy::Adaptive, fast);
        }
        assert_eq!(ad.window_max(), RESOURCE_WINDOW_MAX_FAST);
        cur.on_round_complete(WindowPolicy::Current, slow);
        ad.on_round_complete(WindowPolicy::Adaptive, slow);
        for _ in 0..20 {
            cur.on_round_complete(WindowPolicy::Current, fast);
            ad.on_round_complete(WindowPolicy::Adaptive, fast);
        }
        assert_eq!(cur.window_max(), RESOURCE_WINDOW_MAX_FAST);
        assert_eq!(
            ad.window_max(),
            RESOURCE_WINDOW_MAX_FAST,
            "Adaptive stayed capped after a single slow first part (window {})",
            ad.window()
        );
    }

    #[test]
    fn audit_adaptive_window_min_stays_below_window_after_cap_and_fast_reopen() {
        let mut ws = WindowState::new();
        for _ in 0..(RESOURCE_WINDOW_MAX_SLOW - RESOURCE_WINDOW_INITIAL) {
            ws.on_round_complete(WindowPolicy::Adaptive, adaptive_sample(MID_RATE));
        }
        assert_eq!(ws.window(), RESOURCE_WINDOW_MAX_SLOW);
        // One slow first part (the sender held it back), mid round goodput.
        ws.on_round_complete(
            WindowPolicy::Adaptive,
            RateSample {
                first_part_rate: VERY_SLOW_RATE_THRESHOLD - 1,
                round_rate: MID_RATE,
            },
        );
        assert_eq!(ws.window_max(), RESOURCE_WINDOW_MAX_VERY_SLOW);
        assert!(
            ws.window_min <= ws.window(),
            "cap left window_min {} above window {}",
            ws.window_min,
            ws.window()
        );
        // Fast rounds afterwards: the fast tier opens and the window grows again.
        for _ in 0..(FAST_RATE_ROUNDS + 20) {
            ws.on_round_complete(WindowPolicy::Adaptive, adaptive_sample(RATE_FAST + 1));
            assert!(
                ws.window_min <= ws.window(),
                "window_min {} ran ahead of window {} (window_max {})",
                ws.window_min,
                ws.window(),
                ws.window_max()
            );
        }
        // Loss relief must still work above the very-slow tier.
        let before = ws.window();
        ws.on_timeout(WindowPolicy::Adaptive);
        assert_eq!(
            ws.window(),
            before - 1,
            "timeout no longer shrinks above the tier"
        );
    }

    #[test]
    fn audit_adaptive_very_slow_cap_lifts_when_first_part_rate_recovers() {
        // Control: Current reopens to SLOW on the first mid-rate sample after a
        // slow one (round_complete_current).
        let mut cur = WindowState::new();
        cur.on_round_complete(WindowPolicy::Current, sample(VERY_SLOW_RATE_THRESHOLD - 1));
        assert_eq!(cur.window_max(), RESOURCE_WINDOW_MAX_VERY_SLOW);
        cur.on_round_complete(WindowPolicy::Current, sample(VERY_SLOW_RATE_THRESHOLD));
        assert_eq!(cur.window_max(), RESOURCE_WINDOW_MAX_SLOW);

        // Adaptive must lift its cap the same way.
        let mut ws = WindowState::new();
        for _ in 0..(RESOURCE_WINDOW_MAX_SLOW - RESOURCE_WINDOW_INITIAL) {
            ws.on_round_complete(WindowPolicy::Adaptive, adaptive_sample(MID_RATE));
        }
        assert_eq!(ws.window_max(), RESOURCE_WINDOW_MAX_SLOW);
        ws.on_round_complete(
            WindowPolicy::Adaptive,
            RateSample {
                first_part_rate: VERY_SLOW_RATE_THRESHOLD - 1,
                round_rate: MID_RATE,
            },
        );
        assert_eq!(ws.window_max(), RESOURCE_WINDOW_MAX_VERY_SLOW);
        for _ in 0..20 {
            ws.on_round_complete(WindowPolicy::Adaptive, adaptive_sample(MID_RATE));
        }
        assert!(
            ws.window_max() >= RESOURCE_WINDOW_MAX_SLOW,
            "one slow first-part sample capped Adaptive for good: window_max {} after 20 \
             mid-rate rounds",
            ws.window_max()
        );
    }

    #[test]
    fn adaptive_timeout_before_the_first_round_holds_the_cap_after_a_slow_first_part() {
        // Decision (audit 2149): the first part of the very first window
        // arrived slowly, no round has completed, and a part of that window
        // times out. Adaptive floors the window at the very-slow cap (4), it
        // does not shrink it to 3.
        let mut ws = WindowState::new();
        ws.on_first_part_rate(WindowPolicy::Adaptive, VERY_SLOW_RATE_THRESHOLD - 1);
        assert_eq!(ws.window_max(), RESOURCE_WINDOW_MAX_VERY_SLOW);
        for _ in 0..5 {
            ws.on_timeout(WindowPolicy::Adaptive);
            assert_eq!(ws.window(), RESOURCE_WINDOW_INITIAL);
        }
        // A first part at the threshold lifts the cap again: the timeout
        // shrinks toward window_min once more.
        ws.on_first_part_rate(WindowPolicy::Adaptive, VERY_SLOW_RATE_THRESHOLD);
        assert_eq!(ws.window_max(), RESOURCE_WINDOW_MAX_SLOW);
        ws.on_timeout(WindowPolicy::Adaptive);
        assert_eq!(ws.window(), RESOURCE_WINDOW_INITIAL - 1);
        assert!(ws.window_min <= ws.window());

        // PythonLike and Current react to the rate only at round completion.
        for policy in [WindowPolicy::PythonLike, WindowPolicy::Current] {
            let mut ws = WindowState::new();
            ws.on_first_part_rate(policy, VERY_SLOW_RATE_THRESHOLD - 1);
            assert_eq!(ws.window_max(), RESOURCE_WINDOW_MAX_SLOW, "{policy:?}");
        }
    }

    #[test]
    fn test_pythonlike_timeout_double_steps_window_max_on_wide_gap() {
        let mut ws = WindowState::new();
        // Open the fast tier: window_max 75, window still small.
        for _ in 0..FAST_RATE_ROUNDS {
            ws.on_round_complete(WindowPolicy::PythonLike, round_sample(RATE_FAST + 1));
        }
        assert_eq!(ws.window_max(), RESOURCE_WINDOW_MAX_FAST);
        let (w, m) = (ws.window(), ws.window_max());
        ws.on_timeout(WindowPolicy::PythonLike);
        // Gap far above flexibility: window_max steps down twice.
        assert_eq!(ws.window(), w - 1);
        assert_eq!(ws.window_max(), m - 2);
    }
}
