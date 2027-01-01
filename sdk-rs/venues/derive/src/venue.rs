use crate::account::RpcError;
use crate::public_data::{CandleRow, Instrument, SigningIdentity, SlimTicker, period};
use safe_cex_engine::book::{Book, BookSide};
use safe_cex_engine::de::Number;
use safe_cex_engine::json::ArrayAt;
use safe_cex_engine::log::code;
use safe_cex_engine::model::{Candle, Interval, Market, Ticker};
use safe_cex_engine::request_context::{Context, Operation, Policy, RetryPolicy, Scope};
use safe_cex_engine::socket::Config;
use safe_cex_engine::socket_lifecycle::{
    AuthMode, AuthRecovery, Control, ControlPolicy, EncodedBatch, FeedId, FeedPolicy, Interest,
    Invalidation, LifecycleEvent, SocketError, TrafficPolicy,
};
use safe_cex_engine::{
    Command, ControlFrame, Cx, Level, Method, PublicFeedPolicy, Response, SocketChannel, SocketId,
    SocketSpec, TimerId, Venue,
};
use serde::{Deserialize, Serialize};
use std::cell::Cell;
use std::collections::{HashMap, HashSet, VecDeque};

#[derive(Clone, Default)]
pub struct Options {
    pub testnet: bool,
    pub public_data_only: bool,
    pub enable_option_markets: bool,
    /// The owner wallet (EOA or multisig) whose subaccount trades; public.
    pub wallet: Option<String>,
    /// The session key's signing identity.
    pub credentials: Option<safe_cex_engine::signing::Identity>,
    /// The session key's address as the user entered it; startup checks it.
    pub session_key: Option<String>,
    /// Required only when the wallet has more than one subaccount.
    pub subaccount_id: Option<u64>,
}
safe_cex_crypto::redacted_debug!(Options);
impl Options {
    pub fn validate(&self) -> Result<(), String> {
        if self.public_data_only {
            return Ok(());
        }
        safe_cex_crypto::ethereum::get_address(self.wallet.as_deref().unwrap_or(""))
            .map_err(|_| "Derive requires the owner wallet address")?;
        self.credentials
            .as_ref()
            .ok_or("Derive requires its session key")?
            .signing_ref()
            .map_err(|_| "Derive requires its session key")?;
        if let Some(address) = self.session_key.as_deref() {
            safe_cex_crypto::ethereum::get_address(address)
                .map_err(|_| "Derive session key address is not an address")?;
        }
        Ok(())
    }
}

