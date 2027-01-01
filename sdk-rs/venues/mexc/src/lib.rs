//! MEXC USDT/USDC perpetual futures, driven by the sans-I/O engine.
use safe_cex_engine::ControlFrame;
mod account;
mod clock;
mod depth_query;
mod history;
mod identity;
mod private_read;
mod sign;
mod trading;
mod unknown_outcome;
mod wire;
use safe_cex_engine::Level;
use safe_cex_engine::backoff::Backoff;
use safe_cex_engine::book::{Book, BookSide};
use safe_cex_engine::json::ArrayAt;
use safe_cex_engine::log::code;
use safe_cex_engine::model::{Candle, Interval, Limits, Market, MinMax, Precision, Ticker};
use safe_cex_engine::request_context::{Context, Operation, Policy, RetryPolicy, Scope};
use safe_cex_engine::socket::{self, Config, Supervisor};
use safe_cex_engine::{
    Command, CommandId, Cx, ErrorKind, Method, Outcome, PublicFeedPolicy, Response, SocketId,
    SubscriptionTopic, TimerId, Venue, VenueError,
};
use std::collections::{BTreeSet, HashMap, HashSet};
use wire::*;

const REST: &str = "https://api.mexc.com";
const WS: &str = "wss://contract.mexc.com/edge";
const PING: &str = r#"{"method":"ping"}"#;
const MAX_BUFFERED: usize = 2_000;

#[derive(Default, Debug)]
pub struct Options {
    pub recv_window: Option<u32>,
    pub public_data_only: bool,
    pub identities: safe_cex_engine::signing::Identities,
    pub read_credentials_valid: Option<bool>,
    pub signing_policy: safe_cex_engine::signing_policy::RemoteSigningPolicy,
}

pub enum Pending {
    Private {
        owner: private_read::Owner,
        pending: Box<Pending>,
        replay: private_read::Replay,
    },
    Clock(Box<clock::Request>),
    History(history::Request),
    Identity(CommandId),
    Trade(trading::Request),
    Protective(Box<trading::managed::ManagedRequest>),
    Account(account::Request),
    Markets {
        context: Context,
        rows: Vec<Market>,
        malformed: HashSet<String>,
    },
    Tickers {
        context: Context,
        rows: Vec<Ticker>,
        references: Vec<(String, trading::protection::References)>,
        failed: bool,
    },
    Depth {
        context: Context,
        symbol: String,
        generation: u32,
    },
    BookQuery {
        context: Context,
        limit: usize,
    },
    Candles {
        context: Context,
        limit: usize,
    },
}

impl Pending {
    fn http_class(&self) -> &'static str {
        match self {
            Self::Private { pending, .. } => pending.http_class(),
            Self::Clock(_) => "clock",
            Self::History(_) => "history",
            Self::Identity(_) => "identity",
            Self::Trade(_) => "trade",
            Self::Protective(_) => "protective",
            Self::Account(request) => request.http_class(),
            Self::Markets { .. } => "markets",
            Self::Tickers { .. } => "tickers",
            Self::Depth { .. } => "depth",
            Self::BookQuery { .. } => "orderBook",
            Self::Candles { .. } => "candles",
        }
    }

    fn public_context(&self) -> Option<&Context> {
        match self {
            Self::Markets { context, .. }
            | Self::Tickers { context, .. }
            | Self::Depth { context, .. } => Some(context),
            _ => None,
        }
    }
}

#[derive(Default)]
struct Connection {
    socket: Option<SocketId>,
    open: bool,
    /// When the last public ping left, so its pong measures the socket's latency.
    ping_at: f64,
}

struct BookState {
    count: u32,
    generation: u32,
    book: Book,
    version: Option<u64>,
    buffering: Option<Vec<Depth>>,
    retry: Option<TimerId>,
    failures: u32,
}

pub struct MexcFutures {
    options: Options,
    credentials: Option<safe_cex_engine::signing::Identity>,
    account: account::Account,
    /// Regular, plan and stop order reads share the orders scope.
    orders_auth: safe_cex_engine::MergedScopeAuth,
    trading: trading::Trading,
    defer_private: bool,
    deferred_private: Vec<private_read::Deferred>,
    private_delivery: Option<Context>,
    private_result: Option<Result<String, VenueError>>,
    public: Connection,
    public_supervisor: Supervisor,
    books: HashMap<String, BookState>,
    volume_units: HashMap<String, f64>,
    ticker_symbols: Vec<String>,
    references: HashMap<String, trading::protection::References>,
    ticker_subscriptions: BTreeSet<String>,
    candles: HashMap<(String, Interval), u32>,
    next_book_generation: u32,
    discovery: safe_cex_engine::startup::Backoff<bool>,
    // Catalogue rows rejected as malformed; owned exposure there holds the snapshot.
    malformed_markets: HashSet<String>,
    reread_stalls: u8,
    depth_paused_until: f64,
}

impl MexcFutures {
    fn fail_local_read(cx: &mut Cx<'_, Pending>, error: &str) {
        cx.refuse_command(Operation::Read, error);
    }

    /// A query MEXC cannot answer: typed so callers skip it rather than log a failure.
    fn fail_unsupported_read(cx: &mut Cx<'_, Pending>, error: &str) {
        cx.refuse_command(
            Operation::Read,
            safe_cex_engine::VenueError::new(error)
                .kind(safe_cex_engine::ErrorKind::Unsupported)
                .outcome(safe_cex_engine::Outcome::NotSent),
        );
    }

