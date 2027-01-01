//! The sliding window over one symbol's last traded price (`docs/plans/SPIKE_TRIGGERS_v1.md` §3).
//! Times are the host's monotonic milliseconds; the window never reads a clock.

use std::collections::VecDeque;

/// Samples kept per window; past it the oldest go, which only shortens the window.
pub const MAX_SAMPLES: usize = 4_096;
/// The longest feed silence a window survives, before `window_ms / 2` lowers it.
pub const MAX_FEED_GAP_MS: f64 = 10_000.0;

#[derive(Clone, Copy, Debug, PartialEq)]
struct Sample {
    seq: u64,
    at: f64,
    price: f64,
}

/// The move from the window's extremes to the latest sample.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Moves {
    pub last: f64,
    pub min: f64,
    pub max: f64,
    /// `last - min`, quote units.
    pub up: f64,
    /// `max - last`, quote units.
    pub down: f64,
    /// `up / min`, percent.
    pub up_percent: f64,
    /// `down / max`, percent.
    pub down_percent: f64,
}

#[derive(Clone, Debug)]
pub struct PriceWindow {
    window_ms: f64,
    max_gap_ms: f64,
    /// Every distinct sample still in effect; the front is the price at the window's start.
    samples: VecDeque<Sample>,
    /// Increasing prices: the front is the minimum.
    mins: VecDeque<Sample>,
    /// Decreasing prices: the front is the maximum.
    maxs: VecDeque<Sample>,
    next_seq: u64,
    last_feed_at: Option<f64>,
}

impl PriceWindow {
    pub fn new(window_ms: f64) -> Self {
        Self {
            window_ms,
            max_gap_ms: MAX_FEED_GAP_MS.min(window_ms / 2.0),
            samples: VecDeque::new(),
            mins: VecDeque::new(),
            maxs: VecDeque::new(),
            next_seq: 0,
            last_feed_at: None,
        }
    }

    pub fn window_ms(&self) -> f64 {
        self.window_ms
    }

    pub fn len(&self) -> usize {
        self.samples.len()
    }

    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    fn reset(&mut self) {
        self.samples.clear();
        self.mins.clear();
        self.maxs.clear();
    }

    /// A ticker row arrived for the symbol. A silence longer than the gap drops every sample, so a
    /// move measured across a blind stretch can never cross. Returns whether it reset.
    pub fn feed(&mut self, now: f64) -> bool {
        let reset = self
            .last_feed_at
            .is_some_and(|at| now >= at + self.max_gap_ms || now < at);
        if reset {
            self.reset();
        }
        self.last_feed_at = Some(now);
        reset
    }

    /// Whether any row has arrived yet.
    pub fn has_fed(&self) -> bool {
        self.last_feed_at.is_some()
    }

    /// When the feed counts as stalled (and the next row resets) if no row arrives first; `None`
    /// before the first row.
    pub fn stalls_at(&self) -> Option<f64> {
        self.last_feed_at.map(|at| at + self.max_gap_ms)
    }

    /// Whether the feed has been silent past the gap at `now`.
    pub fn stalled(&self, now: f64) -> bool {
        self.last_feed_at
            .is_none_or(|at| now >= at + self.max_gap_ms)
    }

    fn pop_front(&mut self) {
        if let Some(front) = self.samples.pop_front() {
            if self.mins.front().is_some_and(|s| s.seq == front.seq) {
                self.mins.pop_front();
            }
            if self.maxs.front().is_some_and(|s| s.seq == front.seq) {
                self.maxs.pop_front();
            }
        }
    }

    /// Drop samples older than the window, keeping the one in effect at its start.
    pub fn evict(&mut self, now: f64) {
        let start = now - self.window_ms;
        while self.samples.len() >= 2 && self.samples[1].at <= start {
            self.pop_front();
        }
    }

    /// Record a last price. Returns whether it changed the price (a new sample was kept).
    pub fn sample(&mut self, now: f64, price: f64) -> bool {
        if !(price.is_finite() && price > 0.0) {
            return false;
        }
        self.evict(now);
        if self.samples.back().is_some_and(|s| s.price == price) {
            return false;
        }
        let sample = Sample {
            seq: self.next_seq,
            at: now,
            price,
        };
        self.next_seq += 1;
        while self.mins.back().is_some_and(|s| s.price >= price) {
            self.mins.pop_back();
        }
        self.mins.push_back(sample);
        while self.maxs.back().is_some_and(|s| s.price <= price) {
            self.maxs.pop_back();
        }
        self.maxs.push_back(sample);
        self.samples.push_back(sample);
        while self.samples.len() > MAX_SAMPLES {
            self.pop_front();
        }
        true
    }