struct Depth {
    symbol: String,
    subscribers: u32,
    book: Book,
    sequence: Option<u64>,
}
enum BookChange {
    Add(String),
    Remove(String),
}
struct Candles {
    subscribers: u32,
    generation: u64,
    last: Option<Candle>,
    timer: Option<TimerId>,
}
pub struct Derive {
    pub(crate) options: Options,
    pub(crate) account: crate::account::Account,
    socket: Option<SocketId>,
    open: bool,
    pub(crate) option_markets: crate::option_markets::OptionMarkets,
    option_interests_dirty: bool,
    feed: Option<FeedId>,
    rpc: Cell<u64>,
    book_pending: Option<(u64, BookChange)>,
    book_queue: VecDeque<BookChange>,
    books: Vec<Depth>,
    candles: HashMap<(String, Interval), Candles>,
    generation: u64,
    pub(crate) signing: HashMap<String, SigningIdentity>,
    /// Each symbol's `(minp, maxp)` order price band from the latest ticker.
    pub(crate) bounds: HashMap<String, (f64, f64)>,
    /// Which band sides the live feed set since the startup ticker read began.
    live_bounds: HashMap<String, (bool, bool)>,
    pub(crate) trading: crate::trading::Trading,
    retry: safe_cex_engine::startup::Backoff<bool>,
    live_tickers: safe_cex_engine::startup::LiveTickers,
}
pub enum Pending {
    Markets {
        context: Context,
        page: u32,
        rows: Vec<Market>,
        signing: HashMap<String, SigningIdentity>,
        symbols: HashSet<String>,
        invalid: bool,
    },
    Tickers {
        context: Context,
    },
    OptionCatalogue(Box<crate::option_markets::CatalogueRead>),
    OptionChain(Box<crate::option_markets::ChainRead>),
    Candles {
        context: Context,
        root: Option<Context>,
        symbol: String,
        interval: Interval,
        generation: Option<u64>,
        rows: Vec<Candle>,
        invalid: bool,
    },
    Account(crate::account::Request),
    Trade(crate::trading::Request),
    History(Box<crate::history::Request>),
}
#[derive(Deserialize)]
pub(crate) struct Envelope<T> {
    pub(crate) result: Option<T>,
    pub(crate) error: Option<RpcError>,
}
#[derive(Deserialize)]
struct PaginationResult {
    pagination: Pagination,
}
#[derive(Deserialize)]
struct Pagination {
    num_pages: u32,
}
#[derive(Deserialize)]
struct TickerResult {
    tickers: HashMap<String, SlimTicker>,
}
#[derive(Deserialize)]
struct Message<'a> {
    #[serde(default)]
    id: Option<u64>,
    #[serde(default)]
    method: Option<&'a str>,
    #[serde(borrow)]
    params: Option<Params<'a>>,
    error: Option<RpcError>,
}
#[derive(Deserialize)]
struct Params<'a> {
    channel: &'a str,
    #[serde(borrow)]
    data: &'a serde_json::value::RawValue,
}
#[derive(Deserialize)]
struct TickerNotification {
    instrument_ticker: SlimTicker,
}
#[derive(Deserialize)]
struct BookNotification {
    publish_id: u64,
    bids: Vec<(Number, Number)>,
    asks: Vec<(Number, Number)>,
}
#[derive(Serialize)]
struct Subscription<'a> {
    id: u64,
    method: &'a str,
    params: Channels<'a>,
}
#[derive(Serialize)]
struct Channels<'a> {
    channels: &'a [String],
}
#[derive(Serialize)]
struct MarketBody {
    instrument_type: &'static str,
    expired: bool,
    page_size: u32,
    page: u32,
}
#[derive(Serialize)]
struct CandleBody<'a> {
    instrument_name: &'a str,
    start_timestamp: i64,
    end_timestamp: i64,
    period: &'static str,
}
pub(crate) const fn policy() -> Policy {
    Policy {
        operation: Operation::Read,
        credential: None,
        timeout_ms: 20_000,
        pacing: None,
        retry: RetryPolicy::Never,
    }
}
impl Derive {
    pub fn new(mut options: Options) -> Self {
        // `validate` accepts addresses with or without `0x`; signing, headers and the
        // startup key check use one form.
        for address in [&mut options.wallet, &mut options.session_key]
            .into_iter()
            .flatten()
        {
            if let Ok(normalized) = safe_cex_crypto::ethereum::get_address(address) {
                *address = normalized;
            }
        }
        Self {
            options,
            account: Default::default(),
            socket: None,
            open: false,
            option_markets: Default::default(),
            option_interests_dirty: false,
            feed: None,
            rpc: Cell::new(0),
            book_pending: None,
            book_queue: VecDeque::new(),
            books: vec![],
            candles: HashMap::new(),
            generation: 0,
            signing: HashMap::new(),
            bounds: HashMap::new(),
            live_bounds: HashMap::new(),
            trading: Default::default(),
            retry: Default::default(),
            live_tickers: Default::default(),
        }
    }
    pub(crate) fn rest(&self) -> &'static str {
        if self.options.testnet {
            "https://testnet.api.derive.xyz/v3"
        } else {
            "https://api.derive.xyz/v3"
        }
    }
    pub(crate) fn ws_host(&self) -> &'static str {
        if self.options.testnet {
            "testnet.api.derive.xyz"
        } else {
            "api.derive.xyz"
        }
    }
    pub(crate) fn ws(&self) -> &'static str {
        if self.options.testnet {
            "wss://testnet.api.derive.xyz/v3/ws"
        } else {
            "wss://api.derive.xyz/v3/ws"
        }
    }
    pub(crate) fn enqueue_read(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        context: Context,
        path: &str,
        body: String,
        pending: Pending,
        at: Option<ArrayAt>,
    ) {
        match cx.request_managed_with_headers(
            context,
            None,
            Method::Post,
            format!("{}/public/{path}", self.rest()),
            &[("Content-Type", "application/json")],
            Some(body),
            pending,
        ) {
            Ok(id) => {
                if let Some(at) = at {
                    cx.stream_response(id, at);
                    cx.venue_parses_items(id);
                }
            }
            Err((pending, error)) => {
                self.on_request_failed(cx, pending, &format!("Derive read refused: {error:?}"))
            }
        }
    }
    fn markets(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        page: u32,
        rows: Vec<Market>,
        signing: HashMap<String, SigningIdentity>,
        symbols: HashSet<String>,
    ) {
        let Ok(context) = cx.http_context(Scope::Background, policy()) else {
            self.retry.failed(cx, true);
            return;
        };
        let body = serde_json::to_string(&MarketBody {
            instrument_type: "perp",
            expired: false,
            page_size: 1000,
            page,
        })
        .unwrap();
        self.enqueue_read(
            cx,
            context.clone(),
            "get_all_instruments",
            body,
            Pending::Markets {
                context,
                page,
                rows,
                signing,
                symbols,
                invalid: false,
            },
            Some(ArrayAt::EnvelopeFieldOrNested("result", "instruments")),
        );
    }
    fn tickers(&mut self, cx: &mut Cx<'_, Pending>) {
        self.live_tickers.begin();
        self.live_bounds.clear();
        let Ok(context) = cx.http_live_context(Scope::Background, policy()) else {
            self.retry.failed(cx, false);
            return;
        };
        self.enqueue_read(
            cx,
            context.clone(),
            "get_tickers",
            r#"{"instrument_type":"perp"}"#.into(),
            Pending::Tickers { context },
            None,
        );
    }
    pub(crate) fn finish_public_startup(&self, cx: &mut Cx<'_, Pending>) {
        cx.store.set_orders(vec![]);
        cx.store.set_positions(vec![]);
        cx.store.set_balance(Default::default());
    }

    fn connect_feed(&mut self, cx: &mut Cx<'_, Pending>) -> Result<(), SocketError> {
        if cx.public_feed_policy() != PublicFeedPolicy::Direct {
            return Ok(());
        }
        let feed = match self.feed {
            Some(feed) => feed,
            None => {
                let feed = cx.register_socket_feed(FeedPolicy {
                    role: SocketChannel::Public,
                    supervision: Config {
                        idle_timeout_ms: 60_000.,
                        ping_interval_ms: Some(30_000.),
                        ..Config::default()
                    },
                    auth: AuthMode::None,
                    recovery: AuthRecovery::Reconnect,
                    permanent_refusal_group: None,
                    traffic: TrafficPolicy::AnyText,
                    controls: ControlPolicy::Native,
                    invalidation: Invalidation::Required,
                    subscription_interval_ms: 0.,
                    close_floors: &[],
                    data_silence: None,
                })?;
                self.feed = Some(feed);
                feed
            }
        };
        if cx.socket_epoch(feed).is_some() {
            return Ok(());
        }
        self.socket = Some(
            cx.connect_socket(feed, SocketSpec::new(self.ws()))?
                .socket(),
        );
        cx.set_socket_interests(feed, self.interests(cx.store, None))?;
        Ok(())
    }
    fn interests(
        &self,
        store: &safe_cex_engine::Store,
        change: Option<&BookChange>,
    ) -> Vec<Interest> {
        let mut channels: Vec<_> = store
            .markets()
            .iter()
            .filter(|market| market.is_perpetual == Some(true))
            .map(|m| Interest::from_wire_args(format!("ticker_slim.{}.1000", m.id)))
            .collect();
        let added = match change {
            Some(BookChange::Add(symbol)) => Some(symbol),
            _ => None,
        };
        if self.options.enable_option_markets {
            let ticket = self.books.iter().map(|book| &book.symbol).chain(added)
                .filter(|symbol| !matches!(change, Some(BookChange::Remove(removed)) if removed == *symbol));
            let requested = self
                .option_markets
                .requested
                .iter()
                .chain(ticket)
                .map(String::as_str);
            let option_symbols =
                safe_cex_engine::option_interest::streamed_options(store, requested, |symbol| {
                    store.is_option_market(symbol)
                });
            channels.extend(
                option_symbols
                    .iter()
                    .filter_map(|symbol| store.market(symbol))
                    .map(|market| {
                        Interest::from_wire_args(format!("ticker_slim.{}.1000", market.id))
                    }),
            );
        }
        // Listeners held before markets loaded subscribe once their instrument is known.
        for symbol in self.books.iter().map(|b| &b.symbol).chain(added) {
            if matches!(change, Some(BookChange::Remove(removed)) if removed == symbol) {
                continue;
            }
            if let Some(market) = store.market(symbol) {
                channels.push(Interest::from_wire_args(format!(
                    "orderbook.{}.1.100",
                    market.id
                )));
            }
        }
        channels
    }
    pub(crate) fn sync_option_interests(&mut self, cx: &mut Cx<'_, Pending>) {
        self.option_interests_dirty = self.book_pending.is_some();
        if self.option_interests_dirty {
            return;
        }
        if let Some(feed) = self.feed.filter(|feed| cx.socket_epoch(*feed).is_some())
            && let Err(error) = cx.set_socket_interests(feed, self.interests(cx.store, None))
        {
            cx.notice(
                Level::Warn,
                code::SUBSCRIPTION_REJECTED,
                format!("Derive option subscription unavailable: {error:?}"),
            );
        }
    }

    fn commit_book_change(&mut self, change: BookChange) {
        match change {
            BookChange::Add(symbol) => self.books.push(Depth {
                symbol,
                subscribers: 1,
                book: Book::default(),
                sequence: None,
            }),
            BookChange::Remove(symbol) => {
                if let Some(i) = self.books.iter().position(|b| b.symbol == symbol) {
                    self.books.remove(i);
                }
            }
        }
    }
    fn queue_book_change(&mut self, cx: &mut Cx<'_, Pending>, change: BookChange) {
        self.book_queue.push_back(change);
        self.flush_book_changes(cx);
    }
    fn flush_book_changes(&mut self, cx: &mut Cx<'_, Pending>) {
        while self.book_pending.is_none() {
            let Some(change) = self.book_queue.pop_front() else {
                break;
            };
            match &change {
                BookChange::Add(symbol) => {
                    if let Some(book) = self.books.iter_mut().find(|book| &book.symbol == symbol) {
                        book.subscribers += 1;
                        continue;
                    }
                }
                BookChange::Remove(symbol) => {
                    let Some(book) = self.books.iter_mut().find(|book| &book.symbol == symbol)
                    else {
                        continue;
                    };
                    if book.subscribers > 1 {
                        book.subscribers -= 1;
                        continue;
                    }
                }
            }
            let Some(feed) = self.feed.filter(|feed| cx.socket_epoch(*feed).is_some()) else {
                self.commit_book_change(change);
                continue;
            };
            match cx.set_socket_interests(feed, self.interests(cx.store, Some(&change))) {
                Ok(proposal) => self.book_pending = Some((proposal, change)),
                Err(error) => cx.notice(
                    Level::Warn,
                    code::SUBSCRIPTION_REJECTED,
                    format!("Derive subscription unavailable: {error:?}"),
                ),
            }
        }
    }
    fn candle_request(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        symbol: String,
        interval: Interval,
        bounds: (f64, f64),
        root: Option<Context>,
        generation: Option<u64>,
    ) {
        let (from, to) = bounds;
        let Some(market) = cx.store.market(&symbol) else {
            if let Some(root) = root {
                let _ = cx.fail_context(&root, "Unknown Derive candle market");
            }
            return;
        };
        let id = market.id.clone();
        let context = match &root {
            Some(root) => cx.http_leg_context(root, policy()),
            None => cx.http_live_context(Scope::Background, policy()),
        };
        let Ok(context) = context else {
            if let Some(root) = root {
                let _ = cx.fail_context(&root, "Derive candle read unavailable");
            } else if let Some(generation) = generation
                && let Some(state) = self.candles.get_mut(&(symbol, interval))
                && state.generation == generation
            {
                cx.notice(
                    Level::Warn,
                    code::REQUEST_FAILED,
                    "Derive candle read unavailable",
                );
                state.timer = Some(cx.set_timer(10_000.));
            }
            return;
        };
        let body = serde_json::to_string(&CandleBody {
            instrument_name: &id,
            start_timestamp: (from / 1000.).floor() as i64,
            end_timestamp: (to / 1000.).floor() as i64,
            period: period(interval).unwrap(),
        })
        .unwrap();
        self.enqueue_read(
            cx,
            context.clone(),
            "get_tradingview_chart_data",
            body,
            Pending::Candles {
                context,
                root,
                symbol,
                interval,
                generation,
                rows: vec![],
                invalid: false,
            },
            Some(ArrayAt::Field("result")),
        );
    }
    fn poll(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        symbol: String,
        interval: Interval,
        generation: u64,
    ) {
        let now = cx.protocol_now();
        self.candle_request(
            cx,
            symbol,
            interval,
            (now - interval.ms() * 2., now),
            None,
            Some(generation),
        );
    }
    /// The market list came back as an error. An account's first list refused for good ends its
    /// startup, since the account is read only after it; any other answer is read again.
    fn markets_refused(&mut self, cx: &mut Cx<'_, Pending>, response: Response<'_>) {
        let error = serde_json::from_str::<Envelope<serde::de::IgnoredAny>>(response.body)
            .ok()
            .and_then(|envelope| envelope.error)
            .map_or_else(
                || {
                    safe_cex_engine::VenueError::new(format!(
                        "Derive read refused: HTTP {}",
                        response.status
                    ))
                },
                |error| crate::account::rpc_error(&error, "read"),
            );
        cx.notice(Level::Warn, code::REQUEST_FAILED, &error.message);
        if self.private()
            && !cx.store.loaded().markets
            && crate::account::refuses_account(&error, true)
        {
            cx.startup_failed(error);
            return;
        }
        self.retry.failed(cx, true);
    }
    fn failed(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending, error: &str) {
        cx.notice(
            Level::Warn,
            code::REQUEST_FAILED,
            format!("Derive: {error}"),
        );
        match pending {
            Pending::Markets { context, .. } => {
                let _ = cx.finish_http_context(&context);
                self.retry.failed(cx, true);
            }
            Pending::Tickers { context } => {
                let _ = cx.finish_http_context(&context);
                self.retry.failed(cx, false);
            }
            Pending::Candles {
                context,
                root,
                symbol,
                interval,
                generation,
                ..
            } => {
                let _ = cx.finish_http_context(&context);
                if let Some(root) = root {
                    let _ = cx.fail_context(&root, error);
                }
                if let Some(generation) = generation
                    && let Some(state) = self.candles.get_mut(&(symbol, interval))
                    && state.generation == generation
                {
                    state.timer = Some(cx.set_timer(10_000.));
                }
            }
            Pending::OptionCatalogue(read) => self.option_catalogue_response(cx, *read, Err(error)),
            Pending::OptionChain(read) => self.option_chain_response(cx, *read, Err(error)),
            pending @ Pending::Account(_) => self.on_account_failed(cx, pending, error),
            Pending::Trade(request) => self.trade_response(cx, request, Err(error)),
            Pending::History(request) => {
                self.history_reject(cx, *request, safe_cex_engine::VenueError::new(error))
            }
        }
    }
}
impl Venue for Derive {
    /// 5 matching requests in each 5 s per wallet, cancels included:
    /// https://docs.derive.xyz/rate-limits
    fn order_limit(&self) -> Option<safe_cex_engine::OrderLimit> {
        Some(safe_cex_engine::OrderLimit::per(5, 5_000))
    }
    /// Every command write is a managed request its command owns (TEAL-872).
    fn fences_command_writes() -> bool {
        true
    }

