//! One exchange's public data, brought by one source and read by every account on it (TEAL-1575).
//!
//! The board holds the newest state alone, never a queue: each account reads what changed since it
//! last looked, so a slow one skips ahead, holds up nobody and costs no memory. Only the source
//! writes. One that ends, however it ends, takes its data with it, and one that is stuck gives no
//! sign of life: an account then counts its prices as old (`PriceSockets`), as it does on a
//! connection of its own.
use safe_cex_engine::model::Interval;
use safe_cex_engine::{PublicBook, PublicCandle, PublicFeedUpdate, PublicTicker};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};
use tokio::sync::watch;
use tokio::time::{Duration, Instant};

/// Candles of one chart kept for an account that did not look for a moment: the running one and
/// those that closed just before.
const CANDLES_KEPT: usize = 4;

/// A source that gave no sign of life for this long is stuck: nothing on the board is current.
pub const SILENT: Duration = Duration::from_secs(45);

/// What one account or all of them need beside the prices, which the source always brings.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Topics {
    pub books: BTreeSet<String>,
    pub candles: BTreeSet<(String, Interval)>,
    /// Coins a page or the account names one by one. Only where an exchange lists too many to stream
    /// them all, as with Bybit's options, does the source need to be told.
    pub named: BTreeSet<String>,
}

/// A row with the count at which it last changed; `None` once it is no longer current.
type Dated<T> = (u64, Option<Arc<T>>);

#[derive(Default)]
struct State {
    /// Raised with every write.
    count: u64,
    /// Raised whenever a source ends or begins: what was read before is void.
    term: u64,
    /// When the source last said that it is alive.
    beat: Option<Instant>,
    tickers: HashMap<String, Dated<PublicTicker>>,
    books: HashMap<String, Dated<PublicBook>>,
    candles: HashMap<(String, Interval), Vec<(u64, PublicCandle)>>,
    /// What each reader needs, by its number.
    wanted: HashMap<u64, Topics>,
    readers: u64,
}

pub struct Board {
    state: Mutex<State>,
    /// Raised with every write and beat.
    news: watch::Sender<u64>,
    /// Raised whenever a reader comes, goes or needs something else.
    asked: watch::Sender<u64>,
}

impl std::fmt::Debug for Board {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Board { .. }")
    }
}

impl Default for Board {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            news: watch::channel(0).0,
            asked: watch::channel(0).0,
        }
    }
}

impl Board {
    /// A panic elsewhere never makes the board unusable: every write leaves it whole.
    fn state(&self) -> MutexGuard<'_, State> {
        (self.state.lock()).unwrap_or_else(|error| error.into_inner())
    }

    /// Takes over from any source before this one, whose later writes are ignored.
    pub fn publisher(self: &Arc<Self>) -> Publisher {
        let mut state = self.state();
        state.void();
        Publisher {
            term: state.term,
            board: self.clone(),
        }
    }

    pub fn reader(self: &Arc<Self>) -> Reader {
        let mut state = self.state();
        state.readers += 1;
        let id = state.readers;
        state.wanted.insert(id, Topics::default());
        drop(state);
        self.asked.send_modify(|count| *count += 1);
        Reader {
            news: self.news.subscribe(),
            board: self.clone(),
            id,
            term: 0,
            seen: 0,
            heard: 0,
            again: false,
            prices: None,
            named: BTreeSet::new(),
        }
    }

    /// How many accounts read it.
    pub fn readers(&self) -> usize {
        self.state().wanted.len()
    }

    /// What its readers need together.
    pub fn wanted(&self) -> Topics {
        let state = self.state();
        let mut all = Topics::default();
        for topics in state.wanted.values() {
            all.books.extend(topics.books.iter().cloned());
            all.candles.extend(topics.candles.iter().cloned());
            all.named.extend(topics.named.iter().cloned());
        }
        all
    }

    /// Changes whenever `readers` or `wanted` may have.
    pub fn asked(&self) -> watch::Receiver<u64> {
        self.asked.subscribe()
    }

    /// When the source now on it last gave a sign of life.
    pub fn beat(&self) -> Option<Instant> {
        self.state().beat
    }
}

impl State {
    fn void(&mut self) {
        self.term += 1;
        self.beat = None;
        self.tickers.clear();
        self.books.clear();
        self.candles.clear();
    }
}

/// The source's right to write. Dropped, however that comes about, its data is void.
pub struct Publisher {
    board: Arc<Board>,
    term: u64,
}

impl Publisher {
    /// Also with an empty update: it says that the source is alive.
    pub fn publish(&self, update: PublicFeedUpdate) {
        let mut guard = self.board.state();
        let state = &mut *guard;
        if state.term != self.term {
            return;
        }
        state.beat = Some(Instant::now());
        state.count += 1;
        let count = state.count;
        for symbol in update.ended_tickers {
            state.tickers.insert(symbol, (count, None));
        }
        for row in update.tickers {
            (state.tickers).insert(row.symbol.clone(), (count, Some(Arc::new(row))));
        }
        for symbol in update.ended_books {
            state.books.insert(symbol, (count, None));
        }
        for book in update.books {
            (state.books).insert(book.symbol.clone(), (count, Some(Arc::new(book))));
        }
        for candle in update.candles {
            let key = (candle.symbol.clone(), candle.interval);
            let kept = state.candles.entry(key).or_default();
            kept.retain(|(_, held)| held.timestamp != candle.timestamp);
            kept.push((count, candle));
            kept.sort_by(|(_, a), (_, b)| a.timestamp.total_cmp(&b.timestamp));
            let over = kept.len().saturating_sub(CANDLES_KEPT);
            kept.drain(..over);
        }
        drop(guard);
        self.board.news.send_modify(|news| *news += 1);
    }

