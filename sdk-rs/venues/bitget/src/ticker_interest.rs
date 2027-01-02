//! Tickers stream by interest once the host names one (TEAL-943). Bitget pushes a full row
//! about nine times a second for every subscribed symbol, quiet or busy, so all 922 USDT
//! markets cost some 300 MB a minute. Until `SetTickerInterest` arrives they all stream, as
//! before. Then only what the host named, what the account holds or works, and symbols with
//! an open book or candles do; every other row comes from the bulk read. Unlike Bybit, an open
//! list of every market does not stream them all: the bulk read runs faster instead.
use crate::wire::{Envelope, TickerField, TickerRow};
use crate::{BitgetFutures, CHANNEL, Discovered, Pending, paths, read_policy, update_ticker};
use safe_cex_engine::json::ArrayAt;
use safe_cex_engine::log::code;
use safe_cex_engine::model::Ticker;
use safe_cex_engine::request_context::{Context, Policy, Scope};
use safe_cex_engine::ticker_interest::{
    StreamedTickers, TickerInterest, account_symbols, price_is_old, priced, unread,
};
use safe_cex_engine::{Cx, ErrorKind, Level, Method, Response, Store, TimerId, VenueError};
use std::collections::{BTreeSet, HashSet};

/// How often the rows that do not stream are read, and while a list of every market is open.
const REFRESH_MS: f64 = 5_000.0;
const OPEN_LIST_REFRESH_MS: f64 = 2_000.0;
/// Failed bulk reads space out up to this.
const REFRESH_BACKOFF_MS: f64 = 60_000.0;
/// Topic changes inside this window go out together, as one difference per socket.
const TOPIC_GAP_MS: f64 = 3_000.0;
/// Bitget documents 240 subscription requests an hour on one connection, counting messages,
/// not channels. Tickers stay under it: this many at once, then a steady refill.
const TOPIC_BURST: f64 = 120.0;
const TOPICS_PER_MS: f64 = 100.0 / 3_600_000.0;
/// The last of a socket's allowance is kept for symbols the account holds or works.
const TOPIC_RESERVE: f64 = 20.0;
const PRICE_READ_TIMEOUT_MS: u32 = 5_000;

/// One price read in flight for an algo.
pub struct Read {
    context: Context,
    symbol: String,
}

/// Ticker messages one connection may still send.
struct Allowance {
    left: f64,
    at: f64,
}

impl Default for Allowance {
    fn default() -> Self {
        Self {
            left: TOPIC_BURST,
            at: 0.0,
        }
    }
}

impl Allowance {
    fn left(&self, now: f64) -> f64 {
        (self.left + (now - self.at).max(0.0) * TOPICS_PER_MS).min(TOPIC_BURST)
    }

    fn spend(&mut self, messages: usize, now: f64) {
        self.left = self.left(now) - messages as f64;
        self.at = now;
    }

    /// How long until `needed` messages may go out.
    fn wait(&self, needed: f64, now: f64) -> f64 {
        ((needed - self.left(now)) / TOPICS_PER_MS).max(1.0)
    }
}

#[derive(Default)]
pub(crate) struct State {
    /// `None` until a host names one: every ticker streams.
    interest: Option<TickerInterest>,
    streamed: StreamedTickers,
    /// Ticker topics sent on each public socket since it opened.
    subscribed: [HashSet<String>; 3],
    allowance: [Allowance; 3],
    /// Rows this stream has delivered since they were subscribed, by market index.
    heard: Vec<bool>,
    topics_sent_at: Option<f64>,
    topics_timer: Option<TimerId>,
    /// A change is waiting for its socket's allowance.
    postponed: bool,
    refresh_timer: Option<TimerId>,
    refresh_sent_at: Option<f64>,
    refreshing: bool,
    failures: u32,
}

impl State {
    fn all(&self) -> bool {
        matches!(self.interest, Some(TickerInterest::All(_)))
    }

    fn named(&self) -> &[String] {
        match &self.interest {
            Some(TickerInterest::All(symbols) | TickerInterest::Symbols(symbols)) => symbols,
            None => &[],
        }
    }

    fn heard(&self, market: u32) -> bool {
        self.heard.get(market as usize).copied().unwrap_or(false)
    }