    pub fn new(options: Options) -> Self {
        let credentials = options.identities.primary.clone().filter(|identity| {
            !options.public_data_only
                && identity.validate().is_ok()
                && identity.signing_ref().is_ok()
        });
        Self {
            options,
            credentials,
            account: account::Account::new(),
            orders_auth: Default::default(),
            trading: trading::Trading::default(),
            defer_private: false,
            deferred_private: Vec::new(),
            private_delivery: None,
            private_result: None,
            public: Connection::default(),
            public_supervisor: Supervisor::new(Config {
                idle_timeout_ms: 20_000.0,
                ping_interval_ms: Some(8_000.0),
                ..Config::default()
            }),
            books: HashMap::new(),
            volume_units: HashMap::new(),
            ticker_symbols: vec![],
            references: HashMap::new(),
            ticker_subscriptions: BTreeSet::new(),
            candles: HashMap::new(),
            next_book_generation: 0,
            discovery: Default::default(),
            malformed_markets: HashSet::new(),
            reread_stalls: 0,
            depth_paused_until: 0.0,
        }
    }
    fn get(&mut self, cx: &mut Cx<'_, Pending>, path: &str, symbol: String, generation: u32) {
        let context = match cx.http_live_context(
            Scope::Background,
            Policy {
                operation: Operation::Read,
                credential: None,
                timeout_ms: 20_000,
                pacing: None,
                retry: RetryPolicy::Never,
            },
        ) {
            Ok(context) => context,
            Err(_) => {
                self.resync(cx, &symbol);
                return;
            }
        };
        let pending = Pending::Depth {
            context: context.clone(),
            symbol,
            generation,
        };
        if let Err((pending, error)) = cx.request_managed(
            context,
            None,
            Method::Get,
            format!("{REST}{path}"),
            None,
            pending,
        ) {
            self.failure(cx, pending, &error.venue_error().message);
        }
    }
    fn stream(&mut self, cx: &mut Cx<'_, Pending>, path: &str, tickers: bool) {
        let issue = if tickers {
            Cx::http_live_context
        } else {
            Cx::http_context
        };
        let context = match issue(
            cx,
            Scope::Background,
            Policy {
                operation: Operation::Read,
                credential: None,
                timeout_ms: 20_000,
                pacing: None,
                retry: RetryPolicy::Never,
            },
        ) {
            Ok(context) => context,
            Err(error) => {
                cx.notice(
                    Level::Warn,
                    code::REQUEST_FAILED,
                    error.venue_error().message,
                );
                self.discovery.failed(cx, tickers);
                return;
            }
        };
        let pending = if tickers {
            Pending::Tickers {
                context: context.clone(),
                rows: vec![],
                references: vec![],
                failed: false,
            }
        } else {
            Pending::Markets {
                context: context.clone(),
                rows: vec![],
                malformed: HashSet::new(),
            }
        };
        match cx.request_managed(
            context,
            None,
            Method::Get,
            format!("{REST}{path}"),
            None,
            pending,
        ) {
            Ok(request) => cx.stream_response(request, ArrayAt::EnvelopeField("data")),
            Err((pending, error)) => self.failure(cx, pending, &error.venue_error().message),
        }
    }
    fn send(
        &self,
        cx: &mut Cx<'_, Pending>,
        method: &str,
        symbol: &str,
        extra: Option<(&str, &str)>,
    ) {
        if !self.public.open {
            return;
        }
        let Some(socket) = self.public.socket else {
            return;
        };
        #[derive(serde::Serialize)]
        struct Subscription<'a> {
            method: &'a str,
            param: std::collections::BTreeMap<&'a str, &'a str>,
        }
        let mut param = std::collections::BTreeMap::from([("symbol", symbol)]);
        if let Some((k, v)) = extra {
            param.insert(k, v);
        }
        cx.send(
            socket,
            ControlFrame::subscription(
                serde_json::to_string(&Subscription { method, param }).unwrap(),
            ),
        );
    }
    fn reconcile_tickers(&mut self, cx: &mut Cx<'_, Pending>) {
        if !self.public.open {
            return;
        }
        let ids: Vec<_> = if self.ticker_symbols.is_empty() {
            cx.store
                .markets()
                .iter()
                .take(100)
                .map(|m| m.id.clone())
                .collect()
        } else {
            self.ticker_symbols
                .iter()
                .filter_map(|symbol| cx.store.market(symbol).map(|m| m.id.clone()))
                .collect()
        };
        let desired: BTreeSet<_> = ids.iter().cloned().collect();
        for id in self.ticker_subscriptions.difference(&desired) {
            self.send(cx, "unsub.ticker", id, None);
        }
        // Keep market/request order on the wire while deduplicating ids.
        self.ticker_subscriptions.retain(|id| desired.contains(id));
        for id in ids {
            if self.ticker_subscriptions.insert(id.clone()) {
                self.send(cx, "sub.ticker", &id, None);
            }
        }
    }
    fn mini_ticker(&mut self, cx: &mut Cx<'_, Pending>, item: &str) {
        #[derive(serde::Deserialize)]
        struct Identity<'a> {
            #[serde(borrow)]
            symbol: Str<'a>,
        }
        let Ok(identity) = serde_json::from_str::<Identity<'_>>(item) else {
            cx.notice(
                Level::Warn,
                code::ROW_SKIPPED,
                "Skipping malformed MEXC all-market ticker identity",
            );
            return;
        };
        let symbol = compact(&identity.symbol);
        let Some(market) = cx.store.market(&symbol) else {
            return;
        };
        let size = market.contract_size.unwrap_or(1.0);
        let Ok(raw) = serde_json::from_str::<MiniTick>(item) else {
            cx.notice(
                Level::Warn,
                code::ROW_SKIPPED,
                "Skipping malformed MEXC all-market ticker row",
            );
            return;
        };
        if [raw.last_price, raw.fair_price, raw.index_price]
            .into_iter()
            .flatten()
            .any(|n| n < 0.0)
            || [raw.volume24, raw.amount24]
                .into_iter()
                .flatten()
                .any(|n| n < 0.0)
        {
            cx.notice(
                Level::Warn,
                code::ROW_SKIPPED,
                "Skipping invalid MEXC all-market ticker row",
            );
            return;
        }
        self.references.entry(symbol.clone()).or_default().observe(
            cx.now,
            cx.protocol_now(),
            [raw.last_price, raw.fair_price, raw.index_price],
        );
        cx.store.update_ticker(&symbol, |t| {
            // A zero price is an unavailable quote (seen in the public feed),
            // not a reason to discard valid mark/index/volume fields.
            if let Some(last) = raw.last_price.filter(|n| *n > 0.0) {
                t.last = last;
            }
            if let Some(mark) = raw.fair_price.filter(|n| *n > 0.0) {
                // The all-market feed omits holdVol: retain the known quantity,
                // but value its quote notional at the new mark.
                if t.mark > 0.0 {
                    t.open_interest *= mark / t.mark;
                }
                t.mark = mark;
            }
            if let Some(index) = raw.index_price.filter(|n| *n > 0.0) {
                t.index = index;
            }
            if let Some(rate) = raw.rise_fall_rate {
                t.percentage = if rate.abs() <= 1.0 {
                    rate * 100.0
                } else {
                    rate
                };
            }
            if let Some(volume) = raw.volume24 {
                t.volume = volume * size;
            }
            if let Some(volume) = raw.amount24 {
                t.quote_volume = volume;
            }
        });
    }
    /// Every depth subscribe, unsubscribe and repair; false when the market is unknown.
    fn depth_subscription(&self, cx: &mut Cx<'_, Pending>, subscribe: bool, symbol: &str) -> bool {
        let Some(id) = cx.store.market(symbol).map(|m| m.id.clone()) else {
            return false;
        };
        if !subscribe {
            self.send(cx, "unsub.depth", &id, None);
        } else if let Some(socket) = self.public.socket.filter(|_| self.public.open) {
            cx.send(
                socket,
                ControlFrame::subscription(format!(
                    r#"{{"method":"sub.depth","param":{{"symbol":"{id}","compress":false}}}}"#
                )),
            );
        }
        true
    }
    /// Every kline subscribe, unsubscribe and repair; false when the stream cannot be named.
    fn kline_subscription(
        &self,
        cx: &mut Cx<'_, Pending>,
        subscribe: bool,
        symbol: &str,
        interval: Interval,
    ) -> bool {
        let (Some(m), Some(i)) = (cx.store.market(symbol), wire::interval(interval)) else {
            return false;
        };
        let id = m.id.clone();
        let method = if subscribe {
            "sub.kline"
        } else {
            "unsub.kline"
        };
        self.send(cx, method, &id, Some(("interval", i)));
        true
    }
    fn repair(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        topic: &SubscriptionTopic,
    ) -> Result<(), String> {
        let live = match topic {
            SubscriptionTopic::Candles { symbol, interval } => {
                self.candles.contains_key(&(symbol.clone(), *interval))
            }
            SubscriptionTopic::OrderBook { symbol } => self.books.contains_key(symbol),
        };
        if !live {
            return Err(format!("{topic} is not subscribed"));
        }
        if !self.public.open || self.public.socket.is_none() {
            return Err(format!("the public socket carrying {topic} is not open"));
        }
        // A missed depth delta shows as a version gap, which re-snapshots the book.
        let named = match topic {
            SubscriptionTopic::Candles { symbol, interval } => {
                self.kline_subscription(cx, false, symbol, *interval)
                    && self.kline_subscription(cx, true, symbol, *interval)
            }
            SubscriptionTopic::OrderBook { symbol } => {
                self.depth_subscription(cx, false, symbol)
                    && self.depth_subscription(cx, true, symbol)
            }
        };
        if named {
            Ok(())
        } else {
            Err(format!("MEXC cannot name the stream for {topic}"))
        }
    }
    fn snapshot(&mut self, cx: &mut Cx<'_, Pending>, symbol: &str) {
        if !self.public.open {
            return;
        }
        let Some(market) = cx.store.market(symbol) else {
            return;
        };
        let path = format!("/api/v1/contract/depth/{}?limit=1000", market.id);
        let Some(state) = self.books.get_mut(symbol) else {
            return;
        };
        if state.buffering.is_some() || state.retry.is_some() {
            return;
        }
        if cx.now < self.depth_paused_until {
            state.retry = Some(cx.set_timer(self.depth_paused_until - cx.now));
            return;
        }
        self.next_book_generation = self.next_book_generation.wrapping_add(1);
        state.generation = self.next_book_generation;
        state.version = None;
        state.buffering = Some(vec![]);
        let generation = state.generation;
        self.get(cx, &path, symbol.into(), generation);
    }
    fn resync(&mut self, cx: &mut Cx<'_, Pending>, symbol: &str) {
        let Some(state) = self.books.get_mut(symbol) else {
            return;
        };
        state.version = None;
        state.buffering = None;
        state.generation = state.generation.wrapping_add(1);
        state.failures += 1;
        if let Some(timer) = state.retry.take() {
            cx.clear_timer(timer);
        }
        // Book resync stays on its nominal schedule: its timing decides which buffered
        // deltas apply to the snapshot, and it is per symbol, not a shared retry herd.
        state.retry = Some(cx.set_timer(Backoff::new(250.0, 7, 30_000.0).delay(state.failures)));
    }
    fn apply_depth(book: &mut Book, depth: &Depth) {
        for (side, rows) in [(BookSide::Bids, &depth.bids), (BookSide::Asks, &depth.asks)] {
            for Level(price, amount, _) in rows {
                if *price > 0.0 && *amount >= 0.0 {
                    book.apply(side, *price, *amount);
                }
            }
        }
    }
    fn depth(&mut self, cx: &mut Cx<'_, Pending>, symbol: &str, depth: Depth) {
        if depth
            .bids
            .iter()
            .chain(&depth.asks)
            .any(|Level(p, v, _)| *p <= 0.0 || *v < 0.0)
        {
            self.resync(cx, symbol);
            return;
        }
        let Some(state) = self.books.get_mut(symbol) else {
            return;
        };
        if let Some(buffer) = &mut state.buffering {
            buffer.push(depth);
            if buffer.len() > MAX_BUFFERED {
                self.resync(cx, symbol);
            }
            return;
        }
        let Some(version) = state.version else {
            return;
        };
        if depth.version <= version {
            return;
        }
        if depth.version != version + 1 {
            self.resync(cx, symbol);
            return;
        }
        Self::apply_depth(&mut state.book, &depth);
        state.version = Some(depth.version);
        state.failures = 0;
        cx.book_changed(symbol);
    }
    fn ticker(raw: Tick<'_>, market: &Market) -> Ticker {
        let size = market.contract_size.unwrap_or(1.0);
        let mark = if raw.fair_price == 0.0 {
            raw.last_price
        } else {
            raw.fair_price
        };
        Ticker {
            id: market.id.clone(),
            symbol: market.symbol.clone(),
            bid: if raw.bid1 == 0.0 {
                raw.last_price
            } else {
                raw.bid1
            },
            ask: if raw.ask1 == 0.0 {
                raw.last_price
            } else {
                raw.ask1
            },
            last: raw.last_price,
            mark,
            index: if raw.index_price == 0.0 {
                raw.last_price
            } else {
                raw.index_price
            },
            percentage: if raw.rise_fall_rate.abs() <= 1.0 {
                raw.rise_fall_rate * 100.0
            } else {
                raw.rise_fall_rate
            },
            open_interest: raw.hold_vol * size * mark,
            funding_rate: raw.funding_rate,
            funding_time: millis(raw.funding_time),
            volume: raw.volume24 * size,
            quote_volume: raw.amount24,
            mid_price: None,
        }
    }
    /// `Ok(None)` is a deliberately filtered contract; `Err` a malformed one.
    fn market(raw: Contract<'_>) -> Result<Option<Market>, ()> {
        let settle = if raw.settle_coin.is_empty() {
            &raw.quote_coin
        } else {
            &raw.settle_coin
        };
        if !matches!(settle.as_ref(), "USDT" | "USDC")
            || raw.api_allowed == Some(false)
            || raw.is_hidden == Some(true)
            || raw.state != 0.0
        {
            return Ok(None);
        }
        let step = (raw.contract_size * raw.vol_unit).max(raw.contract_size);
        let precision = Precision {
            amount: step,
            price: raw.price_unit,
        };
        if raw.contract_size <= 0.0 || raw.vol_unit <= 0.0 || !precision.is_tradable() {
            return Err(());
        }
        Ok(Some(Market {
            symbol: compact(&raw.symbol),
            pretty_symbol: Some(raw.symbol.to_string()),
            id: raw.symbol.into_owned(),
            base: raw.base_coin.into_owned(),
            quote: raw.quote_coin.into_owned(),
            active: true,
            precision,
            limits: Limits {
                amount: MinMax {
                    min: (raw.min_vol * raw.contract_size).max(step),
                    max: raw.max_vol * raw.contract_size,
                },
                leverage: MinMax {
                    min: raw.min_leverage,
                    max: raw.max_leverage,
                },
                price: None,
            },
            contract_size: Some(raw.contract_size),
            maker_fee: Some(raw.maker_fee_rate),
            taker_fee: Some(raw.taker_fee_rate),
            is_inverse: None,
            is_perpetual: Some(true),
            is_expiring: None,
            is_spot: None,
            is_read_only: None,
            isolated_only: None,
            reduce_only_market: true,
        }))
    }
    fn candle(raw: Kline<'_>) -> Candle {
        Candle {
            timestamp: (millis(raw.t) / 1000.0).floor(),
            open: raw.o,
            high: raw.h,
            low: raw.l,
            close: raw.c,
            volume: raw.q,
        }
    }
    fn connect_public(&mut self, cx: &mut Cx<'_, Pending>) {
        // Suppressed public feeds never open; supervising them would only churn retries.
        if cx.public_feed_policy() == PublicFeedPolicy::Direct {
            self.public_supervisor.connecting(cx);
        }
        self.public.socket = Some(cx.connect(
            safe_cex_engine::SocketSpec::new(WS).channel(safe_cex_engine::SocketChannel::Public),
        ));
    }
    // The account already started when markets loaded, independent of tickers.
    fn public_ready(&mut self, cx: &mut Cx<'_, Pending>) {
        self.connect_public(cx);
        if self.options.public_data_only || self.options.identities.primary.is_none() {
            cx.store.set_orders(vec![]);
            cx.store.set_positions(vec![]);
            cx.store.set_balance(Default::default());
        }
    }
    fn discovery_read(&mut self, cx: &mut Cx<'_, Pending>, tickers: bool) {
        self.stream(
            cx,
            if tickers {
                "/api/v1/contract/ticker"
            } else {
                "/api/v1/contract/detail"
            },
            tickers,
        );
    }
    fn failure(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending, error: &str) {
        if let Some(context) = pending.public_context() {
            // Engine-admitted failure still owns native cleanup after expiry
            // pruning has removed the Context's retirement metadata.
            let _ = cx.finish_http_context(context);
        }
        match pending {
            Pending::Private { .. } => {
                unreachable!("private ownership is handled before native dispatch")
            }
            Pending::Clock(request) => self.clock_failed(cx, *request, VenueError::new(error)),
            Pending::Identity(command) => self.identity_failed(cx, command, error),
            Pending::Depth {
                symbol, generation, ..
            } => {
                if self
                    .books
                    .get(&symbol)
                    .is_some_and(|s| s.generation == generation)
                {
                    self.resync(cx, &symbol);
                }
            }
            Pending::Candles { context, .. } => {
                let _ = cx.fail_context(&context, error);
            }
            Pending::BookQuery { context, .. } => {
                let _ = cx.fail_context(
                    &context,
                    VenueError::new(error)
                        .kind(ErrorKind::Network)
                        .outcome(Outcome::NotSent),
                );
            }
            Pending::Account(request) => self.account_failed(cx, request, error),
            Pending::Protective(request) => {
                self.protective_failed(cx, *request, VenueError::new(error))
            }
            Pending::Trade(trading::Request {
                command,
                call: trading::Call::SettingRead { .. },
                ..
            }) => self.setting_read_failed(cx, command, ErrorKind::Network),
            Pending::Trade(request) => {
                let band = if let trading::Call::BandRead { symbol, .. } = &request.call {
                    Some(trading::band_unreadable(symbol))
                } else {
                    None
                };
                let error =
                    VenueError::new(band.as_deref().unwrap_or(error)).kind(ErrorKind::Network);
                // The amend read precedes the replacement, which was never sent.
                let before_write = band.is_some()
                    || matches!(request.call, trading::Call::AmendRead { .. })
                    || if let trading::Call::ProtectiveRead { after_cancel, .. } = &request.call {
                        !*after_cancel
                    } else {
                        false
                    };
                let error = if before_write {
                    error.outcome(Outcome::NotSent)
                } else {
                    error.outcome(Outcome::Unknown)
                };
                self.trade_failed(cx, request.command, error)
            }
            Pending::History(request) => self.query_failed(cx, request, error),
            Pending::Markets { .. } | Pending::Tickers { .. } => {
                cx.notice(Level::Warn, code::REQUEST_FAILED, error);
                self.discovery
                    .failed(cx, matches!(pending, Pending::Tickers { .. }));
            }
        }
    }
}

