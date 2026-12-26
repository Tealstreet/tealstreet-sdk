//! Which non-option tickers a venue streams (TEAL-943). A Bybit account lists about 950
//! linear markets, some 12 MB a minute of ticker deltas, and a Bitget one about 920, some
//! 300 MB a minute, whether or not anything reads them. The host names what it reads with
//! `SetTickerInterest`; until it does, every ticker streams.
use crate::model::{OrderStatus, StopTriggerType, Ticker};
use crate::protective_amend::FRESH_TICKER_MS;
use crate::{Cx, Outcome, Store, TimerId, VenueError};
use std::collections::{HashMap, HashSet};

/// A released ticker keeps streaming this long, so a list opened and closed, or an
/// order replaced, costs no unsubscribe and resubscribe.
pub const LINGER_MS: f64 = 30_000.0;
const WANTED: f64 = f64::INFINITY;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TickerInterest {
    /// Something that lists every market is open, or no host ever said. The symbols are the
    /// ones to stream where a venue cannot afford to stream them all.
    All(Vec<String>),
    /// These symbols, beside everything the account itself needs priced.
    Symbols(Vec<String>),
}

impl Default for TickerInterest {
    fn default() -> Self {
        Self::All(Vec::new())
    }
}

/// The streamed symbols under a named interest and when each one stops: never, until it
/// is released.
#[derive(Default)]
pub struct StreamedTickers {
    until: HashMap<String, f64>,
    release_timer: Option<TimerId>,
}

impl StreamedTickers {
    pub fn contains(&self, symbol: &str) -> bool {
        self.until.contains_key(symbol)
    }

    pub fn symbols(&self) -> impl Iterator<Item = &str> {
        self.until.keys().map(String::as_str)
    }

    pub fn clear<P>(&mut self, cx: &mut Cx<'_, P>) {
        self.until.clear();
        if let Some(timer) = self.release_timer.take() {
            cx.clear_timer(timer);
        }
    }

    /// These were streaming before anything was named: each one lingers.
    pub fn release(&mut self, symbols: impl IntoIterator<Item = String>, now: f64) {
        let until = now + LINGER_MS;
        self.until
            .extend(symbols.into_iter().map(|symbol| (symbol, until)));
    }

    /// Streams `symbol` for a while whoever names it. True when it did not stream.
    pub fn hold(&mut self, symbol: &str, now: f64) -> bool {
        let until = now + LINGER_MS;
        if let Some(known) = self.until.get_mut(symbol) {
            *known = known.max(until);
            return false;
        }
        self.until.insert(symbol.to_owned(), until);
        true
    }

    /// Follows the wanted set: growth streams now, a symbol no longer wanted lingers first.
    /// Returns whether the set changed and the symbols that stopped.
    pub fn follow<P>(
        &mut self,
        cx: &mut Cx<'_, P>,
        wanted: HashSet<String>,
    ) -> (bool, Vec<String>) {
        let now = cx.now;
        let mut dropped = Vec::new();
        self.until.retain(|symbol, until| {
            *until = if wanted.contains(symbol) {
                WANTED
            } else {
                until.min(now + LINGER_MS)
            };
            let keep = *until > now;
            if !keep {
                dropped.push(symbol.clone());
            }
            keep
        });
        let mut changed = !dropped.is_empty();
        for symbol in wanted {
            self.until.entry(symbol).or_insert_with(|| {
                changed = true;
                WANTED
            });
        }
        let next = self.until.values().copied().fold(WANTED, f64::min);
        if next < WANTED && self.release_timer.is_none() {
            self.release_timer = Some(cx.set_timer((next - now).max(1.0)));
        }
        (changed, dropped)
    }

    /// Whether `timer` is the next release; the caller then follows its wanted set again.
    pub fn on_timer(&mut self, timer: TimerId) -> bool {
        let ours = self.release_timer == Some(timer);
        if ours {
            self.release_timer = None;
        }
        ours
    }
}

/// A row with a last price an order can be priced from.
pub fn priced(ticker: &Ticker) -> bool {
    ticker.last.is_finite() && ticker.last > 0.0
}

/// The stored last price was seen too long ago to trade on.
pub fn price_is_old(store: &Store, symbol: &str, now: f64) -> bool {
    store
        .reference_seen_at(symbol, StopTriggerType::LastPrice)
        .is_some_and(|seen| now - seen > FRESH_TICKER_MS)
}

/// The refusal when a price an order depends on could not be read again.
pub fn unread(venue: &str, symbol: &str) -> VenueError {
    VenueError::new(format!(
        "Couldn't read the current {symbol} price from {venue}, so the order wasn't sent. Try again."
    ))
    .outcome(Outcome::NotSent)
}

/// Symbols the account cannot go without a live price on, whatever the host reads:
/// open positions and live orders. A row may repeat.
pub fn account_symbols(store: &Store) -> impl Iterator<Item = &str> {
    let held = store
        .positions()
        .iter()
        .filter(|position| position.contracts != 0.0)
        .map(|position| position.symbol.as_str());
    // A filled or cancelled row can linger in the store; only a live order works.
    let working = store
        .orders()
        .iter()
        .filter(|order| !matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled))
        .map(|order| order.symbol.as_str());
    held.chain(working)
}
