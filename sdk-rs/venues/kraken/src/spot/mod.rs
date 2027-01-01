//! Kraken Spot has separate REST authentication and v2 sockets from futures.
mod account;
mod book;
mod socket_codec;
mod trading;
mod wire;
use crate::{Options, sign};
use safe_cex_engine::Level;
use safe_cex_engine::SubscriptionTopic;
use safe_cex_engine::log::code;
use safe_cex_engine::request_context::{
    Context, Operation, Policy, RetryEvidence, RetryPolicy, Scope,
};
use safe_cex_engine::{
    Command, Cx, Method, PublicFeedPolicy, Response, SocketId, TimerId, Venue, VenueError,
    book::{Book, BookSide},
    model::*,
};
use std::collections::{HashMap, HashSet};
use wire::*;

#[derive(Clone)]
pub enum Pending {
    Private(account::Request),
    Markets {
        context: Context,
        route_generation: u64,
    },
    Tickers {
        context: Context,
        route_generation: u64,
    },
    Candles {
        context: Context,
        route_generation: u64,
        params: String,
        retries: u8,
    },
}
#[derive(Default)]
struct Connection {
    feed: Option<safe_cex_engine::socket_lifecycle::FeedId>,
    socket: Option<SocketId>,
    open: bool,
}
#[derive(Default)]
struct DepthState {
    book: Book,
    checksum: book::Checksum,
    synced: bool,
    subscribers: u32,
}
pub struct KrakenSpot {
    options: safe_cex_crypto::secrets::Sensitive<Options>,
    discovery: safe_cex_engine::startup::Backoff<bool>,
    live_tickers: safe_cex_engine::startup::LiveTickers,
    signer: Option<sign::Signer>,
    public: Connection,
    account: account::Account,
    trading: trading::Trading,
    pairs: HashMap<String, String>,
    identities: HashMap<String, String>,
    ws_symbols: HashMap<String, String>,
    ws_canonical: HashMap<String, String>,
    books: HashMap<String, DepthState>,
    candles: HashMap<(String, Interval), u32>,
    ticker_symbols: Vec<String>,
    poll: Option<TimerId>,
    markets_in_flight: bool,
    tickers_in_flight: bool,
    /// Bases whose USD route the last catalogue read rejected as malformed.
    rejected_routes: HashSet<String>,
    ticker_reseed: bool,
    public_route_unsupported: bool,
    private_route_unsupported: bool,
    public_route_generation: u64,
    private_route_generation: u64,
}
impl KrakenSpot {
    pub fn new(options: Options) -> Self {
        let mut options = safe_cex_crypto::secrets::Sensitive::new(options);
        options.public_data_only |= options.key.as_ref().is_none_or(String::is_empty)
            || options.secret.as_ref().is_none_or(String::is_empty);
        let signer =
            if !options.public_data_only && options.key.as_ref().is_some_and(|k| !k.is_empty()) {
                options
                    .secret
                    .as_deref()
                    .and_then(|s| sign::Signer::new(s).ok())
            } else {
                None
            };
        Self {
            options,
            discovery: Default::default(),
            live_tickers: Default::default(),
            signer,
            account: account::Account::default(),
            trading: trading::Trading::default(),
            public: Connection::default(),
            pairs: HashMap::new(),
            identities: HashMap::new(),
            ws_symbols: HashMap::new(),
            ws_canonical: HashMap::new(),
            books: HashMap::new(),
            candles: HashMap::new(),
            ticker_symbols: vec![],
            poll: None,
            markets_in_flight: false,
            tickers_in_flight: false,
            rejected_routes: HashSet::new(),
            ticker_reseed: false,
            public_route_unsupported: false,
            private_route_unsupported: false,
            public_route_generation: 0,
            private_route_generation: 0,
        }
    }
    fn discard_stale_read(&self, cx: &mut Cx<'_, Pending>, pending: &Pending) -> bool {
        let (context, route_generation) = match pending {
            Pending::Private(request) => {
                return !self.current_private_read(request)
                    || !self.current_token(cx, &request.kind);
            }
            Pending::Markets {
                context,
                route_generation,
            }
            | Pending::Tickers {
                context,
                route_generation,
            }
            | Pending::Candles {
                context,
                route_generation,
                ..
            } => (context, route_generation),
        };
        if *route_generation == self.public_route_generation {
            return false;
        }
        if matches!(pending, Pending::Candles { .. }) {
            let _ = cx.fail_context(context, VenueError::unsupported_venue_route());
        } else {
            let _ = cx.finish_http_context(context);
        }
        true
    }
    fn public_failed(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending, error: &str) {
        if self.discard_stale_read(cx, &pending) {
            return;
        }
        match pending {
            Pending::Markets { context, .. } => {
                let _ = cx.finish_http_context(&context);
                self.markets_in_flight = false;
                if !self.public_route_unsupported {
                    self.discovery.failed(cx, false);
                }
            }
            Pending::Tickers { context, .. } => {
                let _ = cx.finish_http_context(&context);
                self.tickers_in_flight = false;
                self.ticker_reseed = false;
                if !self.public_route_unsupported {
                    self.discovery.failed(cx, true);
                }
            }
            Pending::Candles { context, .. } => {
                let _ = cx.fail_context(&context, error);
            }
            Pending::Private(_) => unreachable!(),
        }
        if !self.public_route_unsupported {
            cx.notice(Level::Warn, code::REQUEST_FAILED, error);
        }
    }
    fn read(&mut self, cx: &mut Cx<'_, Pending>, path: &str, context: Context, pending: Pending) {
        if let Err((pending, reason)) = cx.request_managed(
            context,
            None,
            Method::Get,
            format!("https://api.kraken.com/0/public/{path}"),
            None,
            pending,
        ) {
            self.public_failed(cx, pending, &reason.to_string());
        }
    }
    fn candle_request(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending) {
        if self.public_route_unsupported {
            self.candle_preparation_failed(cx, pending, VenueError::unsupported_venue_route());
            return;
        }
        let Pending::Candles {
            context, params, ..
        } = &pending
        else {
            unreachable!()
        };
        if let Err((pending, error)) = cx.request_managed(
            context.clone(),
            None,
            Method::Get,
            format!("https://api.kraken.com/0/public/OHLC{params}"),
            None,
            pending,
        ) {
            self.candle_preparation_failed(cx, pending, error.venue_error());
        }
    }
    fn candle_preparation_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        pending: Pending,
        error: VenueError,
    ) {
        if self.discard_stale_read(cx, &pending) {
            return;
        }
        let Pending::Candles { context, .. } = pending else {
            unreachable!()
        };
        let _ = cx.fail_context(&context, error);
    }
    fn markets(&mut self, cx: &mut Cx<'_, Pending>) {
        if !self.public_route_unsupported && !self.markets_in_flight {
            let context = match cx.http_context(
                Scope::Background,
                crate::public_context::policy(Operation::Read),
            ) {
                Ok(context) => context,
                Err(reason) => {
                    self.discovery.failed(cx, false);
                    cx.notice(Level::Warn, code::REQUEST_FAILED, reason.to_string());
                    return;
                }
            };
            self.markets_in_flight = true;
            self.read(
                cx,
                "AssetPairs",
                context.clone(),
                Pending::Markets {
                    context,
                    route_generation: self.public_route_generation,
                },
            );
        }
    }
    fn tickers(&mut self, cx: &mut Cx<'_, Pending>) {
        if !self.public_route_unsupported && !self.tickers_in_flight {
            let context = match cx.http_live_context(
                Scope::Background,
                crate::public_context::policy(Operation::Read),
            ) {
                Ok(context) => context,
                Err(reason) => {
                    self.discovery.failed(cx, true);
                    cx.notice(Level::Warn, code::REQUEST_FAILED, reason.to_string());
                    return;
                }
            };
            self.tickers_in_flight = true;
            self.live_tickers.begin();
            self.read(
                cx,
                "Ticker",
                context.clone(),
                Pending::Tickers {
                    context,
                    route_generation: self.public_route_generation,
                },
            );
        }
    }
    fn connect_public(&mut self, cx: &mut Cx<'_, Pending>) {
        if let Err(error) = self.managed_connect(cx, false) {
            self.socket_error(cx, false, error);
        }
    }
    fn markets_response(&mut self, cx: &mut Cx<'_, Pending>, text: &str) -> Result<(), String> {
        let mut markets = vec![];
        let mut pairs = HashMap::new();
        let mut identities = HashMap::new();
        let mut rejected = false;
        let mut rejected_routes = HashSet::new();
        map_each::<&serde_json::value::RawValue>(text, |key, raw| {
            if key.ends_with(".d") {
                return;
            }
            let mut reject = |wsname: &str| {
                rejected = true;
                rejected_routes.extend(rejected_usd_route(&key, wsname));
                safe_cex_engine::startup::skipped_row(cx);
            };
            let Ok(p) = serde_json::from_str::<Pair<'_>>(raw.get()) else {
                let name = serde_json::from_str::<PairName<'_>>(raw.get());
                reject(name.as_ref().map_or("", |n| &n.wsname));
                return;
            };
            let Some((base, quote)) = p.wsname.split_once('/') else {
                reject(&p.wsname);
                return;
            };
            if base.is_empty()
                || quote.is_empty()
                || base.trim() != base
                || quote.trim() != quote
                || quote.contains('/')
            {
                reject(&p.wsname);
                return;
            }
            let base = asset(base);
            let quote = asset(quote);
            if !matches!(quote, "USD" | "USDT" | "USDC") {
                return;
            }
            let pd = p.pair_decimals.unwrap_or(2);
            let ad = p.lot_decimals.unwrap_or(8);
            if pd > 18 || ad > 18 || p.ordermin < 0. {
                reject(&p.wsname);
                return;
            }
            let symbol = p.wsname.to_string();
            let pretty = format!("{base}{quote}");
            if pairs.contains_key(&symbol) {
                reject(&p.wsname);
                return;
            }
            for id in [&*key, &*p.altname, &symbol, &pretty] {
                if !id.is_empty() {
                    identities.insert(id.to_owned(), symbol.clone());
                }
            }
            pairs.insert(symbol.clone(), key.to_string());
            markets.push(Market {
                id: format!("{base}/{quote}"),
                symbol,
                pretty_symbol: Some(pretty),
                base: base.into(),
                quote: quote.into(),
                active: p.status == "online",
                precision: Precision {
                    amount: 10f64.powi(-(ad as i32)),
                    price: 10f64.powi(-(pd as i32)),
                },
                limits: Limits {
                    amount: MinMax {
                        min: p.ordermin,
                        max: 9_007_199_254_740_991.,
                    },
                    leverage: MinMax { min: 1., max: 1. },
                    price: None,
                },
                contract_size: Some(1.),
                is_expiring: None,
                is_inverse: Some(false),
                is_spot: Some(true),
                is_perpetual: None,
                is_read_only: None,
                isolated_only: None,
                reduce_only_market: false,
                taker_fee: None,
                maker_fee: None,
            });
        })
        .map_err(|_| "Kraken Spot invalid markets")?;
        if markets.is_empty() {
            return Err("No supported Kraken Spot market rows".into());
        }
        let added = markets
            .iter()
            .any(|market| !self.pairs.contains_key(&market.symbol));
        self.ws_symbols = markets
            .iter()
            .map(|m| (m.symbol.clone(), format!("{}/{}", m.base, m.quote)))
            .collect();
        self.ws_canonical = self
            .ws_symbols
            .iter()
            .map(|(a, b)| (b.clone(), a.clone()))
            .collect();
        self.pairs = pairs;
        self.identities = identities;
        self.rejected_routes = rejected_routes;
        if rejected {
            self.discovery.failed(cx, false);
        } else {
            self.discovery.succeeded(cx, &false);
        }
        cx.store.set_markets(markets);
        self.sync_public_interests(cx);
        self.ticker_reseed |= added && cx.store.loaded().tickers;
        if added {
            self.revalue_after_catalogue(cx);
        } else {
            self.revalue_pending_balances(cx);
        }
        if self.public.socket.is_none() {
            self.connect_public(cx);
        }
        self.private_start(cx);
        // A persistently rejected pair re-reads only the catalogue; tickers are
        // re-seeded when the read lists a new pair.
        if !cx.store.loaded().tickers || added || self.ticker_reseed {
            self.tickers(cx);
        }
        Ok(())
    }
    fn tickers_response(&mut self, cx: &mut Cx<'_, Pending>, text: &str) -> Result<(), String> {
        let mut rows = vec![];
        map_each::<&serde_json::value::RawValue>(text, |key, raw| {
            let Ok(t) = serde_json::from_str::<RestTicker>(raw.get()) else {
                safe_cex_engine::startup::skipped_row(cx);
                return;
            };
            let Some(symbol) = self.identities.get(&*key) else {
                return;
            };
            let Some(m) = cx.store.market(symbol) else {
                return;
            };
            let n = |s: Option<&String>| -> Option<f64> {
                safe_cex_engine::startup::number_or_zero(s?)
            };
            let Some((ask, bid, last, volume, open)) = n(t.a.first())
                .zip(n(t.b.first()))
                .zip(n(t.c.first()))
                .zip(n(t.v.get(1)))
                .zip(n(Some(&t.o)))
                .map(|((((a, b), c), v), o)| (a, b, c, v, o))
            else {
                safe_cex_engine::startup::skipped_row(cx);
                return;
            };
            rows.push(Ticker {
                id: m.id.clone(),
                symbol: symbol.clone(),
                bid,
                ask,
                last,
                mark: last,
                index: last,
                percentage: if open > 0. {
                    (last - open) / open * 100.
                } else {
                    0.
                },
                volume,
                quote_volume: volume * last,
                ..Ticker::default()
            });
        })
        .map_err(|_| "Kraken Spot invalid tickers")?;
        if rows.is_empty() {
            return Err("No valid Kraken Spot ticker rows".into());
        }
        self.discovery.succeeded(cx, &true);
        self.live_tickers.finish(cx.store, &mut rows);
        cx.store.set_tickers(rows);
        self.revalue_pending_balances(cx);
        if self.public.socket.is_none() {
            self.connect_public(cx);
        }
        Ok(())
    }
}
impl Venue for KrakenSpot {
    /// The lowest tier's counter, as the tier is not readable here: 60 orders, less one a second.
    /// https://docs.kraken.com/exchange/guides/general/ratelimits
    fn order_limit(&self) -> Option<safe_cex_engine::OrderLimit> {
        Some(safe_cex_engine::OrderLimit::counter(60, 1.))
    }
    fn display_name(&self) -> Option<&str> {
        Some("Kraken")
    }
    /// `on_command` plans or refuses `CancelOrdersWithSymbols` itself.
    fn answers_cancel_with_symbols(&self) -> bool {
        true
    }
    fn http_plans() -> bool {
        false
    }
    fn guard_pending_placements(&self) -> bool {
        true
    }
    fn fence_uncertain_placements(&self) -> bool {
        true
    }
    /// Its list goes on past an order Kraken says is gone (`sweep_goes_on`).
    fn symbol_cancel_passes_cancelled(&self) -> bool {
        true
    }
    fn guard_order_mutations(&self) -> bool {
        true
    }
    fn reconcile_uncertain(&mut self, cx: &mut Cx<'_, Pending>, _symbols: Option<&[String]>) {
        self.reconcile_orders(cx);
    }