    /// The source streams these no longer, so what it brought of them goes stale from now on.
    pub fn forget(&self, topics: &Topics) {
        let mut state = self.board.state();
        if state.term != self.term {
            return;
        }
        for symbol in &topics.books {
            state.books.remove(symbol);
        }
        for key in &topics.candles {
            state.candles.remove(key);
        }
    }
}

impl Drop for Publisher {
    fn drop(&mut self) {
        let mut state = self.board.state();
        if state.term == self.term {
            state.void();
            drop(state);
            self.board.news.send_modify(|news| *news += 1);
        }
    }
}

/// What an account reads at once.
pub struct Taken {
    pub update: PublicFeedUpdate,
    /// The source gave a sign of life since the last call.
    pub alive: bool,
}

/// One account's place on the board.
pub struct Reader {
    board: Arc<Board>,
    news: watch::Receiver<u64>,
    id: u64,
    term: u64,
    /// The count up to which it has read.
    seen: u64,
    /// The count at the last call, which `read_again` leaves alone.
    heard: u64,
    /// Something is to be read that the source need not have written since.
    again: bool,
    /// The only coins whose prices the account needs; `None` for all.
    prices: Option<HashSet<String>>,
    /// What the board knows as this account's `Topics::named`.
    named: BTreeSet<String>,
}

impl Reader {
    /// Waits until there is something to `take`.
    pub async fn changed(&mut self) {
        if self.news.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }

    /// Everything that changed since the last call; `None` when there is nothing new, or the source
    /// is stuck.
    pub fn take(&mut self) -> Option<Taken> {
        self.news.borrow_and_update();
        let state = self.board.state();
        let ended = state.term != self.term;
        // Every write raises the count and is a sign of life; a source that has ended gives none.
        let alive = state.beat.is_some() && state.count != self.heard;
        let stuck = state.beat.is_some_and(|beat| beat.elapsed() >= SILENT);
        if !ended && (stuck || !alive && !self.again) {
            return None;
        }
        (self.heard, self.again) = (state.count, false);
        if ended {
            (self.term, self.seen) = (state.term, 0);
        }
        let seen = std::mem::replace(&mut self.seen, state.count);
        let mut update = PublicFeedUpdate {
            ended,
            ..Default::default()
        };
        let needs =
            |symbol: &str| (self.prices.as_ref()).is_none_or(|needed| needed.contains(symbol));
        for (symbol, (at, row)) in &state.tickers {
            if *at > seen && needs(symbol) {
                match row {
                    Some(row) => update.tickers.push(PublicTicker::clone(row)),
                    None => update.ended_tickers.push(symbol.clone()),
                }
            }
        }
        let topics = &state.wanted[&self.id];
        for symbol in &topics.books {
            match state.books.get(symbol) {
                Some((at, Some(book))) if *at > seen => update.books.push(PublicBook::clone(book)),
                Some((at, None)) if *at > seen => update.ended_books.push(symbol.clone()),
                _ => {}
            }
        }
        for key in &topics.candles {
            let kept = state.candles.get(key).into_iter().flatten();
            (update.candles).extend(kept.filter(|(at, _)| *at > seen).map(|(_, c)| c.clone()));
        }
        Some(Taken { update, alive })
    }

    /// Everything is read again with the next `take`, for instance after the account's list of
    /// markets changed, as a row of a market it did not know was lost on it, or after it counted the
    /// source as silent.
    pub fn read_again(&mut self) {
        (self.seen, self.again) = (0, true);
        self.news.mark_changed();
    }

    pub fn want_book(&mut self, symbol: &str, wanted: bool) {
        self.want(|topics| {
            if wanted {
                topics.books.insert(symbol.to_owned())
            } else {
                topics.books.remove(symbol)
            }
        });
    }

    pub fn want_candles(&mut self, symbol: &str, interval: Interval, wanted: bool) {
        let key = (symbol.to_owned(), interval);
        self.want(|topics| {
            if wanted {
                topics.candles.insert(key)
            } else {
                topics.candles.remove(&key)
            }
        });
    }

    pub fn name(&mut self, symbols: BTreeSet<String>) {
        if symbols != self.named {
            self.named.clone_from(&symbols);
            self.want(|topics| {
                topics.named = symbols;
                true
            });
        }
    }

    fn want(&mut self, change: impl FnOnce(&mut Topics) -> bool) {
        let changed = (self.board.state().wanted.get_mut(&self.id)).is_some_and(change);
        if changed {
            // Another account may have it on the board already.
            self.read_again();
            self.board.asked.send_modify(|count| *count += 1);
        }
    }

    /// Needs the prices of these coins alone, or of all. Returns those it needed and no longer does:
    /// their last price is not current from now on.
    pub fn want_prices(&mut self, prices: Option<HashSet<String>>) -> Vec<String> {
        if prices == self.prices {
            return Vec::new();
        }
        let dropped = match &prices {
            None => Vec::new(),
            Some(needed) => {
                let state = self.board.state();
                let had = |symbol: &&String| {
                    (self.prices.as_ref()).is_none_or(|before| before.contains(*symbol))
                };
                (state.tickers.keys().filter(had))
                    .filter(|symbol| !needed.contains(*symbol))
                    .cloned()
                    .collect()
            }
        };
        self.prices = prices;
        self.read_again();
        dropped
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.board.state().wanted.remove(&self.id);
        self.board.asked.send_modify(|count| *count += 1);
    }
}

#[cfg(test)]
#[path = "shared_feed_tests.rs"]
mod tests;