    type Pending = Pending;
    fn display_name(&self) -> Option<&str> {
        Some("Derive")
    }
    fn http_plans() -> bool {
        true
    }
    fn http_pacing(&self) -> &[safe_cex_engine::request_context::Pacing] {
        &[crate::option_markets::PUBLIC_PACING]
    }
    fn dispatch_nonce() -> bool {
        true
    }
    fn http_release() -> safe_cex_engine::HttpRelease<Self> {
        safe_cex_engine::HttpRelease::NonceUnscheduled(|_, _, _| Ok(()))
    }
    fn address_nonce_domain(&self) -> Option<&'static safe_cex_engine::nonce::NonceDomain> {
        Some(&safe_cex_engine::nonce::DERIVE)
    }
    fn public_address_slots(&self) -> safe_cex_engine::AddressSetupSlots {
        if self.options.public_data_only || self.options.validate().is_err() {
            safe_cex_engine::AddressSetupSlots::None
        } else {
            safe_cex_engine::AddressSetupSlots::Primary
        }
    }
    /// `cancel_by_instrument` "cancels every open order for a subaccount on a single instrument"
    /// (docs.derive.xyz), and the stops after it leave out those already cancelled.
    fn symbol_cancel_passes_cancelled(&self) -> bool {
        true
    }
    /// One request cancels one order, so the engine sends each as its own part.
    fn splits_cancels() -> bool {
        true
    }
    /// `on_command` plans or refuses `CancelOrdersWithSymbols` itself.
    fn answers_cancel_with_symbols(&self) -> bool {
        true
    }
    /// Its request for an instrument leaves untriggered stops, which are cancelled by the ID in our own list.
    fn symbol_cancel_needs_list(&self) -> bool {
        true
    }
    fn reconcile_uncertain(&mut self, cx: &mut Cx<'_, Pending>, _symbols: Option<&[String]>) {
        self.request_snapshot(cx);
    }
    // Every published snapshot commits both order lists' cover (`ORDERS_READ`).
    fn refreshes_orders(&self) -> bool {
        true
    }
    fn on_http_owner_retired_preflight(
        &mut self,
        retired: &safe_cex_engine::request_context::HttpOwnerRetirement,
    ) -> Option<safe_cex_engine::request_context::Preflight> {
        self.trade_owner_retired(retired)
    }
    fn on_http_preflight_ready(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        owner: &safe_cex_engine::request_context::Preflight,
    ) {
        self.trade_preflight_ready(cx, owner);
    }
    fn on_http_plan_ready(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        owner: &safe_cex_engine::request_context::Plan,
    ) {
        self.trade_plan_ready(cx, owner);
    }
    fn capture_http_reconciliation(
        &self,
        pending: &Pending,
    ) -> Result<
        safe_cex_engine::request_context::ReconciliationData,
        safe_cex_engine::request_context::Error,
    > {
        match pending {
            Pending::Trade(request) => request.reconciliation(),
            _ => Err(safe_cex_engine::request_context::Error::Invalid),
        }
    }
    fn startup_reads(pending: &Pending) -> safe_cex_engine::startup::Sections {
        use safe_cex_engine::startup::Sections as S;
        match pending {
            Pending::Markets { .. } => S::MARKETS,
            Pending::Tickers { .. } => S::TICKERS,
            Pending::Account(request) if request.startup() => S::ACCOUNT,
            _ => S::NONE,
        }
    }
    fn start(&mut self, cx: &mut Cx<'_, Pending>) {
        if let Err(error) = self.options.validate() {
            cx.startup_failed(
                safe_cex_engine::VenueError::new(error)
                    .kind(safe_cex_engine::ErrorKind::InvalidInput),
            );
            return;
        }
        self.markets(cx, 1, vec![], HashMap::new(), HashSet::new());
    }
    fn managed_sockets() -> bool {
        true
    }
    /// `get_order_history` has no order id or status filter, so the engine refuses both
    /// rather than ignore them.
    /// The ticker carries no trade price: `last` is always the mark.
    fn last_is_trade(&self, _: &safe_cex_engine::Store, _: &str) -> bool {
        false
    }
    fn capabilities(&self) -> safe_cex_engine::Capabilities {
        safe_cex_engine::Capabilities {
            reduce_only_market: true,
            reject_order_history_filters: true,
            order_read_covers: true,
            options: self
                .options
                .enable_option_markets
                .then_some(crate::option_markets::CAPABILITIES),
            nuke_account_cancel: true,
            ..safe_cex_engine::Capabilities::BASE
        }
    }
    fn socket_capabilities() -> safe_cex_engine::socket_lifecycle::SocketCapabilities {
        safe_cex_engine::socket_lifecycle::SocketCapabilities { handoff: false }
    }
    fn socket_control(
        &self,
        _: &safe_cex_engine::Store,
        feed: FeedId,
        _: bool,
        text: &str,
    ) -> Control {
        if self.is_private_feed(feed) {
            return self.private_control(text);
        }
        if text == "pong" {
            Control::Pong
        } else {
            Control::Other
        }
    }
    fn on_socket_event(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        event: LifecycleEvent,
    ) -> Result<(), SocketError> {
        let feed = match &event {
            LifecycleEvent::Opened(e) | LifecycleEvent::Ping(e) | LifecycleEvent::RetryLogin(e) => {
                e.feed()
            }
            LifecycleEvent::Ready { epoch, .. }
            | LifecycleEvent::Authenticated { epoch, .. }
            | LifecycleEvent::AuthFailure { epoch, .. }
            | LifecycleEvent::Retired { epoch, .. } => epoch.feed(),
            LifecycleEvent::Reconnect(feed)
            | LifecycleEvent::InterestsCommitted { feed, .. }
            | LifecycleEvent::InterestsRefused { feed, .. } => *feed,
        };
        if self.is_private_feed(feed) {
            return self.private_socket_event(cx, event);
        }
        match event {
            LifecycleEvent::Opened(epoch) => {
                self.socket = Some(epoch.socket());
                self.open = true;
                self.rpc.set(0);
            }
            LifecycleEvent::Ping(epoch) => cx.send(epoch.socket(), ControlFrame::heartbeat("ping")),
            LifecycleEvent::Reconnect(_) => self.connect_feed(cx)?,
            LifecycleEvent::Retired { .. } => {
                self.socket = None;
                self.open = false;
                if let Some((_, change)) = self.book_pending.take() {
                    self.commit_book_change(change);
                }
                self.flush_book_changes(cx);
                for depth in &mut self.books {
                    depth.book.clear();
                    depth.sequence = None;
                    cx.book_changed(&depth.symbol);
                }
            }
            LifecycleEvent::InterestsCommitted { proposal, .. } => {
                if self
                    .book_pending
                    .as_ref()
                    .is_some_and(|(id, _)| *id == proposal)
                {
                    let (_, change) = self.book_pending.take().expect("matching proposal");
                    self.commit_book_change(change);
                    self.flush_book_changes(cx);
                    if self.option_interests_dirty {
                        self.sync_option_interests(cx);
                    }
                }
            }
            LifecycleEvent::InterestsRefused {
                proposal, error, ..
            } => {
                if self
                    .book_pending
                    .as_ref()
                    .is_some_and(|(id, _)| *id == proposal)
                {
                    self.book_pending = None;
                    self.flush_book_changes(cx);
                    if self.option_interests_dirty {
                        self.sync_option_interests(cx);
                    }
                }
                cx.notice(
                    Level::Warn,
                    code::SUBSCRIPTION_REJECTED,
                    format!("Derive subscription refused: {error:?}"),
                );
            }
            _ => {}
        }
        Ok(())
    }
    fn subscription_interest(
        &self,
        store: &safe_cex_engine::Store,
        topic: &safe_cex_engine::SubscriptionTopic,
    ) -> Option<(FeedId, String)> {
        let safe_cex_engine::SubscriptionTopic::OrderBook { symbol } = topic else {
            return None;
        };
        Some((
            self.feed?,
            format!("orderbook.{}.1.100", store.market(symbol)?.id),
        ))
    }
    fn encode_socket_interests(
        &self,
        store: &safe_cex_engine::Store,
        feed: FeedId,
        subscribe: bool,
        interests: &[Interest],
        emit: &mut dyn FnMut(EncodedBatch) -> Result<(), SocketError>,
    ) -> Result<(), SocketError> {
        if self.is_private_feed(feed) {
            return self.encode_private_interests(subscribe, interests, emit);
        }
        if self.feed != Some(feed) {
            return Err(SocketError::Stale);
        }
        let method = if subscribe {
            "subscribe"
        } else {
            "unsubscribe"
        };
        let mut ticker_items: Vec<_> = interests
            .iter()
            .filter(|i| i.key.starts_with("ticker_slim."))
            .collect();
        ticker_items.sort_by_key(|item| {
            item.key
                .strip_prefix("ticker_slim.")
                .and_then(|key| key.strip_suffix(".1000"))
                .and_then(|id| store.market_index_by_id(id))
                .unwrap_or(u32::MAX)
        });
        let mut send = |items: Vec<&Interest>| -> Result<(), SocketError> {
            if items.is_empty() {
                return Ok(());
            }
            let id = self.rpc.get().checked_add(1).ok_or(SocketError::Capacity)?;
            let channels: Vec<String> = items.iter().map(|i| i.wire_args.to_string()).collect();
            let text = serde_json::to_string(&Subscription {
                id,
                method,
                params: Channels {
                    channels: &channels,
                },
            })
            .map_err(|_| SocketError::InvalidInterest)?;
            emit(EncodedBatch {
                text,
                covered_keys: items.iter().map(|i| i.key.clone()).collect(),
            })?;
            self.rpc.set(id);
            Ok(())
        };
        send(ticker_items)?;
        let mut book_items: Vec<_> = interests
            .iter()
            .filter(|i| i.key.starts_with("orderbook."))
            .collect();
        book_items.sort_by_key(|item| {
            self.books
                .iter()
                .position(|b| {
                    store.market(&b.symbol).is_some_and(|market| {
                        item.key.as_ref() == format!("orderbook.{}.1.100", market.id)
                    })
                })
                .unwrap_or(usize::MAX)
        });
        for item in book_items {
            send(vec![item])?;
        }
        Ok(())
    }
    fn on_open(&mut self, _: &mut Cx<'_, Pending>, _: SocketId) {}
    fn on_message(&mut self, cx: &mut Cx<'_, Pending>, socket: SocketId, text: &str) {
        if self.is_private_socket(socket) {
            self.private_message(cx, text);
            return;
        }
        if self.socket != Some(socket) || !self.open {
            return;
        }
        if text == "ping" {
            cx.send(socket, ControlFrame::heartbeat("pong"));
            return;
        }
        if text == "pong" {
            return;
        }
        let Ok(message) = serde_json::from_str::<Message<'_>>(text) else {
            return;
        };
        if message.id.is_some() {
            if let Some(error) = message.error {
                cx.notice(
                    Level::Warn,
                    code::SUBSCRIPTION_REJECTED,
                    format!("Derive subscription rejected: {}", error.message),
                );
            }
            return;
        }
        let Some(params) = message
            .params
            .filter(|_| message.method == Some("subscription"))
        else {
            return;
        };
        if let Some(id) = params
            .channel
            .strip_prefix("ticker_slim.")
            .and_then(|s| s.strip_suffix(".1000"))
        {
            let Some(symbol) = cx.store.market_by_id(id).map(|m| m.symbol.clone()) else {
                return;
            };
            let Ok(row) = serde_json::from_str::<TickerNotification>(params.data.get()) else {
                return;
            };
            let t = &row.instrument_ticker;
            if cx.store.is_option_market(&symbol) {
                if let Some(index) = cx.store.ensure_ticker(&symbol) {
                    let mark = u16::from(t.mark.is_some());
                    let underlying = u16::from(t.index.is_some());
                    let observed = (mark << 2) | (mark << 3) | (underlying << 4);
                    cx.store
                        .update_ticker_at_observed(index, observed, |ticker| {
                            t.apply_option_prices(ticker);
                        });
                    cx.store.set_option_ticker(index, t.option_quote());
                }
                return;
            }
            let mask = u16::from(t.b.is_some())
                | (u16::from(t.a.is_some()) << 1)
                | (u16::from(t.mark.is_some()) << 2)
                | (u16::from(t.mark.is_some()) << 3)
                | (u16::from(t.index.is_some()) << 4)
                | (u16::from(t.stats.as_ref().is_some_and(|s| s.p.is_some())) << 5)
                | (u16::from(t.stats.as_ref().is_some_and(|s| s.oi.is_some())) << 6)
                | (u16::from(t.f.is_some()) << 7)
                | (u16::from(t.t.is_some()) << 8)
                | (u16::from(t.stats.as_ref().is_some_and(|s| s.c.is_some())) << 9)
                | (u16::from(t.stats.as_ref().is_some_and(|s| s.v.is_some())) << 10);
            cx.store.update_ticker(&symbol, |ticker| t.apply(ticker));
            t.bounds(self.bounds.entry(symbol.clone()).or_default());
            let live = self.live_bounds.entry(symbol.clone()).or_default();
            live.0 |= t.minp.is_some_and(|n| n.0.is_finite() && n.0 > 0.);
            live.1 |= t.maxp.is_some_and(|n| n.0.is_finite() && n.0 > 0.);
            self.live_tickers.record(cx.store, &symbol, mask);
        } else if let Some(id) = params
            .channel
            .strip_prefix("orderbook.")
            .and_then(|s| s.strip_suffix(".1.100"))
        {
            let Some(market) = cx.store.market_by_id(id) else {
                return;
            };
            let Some(depth) = self.books.iter_mut().find(|b| b.symbol == market.symbol) else {
                return;
            };
            let Ok(row) = serde_json::from_str::<BookNotification>(params.data.get()) else {
                return;
            };
            if depth
                .sequence
                .is_some_and(|previous| row.publish_id <= previous)
            {
                return;
            }
            depth.sequence = Some(row.publish_id);
            let mut bids: Vec<_> = row
                .bids
                .into_iter()
                .map(|(p, a)| (p.0, a.0))
                .filter(|(p, a)| *p > 0. && *a > 0.)
                .collect();
            let mut asks: Vec<_> = row
                .asks
                .into_iter()
                .map(|(p, a)| (p.0, a.0))
                .filter(|(p, a)| *p > 0. && *a > 0.)
                .collect();
            bids.sort_by(|a, b| b.0.total_cmp(&a.0));
            asks.sort_by(|a, b| a.0.total_cmp(&b.0));
            depth.book.load_sorted_owned(BookSide::Bids, bids);
            depth.book.load_sorted_owned(BookSide::Asks, asks);
            cx.book_changed(&depth.symbol);
        }
    }
    fn on_close(&mut self, _: &mut Cx<'_, Pending>, _: SocketId, _: u16) {}
    fn on_item(&mut self, cx: &mut Cx<'_, Pending>, pending: &mut Pending, item: &str) {
        match pending {
            Pending::Markets {
                context,
                rows,
                signing,
                symbols,
                invalid,
                ..
            } if cx.validate_http_context(context).is_ok() => {
                let Ok(row) = serde_json::from_str::<Instrument<'_>>(item) else {
                    safe_cex_engine::startup::skipped_row(cx);
                    return;
                };
                if let Some((market, identity)) = row.project() {
                    if signing.contains_key(&market.id) || !symbols.insert(market.symbol.clone()) {
                        *invalid = true;
                        return;
                    }
                    signing.insert(market.id.clone(), identity);
                    rows.push(market);
                }
            }
            Pending::Candles {
                context,
                root,
                rows,
                invalid,
                ..
            } => {
                let valid = root.as_ref().map_or_else(
                    || cx.validate_background_read_http_delivery(context),
                    |root| cx.validate_read_http_delivery(root, context),
                );
                if valid.is_err() {
                    return;
                }
                match serde_json::from_str::<CandleRow>(item) {
                    Ok(row) => rows.push(row.into()),
                    Err(_) => *invalid = true,
                }
            }
            Pending::History(request) => self.history_item(cx, request, item),
            _ => {}
        }
    }
    fn on_response(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending, response: Response<'_>) {
        let pending = match pending {
            Pending::Account(request) => {
                self.account_response(cx, request, response);
                return;
            }
            Pending::Trade(request) => {
                self.trade_response(cx, request, Ok(response));
                return;
            }
            Pending::History(request) => {
                self.history_response(cx, *request, response);
                return;
            }
            Pending::OptionCatalogue(read) => {
                self.option_catalogue_response(cx, *read, Ok(response));
                return;
            }
            Pending::OptionChain(read) => {
                self.option_chain_response(cx, *read, Ok(response));
                return;
            }
            pending => pending,
        };
        if !(200..300).contains(&response.status) {
            self.failed(cx, pending, &format!("HTTP {}", response.status));
            return;
        }
        match pending {
            Pending::Account(_)
            | Pending::Trade(_)
            | Pending::History(_)
            | Pending::OptionCatalogue(_)
            | Pending::OptionChain(_) => {
                unreachable!("routed above")
            }
            Pending::Markets {
                context,
                page,
                rows,
                signing,
                symbols,
                invalid,
            } => {
                let live = cx.validate_http_context(&context).is_ok();
                let _ = cx.finish_http_context(&context);
                if !live {
                    return;
                }
                let envelope = serde_json::from_str::<Envelope<PaginationResult>>(response.body);
                let pages = envelope.ok().and_then(|e| {
                    if e.error.is_none() {
                        e.result.map(|r| r.pagination.num_pages)
                    } else {
                        None
                    }
                });
                let Some(pages) = pages.filter(|n| *n >= page) else {
                    self.retry.failed(cx, true);
                    return;
                };
                if invalid {
                    self.retry.failed(cx, true);
                    return;
                }
                if page < pages {
                    self.markets(cx, page + 1, rows, signing, symbols);
                    return;
                }
                if rows.is_empty() {
                    self.retry.failed(cx, true);
                    return;
                }
                self.retry.succeeded(cx, &true);
                self.signing = signing;
                cx.store.set_markets(rows);
                if !cx.frame_fed() {
                    if let Err(error) = self.connect_feed(cx) {
                        cx.notice(
                            Level::Warn,
                            code::STREAM_UNAVAILABLE,
                            format!("Derive socket unavailable: {error:?}"),
                        );
                    }
                    self.tickers(cx);
                }
            }
            Pending::Tickers { context } => {
                let live = cx.validate_http_context(&context).is_ok();
                let _ = cx.finish_http_context(&context);
                if !live {
                    return;
                }
                let result = serde_json::from_str::<Envelope<TickerResult>>(response.body)
                    .ok()
                    .and_then(|e| if e.error.is_none() { e.result } else { None });
                let Some(result) = result else {
                    self.retry.failed(cx, false);
                    return;
                };
                let mut rows = Vec::new();
                for market in cx
                    .store
                    .markets()
                    .iter()
                    .filter(|market| market.is_perpetual == Some(true))
                {
                    let mut ticker = Ticker {
                        id: market.id.clone(),
                        symbol: market.symbol.clone(),
                        ..Default::default()
                    };
                    if let Some(row) = result.tickers.get(&market.id) {
                        row.apply(&mut ticker);
                        // A side the live feed already set is newer than this read.
                        let band = self.bounds.entry(market.symbol.clone()).or_default();
                        let live = self
                            .live_bounds
                            .get(&market.symbol)
                            .copied()
                            .unwrap_or_default();
                        let mut read = *band;
                        row.bounds(&mut read);
                        if !live.0 {
                            band.0 = read.0;
                        }
                        if !live.1 {
                            band.1 = read.1;
                        }
                    }
                    rows.push(ticker);
                }
                self.live_tickers.finish(cx.store, &mut rows);
                self.live_bounds.clear();
                cx.store.set_tickers(rows);
                self.retry.succeeded(cx, &false);
                if self.private() {
                    self.account_start(cx);
                } else if self.options.enable_option_markets {
                    self.load_option_catalogue(cx);
                } else {
                    self.finish_public_startup(cx);
                }
            }
            Pending::Candles {
                context,
                root,
                symbol,
                interval,
                generation,
                mut rows,
                invalid,
            } => {
                let valid = root
                    .as_ref()
                    .map_or_else(
                        || cx.validate_background_read_http_delivery(&context),
                        |root| cx.validate_read_http_delivery(root, &context),
                    )
                    .is_ok();
                let _ = cx.finish_http_context(&context);
                if !valid {
                    return;
                }
                let envelope =
                    serde_json::from_str::<Envelope<serde::de::IgnoredAny>>(response.body);
                if invalid
                    || envelope
                        .ok()
                        .is_none_or(|e| e.error.is_some() || e.result.is_none())
                {
                    if let Some(root) = root {
                        let _ = cx.fail_context(&root, "Malformed Derive candles");
                    } else {
                        cx.notice(
                            Level::Warn,
                            code::REQUEST_FAILED,
                            "Malformed Derive candles",
                        );
                    }
                } else {
                    safe_cex_engine::model::sort_candles_by_time(&mut rows);
                    if let Some(root) = root {
                        let _ = cx.done_context(&root, serde_json::to_string(&rows).unwrap());
                    }
                    if let Some(generation) = generation
                        && let Some(state) = self.candles.get_mut(&(symbol.clone(), interval))
                        && state.generation == generation
                    {
                        if state.last.is_none() {
                            if let Some(candle) = rows.last().copied() {
                                cx.candle(&symbol, interval, candle);
                                state.last = Some(candle);
                            }
                        } else {
                            let previous = state.last.expect("checked above");
                            for candle in rows {
                                if candle.timestamp >= previous.timestamp && candle != previous {
                                    cx.candle(&symbol, interval, candle);
                                    state.last = Some(candle);
                                }
                            }
                        }
                    }
                }
                if let Some(generation) = generation
                    && let Some(state) = self.candles.get_mut(&(symbol, interval))
                    && state.generation == generation
                {
                    state.timer = Some(cx.set_timer(10_000.));
                }
            }
        }
    }
    fn on_request_failed(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending, error: &str) {
        self.failed(cx, pending, error);
    }
    fn on_stream_error(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        pending: Pending,
        response: Response<'_>,
    ) {
        match pending {
            Pending::History(request) => self.history_stream_error(cx, *request, response),
            Pending::Markets { context, .. } => {
                let live = cx.validate_http_context(&context).is_ok();
                let _ = cx.finish_http_context(&context);
                if live {
                    self.markets_refused(cx, response);
                }
            }
            pending => self.failed(
                cx,
                pending,
                &format!(
                    "response did not contain the expected list: {}",
                    response.body
                ),
            ),
        }
    }
    fn on_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) {
        if self.option_timer(cx, timer) || self.account_timer(cx, timer) {
            return;
        }
        if let Some(markets) = self.retry.on_timer(timer) {
            if markets {
                self.markets(cx, 1, vec![], HashMap::new(), HashSet::new());
            } else {
                self.tickers(cx);
            }
            return;
        }
        let next = self
            .candles
            .iter_mut()
            .find_map(|((symbol, interval), state)| {
                if state.timer == Some(timer) {
                    state.timer = None;
                    Some((symbol.clone(), *interval, state.generation))
                } else {
                    None
                }
            });
        if let Some((symbol, interval, generation)) = next {
            self.poll(cx, symbol, interval, generation);
        }
    }
    fn on_command(&mut self, cx: &mut Cx<'_, Pending>, command: Command) {
        match command {
            Command::SetTickerSymbols { symbols } => {
                if self.options.enable_option_markets && self.option_markets.requested != symbols {
                    self.option_markets.requested = symbols;
                    self.sync_option_interests(cx);
                }
            }
            Command::FetchOptionChains { .. } => self.fetch_option_chains(cx),
            Command::FetchOptionChain { query, .. } => self.fetch_option_chain(cx, query),
            Command::SubscribeOrderBook { symbol } => {
                if cx.store.loaded().markets && cx.store.market(&symbol).is_none() {
                    cx.notice(
                        Level::Warn,
                        code::COMMAND_UNSUPPORTED,
                        "Unknown Derive market",
                    );
                    return;
                }
                self.queue_book_change(cx, BookChange::Add(symbol));
            }
            Command::UnsubscribeOrderBook { symbol } => {
                self.queue_book_change(cx, BookChange::Remove(symbol))
            }
            Command::SubscribeCandles { symbol, interval } => {
                if period(interval).is_none() || cx.store.market(&symbol).is_none() {
                    cx.notice(
                        Level::Warn,
                        code::COMMAND_UNSUPPORTED,
                        "Unsupported Derive candle interval or market",
                    );
                    return;
                }
                let key = (symbol.clone(), interval);
                if let Some(state) = self.candles.get_mut(&key) {
                    state.subscribers += 1;
                    return;
                }
                self.generation += 1;
                let generation = self.generation;
                self.candles.insert(
                    key,
                    Candles {
                        subscribers: 1,
                        generation,
                        last: None,
                        timer: None,
                    },
                );
                self.poll(cx, symbol, interval, generation);
            }
            Command::UnsubscribeCandles { symbol, interval } => {
                let key = (symbol, interval);
                if let Some(state) = self.candles.get_mut(&key) {
                    state.subscribers -= 1;
                    if state.subscribers == 0 {
                        if let Some(timer) = state.timer {
                            cx.clear_timer(timer);
                        }
                        self.candles.remove(&key);
                    }
                }
            }
            Command::FetchCandles {
                symbol,
                interval,
                limit,
                from_ms,
                to_ms,
                ..
            } => {
                let root = match cx.admit_caller_read_root(None, None) {
                    Ok(root) => root,
                    Err(_) => return,
                };
                if period(interval).is_none() {
                    let _ = cx.fail_context(&root, interval.unsupported("Derive"));
                    return;
                }
                let to = to_ms.unwrap_or_else(|| cx.protocol_now());
                let from = from_ms
                    .unwrap_or(to - interval.ms() * f64::from(limit.unwrap_or(500).min(1000)));
                if !from.is_finite() || !to.is_finite() || from < 0. || from > to {
                    let _ = cx.fail_context(&root, "Invalid candle time range");
                    return;
                }
                self.candle_request(cx, symbol, interval, (from, to), Some(root), None);
            }
            Command::Query { command, query } => self.query(cx, command, query),
            other @ (Command::PlaceOrders { .. }
            | Command::CancelOrders { .. }
            | Command::CancelOrdersWithSymbols { .. }
            | Command::CancelSymbolOrders { .. }
            | Command::AmendOrder { .. }) => self.trade_command(cx, other),
            other => {
                if other.completion_id().is_some() {
                    let operation = if matches!(
                        other,
                        Command::PlaceOrders { .. }
                            | Command::CancelOrders { .. }
                            | Command::CancelOrdersWithSymbols { .. }
                            | Command::CancelSymbolOrders { .. }
                            | Command::AmendOrder { .. }
                            | Command::AmendOrderWithSymbol { .. }
                            | Command::SetLeverage { .. }
                            | Command::SetMarginType { .. }
                            | Command::SetPositionMode { .. }
                            | Command::SetStpMode { .. }
                    ) {
                        Operation::Mutation
                    } else {
                        Operation::Read
                    };
                    cx.refuse_command(operation, "Derive does not support this operation yet");
                }
            }
        }
    }
    fn book(&self, symbol: &str) -> Option<&Book> {
        self.books
            .iter()
            .find(|book| book.symbol == symbol)
            .map(|book| &book.book)
    }
    fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
        Box::new(self.books.iter().map(|b| (b.symbol.as_str(), &b.book)))
    }
}

#[cfg(test)]
#[path = "../tests/support/late_market_refusal.rs"]
mod late_market_refusal;