    #[inline]
    fn dispatch_nonce() -> bool {
        true
    }

    #[inline]
    fn managed_sockets() -> bool {
        true
    }

    type Pending = Pending;
    fn http_write_command(&self, pending: &Pending) -> Option<safe_cex_engine::CommandId> {
        match pending {
            Pending::Private(request) if request.kind.is_trade() => self.trading.command(),
            _ => None,
        }
    }
    fn startup_reads(pending: &Pending) -> safe_cex_engine::startup::Sections {
        use safe_cex_engine::startup::Sections as S;
        match pending {
            Pending::Markets { .. } => S::MARKETS,
            Pending::Tickers { .. } => S::TICKERS,
            Pending::Private(read) => match read.kind {
                account::Kind::Balance { .. } => S::BALANCE,
                account::Kind::Orders { .. } => S::ORDERS,
                account::Kind::Token { .. } => S::ACCOUNT,
                _ => S::NONE,
            },
            _ => S::NONE,
        }
    }

    /// Kraken has a cancel of the whole account, but none of one pair: this names the orders of our own list.
    fn symbol_cancel_needs_list(&self) -> bool {
        true
    }
    /// It also cancels the accepted orders it has no row of.
    fn symbol_cancel_names_accepted(&self) -> bool {
        true
    }
    fn cancels_whole_account(&self) -> bool {
        true
    }
    fn capabilities(&self) -> safe_cex_engine::Capabilities {
        safe_cex_engine::Capabilities {
            nuke_account_cancel: true,
            symbol_cancel_misses_unseen: true,
            // The legs are orders of their own, sent without waiting for the fill (TEAL-1285).
            refuses_resting_entry_legs: true,
            ..safe_cex_engine::Capabilities::NO_HISTORY
        }
    }
    fn socket_control(
        &self,
        _store: &safe_cex_engine::Store,
        feed: safe_cex_engine::socket_lifecycle::FeedId,
        authenticated: bool,
        text: &str,
    ) -> safe_cex_engine::socket_lifecycle::Control {
        self.managed_control(feed, authenticated, text)
    }
    fn on_socket_event(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        event: safe_cex_engine::socket_lifecycle::LifecycleEvent,
    ) -> Result<(), safe_cex_engine::socket_lifecycle::SocketError> {
        self.managed_event(cx, event)
    }
    fn encode_socket_interests(
        &self,
        _store: &safe_cex_engine::Store,
        feed: safe_cex_engine::socket_lifecycle::FeedId,
        subscribe: bool,
        items: &[safe_cex_engine::socket_lifecycle::Interest],
        emit: &mut dyn FnMut(
            safe_cex_engine::socket_lifecycle::EncodedBatch,
        ) -> Result<(), safe_cex_engine::socket_lifecycle::SocketError>,
    ) -> Result<(), safe_cex_engine::socket_lifecycle::SocketError> {
        self.managed_encode(feed, subscribe, items, emit)
    }
    fn subscription_interest(
        &self,
        _store: &safe_cex_engine::Store,
        topic: &SubscriptionTopic,
    ) -> Option<(safe_cex_engine::socket_lifecycle::FeedId, String)> {
        self.topic_interest(topic)
    }
    fn start(&mut self, cx: &mut Cx<'_, Pending>) {
        if !self.options.public_data_only && self.signer.is_none() {
            self.reject_auth(cx, "Kraken Spot invalid secret: expected nonempty base64");
            return;
        }
        self.markets(cx);
        self.poll = Some(cx.set_timer(5_000.));
    }
    fn on_reconnect_routes(&mut self, cx: &mut Cx<'_, Pending>) {
        if std::mem::take(&mut self.public_route_unsupported) {
            self.markets(cx);
        }
        if std::mem::take(&mut self.private_route_unsupported) {
            self.balance_read(cx);
            self.reconcile_orders(cx);
            self.resume_private_poll(cx);
        }
    }
    fn on_public_feed(&mut self, cx: &mut Cx<'_, Pending>) {
        self.revalue_pending_balances(cx);
    }
    fn on_open(&mut self, cx: &mut Cx<'_, Pending>, socket: SocketId) {
        if self.private_open(cx, socket) {
            return;
        }
        if self.public.socket != Some(socket) {
            return;
        }
        self.public.open = true;
        self.sync_public_interests(cx);
    }
    fn on_message(&mut self, cx: &mut Cx<'_, Pending>, socket: SocketId, text: &str) {
        if self.private_message(cx, socket, text) {
            return;
        }
        if self.public.socket != Some(socket) || !self.public.open {
            return;
        }
        let Ok(msg) = serde_json::from_str::<Ws<'_>>(text) else {
            return;
        };
        if msg.success == Some(false) {
            cx.notice(
                Level::Warn,
                code::SUBSCRIPTION_REJECTED,
                format!("Kraken Spot subscription: {}", msg.error),
            );
            return;
        }
        let Some(data) = msg.data else { return };
        match &*msg.channel {
            "ticker" => {
                let mut has_wallet_quote = false;
                let _ = safe_cex_engine::json::each::<WsTicker<'_>>(data.get(), |t| {
                    has_wallet_quote |= t.last.is_some_and(|last| last.is_finite() && last > 0.0);
                    let symbol = self
                        .ws_canonical
                        .get(&*t.symbol)
                        .map_or(&*t.symbol, String::as_str);
                    let supplied = u16::from(t.bid.is_some())
                        | (u16::from(t.ask.is_some()) << 1)
                        | (u16::from(t.last.is_some()) << 2)
                        | (u16::from(t.last.is_some()) << 3)
                        | (u16::from(t.last.is_some()) << 4)
                        | (u16::from(t.change_pct.is_some()) << 5)
                        | (u16::from(t.volume.is_some()) << 9);
                    cx.store.update_ticker(symbol, |old| {
                        if let Some(n) = t.bid {
                            old.bid = n
                        }
                        if let Some(n) = t.ask {
                            old.ask = n
                        }
                        if let Some(n) = t.last {
                            old.last = n;
                            old.mark = n;
                            old.index = n
                        }
                        if let Some(n) = t.volume {
                            old.volume = n
                        }
                        if let Some(n) = t.change_pct {
                            old.percentage = n
                        }
                    });
                    self.live_tickers.record(cx.store, symbol, supplied);
                });
                if has_wallet_quote {
                    self.revalue_pending_balances(cx);
                }
            }
            "book" => {
                let _ = safe_cex_engine::json::each::<Depth<'_>>(data.get(), |d| {
                    let symbol = self
                        .ws_canonical
                        .get(&*d.symbol)
                        .map_or(&*d.symbol, String::as_str);
                    let Some(state) = self.books.get_mut(symbol) else {
                        return;
                    };
                    let snapshot = msg.kind == "snapshot";
                    if !snapshot && !state.synced {
                        return;
                    }
                    if d.bids
                        .iter()
                        .chain(&d.asks)
                        .any(|l| l.price.value <= 0. || l.qty.value < 0.)
                    {
                        return;
                    }
                    if snapshot {
                        state.book.clear();
                        state.checksum.clear();
                        state.synced = true
                    }
                    for (side, levels) in [(BookSide::Bids, d.bids), (BookSide::Asks, d.asks)] {
                        for l in levels {
                            state.checksum.apply(side, &l);
                            state.book.apply(side, l.price.value, l.qty.value)
                        }
                    }
                    // Kraken drops levels that leave subscribed depth without explicit zero updates.
                    for side in [BookSide::Bids, BookSide::Asks] {
                        let levels = if side == BookSide::Bids {
                            state.book.bids()
                        } else {
                            state.book.asks()
                        };
                        if levels.len() > 100 {
                            let levels = levels[..100].to_vec();
                            state.book.load_sorted_owned(side, levels);
                        }
                    }
                    if !state.checksum.matches(&state.book, d.checksum) {
                        state.book.clear();
                        state.checksum.clear();
                        state.synced = false;
                        cx.book_changed(symbol);
                        self.repair_book(cx, symbol);
                        return;
                    }
                    cx.book_changed(symbol);
                });
            }
            "ohlc" => {
                let mut candles: Vec<(String, Interval, Candle)> = Vec::new();
                let _ = safe_cex_engine::json::each::<Ohlc<'_>>(data.get(), |o| {
                    let Some(timestamp) = crate::history::timestamp(&o.interval_begin) else {
                        return;
                    };
                    let candle = Candle {
                        timestamp: timestamp / 1000.,
                        open: o.open,
                        high: o.high,
                        low: o.low,
                        close: o.close,
                        volume: o.volume,
                    };
                    for (symbol, tf) in self.candles.keys() {
                        if symbol
                            == self
                                .ws_canonical
                                .get(&*o.symbol)
                                .map_or(&*o.symbol, String::as_str)
                            && interval(*tf) == Some(o.interval)
                        {
                            candles.push((symbol.clone(), *tf, candle));
                        }
                    }
                });
                candles.sort_by(|a, b| a.2.timestamp.total_cmp(&b.2.timestamp));
                // A subscribe answers with recent candles as a snapshot: only the newest is live.
                if msg.kind == "snapshot" {
                    let mut newest: Vec<(String, Interval, Candle)> = Vec::new();
                    for row in candles.into_iter().rev() {
                        if !newest.iter().any(|(s, i, _)| *s == row.0 && *i == row.1) {
                            newest.push(row);
                        }
                    }
                    candles = newest;
                }
                for (symbol, tf, candle) in candles {
                    cx.candle(&symbol, tf, candle);
                }
            }
            _ => {}
        }
    }
    fn on_close(&mut self, cx: &mut Cx<'_, Pending>, socket: SocketId, _code: u16) {
        if self.private_close(cx, socket) {
            return;
        }
        if self.public.socket != Some(socket) {
            return;
        }
        self.public.socket = None;
        self.public.open = false;
        for (symbol, s) in &mut self.books {
            s.book.clear();
            s.checksum.clear();
            s.synced = false;
            cx.book_changed(symbol);
        }
    }
    fn on_response(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending, response: Response<'_>) {
        if self.discard_stale_read(cx, &pending) {
            return;
        }
        if let Pending::Private(request) = pending {
            self.private_response(cx, request, response);
            return;
        }
        if let Pending::Candles { context, .. } = &pending
            && let Err(error) = cx.validate_read_http_delivery(context, context)
        {
            let _ = cx.fail_context(context, error.venue_error());
            return;
        }
        if let Pending::Markets { context, .. } | Pending::Tickers { context, .. } = &pending
            && cx.validate_background_read_http_delivery(context).is_err()
        {
            return;
        }
        let r = result(response).and_then(|text| match pending.clone() {
            Pending::Private(_) => unreachable!(),
            Pending::Markets { context, .. } => {
                let _ = cx.finish_http_context(&context);
                self.markets_in_flight = false;
                self.markets_response(cx, text)
            }
            Pending::Tickers { context, .. } => {
                let _ = cx.finish_http_context(&context);
                self.tickers_in_flight = false;
                self.ticker_reseed = false;
                self.tickers_response(cx, text)
            }
            Pending::Candles { context, .. } => {
                let mut rows = vec![];
                let mut failed = false;
                map_each::<&serde_json::value::RawValue>(text, |key, raw| {
                    if key == "last" {
                        return;
                    }
                    let r = safe_cex_engine::json::each::<(
                        f64,
                        String,
                        String,
                        String,
                        String,
                        String,
                        String,
                        u64,
                    )>(raw.get(), |r| {
                        let n = |s: &str| s.parse::<f64>().ok().filter(|n| n.is_finite());
                        if let Some((o, h, l, c, v)) = n(&r.1)
                            .zip(n(&r.2))
                            .zip(n(&r.3))
                            .zip(n(&r.4))
                            .zip(n(&r.6))
                            .map(|((((o, h), l), c), v)| (o, h, l, c, v))
                        {
                            rows.push(Candle {
                                timestamp: r.0,
                                open: o,
                                high: h,
                                low: l,
                                close: c,
                                volume: v,
                            })
                        } else {
                            failed = true
                        }
                    });
                    if r.is_err() {
                        failed = true
                    }
                })
                .map_err(|_| "Kraken Spot invalid candles")?;
                if failed {
                    return Err("Kraken Spot invalid candles".into());
                }
                safe_cex_engine::model::sort_candles_by_time(&mut rows);
                {
                    let result: Result<String, String> =
                        serde_json::to_string(&rows).map_err(|e| e.to_string());
                    match result {
                        Ok(data) => {
                            let _ = cx.done_context(&context, data);
                        }
                        Err(error) => {
                            let _ = cx.fail_context(&context, error);
                        }
                    }
                };
                Ok(())
            }
        });
        if let Err(e) = r {
            self.public_failed(cx, pending, &e);
        }
    }
    fn on_http_preparation_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        pending: Pending,
        _reason: safe_cex_engine::request_context::Error,
        error: VenueError,
    ) {
        match pending {
            Pending::Candles { .. } => self.candle_preparation_failed(cx, pending, error),
            // The default signing path reads a lost write as unconfirmed.
            Pending::Private(request) if request.kind.is_trade() => {
                self.private_failed(cx, request, error)
            }
            pending => self.on_sign_error(cx, pending, error),
        }
    }
    fn on_http_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        mut pending: Pending,
        error: VenueError,
    ) {
        if self.discard_stale_read(cx, &pending) {
            return;
        }
        if error.cause_code == Some(safe_cex_engine::ErrorCause::UnsupportedVenueRoute) {
            if let Pending::Private(request) = pending {
                if request.kind.is_trade() {
                    self.private_failed(
                        cx,
                        request,
                        error.outcome(safe_cex_engine::Outcome::Unknown),
                    );
                } else {
                    self.private_route_unsupported = true;
                    self.stop_private_reads(cx);
                    cx.unsupported_route_refused(&error);
                }
            } else {
                self.public_route_unsupported = true;
                self.public_route_generation += 1;
                self.markets_in_flight = false;
                self.tickers_in_flight = false;
                self.discovery.succeeded(cx, &false);
                self.discovery.succeeded(cx, &true);
                cx.unsupported_route_refused(&error);
                match pending {
                    Pending::Markets { context, .. } | Pending::Tickers { context, .. } => {
                        let _ = cx.finish_http_context(&context);
                    }
                    Pending::Candles { context, .. } => {
                        let _ = cx.fail_context(&context, error);
                    }
                    Pending::Private(_) => unreachable!(),
                }
            }
            return;
        }
        let Pending::Candles {
            context, retries, ..
        } = &mut pending
        else {
            self.on_request_failed(cx, pending, &error.message);
            return;
        };
        if let Err(reason) = cx.validate_http_context(context) {
            self.candle_preparation_failed(cx, pending, reason.venue_error());
            return;
        }
        if *retries < 3 {
            match cx.http_retry_context(context, RetryEvidence::ReadFailure) {
                Ok(next) => {
                    *context = next;
                    *retries += 1;
                    self.candle_request(cx, pending);
                }
                Err(reason) => self.candle_preparation_failed(cx, pending, reason.venue_error()),
            }
        } else {
            let message = error.message.clone();
            self.candle_preparation_failed(cx, pending, error);
            cx.notice(Level::Warn, code::REQUEST_FAILED, message);
        }
    }
    fn on_request_failed(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending, error: &str) {
        if self.discard_stale_read(cx, &pending) {
            return;
        }
        if let Pending::Private(request) = pending {
            self.private_network_failed(cx, request, error);
        } else {
            self.public_failed(cx, pending, error);
        }
    }
    fn on_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) {
        if let Some(tickers) = self.discovery.on_timer(timer) {
            if tickers {
                self.tickers(cx);
            } else {
                self.markets(cx);
            }
            return;
        }
        if self.private_timer(cx, timer) || self.trade_timer(cx, timer) {
            return;
        }
        if self.poll == Some(timer) {
            self.poll = None;
            self.poll = Some(cx.set_timer(5_000.));
        }
    }
    fn on_venue_action(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: safe_cex_engine::CommandId,
        action: safe_cex_engine::VenueAction,
    ) {
        match action {
            safe_cex_engine::VenueAction::CancelAccountOrders => {
                self.cancel_account_orders(cx, command)
            }
            _ => safe_cex_engine::unsupported_venue_action(cx, command),
        }
    }
    fn on_command(&mut self, cx: &mut Cx<'_, Pending>, command: Command) {
        if self.trade_command(cx, &command) {
            return;
        }
        match command {
            Command::SetTickerSymbols { symbols } => {
                self.ticker_symbols = symbols;
                self.sync_public_interests(cx);
            }
            Command::SubscribeOrderBook { symbol } => {
                let s = self.books.entry(symbol.clone()).or_default();
                s.subscribers += 1;
                if s.subscribers == 1 {
                    self.sync_public_interests(cx)
                }
            }
            Command::UnsubscribeOrderBook { symbol } => {
                if let Some(s) = self.books.get_mut(&symbol) {
                    s.subscribers = s.subscribers.saturating_sub(1);
                    if s.subscribers == 0 {
                        self.books.remove(&symbol);
                        self.sync_public_interests(cx);
                    }
                }
            }
            Command::SubscribeCandles {
                symbol,
                interval: tf,
            } => {
                let Some(_) = interval(tf) else {
                    cx.notice(
                        Level::Error,
                        code::COMMAND_UNSUPPORTED,
                        tf.unsupported("Kraken Spot"),
                    );
                    return;
                };
                let count = self.candles.entry((symbol.clone(), tf)).or_default();
                *count += 1;
                if *count == 1 {
                    self.sync_public_interests(cx);
                }
            }
            Command::UnsubscribeCandles {
                symbol,
                interval: tf,
            } => {
                let k = (symbol.clone(), tf);
                if let Some(count) = self.candles.get_mut(&k) {
                    *count = count.saturating_sub(1);
                    if *count == 0 {
                        self.candles.remove(&k);
                        if let Some(i) = interval(tf)
                            && !self
                                .candles
                                .keys()
                                .any(|(s, t)| s == &symbol && interval(*t) == Some(i))
                        {
                            self.sync_public_interests(cx);
                        }
                    }
                }
            }
            Command::FetchCandles {
                command: _,
                symbol,
                interval: tf,
                from_ms,
                ..
            } => {
                if let Some(i) = interval(tf) {
                    let pair = self
                        .pairs
                        .get(&symbol)
                        .map_or(symbol.as_str(), String::as_str);
                    let mut p = format!(
                        "?pair={}&interval={i}",
                        safe_cex_engine::url::encode_component(pair)
                    );
                    if let Some(s) = from_ms {
                        p.push_str(&format!("&since={}", (s / 1000.).floor()));
                    }
                    let Ok(context) = cx.admit_http_command(Policy {
                        operation: Operation::Read,
                        credential: None,
                        timeout_ms: 20_000,
                        pacing: None,
                        retry: RetryPolicy::ReadFailure,
                    }) else {
                        return;
                    };
                    self.candle_request(
                        cx,
                        Pending::Candles {
                            context,
                            route_generation: self.public_route_generation,
                            params: p,
                            retries: 0,
                        },
                    );
                } else {
                    crate::public_context::local(
                        cx,
                        Operation::Read,
                        Err(tf.unsupported("Kraken Spot").into()),
                    )
                }
            }
            _ => {}
        }
    }
    fn book(&self, symbol: &str) -> Option<&Book> {
        self.books.get(symbol).filter(|s| s.synced).map(|s| &s.book)
    }
    fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
        Box::new(self.books.iter().map(|(s, b)| (s.as_str(), &b.book)))
    }
}