    /// The stream delivered this row. A frame in flight when its topic was dropped owns nothing.
    pub(crate) fn note_heard(&mut self, market: u32, socket: usize, symbol: &str) {
        if self.heard(market) || !self.subscribed[socket].contains(symbol) {
            return;
        }
        let market = market as usize;
        if self.heard.len() <= market {
            self.heard.resize(market + 1, false);
        }
        self.heard[market] = true;
    }

    fn forget(&mut self, store: &Store, symbol: &str) {
        if let Some(heard) = store
            .market_index(symbol)
            .and_then(|market| self.heard.get_mut(market as usize))
        {
            *heard = false;
        }
    }

    /// Socket `index` closed; what it carried is no longer live.
    pub(crate) fn closed(&mut self, store: &Store, index: usize) {
        for symbol in std::mem::take(&mut self.subscribed[index]) {
            self.forget(store, &symbol);
        }
    }

    /// Socket `index` opened and was sent this many messages.
    pub(crate) fn opened(&mut self, index: usize, messages: usize, now: f64) {
        self.allowance[index] = Allowance::default();
        self.allowance[index].spend(messages, now);
    }

    /// A refused topic is sent again with the next change, not on its own.
    pub(crate) fn retry(&mut self, symbol: &str) {
        for subscribed in &mut self.subscribed {
            subscribed.remove(symbol);
        }
    }

    fn refresh_ms(&self) -> f64 {
        let every = if self.all() {
            OPEN_LIST_REFRESH_MS
        } else {
            REFRESH_MS
        };
        (every * f64::from(1u32 << self.failures.min(5))).min(REFRESH_BACKOFF_MS)
    }
}

impl BitgetFutures {
    pub(crate) fn tickers_narrowed(&self, cx: &Cx<'_, Pending>) -> bool {
        self.ticker_interest.interest.is_some() && !cx.frame_fed()
    }

    pub(crate) fn set_ticker_interest(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        interest: TickerInterest,
    ) {
        if self.ticker_interest.interest.as_ref() == Some(&interest) {
            return;
        }
        let first = self.ticker_interest.interest.replace(interest).is_none();
        // A frame-fed engine streams nothing; it only prices its orders by this.
        if cx.frame_fed() {
            return;
        }
        if first {
            let streaming = self.ticker_interest.subscribed.iter().flatten().cloned();
            let streaming: Vec<_> = streaming.collect();
            self.ticker_interest.streamed.release(streaming, cx.now);
        }
        self.sync_ticker_streams(cx);
        self.schedule_ticker_refresh(cx);
    }