    /// The move over the window as it stands (call `evict` first when time has passed).
    pub fn moves(&self) -> Option<Moves> {
        let last = self.samples.back()?.price;
        let min = self.mins.front()?.price;
        let max = self.maxs.front()?.price;
        let up = last - min;
        let down = max - last;
        Some(Moves {
            last,
            min,
            max,
            up,
            down,
            up_percent: up / min * 100.0,
            down_percent: down / max * 100.0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn brute(samples: &[(f64, f64)], now: f64, window: f64) -> (f64, f64) {
        // the sample in effect at the window's start, then everything inside it
        let start = now - window;
        let first = samples
            .iter()
            .rposition(|(at, _)| *at <= start)
            .unwrap_or(0);
        let inside = &samples[first..];
        let min = inside.iter().map(|s| s.1).fold(f64::INFINITY, f64::min);
        let max = inside.iter().map(|s| s.1).fold(f64::NEG_INFINITY, f64::max);
        (min, max)
    }

    #[test]
    fn up_and_down_moves_against_the_extremes() {
        let mut w = PriceWindow::new(60_000.0);
        for (at, price) in [
            (0.0, 100.0),
            (1_000.0, 90.0),
            (2_000.0, 130.0),
            (3_000.0, 120.0),
        ] {
            w.feed(at);
            w.sample(at, price);
        }
        let m = w.moves().unwrap();
        assert_eq!((m.min, m.max, m.last), (90.0, 130.0, 120.0));
        assert_eq!((m.up, m.down), (30.0, 10.0));
        assert!((m.up_percent - 30.0 / 90.0 * 100.0).abs() < 1e-12);
        assert!((m.down_percent - 10.0 / 130.0 * 100.0).abs() < 1e-12);
    }

    #[test]
    fn the_price_in_effect_at_the_window_start_is_kept() {
        let mut w = PriceWindow::new(10_000.0);
        w.sample(0.0, 100.0);
        // no trade for 30 s: the price is still 100 when 105 prints
        w.sample(30_000.0, 105.0);
        let m = w.moves().unwrap();
        assert_eq!((m.min, m.up), (100.0, 5.0));
        // another 30 s later the 100 is long out of the window
        w.sample(60_000.0, 104.0);
        let m = w.moves().unwrap();
        assert_eq!((m.min, m.max), (104.0, 105.0));
    }

    #[test]
    fn equal_prices_are_one_sample() {
        let mut w = PriceWindow::new(10_000.0);
        assert!(w.sample(0.0, 100.0));
        assert!(!w.sample(500.0, 100.0));
        assert!(!w.sample(1_000.0, f64::NAN));
        assert!(!w.sample(1_000.0, 0.0));
        assert_eq!(w.len(), 1);
    }

    #[test]
    fn a_silent_feed_resets_and_a_quiet_market_does_not() {
        let mut w = PriceWindow::new(60_000.0);
        w.feed(0.0);
        w.sample(0.0, 100.0);
        // rows keep arriving with the same last for 50 s: a quiet market
        for t in 1..=50 {
            assert!(!w.feed(t as f64 * 1_000.0));
        }
        w.sample(50_000.0, 140.0);
        assert_eq!(w.moves().unwrap().up, 40.0);
        // then nothing for 11 s (gap = min(10 s, 30 s))
        assert!(w.stalled(61_001.0));
        assert!(w.feed(61_001.0));
        assert!(w.is_empty());
        w.sample(61_001.0, 200.0);
        assert_eq!(w.moves().unwrap().up, 0.0);
    }

    #[test]
    fn a_short_window_uses_half_its_length_as_the_gap() {
        let mut w = PriceWindow::new(10_000.0);
        w.feed(0.0);
        assert!(!w.feed(4_999.0));
        assert!(w.feed(9_999.0));
    }

    #[test]
    fn a_clock_going_backwards_resets() {
        let mut w = PriceWindow::new(60_000.0);
        w.feed(10_000.0);
        w.sample(10_000.0, 1.0);
        assert!(w.feed(9_000.0));
        assert!(w.is_empty());
    }

    #[test]
    fn deques_match_a_brute_force_scan() {
        // a deterministic walk with repeats, plateaus and gaps inside the window
        let mut w = PriceWindow::new(7_000.0);
        let mut kept: Vec<(f64, f64)> = Vec::new();
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut price = 1_000.0;
        let mut at = 0.0;
        let mut checked = 0;
        for _ in 0..5_000 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            at += (seed % 1_500) as f64;
            price += ((seed >> 20) % 21) as f64 - 10.0;
            if w.sample(at, price) {
                kept.push((at, price));
            }
            let (min, max) = brute(&kept, at, 7_000.0);
            let m = w.moves().unwrap();
            assert_eq!((m.min, m.max), (min, max), "at {at}");
            checked += 1;
        }
        assert_eq!(checked, 5_000);
    }

    #[test]
    fn the_sample_cap_drops_the_oldest() {
        let mut w = PriceWindow::new(900_000.0);
        for i in 0..(MAX_SAMPLES + 10) {
            w.sample(i as f64, 1_000.0 + (i % 2) as f64 + i as f64 * 1e-6);
        }
        assert_eq!(w.len(), MAX_SAMPLES);
    }
}
