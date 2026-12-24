//! Linear, inverse and spot tickers stream by interest once the host names one
//! (TEAL-943). Until `SetTickerInterest` arrives every listed ticker streams. A named
//! set streams beside every symbol the account holds, works or has a book, candles or
//! trades open on. The other rows are read over REST every 30 s, so a reader nobody
//! declared sees a price at most that old, never one frozen at startup. Hyro keeps its
//! own capped set, and options keep theirs (`option_stream.rs`).
use crate::wire::TickerRow;
use crate::{BybitLinear, Category, Pending, Query, Rest, Then, Variant};
use safe_cex_engine::log::code;
use safe_cex_engine::model::{StopTriggerType, Ticker};
use safe_cex_engine::protective_amend::FRESH_TICKER_MS;
use safe_cex_engine::request_context::{Context, Policy};
use safe_cex_engine::ticker_interest::{TickerInterest, account_symbols};
use safe_cex_engine::{Cx, ErrorKind, Level, Outcome, Response, Store, TimerId, VenueError};
use std::collections::{HashMap, HashSet};

/// A released ticker keeps streaming this long, so a list opened and closed, or an
/// order replaced, costs no unsubscribe and resubscribe.
const LINGER_MS: f64 = 30_000.0;
/// How often the tickers that do not stream are read.
const REFRESH_MS: f64 = 30_000.0;
const WANTED: f64 = f64::INFINITY;

const PRICE_READ_TIMEOUT_MS: u32 = 5_000;

/// One price read in flight.
pub struct Read {
    context: Context,
    symbol: String,
}