    /// What a frame-fed engine may take as live; `None` while every ticker streams.
    pub(crate) fn streamed_tickers<'a>(&self, store: &'a Store) -> Option<BTreeSet<&'a str>> {
        self.ticker_interest.interest.as_ref()?;
        let markets = store.markets().iter().zip(&self.ticker_interest.heard);
        let heard = markets.filter(|(_, heard)| **heard);
        Some(heard.map(|(market, _)| market.symbol.as_str()).collect())
    }

    /// The stored price is old and nothing streams it.
    pub(crate) fn ticker_stale(&self, store: &Store, symbol: &str, now: f64) -> bool {
        let streams = store.source_streams(symbol).or_else(|| {
            self.ticker_interest.interest.as_ref()?;
            let market = store.market_index(symbol)?;
            Some(self.ticker_interest.heard(market))
        });
        streams == Some(false) && price_is_old(store, symbol, now)
    }

    /// What the host named and what the account cannot go without.
    fn wanted_tickers(&self, store: &Store) -> HashSet<String> {
        let named = self.ticker_interest.named().iter();
        named
            .chain(self.books.keys())
            .chain(self.candles.keys().map(|(symbol, _)| symbol))
            .map(String::as_str)
            .chain(account_symbols(store))
            .filter(|symbol| store.market_index(symbol).is_some())
            .map(str::to_owned)
            .collect()
    }

    /// Follows the named set, the account and open feeds.
    pub(crate) fn sync_ticker_streams(&mut self, cx: &mut Cx<'_, Pending>) {
        if !self.tickers_narrowed(cx) {
            return;
        }
        let wanted = self.wanted_tickers(cx.store);
        let (changed, dropped) = self.ticker_interest.streamed.follow(cx, wanted);
        for symbol in &dropped {
            cx.store.stop_quote(symbol);
        }
        // A postponed symbol the account now holds need not wait.
        if changed || self.ticker_interest.postponed {
            self.sync_ticker_topics(cx);
        }
    }

    /// The tickers socket `index` should carry: every third market while all stream. By interest,
    /// new ones only go on the sockets without books and candles, whose subscribes then never
    /// wait behind a ticker; one already streaming stays where it is.
    fn socket_tickers(&self, cx: &Cx<'_, Pending>, index: usize) -> HashSet<String> {
        let every = !self.tickers_narrowed(cx);
        let interest = &self.ticker_interest;
        cx.store
            .markets()
            .iter()
            .enumerate()
            .filter(|(market, row)| {
                if every {
                    return market % 3 == index;
                }
                interest.streamed.contains(&row.symbol)
                    && match self.ticker_socket(&row.symbol) {
                        Some(carrier) => carrier == index,
                        None => 1 + market % 2 == index,
                    }
            })
            .map(|(_, row)| row.symbol.clone())
            .collect()
    }

    /// Every ticker topic a socket subscribes as it opens. Called before it is marked open.
    pub(crate) fn opened_tickers(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        index: usize,
    ) -> Vec<(String, String)> {
        self.sync_ticker_streams(cx);
        let tickers = self.socket_tickers(cx, index);
        self.ticker_interest.subscribed[index] = tickers;
        cx.store
            .markets()
            .iter()
            .filter(|row| self.ticker_interest.subscribed[index].contains(&row.symbol))
            .map(|row| ticker_topic(row.symbol.clone()))
            .collect()
    }

    /// Whether a refused ticker topic is still wanted, and the socket that carries it.
    pub(crate) fn ticker_socket(&self, symbol: &str) -> Option<usize> {
        let subscribed = &self.ticker_interest.subscribed;
        (0..subscribed.len()).find(|index| subscribed[*index].contains(symbol))
    }

    /// Sends each open socket the difference, at most once per `TOPIC_GAP_MS` and within its
    /// allowance. What has to wait is not `heard`, so it shows the bulk row and counts as old.
    pub(crate) fn sync_ticker_topics(&mut self, cx: &mut Cx<'_, Pending>) {
        if let Some(timer) = self.ticker_interest.topics_timer.take() {
            cx.clear_timer(timer);
        }
        let due = self
            .ticker_interest
            .topics_sent_at
            .map(|at| at + TOPIC_GAP_MS);
        if let Some(due) = due.filter(|due| *due > cx.now) {
            self.ticker_interest.topics_timer = Some(cx.set_timer(due - cx.now));
            return;
        }
        let mut wait = f64::INFINITY;
        for index in 0..self.ticker_interest.subscribed.len() {
            let connection = &self.sockets[index];
            let Some(socket) = connection.socket.filter(|_| connection.open) else {
                continue;
            };
            let next = self.socket_tickers(cx, index);
            let known = &self.ticker_interest.subscribed[index];
            let mut dropped: Vec<_> = known.difference(&next).cloned().collect();
            let mut added: Vec<_> = next.difference(known).cloned().collect();
            if dropped.is_empty() && added.is_empty() {
                continue;
            }
            let allowance = &self.ticker_interest.allowance[index];
            let left = allowance.left(cx.now);
            if left < TOPIC_RESERVE + 1.0 {
                wait = wait.min(allowance.wait(TOPIC_RESERVE + 1.0, cx.now));
                let account: HashSet<_> = account_symbols(cx.store).collect();
                added.retain(|symbol| account.contains(symbol.as_str()));
                dropped.clear();
                if left < 1.0 && !added.is_empty() {
                    wait = wait.min(allowance.wait(1.0, cx.now));
                    added.clear();
                }
            }
            let mut sent = 0;
            for symbol in &dropped {
                self.ticker_interest.subscribed[index].remove(symbol);
                self.ticker_interest.forget(cx.store, symbol);
            }
            self.ticker_interest.subscribed[index].extend(added.iter().cloned());
            for (op, symbols) in [("unsubscribe", &mut dropped), ("subscribe", &mut added)] {
                if symbols.is_empty() {
                    continue;
                }
                symbols.sort_unstable();
                let topics: Vec<_> = symbols.drain(..).map(ticker_topic).collect();
                sent += self.send_topics(cx, socket, op, &topics);
            }
            if sent > 0 {
                self.ticker_interest.allowance[index].spend(sent, cx.now);
                self.ticker_interest.topics_sent_at = Some(cx.now);
            }
        }
        self.ticker_interest.postponed = wait.is_finite();
        if wait.is_finite() {
            self.ticker_interest.topics_timer = Some(cx.set_timer(wait));
        }
    }

    pub(crate) fn on_ticker_interest_timer(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        timer: TimerId,
    ) -> bool {
        if self.ticker_interest.streamed.on_timer(timer) {
            self.sync_ticker_streams(cx);
            return true;
        }
        if self.ticker_interest.topics_timer == Some(timer) {
            self.ticker_interest.topics_timer = None;
            self.sync_ticker_topics(cx);
            return true;
        }
        if self.ticker_interest.refresh_timer == Some(timer) {
            self.ticker_interest.refresh_timer = None;
            self.schedule_ticker_refresh(cx);
            return true;
        }
        false
    }

    /// Sends a bulk read that is due, and wakes again for the next one.
    fn schedule_ticker_refresh(&mut self, cx: &mut Cx<'_, Pending>) {
        // A public engine that names nothing at all has no reader: a candle or book source.
        let unread = self.options.public_data_only
            && !self.ticker_interest.all()
            && self.ticker_interest.named().is_empty();
        if unread || !self.tickers_narrowed(cx) {
            if let Some(timer) = self.ticker_interest.refresh_timer.take() {
                cx.clear_timer(timer);
            }
            return;
        }
        let every = self.ticker_interest.refresh_ms();
        let due = self
            .ticker_interest
            .refresh_sent_at
            .map_or(cx.now, |at| at + every);
        let mut wait = due - cx.now;
        if wait <= 0.0 {
            self.refresh_tickers(cx);
            wait = every;
        }
        let next = cx.set_poll_timer(wait);
        if let Some(timer) = self.ticker_interest.refresh_timer.replace(next) {
            cx.clear_timer(timer);
        }
    }

    fn refresh_tickers(&mut self, cx: &mut Cx<'_, Pending>) {
        // The first bulk read has not answered, or every row streams.
        let unheard = |market: usize| !self.ticker_interest.heard(market as u32);
        if self.ticker_interest.refreshing
            || cx.store.tickers().is_empty()
            || !(0..cx.store.markets().len()).any(unheard)
        {
            return;
        }
        let Ok(context) = Cx::http_context(cx, Scope::Background, read_policy(None)) else {
            self.ticker_interest.failures += 1;
            return;
        };
        self.ticker_interest.refreshing = true;
        self.ticker_interest.refresh_sent_at = Some(cx.now);
        let url = format!(
            "{}{}?productType={}",
            paths::REST,
            paths::TICKERS,
            self.product()
        );
        let pending = Pending::Discovery {
            context: context.clone(),
            rows: Discovered::Refresh {
                sent_at: cx.now,
                rows: Vec::new(),
            },
        };
        match cx.request_managed_with_headers(
            context,
            None,
            Method::Get,
            url,
            CHANNEL,
            None,
            pending,
        ) {
            Ok(id) => cx.stream_response(id, ArrayAt::Envelope(&[&["data"]])),
            Err((pending, reason)) => {
                self.discovery_failed(cx, &pending, reason.read_venue_error())
            }
        }
    }

    /// A row the stream delivers is skipped: the stream is newer.
    pub(crate) fn refreshed_row(&self, cx: &Cx<'_, Pending>, item: &str) -> Option<Ticker> {
        let row: TickerRow<'_> = serde_json::from_str(item).ok()?;
        let market = cx.store.market_index(&row.symbol)?;
        if self.ticker_interest.heard(market) {
            return None;
        }
        read_row(cx, &row)
    }

    /// Bulk rows are shown, not traded on: an order reads its own price.
    pub(crate) fn on_ticker_refresh(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        sent_at: f64,
        rows: Vec<Ticker>,
    ) {
        self.ticker_interest.refreshing = false;
        if std::mem::take(&mut self.ticker_interest.failures) > 0 {
            self.schedule_ticker_refresh(cx);
        }
        for ticker in rows {
            // The stream or a single price read answered since this read went out.
            let last = safe_cex_engine::model::StopTriggerType::LastPrice;
            let seen = cx.store.reference_seen_at(&ticker.symbol, last);
            if seen.is_none_or(|seen| seen < sent_at) {
                cx.store.show_ticker(ticker);
            }
        }
    }

    pub(crate) fn ticker_refresh_failed(&mut self, cx: &mut Cx<'_, Pending>, error: &VenueError) {
        self.ticker_interest.refreshing = false;
        self.ticker_interest.failures += 1;
        // Once per outage; the next read is spaced out.
        if self.ticker_interest.failures == 1 {
            cx.notice(
                Level::Warn,
                code::REQUEST_FAILED,
                format!("Failed to refresh Bitget tickers: {}", error.message),
            );
        }
        self.schedule_ticker_refresh(cx);
    }

    /// An algo prices an order on `symbol` next. The symbol also streams for a while, so
    /// what follows (a wait, a re-quote) sees every tick.
    pub(crate) fn read_ticker(&mut self, cx: &mut Cx<'_, Pending>, symbol: String) {
        let policy = Policy {
            timeout_ms: PRICE_READ_TIMEOUT_MS,
            ..read_policy(None)
        };
        // The engine owns an initial admission refusal.
        let Ok(context) = cx.admit_http_command(policy) else {
            return;
        };
        // The stream that brought a streamed symbol's price may have ended (TEAL-1577).
        if !self.ticker_stale(cx.store, &symbol, cx.now) && !cx.store.awaits_quote(&symbol) {
            let _ = cx.done_context(&context, "null".into());
            return;
        }
        if !cx.frame_fed() && self.ticker_interest.streamed.hold(&symbol, cx.now) {
            self.sync_ticker_topics(cx);
        }
        let url = format!("{}{}", paths::REST, self.ticker_path(&symbol));
        let pending = Pending::TickerRead(Read {
            context: context.clone(),
            symbol,
        });
        if let Err((Pending::TickerRead(read), _)) =
            cx.request_managed_with_headers(context, None, Method::Get, url, CHANNEL, None, pending)
        {
            self.on_ticker_read(cx, read, None);
        }
    }

    pub(crate) fn ticker_path(&self, symbol: &str) -> String {
        format!(
            "{}?symbol={}&productType={}",
            paths::TICKER,
            crate::sign::encode(symbol),
            self.product()
        )
    }

    /// `None`: the read got no answer.
    pub(crate) fn on_ticker_read(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        read: Read,
        response: Option<&Response<'_>>,
    ) {
        let Read { context, symbol } = read;
        let stream_is_newer = !cx.store.awaits_quote(&symbol);
        if self.store_read_price(cx, &symbol, response, stream_is_newer) {
            let _ = cx.done_context(&context, "null".into());
        } else {
            let error = unread("Bitget", &symbol).kind(ErrorKind::Network);
            let _ = cx.fail_context(&context, error);
        }
    }

    /// Takes a one-symbol answer into the store. False when nothing current prices `symbol`.
    /// `stream_is_newer`: a symbol the stream brings keeps the stream's price.
    pub(crate) fn store_read_price(
        &self,
        cx: &mut Cx<'_, Pending>,
        symbol: &str,
        response: Option<&Response<'_>>,
        stream_is_newer: bool,
    ) -> bool {
        // The stream may have answered while the read was out, and is newer.
        let market = cx.store.market_index(symbol);
        if stream_is_newer && market.is_some_and(|market| self.ticker_interest.heard(market)) {
            return true;
        }
        let ticker = response
            .filter(|response| response.status == 200)
            .and_then(|response| {
                let rows = serde_json::from_str::<Envelope<Vec<TickerRow<'_>>>>(response.body);
                let rows = rows.ok()?.checked().ok()?;
                read_row(cx, rows.iter().find(|row| row.symbol == symbol)?)
            });
        let Some(ticker) = ticker else {
            return false;
        };
        cx.store.ensure_ticker(symbol);
        cx.store.read_ticker(ticker);
        true
    }
}

/// A REST row laid over the stored one, so it reads as the stream would have left it.
fn read_row(cx: &Cx<'_, Pending>, row: &TickerRow<'_>) -> Option<Ticker> {
    row.value(TickerField::LastPr)?;
    let market = cx.store.market_by_id(&row.symbol)?;
    let mut ticker = cx.store.ticker(&market.symbol).cloned().unwrap_or(Ticker {
        id: market.id.clone(),
        symbol: market.symbol.clone(),
        ..Ticker::default()
    });
    update_ticker(&mut ticker, row);
    // REST names no next funding time, so one the stream left behind can have passed.
    if ticker.funding_time < cx.protocol_now() {
        ticker.funding_time = 0.0;
    }
    Some(ticker).filter(priced)
}

/// The (channel, instId) of one ticker stream.
fn ticker_topic(symbol: String) -> (String, String) {
    ("ticker".to_owned(), symbol)
}
