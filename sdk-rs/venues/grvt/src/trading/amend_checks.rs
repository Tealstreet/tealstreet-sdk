//! Pre-cancel refusals for a GRVT limit amend (TEAL-241). GRVT has no order modify,
//! and its bulk cancel-replace places the new order even when the old one is gone,
//! so an amend still cancels first: whatever GRVT would refuse is refused here.
use super::{Effect, Step};
use crate::wire::Number;
use safe_cex_engine::model::{Order, OrderSide, TimeInForce};
use safe_cex_engine::{ErrorKind, Outcome, VenueError};
use serde::{Deserialize, Serialize};

/// Public mini ticker: GRVT's live best bid (`bb`) and best ask (`ba`).
pub(super) const MINI: &str = "/lite/v1/mini";

pub(super) struct BookCheck {
    symbol: String,
    side: OrderSide,
    price: f64,
    tick: f64,
}

fn unchanged(symbol: &str, reason: &str) -> String {
    format!("Your {symbol} order was not changed: {reason}")
}

/// GRVT refuses an order below the instrument's `min_notional` (2066/2067, live).
pub(super) fn check_min_notional(
    replacement: &Order,
    min_notional: Option<f64>,
    tick: f64,
) -> Result<(), VenueError> {
    let Some(minimum) = min_notional.filter(|value| *value > 0.) else {
        return Ok(());
    };
    let value = replacement.amount * replacement.price;
    // A half-tick of the order's own value absorbs f64 error without admitting a whole tick.
    if value + replacement.amount * tick / 2. >= minimum {
        return Ok(());
    }
    Err(VenueError::new(unchanged(
        &replacement.symbol,
        &format!("its new value of {value} is below GRVT's minimum order value of {minimum}"),
    ))
    .kind(ErrorKind::InvalidInput)
    .outcome(Outcome::NotSent))
}

/// A post-only replacement at a new price first reads the live book: GRVT rejects one
/// that would meet the opposite best quote (`FAIL_POST_ONLY`) after the cancel landed.
pub(super) fn book_step(
    replacement: &Order,
    instrument: &str,
    tick: f64,
    price_changed: bool,
) -> Option<Step> {
    if !price_changed || replacement.time_in_force != Some(TimeInForce::PostOnly) {
        return None;
    }
    #[derive(Serialize)]
    struct Mini<'a> {
        i: &'a str,
    }
    Some(Step {
        signing: None,
        path: MINI,
        body: serde_json::to_string(&Mini { i: instrument }).expect("GRVT mini ticker body"),
        effect: Effect::Book(Box::new(BookCheck {
            symbol: replacement.symbol.clone(),
            side: replacement.side,
            price: replacement.price,
            tick,
        })),
    })
}

impl BookCheck {
    pub(super) fn check(&self, body: &str) -> Result<(), VenueError> {
        #[derive(Deserialize)]
        struct Reply {
            r: Mini,
        }
        #[derive(Deserialize)]
        struct Mini {
            #[serde(default)]
            bb: Option<Number>,
            #[serde(default)]
            ba: Option<Number>,
        }
        let mini = serde_json::from_str::<Reply>(body)
            .map_err(|_| self.unreadable())?
            .r;
        let (quote, name) = match self.side {
            OrderSide::Buy => (mini.ba, "best ask"),
            OrderSide::Sell => (mini.bb, "best bid"),
        };
        let quote = quote
            .map(|value| value.0)
            .filter(|value| value.is_finite() && *value > 0.)
            .ok_or_else(|| self.unreadable())?;
        let gap = match self.side {
            OrderSide::Buy => quote - self.price,
            OrderSide::Sell => self.price - quote,
        };
        if gap > self.tick / 2. {
            return Ok(());
        }
        let side = match self.side {
            OrderSide::Buy => "buy",
            OrderSide::Sell => "sell",
        };
        Err(VenueError::new(unchanged(
            &self.symbol,
            &format!(
                "a post-only {side} at {} would meet GRVT's {name} of {quote}, so GRVT would refuse it after the cancel",
                self.price
            ),
        ))
        .kind(ErrorKind::InvalidInput)
        .outcome(Outcome::NotSent))
    }
    /// The book read failed: nothing was cancelled, so the order stays as it was.
    pub(super) fn unreadable(&self) -> VenueError {
        VenueError::new(unchanged(
            &self.symbol,
            "GRVT's best prices couldn't be read. Try again.",
        ))
        .kind(ErrorKind::Network)
        .outcome(Outcome::NotSent)
    }
}