/// `symbol`'s own row of a one-symbol ticker read.
pub(crate) fn ticker_row<T>(
    response: &Response<'_>,
    symbol: &str,
    map: impl FnOnce(&TickerRow<'_>) -> T,
) -> Option<T> {
    if crate::venue_error(response).is_some() {
        return None;
    }
    let row = crate::account::raw_first_row(response.body)?;
    let row: TickerRow<'_> = serde_json::from_str(&row).ok()?;
    (row.symbol == symbol).then(|| map(&row))
}

pub(crate) fn unread(symbol: &str) -> VenueError {
    VenueError::new(format!(
        "Couldn't read the current {symbol} price from Bybit, so the order wasn't sent. Try again."
    ))
    .outcome(Outcome::NotSent)
}

#[derive(Default)]
pub(crate) struct State {
    interest: TickerInterest,
    /// An interest was named at least once, so a row may have missed its stream since.
    narrowed: bool,
    /// Released symbols. The engine may not have unsubscribed one yet when it returns.
    dropped: HashSet<String>,
    /// The streamed symbols under a named interest and when each one stops: `WANTED`
    /// until it is released.
    streamed: HashMap<String, f64>,
    release_timer: Option<TimerId>,
    refresh_timer: Option<TimerId>,
}

impl State {
    fn named(&self) -> Option<&[String]> {
        match &self.interest {
            TickerInterest::All => None,
            TickerInterest::Symbols(symbols) => Some(symbols),
        }
    }
}

fn priced(ticker: &Ticker) -> bool {
    ticker.last.is_finite() && ticker.last > 0.0
}

impl BybitLinear {
    /// Whether this non-option ticker is in the desired stream set.
    pub(crate) fn ticker_streams(&self, symbol: &str) -> bool {
        self.ticker_interest.named().is_none() || self.ticker_interest.streamed.contains_key(symbol)
    }

    fn ticker_interest_named(&self) -> bool {
        self.ticker_interest.named().is_some()
    }

    /// Whether a stored price can be a refresh old. Opening every market again does not
    /// end this: hundreds of subscribes are paced.
    pub(crate) fn tickers_narrowed(&self) -> bool {
        self.ticker_interest.narrowed
    }

    /// The stored price is not from this socket's stream, so it may be a refresh old.
    pub(crate) fn ticker_unstreamed(&self, symbol: &str) -> bool {
        let category = self.category_for(symbol);
        // Options keep their own streams.
        if !self.tickers_narrowed() || category == Category::Option {
            return false;
        }
        let public = if category == self.category {
            Some(&self.public)
        } else {
            let mut products = self.products.iter();
            products
                .find(|product| product.category == category)
                .map(|product| &product.public)
        };
        public.is_some_and(|public| !public.heard_tickers.contains(symbol))
    }

    pub(crate) fn set_ticker_interest(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        interest: TickerInterest,
    ) {
        if self.variant.is_hyro() || interest == self.ticker_interest.interest {
            return;
        }
        let was_all = self.ticker_interest.named().is_none();
        self.ticker_interest.interest = interest;
        self.ticker_interest.narrowed |= self.ticker_interest_named();
        // A frame-fed engine streams nothing; it only prices its orders by this.
        if cx.frame_fed() {
            return;
        }
        if self.ticker_interest_named() {
            if was_all {
                self.release_every_ticker(cx);
                self.arm_ticker_refresh(cx);
            }
            self.sync_ticker_streams(cx);
            return;
        }
        self.ticker_interest.streamed.clear();
        for timer in [
            self.ticker_interest.release_timer.take(),
            self.ticker_interest.refresh_timer.take(),
        ]
        .into_iter()
        .flatten()
        {
            cx.clear_timer(timer);
        }
        self.sync_ticker_feeds(cx);
        // Hundreds of subscribes are paced; the opened list is priced by one read first.
        self.refresh_unstreamed_tickers(cx);
    }

    /// The stored price is old and nothing streams it.
    pub(crate) fn ticker_stale(&self, store: &Store, symbol: &str, now: f64) -> bool {
        self.ticker_unstreamed(symbol)
            && store
                .reference_seen_at(symbol, StopTriggerType::LastPrice)
                .is_some_and(|seen| now - seen > FRESH_TICKER_MS)
    }

    pub(crate) fn stale_tickers(&self, store: &Store, now: f64) -> Vec<String> {
        if !self.tickers_narrowed() {
            return Vec::new();
        }
        let rows = store.tickers().iter().map(|ticker| &ticker.symbol);
        rows.filter(|symbol| self.ticker_stale(store, symbol, now))
            .cloned()
            .collect()
    }

    /// An algo prices an order on `symbol` next. The symbol also streams for a while, so
    /// what follows (a wait, a re-quote) sees every tick.
    pub(crate) fn read_ticker(&mut self, cx: &mut Cx<'_, Pending>, symbol: String) {
        let policy = Policy {
            timeout_ms: PRICE_READ_TIMEOUT_MS,
            ..crate::policy::read_policy()
        };
        // The engine owns an initial admission refusal.
        let Ok(context) = cx.admit_http_command(policy) else {
            return;
        };
        if !self.ticker_stale(cx.store, &symbol, cx.now) {
            let _ = cx.done_context(&context, "null".into());
            return;
        }
        self.stream_for_a_while(cx, &symbol);
        self.select_category(self.category_for(&symbol));
        let query = Query::new()
            .str("category", self.paths.category)
            .str("symbol", &symbol);
        let read = Read {
            context: context.clone(),
            symbol,
        };
        let rest = Rest::get("/v5/market/tickers", query);
        self.queue_read(cx, context, rest, Then::TickerRead(read));
    }

    fn stream_for_a_while(&mut self, cx: &mut Cx<'_, Pending>, symbol: &str) {
        if !self.ticker_interest_named() || cx.frame_fed() {
            return;
        }
        let until = cx.now + LINGER_MS;
        let streamed = &mut self.ticker_interest.streamed;
        if let Some(known) = streamed.get_mut(symbol) {
            *known = known.max(until);
            return;
        }
        streamed.insert(symbol.to_owned(), until);
        self.sync_ticker_feeds(cx);
        self.sync_ticker_streams(cx);
    }

    /// `None`: the read got no answer.
    pub(crate) fn on_ticker_read(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        read: Read,
        response: Option<&Response<'_>>,
    ) {
        let Read { context, symbol } = read;
        self.select_category(self.category_for(&symbol));
        let inverse = self.variant == Variant::Linear && self.category == Category::Inverse;
        let ticker = response
            .and_then(|response| {
                ticker_row(response, &symbol, |row| {
                    crate::ticker_as_streamed(row, inverse)
                })
            })
            .filter(priced)
            .and_then(|ticker| self.listed_ticker(cx.store, ticker));
        // The stream may have answered while the read was out, and is newer.
        if !self.public.heard_tickers.contains(&symbol) {
            let Some(ticker) = ticker else {
                let _ = cx.fail_context(&context, unread(&symbol).kind(ErrorKind::Network));
                return;
            };
            cx.store.read_ticker(ticker);
        }
        let _ = cx.done_context(&context, "null".into());
    }

    /// Every ticker was streaming: each one lingers before the named set takes over.
    fn release_every_ticker(&mut self, cx: &Cx<'_, Pending>) {
        let until = cx.now + LINGER_MS;
        let selected = self.category;
        for category in self.ticker_categories() {
            self.select_category(category);
            if !self.public.open {
                continue;
            }
            let released: Vec<String> = cx
                .store
                .markets()
                .iter()
                .filter(|market| self.owns_symbol(&market.symbol))
                .map(|market| market.symbol.clone())
                .collect();
            let streamed = &mut self.ticker_interest.streamed;
            streamed.extend(released.into_iter().map(|symbol| (symbol, until)));
        }
        self.select_category(selected);
    }

    fn ticker_categories(&self) -> Vec<Category> {
        let mut categories = self.categories();
        categories.retain(|category| *category != Category::Option);
        categories
    }

    /// What the host named, what the account cannot go without, and each feed's anchor.
    fn wanted_tickers(&mut self, cx: &Cx<'_, Pending>) -> HashSet<String> {
        let mut wanted = self.read_tickers(cx);
        let selected = self.category;
        for category in self.ticker_categories() {
            self.select_category(category);
            let listed = |symbol: &str| {
                self.category_for(symbol) == category && cx.store.market(symbol).is_some()
            };
            if !wanted.iter().any(|symbol| listed(symbol)) {
                continue;
            }
            let known = self.public.ticker_anchor.as_ref();
            let anchor = known.filter(|symbol| listed(symbol)).cloned().or_else(|| {
                let rows = cx.store.tickers().iter().filter(|row| listed(&row.symbol));
                rows.max_by(|a, b| a.quote_volume.total_cmp(&b.quote_volume))
                    .map(|row| row.symbol.clone())
            });
            if let Some(anchor) = anchor {
                wanted.insert(anchor.clone());
                self.public.ticker_anchor = Some(anchor);
            }
        }
        self.select_category(selected);
        wanted
    }

    fn read_tickers(&self, cx: &Cx<'_, Pending>) -> HashSet<String> {
        let named = self.ticker_interest.named().unwrap_or_default();
        named
            .iter()
            .chain(self.books.keys())
            .chain(self.candles.keys().map(|(symbol, _)| symbol))
            .chain(self.trade_subscribers.keys())
            .map(String::as_str)
            .chain(account_symbols(cx.store))
            .filter(|symbol| self.category_for(symbol) != Category::Option)
            .map(str::to_owned)
            .collect()
    }

    /// Follows the named set, the account and open feeds. Growth subscribes now; a
    /// symbol no longer wanted lingers first.
    pub(crate) fn sync_ticker_streams(&mut self, cx: &mut Cx<'_, Pending>) {
        if !self.ticker_interest_named() || cx.frame_fed() {
            return;
        }
        let wanted = self.wanted_tickers(cx);
        let State {
            streamed, dropped, ..
        } = &mut self.ticker_interest;
        let mut changed = false;
        for (symbol, until) in streamed.iter_mut() {
            if wanted.contains(symbol) {
                *until = WANTED;
            } else {
                *until = until.min(cx.now + LINGER_MS);
            }
        }
        streamed.retain(|symbol, until| {
            let keep = *until > cx.now;
            if !keep {
                changed = true;
                dropped.insert(symbol.clone());
            }
            keep
        });
        for symbol in wanted {
            streamed.entry(symbol).or_insert_with(|| {
                changed = true;
                WANTED
            });
        }
        let next = streamed.values().copied().fold(WANTED, f64::min);
        if next < WANTED && self.ticker_interest.release_timer.is_none() {
            self.ticker_interest.release_timer = Some(cx.set_timer((next - cx.now).max(1.0)));
        }
        if changed {
            self.sync_ticker_feeds(cx);
        }
    }

    fn sync_ticker_feeds(&mut self, cx: &mut Cx<'_, Pending>) {
        let selected = self.category;
        for category in self.ticker_categories() {
            self.select_category(category);
            if let Some(symbols) = self
                .ticker_interest
                .named()
                .map(|_| &self.ticker_interest.streamed)
            {
                // A resubscribed ticker starts again from its own snapshot.
                let public = &mut self.public;
                public
                    .heard_tickers
                    .retain(|symbol| symbols.contains_key(symbol));
                public
                    .ticker_references
                    .retain(|symbol, _| symbols.contains_key(symbol));
            }
            self.sync_public_interests(cx);
            self.resubscribe_returned(cx);
        }
        self.select_category(selected);
    }

    /// A symbol wanted again before its unsubscribe went out would get no new snapshot, and
    /// its released row nothing to build on. The engine unsubscribes only what still streams.
    fn resubscribe_returned(&mut self, cx: &mut Cx<'_, Pending>) {
        let live = self.public.open && !self.public.tickers_capped;
        let Some(feed) = self.public.feed.filter(|_| live) else {
            return;
        };
        let mut topics = self.ticker_topics(cx);
        topics.retain(|topic| {
            !self.public.refused_topics.contains(topic)
                && topic
                    .strip_prefix("tickers.")
                    .is_some_and(|symbol| self.ticker_interest.dropped.remove(symbol))
        });
        if !topics.is_empty()
            && let Err(error) = cx.repair_socket_interests(feed, topics)
        {
            self.socket_failed(cx, error);
        }
    }

    pub(crate) fn on_ticker_interest_timer(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        timer: TimerId,
    ) -> bool {
        if self.ticker_interest.release_timer == Some(timer) {
            self.ticker_interest.release_timer = None;
            self.sync_ticker_streams(cx);
            return true;
        }
        if self.ticker_interest.refresh_timer == Some(timer) {
            self.refresh_unstreamed_tickers(cx);
            self.arm_ticker_refresh(cx);
            return true;
        }
        false
    }

    fn arm_ticker_refresh(&mut self, cx: &mut Cx<'_, Pending>) {
        self.ticker_interest.refresh_timer = Some(cx.set_poll_timer(REFRESH_MS));
    }

    /// One read per category with a listed ticker the stream has not delivered.
    fn refresh_unstreamed_tickers(&mut self, cx: &mut Cx<'_, Pending>) {
        if !self.tickers_ready || cx.now < self.discovery_paused_until {
            return;
        }
        let selected = self.category;
        for category in self.ticker_categories() {
            self.select_category(category);
            let missing = cx.store.markets().iter().any(|market| {
                self.owns_symbol(&market.symbol)
                    && !self.public.heard_tickers.contains(&market.symbol)
            });
            if missing && self.public.refreshing_tickers.is_none() {
                self.public.refreshing_tickers = Some(cx.now);
                let query = Query::new().str("category", self.paths.category);
                self.send_discovery(
                    cx,
                    Rest::get("/v5/market/tickers", query).streamed(),
                    Then::TickerRefresh(Vec::new()),
                );
            }
        }
        self.select_category(selected);
    }

    pub(crate) fn on_ticker_refresh(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        tickers: Vec<Ticker>,
        failure: Option<String>,
    ) {
        let sent_at = self.public.refreshing_tickers.take();
        if let Some(error) = failure {
            cx.notice(
                Level::Warn,
                code::REQUEST_FAILED,
                format!("Failed to refresh Bybit tickers: {error}"),
            );
            return;
        }
        for ticker in tickers {
            // The stream has answered since the read went out, and is newer. A row without a
            // price keeps the stored one.
            if self.public.heard_tickers.contains(&ticker.symbol) || !priced(&ticker) {
                continue;
            }
            // So has an algo's own read of this one price.
            let last = StopTriggerType::LastPrice;
            let seen = cx.store.reference_seen_at(&ticker.symbol, last);
            if seen
                .zip(sent_at)
                .is_some_and(|(seen, sent_at)| seen >= sent_at)
            {
                continue;
            }
            if let Some(ticker) = self.listed_ticker(cx.store, ticker) {
                cx.store.show_ticker(ticker);
            }
        }
    }

    /// A stream snapshot: from here the stream owns this row until it is released.
    pub(crate) fn note_ticker_heard(&mut self, cx: &mut Cx<'_, Pending>, symbol: &str) {
        // A frame already in flight when its topic was dropped owns nothing.
        if self.public.heard_tickers.contains(symbol) || !self.ticker_streams(symbol) {
            return;
        }
        self.public.heard_tickers.insert(symbol.to_owned());
        if self.tickers_narrowed() {
            self.reclassify_unpriced_tpsl(cx, Some(symbol));
        }
    }
}