impl Venue for MexcFutures {
    fn splits_cancels() -> bool {
        true
    }
    /// `order/cancel` takes 50 orders and answers for each. The requests for stops and for plan orders
    /// give one answer for all they name, so those go alone.
    fn cancel_group(
        &self,
        order: &safe_cex_engine::model::Order,
    ) -> safe_cex_engine::cancel_split::CancelGroup {
        use safe_cex_engine::cancel_split::CancelGroup;
        let triggers = [&self.account.stop_ids, &self.account.plan_ids];
        if triggers.iter().any(|ids| ids.contains(&order.id)) {
            return CancelGroup::ALONE;
        }
        CancelGroup {
            key: 1,
            max: 50,
            one_symbol: false,
        }
    }
    fn display_name(&self) -> Option<&str> {
        Some("MEXC")
    }
    // MEXC orders count contracts (`vol`); the market's step and minimum are scaled to base.
    fn order_minimum(
        &self,
        market: &safe_cex_engine::model::Market,
        _kind: safe_cex_engine::model::OrderType,
    ) -> safe_cex_engine::order_minimum::OrderMinimum {
        safe_cex_engine::order_minimum::OrderMinimum::scaled_to_contracts(market)
    }
    fn closes_whole_without_size(&self) -> bool {
        true
    }
    fn unknown_outcome_telemetry() -> Option<safe_cex_engine::UnknownOutcomeTelemetry> {
        Some(unknown_outcome::telemetry)
    }
    fn repair_subscription(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        topic: &SubscriptionTopic,
    ) -> Option<Result<(), String>> {
        Some(self.repair(cx, topic))
    }
    fn account_auth_outcome(
        &self,
        pending: &Self::Pending,
        response: &Response<'_>,
        _now: f64,
        _store: &safe_cex_engine::Store,
    ) -> Option<safe_cex_engine::AuthOutcome> {
        if let Pending::Private { pending, .. } = pending {
            self.account_auth(pending, response)
        } else {
            self.account_auth(pending, response)
        }
    }

