//! Whether a price a native host holds is current, from the connections that bring prices and
//! from when the engine last heard this one (TEAL-1577). The one place that decides it.
use crate::protective_amend::FRESH_TICKER_MS;

/// What the connections say about the prices an account holds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PriceState {
    /// None is silent. A connection that ended took its prices with it (`Store::quotes_ended`).
    Up,
    /// One is silent, or none has brought anything yet.
    Down,
}

impl PriceState {
    /// `quoted_at` is `Store::quoted_at`, and `now` the host's clock.
    pub fn current(self, quoted_at: Option<f64>, now: f64) -> bool {
        // Never had one, lost it with its connection, or holds one that is only to show.
        let Some(quoted) = quoted_at.filter(|at| at.is_finite()) else {
            return false;
        };
        match self {
            // On a connection that stays up a price that stands still is a quiet market.
            Self::Up => true,
            // A price from the future proves nothing recent.
            Self::Down => (0.0..=FRESH_TICKER_MS).contains(&(now - quoted)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::PriceState::{Down, Up};

    #[test]
    fn a_price_that_stands_still_is_current_only_while_the_connections_are_up() {
        let now = 100_000.0;
        for (state, standing) in [(Up, true), (Down, false)] {
            assert!(state.current(Some(now), now), "{state:?}");
            assert_eq!(state.current(Some(now - 600_000.0), now), standing);
            for none in [None, Some(f64::NEG_INFINITY), Some(f64::NAN)] {
                assert!(!state.current(none, now), "{state:?} {none:?}");
            }
        }
        assert!(!Down.current(Some(now + 1.0), now));
    }
}
