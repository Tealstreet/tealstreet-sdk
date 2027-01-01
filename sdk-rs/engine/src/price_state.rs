//! Whether a price a native host holds is current, from the connections that bring prices and
//! from when the engine last heard this one (TEAL-1577). The one place that decides it.
use crate::protective_amend::FRESH_TICKER_MS;

/// What the connections say about the prices an account holds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PriceState {
    /// All are up. A price from before `since` came over a connection that has ended: its symbol
    /// has no current price until the new one brings it. -inf while none has ended.
    Up { since: f64 },
    /// One that brought prices is gone or silent, or none has brought anything yet.
    Down,
}

impl PriceState {
    /// `quoted_at` is `Store::quoted_at`, and `now` the host's clock.
    pub fn current(self, quoted_at: Option<f64>, now: f64) -> bool {
        // Never had one, or holds one that is only to show.
        let Some(quoted) = quoted_at.filter(|at| at.is_finite()) else {
            return false;
        };
        match self {
            // On a connection that stays up a price that stands still is a quiet market.
            Self::Up { since } => quoted >= since,
            // Which symbols the lost one carried is not known. A price from the future proves
            // nothing recent.
            Self::Down => (0.0..=FRESH_TICKER_MS).contains(&(now - quoted)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::PriceState::{Down, Up};

    #[test]
    fn a_price_is_current_only_from_the_connection_that_is_up() {
        let now = 100_000.0;
        let (moves, quiet) = (Some(now), Some(now - 60_000.0));
        let never_ended = Up {
            since: f64::NEG_INFINITY,
        };
        let came_back = Up {
            since: now - 1_000.0,
        };
        for (state, moving, standing) in [
            (never_ended, true, true),
            (Down, true, false),
            (came_back, true, false),
        ] {
            assert_eq!(state.current(moves, now), moving, "{state:?}");
            assert_eq!(state.current(quiet, now), standing, "{state:?}");
            for none in [None, Some(f64::NEG_INFINITY), Some(f64::NAN)] {
                assert!(!state.current(none, now), "{state:?} {none:?}");
            }
        }
        assert!(!Down.current(Some(now + 1.0), now));
    }
}