    fn cancel_needs_stored_order(&self) -> bool {
        true
    }
    /// Its cancel of a symbol is the exchange's own request.
    fn symbol_cancel_passes_cancelled(&self) -> bool {
        true
    }

    fn guard_order_mutations(&self) -> bool {
        true
    }

    type Pending = Pending;
    fn http_write_command(&self, pending: &Pending) -> Option<safe_cex_engine::CommandId> {
        match pending {
            Pending::Trade(request) => Some(request.command),
            _ => None,
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    fn http_budget_write_owned(&self, pending: &Pending) -> Option<bool> {
        match pending {
            Pending::Private { pending, .. } => self.http_budget_write_owned(pending),
            Pending::Trade(_) => Some(true),
            _ => Some(false),
        }
    }
    fn startup_reads(pending: &Pending) -> safe_cex_engine::startup::Sections {
        use safe_cex_engine::startup::Sections as S;
        match pending {
            Pending::Private { pending, .. } => Self::startup_reads(pending),
            Pending::Markets { .. } => S::MARKETS,
            Pending::Tickers { .. } => S::TICKERS,
            Pending::Account(account::Request::Mode) => S::ACCOUNT,
            Pending::Account(account::Request::Snapshot(read)) => match read.scope {
                account::Scope::Assets => S::BALANCE,
                account::Scope::Positions => S::POSITIONS,
                _ => S::ORDERS,
            },
            _ => S::NONE,
        }
    }

    fn capabilities(&self) -> safe_cex_engine::Capabilities {
        safe_cex_engine::Capabilities {
            reduce_only_market: true,
            quantity_units: safe_cex_engine::QuantityUnits::NativePlacement,
            leverage_query: safe_cex_engine::LeverageQuery::OnMetadata,
            order_book_query: true,
            account: safe_cex_engine::AccountLookup::Query,
            ..safe_cex_engine::Capabilities::BASE
        }
    }
    fn start(&mut self, cx: &mut Cx<'_, Pending>) {
        if let Some(valid) = self.options.read_credentials_valid
            && let Err(error) = safe_cex_engine::ReadCredentials::status(valid)
        {
            cx.notice(Level::Error, code::CONFIG_INVALID, error);
            return;
        }
        self.discovery_read(cx, false);
    }
    fn on_open(&mut self, cx: &mut Cx<'_, Pending>, socket: SocketId) {
        if self.account.private.socket == Some(socket) {
            self.account_open(cx, socket);
            return;
        }
        if self.public.socket != Some(socket) {
            return;
        }
        self.public.open = true;
        self.public_supervisor.opened(cx);
        self.public.ping_at = cx.now;
        cx.send(socket, ControlFrame::heartbeat(PING));
        // Sparse once-per-second prices cover every listed market. Detailed
        // subscriptions provide funding, index and open-interest quantities.
        cx.send(
            socket,
            ControlFrame::subscription(r#"{"method":"sub.tickers","param":{},"gzip":false}"#),
        );
        self.reconcile_tickers(cx);
        let symbols: Vec<_> = self.books.keys().cloned().collect();
        for symbol in symbols {
            self.depth_subscription(cx, true, &symbol);
            self.snapshot(cx, &symbol);
        }
        for (symbol, interval) in self.candles.keys() {
            self.kline_subscription(cx, true, symbol, *interval);
        }
    }
    fn on_message(&mut self, cx: &mut Cx<'_, Pending>, socket: SocketId, text: &str) {
        if self.account.private.socket == Some(socket) {
            self.account_message(cx, text);
            return;
        }
        if self.public.socket != Some(socket) {
            return;
        }
        self.public_supervisor.received(cx.now);
        let Ok(message) = serde_json::from_str::<Message<'_>>(text) else {
            return;
        };
        if message.channel == "pong" {
            cx.store
                .set_latency(((cx.now - self.public.ping_at).max(0.0) / 2.0).round());
            return;
        }
        let Some(data) = message.data else {
            return;
        };
        if message.success == Some(false) {
            cx.notice(
                Level::Warn,
                code::SUBSCRIPTION_REJECTED,
                "MEXC websocket request failed",
            );
            return;
        }
        let symbol = compact(&message.symbol);
        match message.channel.as_ref() {
            "push.tickers" => {
                let _ = safe_cex_engine::json::each::<&serde_json::value::RawValue>(
                    data.get(),
                    |row| self.mini_ticker(cx, row.get()),
                );
            }
            "push.ticker" => {
                if let (Ok(raw), Some(market)) = (
                    serde_json::from_str::<Tick<'_>>(data.get()),
                    cx.store.market(&symbol),
                ) {
                    self.references.entry(symbol.clone()).or_default().observe(
                        cx.now,
                        cx.protocol_now(),
                        [
                            Some(raw.last_price),
                            Some(raw.fair_price),
                            Some(raw.index_price),
                        ],
                    );
                    let ticker = Self::ticker(raw, market);
                    cx.store.update_ticker(&symbol, |t| *t = ticker);
                }
            }
            "push.depth" => match serde_json::from_str(data.get()) {
                Ok(depth) => self.depth(cx, &symbol, depth),
                Err(_) => self.resync(cx, &symbol),
            },
            "push.kline" => {
                if let Ok(raw) = serde_json::from_str::<Kline<'_>>(data.get()) {
                    let interval = self
                        .candles
                        .keys()
                        .find(|(s, i)| {
                            s == &symbol && wire::interval(*i) == Some(raw.interval.as_ref())
                        })
                        .map(|(_, i)| *i);
                    if let Some(interval) = interval {
                        cx.candle(&symbol, interval, Self::candle(raw));
                    }
                }
            }
            _ => {}
        }
    }
    fn on_close(&mut self, cx: &mut Cx<'_, Pending>, socket: SocketId, _code: u16) {
        if self.account.private.socket == Some(socket) {
            self.account_close(cx, socket);
            return;
        }
        if self.public.socket != Some(socket) {
            return;
        }
        self.public.socket = None;
        self.public.open = false;
        self.references.clear();
        self.ticker_subscriptions.clear();
        self.public_supervisor.retry(cx);
        for state in self.books.values_mut() {
            state.version = None;
            state.buffering = None;
            state.generation = state.generation.wrapping_add(1);
        }
    }
    fn on_item(&mut self, cx: &mut Cx<'_, Pending>, pending: &mut Pending, item: &str) {
        if let Pending::Private { owner, pending, .. } = pending {
            if owner.current(cx) {
                self.on_item(cx, pending, item);
            }
            return;
        }
        if let Some(context) = pending.public_context()
            && cx.validate_background_read_http_delivery(context).is_err()
        {
            return;
        }
        match pending {
            Pending::History(request) => self.query_item(cx, request, item),
            Pending::Account(account::Request::Leverage { rows, bad, .. }) => {
                match serde_json::from_str::<wire::LeverageRow>(item) {
                    Ok(r) => rows.push(r),
                    Err(_) => *bad = true,
                }
            }
            Pending::Account(account::Request::Snapshot(snapshot)) => {
                self.account_item(cx, snapshot, item)
            }
            Pending::Markets {
                rows, malformed, ..
            } => match serde_json::from_str::<Contract<'_>>(item) {
                Ok(raw) => {
                    let unit = raw.vol_unit;
                    let band = (raw.bid_limit_price_rate, raw.ask_limit_price_rate);
                    let symbol = compact(&raw.symbol);
                    match Self::market(raw) {
                        Ok(Some(m)) => {
                            self.volume_units.insert(m.symbol.clone(), unit);
                            self.trading.price_limits.insert(m.symbol.clone(), band);
                            rows.push(m);
                        }
                        Ok(None) => {}
                        Err(()) => {
                            safe_cex_engine::startup::skipped_row(cx);
                            malformed.insert(symbol);
                        }
                    }
                }
                Err(_) => {
                    safe_cex_engine::startup::skipped_row(cx);
                    if let Ok(row) = serde_json::from_str::<ContractIdentity<'_>>(item)
                        && !row.symbol.is_empty()
                    {
                        malformed.insert(compact(&row.symbol));
                    }
                }
            },
            Pending::Tickers {
                rows, references, ..
            } => match serde_json::from_str::<Tick<'_>>(item) {
                Ok(raw) => {
                    if let Some(m) = cx.store.market_by_id(&raw.symbol) {
                        let mut receipt = trading::protection::References::default();
                        receipt.observe(
                            cx.now,
                            cx.protocol_now(),
                            [
                                Some(raw.last_price),
                                Some(raw.fair_price),
                                Some(raw.index_price),
                            ],
                        );
                        references.push((m.symbol.clone(), receipt));
                        rows.push(Self::ticker(raw, m));
                    }
                }
                Err(_) => safe_cex_engine::startup::skipped_row(cx),
            },
            _ => {}
        }
    }
    fn on_response(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending, response: Response<'_>) {
        if let Pending::Protective(request) = pending {
            self.protective_response(cx, *request, response);
            return;
        }
        if let Pending::Clock(request) = pending {
            self.clock_response(cx, *request, response);
            return;
        }
        let Some(pending) = self.recover_clock(cx, pending, &response) else {
            return;
        };
        if let Pending::Private {
            owner,
            pending,
            replay,
        } = pending
        {
            if !owner.current(cx) {
                self.private_failed(
                    cx,
                    Pending::Private {
                        owner,
                        pending,
                        replay,
                    },
                    VenueError::new("MEXC read expired"),
                );
                return;
            }
            self.private_delivery = owner.root().cloned();
            self.defer_private = true;
            self.on_response(cx, *pending, response);
            self.finish_private(cx, owner);
            return;
        }
        if let Pending::Trade(request) = pending {
            self.trade_response(cx, request, response);
            return;
        }
        if let Pending::BookQuery { context, limit } = pending {
            self.book_query_response(cx, context, limit, response);
            return;
        }
        if matches!(&pending, Pending::Markets { .. } | Pending::Tickers { .. })
            && let Err(error) = Envelope::checked(response.body)
        {
            let error = if response.status == 425 {
                http_failure(pending.http_class(), response)
            } else {
                error
            };
            self.failure(cx, pending, &error);
            return;
        }
        if response.status == 429 {
            self.depth_paused_until = cx.now
                + response
                    .header("retry-after")
                    .and_then(|s| s.parse::<f64>().ok())
                    .map_or(10_000.0, |s| s * 1000.0);
        }
        if response.status == 429 {
            self.account.paused_until = self.depth_paused_until;
        }
        if let Some(context) = pending.public_context()
            && let Err(error) = cx.validate_background_read_http_delivery(context)
        {
            self.failure(cx, pending, &error.venue_error().message);
            return;
        }
        if matches!(
            &pending,
            Pending::Identity(_) | Pending::Account(_) | Pending::History(_)
        ) && let Some(error) = Envelope::refusal(response.body)
        {
            if let Pending::Account(request) = &pending
                && self.account_startup_refusal(cx, request, &response)
            {
                return;
            }
            self.read_refused(cx, pending, error);
            return;
        }
        // Account reads classify their own HTTP failures (a refused key ends startup).
        if response.status != 200 && !matches!(pending, Pending::Account(_)) {
            let error = http_failure(pending.http_class(), response);
            self.failure(cx, pending, &error);
            return;
        }
        let background = pending.public_context().cloned();
        let mut start_account_and_tickers = false;
        (|| match pending {
            Pending::Clock(_) => unreachable!("clock handled before native dispatch"),
            Pending::Private { .. } => {
                unreachable!("private ownership is handled before native dispatch")
            }
            Pending::Identity(command) => self.identity_response(cx, command, response),
            Pending::Account(request) => {
                let ok = response.status == 200;
                self.account_response(cx, request, response);
                if ok {
                    self.refresh_stop_orders(cx);
                }
            }
            Pending::Trade(_) | Pending::Protective(_) => unreachable!(),
            Pending::History(request) => self.query_response(cx, request, response),
            Pending::Markets {
                rows, malformed, ..
            } => {
                if rows.is_empty() {
                    cx.notice(
                        Level::Warn,
                        code::REQUEST_FAILED,
                        "Malformed MEXC market list",
                    );
                    self.discovery.failed(cx, false);
                    return;
                }
                let refresh = cx.store.loaded().markets;
                let rows = if refresh {
                    keep_listed(cx.store.markets(), rows)
                } else {
                    rows
                };
                cx.store.set_markets(rows);
                let before = self.malformed_markets.len();
                self.malformed_markets.extend(malformed);
                self.malformed_markets
                    .retain(|symbol| cx.store.market(symbol).is_none());
                let after = self.malformed_markets.len();
                // A partial catalogue commits so private reads start, then re-reads.
                if reread_partial(cx, &mut self.reread_stalls, refresh, before, after) {
                    self.discovery.failed(cx, false);
                } else {
                    self.discovery.succeeded(cx, &false);
                }
                if refresh {
                    return;
                }
                start_account_and_tickers = true;
            }
            Pending::Tickers {
                mut rows,
                references,
                failed,
                ..
            } => {
                if failed || rows.is_empty() {
                    cx.notice(
                        Level::Warn,
                        code::REQUEST_FAILED,
                        "Malformed MEXC ticker list",
                    );
                    self.discovery.failed(cx, true);
                    return;
                }
                self.references.extend(references);
                rows.sort_by_key(|t| cx.store.market_index(&t.symbol));
                self.discovery.succeeded(cx, &true);
                cx.store.set_tickers(rows);
                self.public_ready(cx);
            }
            Pending::Depth {
                symbol, generation, ..
            } => {
                let depth = Envelope::checked(response.body).and_then(|e| {
                    let snapshot: DepthSnapshot =
                        serde_json::from_str(e.payload()?).map_err(|e| e.to_string())?;
                    if snapshot
                        .bids
                        .iter()
                        .chain(&snapshot.asks)
                        .any(|Level(p, v, _)| *p <= 0.0 || *v < 0.0)
                    {
                        return Err("Invalid MEXC depth snapshot level".into());
                    }
                    Ok(Depth {
                        version: snapshot.version,
                        bids: snapshot.bids,
                        asks: snapshot.asks,
                    })
                });
                let Some(state) = self.books.get_mut(&symbol) else {
                    return;
                };
                if state.generation != generation {
                    return;
                }
                let Ok(depth) = depth else {
                    self.resync(cx, &symbol);
                    return;
                };
                state.book.clear();
                Self::apply_depth(&mut state.book, &depth);
                state.version = Some(depth.version);
                let buffer = state.buffering.take().unwrap_or_default();
                for update in buffer {
                    self.depth(cx, &symbol, update);
                }
                if self.book(&symbol).is_some() {
                    cx.book_changed(&symbol);
                }
            }
            Pending::BookQuery { .. } => unreachable!(),
            Pending::Candles { context, limit } => {
                let result = Envelope::checked(response.body).and_then(|e| {
                    let k: Klines =
                        serde_json::from_str(e.payload()?).map_err(|e| e.to_string())?;
                    let n = k.time.len();
                    if [
                        k.open.len(),
                        k.high.len(),
                        k.low.len(),
                        k.close.len(),
                        k.vol.len(),
                    ]
                    .iter()
                    .any(|&l| l != n)
                    {
                        return Err("Malformed MEXC klines".into());
                    }
                    let rows: Vec<Candle> = (n.saturating_sub(limit)..n)
                        .map(|i| Candle {
                            timestamp: (millis(k.time[i]) / 1000.0).floor(),
                            open: k.open[i],
                            high: k.high[i],
                            low: k.low[i],
                            close: k.close[i],
                            volume: k.vol[i],
                        })
                        .collect();
                    serde_json::to_string(&rows).map_err(|e| e.to_string())
                });
                match result {
                    Ok(data) => {
                        let _ = cx.done_context(&context, data);
                    }
                    Err(error) => {
                        let _ = cx.fail_context(&context, error);
                    }
                };
            }
        })();
        if let Some(context) = background {
            let _ = cx.finish_http_context(&context);
        }
        if start_account_and_tickers {
            self.account_start(cx);
            self.discovery_read(cx, true);
        }
    }
    fn on_stream_error(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        pending: Pending,
        response: Response<'_>,
    ) {
        if let Pending::Clock(request) = pending {
            self.clock_response(cx, *request, response);
            return;
        }
        let Some(pending) = self.recover_clock(cx, pending, &response) else {
            return;
        };
        if let Pending::Private {
            owner,
            pending,
            replay,
        } = pending
        {
            if !owner.current(cx) {
                self.private_failed(
                    cx,
                    Pending::Private {
                        owner,
                        pending,
                        replay,
                    },
                    VenueError::new("MEXC read expired"),
                );
                return;
            }
            self.private_delivery = owner.root().cloned();
            self.defer_private = true;
            self.on_stream_error(cx, *pending, response);
            self.finish_private(cx, owner);
            return;
        }
        if let Pending::Account(request) = &pending
            && self.account_startup_refusal(cx, request, &response)
        {
            return;
        }
        if let Some(error) = Envelope::refusal(response.body) {
            self.read_refused(cx, pending, error);
            return;
        }
        self.on_request_failed(
            cx,
            pending,
            &format!(
                "response did not contain the expected list: {}",
                response.body
            ),
        );
    }
    fn reconcile_uncertain(&mut self, cx: &mut Cx<'_, Pending>, _symbols: Option<&[String]>) {
        self.settle_protective_retirement(cx);
    }
    fn http_release_veto(
        &self,
        store: &safe_cex_engine::Store,
        pending: &Pending,
        release: &safe_cex_engine::request_context::HttpRelease,
    ) -> Result<(), VenueError> {
        if let Pending::Protective(request) = pending {
            self.protective_release(
                store,
                request,
                release.time.raw_ms,
                release.time.protocol_ms,
            )
        } else {
            Ok(())
        }
    }
    fn capture_http_reconciliation(
        &self,
        pending: &Pending,
    ) -> Result<
        safe_cex_engine::request_context::ReconciliationData,
        safe_cex_engine::request_context::Error,
    > {
        match pending {
            Pending::Protective(request) => {
                safe_cex_engine::request_context::ReconciliationData::new(
                    request.native.command.to_string(),
                )
            }
            _ => Err(safe_cex_engine::request_context::Error::Invalid),
        }
    }
    fn on_http_preflight_ready(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        preflight: &safe_cex_engine::request_context::Preflight,
    ) {
        self.protective_preflight_ready(cx, preflight);
    }
    fn on_http_plan_ready(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        plan: &safe_cex_engine::request_context::Plan,
    ) {
        self.protective_plan_ready(cx, plan);
    }
    fn on_http_owner_retired_preflight(
        &mut self,
        owner: &safe_cex_engine::request_context::HttpOwnerRetirement,
    ) -> Option<safe_cex_engine::request_context::Preflight> {
        self.protective_retired(owner)
    }
    fn on_sign_error(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending, error: VenueError) {
        cx.with_startup_request_failure(pending, error, |cx, pending, error| {
            if let Pending::Protective(request) = pending {
                self.protective_failed(cx, *request, error);
                return;
            }
            if let Pending::Clock(request) = pending {
                self.clock_failed(cx, *request, error);
                return;
            }
            if matches!(pending, Pending::Private { .. }) {
                self.private_precommit_failed(
                    cx,
                    pending,
                    safe_cex_engine::request_context::Error::Invalid,
                    error,
                );
                return;
            }
            match pending {
                Pending::Trade(request) => {
                    let error = match &request.call {
                        trading::Call::ProtectiveRead {
                            after_cancel: true, ..
                        } => error.outcome(Outcome::Unknown),
                        _ => error,
                    };
                    self.trade_failed(cx, request.command, error)
                }
                Pending::History(request) => self.query_failed(cx, request, error),
                Pending::Candles { context, .. } => {
                    let _ = cx.fail_context(&context, error);
                }
                Pending::BookQuery { context, .. } => {
                    let _ = cx.fail_context(&context, error.outcome(Outcome::NotSent));
                }
                pending => self.on_request_failed(cx, pending, &error.message),
            }
        });
    }
    fn on_http_preparation_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        pending: Pending,
        reason: safe_cex_engine::request_context::Error,
        error: VenueError,
    ) {
        cx.with_startup_request_failure(pending, error, |cx, pending, error| {
            if matches!(pending, Pending::Private { .. }) {
                self.private_precommit_failed(cx, pending, reason, error);
            } else {
                self.on_sign_error(cx, pending, error);
            }
        });
    }
    fn on_http_failed(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending, error: VenueError) {
        if let Pending::Protective(request) = pending {
            self.protective_failed(cx, *request, error);
            return;
        }
        if let Pending::Clock(request) = pending {
            self.clock_failed(cx, *request, error);
            return;
        }
        if matches!(pending, Pending::Private { .. }) {
            self.private_failed(cx, pending, error);
            return;
        }
        match pending {
            Pending::Candles { context, .. } | Pending::BookQuery { context, .. } => {
                let _ = cx.fail_context(&context, error.outcome(Outcome::NotSent));
            }
            pending => self.on_request_failed(cx, pending, &error.message),
        }
    }
    fn on_request_failed(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending, error: &str) {
        if matches!(pending, Pending::Private { .. }) {
            self.private_failed(cx, pending, VenueError::new(error));
            return;
        }
        self.failure(cx, pending, error);
    }
    fn on_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) {
        self.account_timer(cx, timer);
        self.trade_timer(cx, timer);
        if let Some(tickers) = self.discovery.on_timer(timer) {
            self.discovery_read(cx, tickers);
            return;
        }
        match self.public_supervisor.on_timer(cx, timer) {
            socket::Tick::Reconnect => self.connect_public(cx),
            socket::Tick::Ping => {
                if let Some(socket) = self.public.socket {
                    self.public.ping_at = cx.now;
                    cx.send(socket, ControlFrame::heartbeat(PING));
                }
            }
            socket::Tick::TimedOut(_) => {
                if let Some(socket) = self.public.socket {
                    cx.close(socket);
                    self.on_close(cx, socket, 1006);
                }
            }
            _ => (),
        }
        let symbols: Vec<_> = self
            .books
            .iter()
            .filter(|(_, s)| s.retry == Some(timer))
            .map(|(s, _)| s.clone())
            .collect();
        for symbol in symbols {
            self.books.get_mut(&symbol).unwrap().retry = None;
            self.snapshot(cx, &symbol);
        }
    }
    fn on_command(&mut self, cx: &mut Cx<'_, Pending>, command: Command) {
        match command {
            Command::FetchAccount { command } => self.fetch_identity(cx, command),
            Command::SetTickerSymbols { symbols } => {
                self.ticker_symbols = symbols;
                self.reconcile_tickers(cx);
            }
            Command::Query { command, query } => self.start_query(cx, command, query),
            Command::FetchLeverage { command, symbol } => self.fetch_leverage(cx, command, symbol),
            Command::SubscribeOrderBook { symbol } => {
                if let Some(s) = self.books.get_mut(&symbol) {
                    s.count += 1;
                    return;
                }
                self.books.insert(
                    symbol.clone(),
                    BookState {
                        count: 1,
                        generation: 0,
                        book: Book::default(),
                        version: None,
                        buffering: None,
                        retry: None,
                        failures: 0,
                    },
                );
                self.depth_subscription(cx, true, &symbol);
                self.snapshot(cx, &symbol);
            }
            Command::UnsubscribeOrderBook { symbol } => {
                if let Some(s) = self.books.get_mut(&symbol) {
                    s.count = s.count.saturating_sub(1);
                    if s.count > 0 {
                        return;
                    }
                }
                if let Some(s) = self.books.remove(&symbol)
                    && let Some(t) = s.retry
                {
                    cx.clear_timer(t);
                }
                self.depth_subscription(cx, false, &symbol);
            }
            Command::UnsubscribeCandles { symbol, interval } => {
                let key = (symbol.clone(), interval);
                if let Some(count) = self.candles.get_mut(&key) {
                    *count = count.saturating_sub(1);
                    if *count == 0 {
                        self.candles.remove(&key);
                        self.kline_subscription(cx, false, &symbol, interval);
                    }
                }
            }
            Command::SubscribeCandles { symbol, interval } => {
                if wire::interval(interval).is_none() {
                    cx.notice(
                        Level::Error,
                        code::COMMAND_UNSUPPORTED,
                        interval.unsupported("MEXC"),
                    );
                    return;
                }
                let key = (symbol.clone(), interval);
                let n = self.candles.entry(key).or_insert(0);
                *n += 1;
                if *n == 1 {
                    self.kline_subscription(cx, true, &symbol, interval);
                }
            }
            Command::FetchOrderBook {
                command: _,
                symbol,
                limit,
            } => self.fetch_book(cx, &symbol, limit),
            Command::FetchCandles {
                command: _,
                symbol,
                interval,
                limit,
                from_ms,
                to_ms,
            } => {
                let context = match cx.admit_http_command(Policy {
                    operation: Operation::Read,
                    credential: None,
                    timeout_ms: 20_000,
                    pacing: None,
                    retry: RetryPolicy::Never,
                }) {
                    Ok(context) => context,
                    Err(_) => return,
                };
                let Some(i) = wire::interval(interval) else {
                    let _ = cx.fail_context(&context, interval.unsupported("MEXC"));
                    return;
                };
                let Some(m) = cx.store.market(&symbol) else {
                    let _ = cx.fail_context(&context, "Unknown MEXC market");
                    return;
                };
                let mut path = format!("/api/v1/contract/kline/{}?interval={i}", m.id);
                if let Some(t) = from_ms {
                    path.push_str(&format!("&start={}", (t / 1000.0).floor()));
                }
                if let Some(t) = to_ms {
                    path.push_str(&format!("&end={}", (t / 1000.0).floor()));
                }
                if let Err((pending, error)) = cx.request_managed(
                    context.clone(),
                    None,
                    Method::Get,
                    format!("{REST}{path}"),
                    None,
                    Pending::Candles {
                        context,
                        limit: limit.map_or(usize::MAX, |n| n as usize),
                    },
                ) {
                    self.on_sign_error(cx, pending, error.venue_error());
                }
            }
            trade => self.trade_command(cx, trade),
        }
    }
    fn book(&self, symbol: &str) -> Option<&Book> {
        self.books
            .get(symbol)
            .filter(|s| s.version.is_some())
            .map(|s| &s.book)
    }
    fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
        Box::new(self.books.iter().map(|(s, b)| (s.as_str(), &b.book)))
    }
}

