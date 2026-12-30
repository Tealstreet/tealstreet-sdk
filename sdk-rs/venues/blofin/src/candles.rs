//! The open candle's close, held between the best bid and ask (TEAL-1401).
use crate::Pending;
use safe_cex_engine::{
    Cx,
    model::{Candle, Interval},
};
use std::collections::HashMap;

/// An older quote no longer moves a candle. Live, neither book stream paused longer than 690 ms.
const FRESH_QUOTE_MS: f64 = 1_000.;

/// The newest best bid and ask, from `books5` or `books`.
#[derive(Clone, Copy)]
struct Quote {
    bid: f64,
    ask: f64,
    /// BloFin's own time, which orders the two streams and places the quote in a bar.
    venue_ms: f64,
    received_ms: f64,
}

#[derive(Default)]
pub(crate) struct CandleState {
    pub(crate) subscribers: u32,
    /// BloFin's own candle. Never the shown one, or the price would drift with the book.
    native: Option<Candle>,
    shown: Option<Candle>,
    /// BloFin has sent this bar's final values.
    closed: bool,
}

impl CandleState {
    pub(crate) fn subscribed() -> Self {
        Self {
            subscribers: 1,
            ..Self::default()
        }
    }

    fn current(&self, interval: Interval, quote: Option<&Quote>, now: f64) -> Option<Candle> {
        let native = self.native?;
        // Not a multiple of the interval: weekly bars start on Monday.
        let bar = native.timestamp * 1000.0..native.timestamp * 1000.0 + interval.ms();
        let Some(quote) = quote.filter(|quote| {
            !self.closed
                && bar.contains(&quote.venue_ms)
                && now - quote.received_ms <= FRESH_QUOTE_MS
        }) else {
            return Some(native);
        };
        let close = native.close.clamp(quote.bid, quote.ask);
        Some(Candle {
            close,
            high: native.high.max(close),
            low: native.low.min(close),
            ..native
        })
    }

    fn show(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        symbol: &str,
        interval: Interval,
        quote: Option<&Quote>,
    ) {
        let next = self.current(interval, quote, cx.now);
        if let Some(candle) = next
            && self.shown != next
        {
            self.shown = next;
            cx.candle(symbol, interval, candle);
        }
    }
}

#[derive(Default)]
pub(crate) struct Candles {
    pub(crate) open: HashMap<(String, Interval), CandleState>,
    quotes: HashMap<String, Quote>,
}

impl Candles {
    /// A best bid and ask from either book stream; an older one than the held one is ignored.
    pub(crate) fn quote(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        symbol: &str,
        bid: f64,
        ask: f64,
        venue_ms: f64,
    ) {
        if !(bid > 0.0 && bid < ask && ask.is_finite())
            || !self.open.keys().any(|(s, _)| s == symbol)
            || self
                .quotes
                .get(symbol)
                .is_some_and(|held| held.venue_ms > venue_ms)
        {
            return;
        }
        let quote = Quote {
            bid,
            ask,
            venue_ms,
            received_ms: cx.now,
        };
        self.quotes.insert(symbol.to_owned(), quote);
        for ((s, interval), state) in &mut self.open {
            if s == symbol {
                state.show(cx, s, *interval, Some(&quote));
            }
        }
    }

    pub(crate) fn native(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        symbol: &str,
        interval: Interval,
        candle: Candle,
        closed: bool,
    ) {
        let Some(((symbol, _), state)) = self
            .open
            .iter_mut()
            .find(|((s, i), _)| s == symbol && *i == interval)
        else {
            return;
        };
        if let Some(last) = state.native {
            if candle.timestamp < last.timestamp {
                // A bar already left behind: its own values, and the open bar stays.
                cx.candle(symbol, interval, candle);
                return;
            }
            if candle.timestamp > last.timestamp {
                // Left without its final message: end it on BloFin's last values, not the book's.
                if state.shown != state.native {
                    cx.candle(symbol, interval, last);
                }
                state.closed = false;
            }
        }
        state.native = Some(candle);
        state.closed |= closed;
        state.show(cx, symbol, interval, self.quotes.get(symbol));
    }

    /// The public stream ended: no quote from before it may move a candle after it.
    pub(crate) fn stream_ended(&mut self) {
        self.quotes.clear();
    }
}