/// A refresh keeps every listed market the new catalogue omits or filters out, unchanged.
fn keep_listed(
    listed: &[safe_cex_engine::model::Market],
    rows: Vec<safe_cex_engine::model::Market>,
) -> Vec<safe_cex_engine::model::Market> {
    let mut fresh: Vec<_> = rows.into_iter().map(Some).collect();
    let mut index = std::collections::HashMap::new();
    for (i, market) in fresh.iter().enumerate() {
        if let Some(market) = market {
            index.entry(market.symbol.clone()).or_insert(i);
        }
    }
    let mut merged: Vec<_> = listed
        .iter()
        .map(|old| {
            index
                .get(&old.symbol)
                .and_then(|&i| fresh[i].take())
                .unwrap_or_else(|| old.clone())
        })
        .collect();
    merged.extend(fresh.into_iter().flatten());
    merged
}

/// Whether a partial catalogue re-reads; five refreshes in a row that leave its
/// malformed set no smaller end the retry.
fn reread_partial<P>(
    cx: &mut safe_cex_engine::Cx<'_, P>,
    stalls: &mut u8,
    refresh: bool,
    before: usize,
    after: usize,
) -> bool {
    if after == 0 {
        *stalls = 0;
        return false;
    }
    *stalls = if refresh && after >= before {
        stalls.saturating_add(1)
    } else {
        0
    };
    if *stalls == 5 {
        cx.notice(
            Level::Warn,
            code::REQUEST_FAILED,
            format!("MEXC stops re-reading a catalogue with {after} malformed markets"),
        );
    }
    *stalls < 5
}

#[cfg(test)]
#[path = "../tests/support/secondary.rs"]
mod secondary_tests;
