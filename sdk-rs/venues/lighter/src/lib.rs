//! Lighter perpetuals: deterministic public streams and engine-owned recovery.
use safe_cex_engine::ControlFrame;
mod account;
mod history;
mod identity;
mod limits;
pub mod registration;
pub mod sign;
mod telemetry;
mod trading;
mod venue_state;
mod wire;
use safe_cex_engine::book::{Book, BookSide};
use safe_cex_engine::json::ArrayAt;
use safe_cex_engine::log::code;
use safe_cex_engine::model::{
    Candle, Interval, Limits, Market, MinMax, Position, PositionSide, Precision, Ticker,
};
use safe_cex_engine::request_context::{Context, Operation, Policy, RetryPolicy, Scope};
use safe_cex_engine::socket::{Config, Timeout};
use safe_cex_engine::socket_lifecycle::{
    AuthMode, AuthRecovery, ControlPolicy, EncodedBatch, FeedId, FeedPolicy, Interest,
    Invalidation, LifecycleEvent, RetireReason, SocketCapabilities, SocketError, TrafficPolicy,
};
use safe_cex_engine::{
    Command, CommandId, Cx, ErrorKind, Method, PublicFeedPolicy, Response, SocketChannel, SocketId,
    Store, SubscriptionTopic, TimerId, Venue, VenueError,
};
use std::collections::{BTreeSet, HashMap, HashSet};
use wire::*;

fn revalue_position(position: &mut Position, price: f64) {
    if position.contracts != 0.0 {
        let sign = if position.side == PositionSide::Long {
            1.0
        } else {
            -1.0
        };
        position.unrealized_pnl = sign * position.contracts * (price - position.entry_price);
    }
}

#[derive(Clone)]
pub struct Options {
    pub testnet: bool,
    pub robinhood: bool,
    pub public_data_only: bool,
    pub identity: Option<safe_cex_engine::signing::Identity>,
    pub l1_address: Option<String>,
    pub remote_signer: bool,
    pub signer_provider: Option<String>,
    pub application_id: Option<String>,
    pub api_key_index: Option<String>,
    pub integrator_account_index: Option<u64>,
    /// Builder-fee exempt: orders carry no integrator, with no tier check or approval read.
    /// Set only by the registry from `EngineOptions::builder_fee_exempt`.
    pub skip_builder_fee: bool,
    pub builder_fee: safe_cex_engine::builder_fee::BuilderFee,
    pub stop_slippage_pct: f64,
    /// The host sends this account's sockets through Tealstreet's WS route, where
    /// read-only promotion does not apply: legacy promoted the direct route only.
    pub ws_routed: bool,
}
safe_cex_crypto::redacted_debug!(Options);

impl Default for Options {
    fn default() -> Self {
        Self {
            testnet: false,
            robinhood: false,
            public_data_only: false,
            identity: None,
            l1_address: None,
            remote_signer: false,
            signer_provider: None,
            application_id: None,
            api_key_index: None,
            integrator_account_index: None,
            skip_builder_fee: false,
            builder_fee: Default::default(),
            stop_slippage_pct: 1.0,
            ws_routed: false,
        }
    }
}
type TickerSeed = (String, Ticker, Option<(f64, f64)>);
pub enum Pending {
    Account {
        context: Context,
        request: account::Request,
    },
    History(history::Request),
    Identity(identity::Request),
    Trade(trading::Request),
    /// A background read proving an acknowledged placement.
    Proof {
        context: Context,
        read: trading::ProofRead,
    },
    Tier {
        plan: safe_cex_engine::request_context::Plan,
        slot: safe_cex_engine::request_context::plan::Slot,
        context: Context,
    },
    Markets {
        context: Context,
        fallback: bool,
        rows: Vec<Market>,
        metadata: HashMap<String, MarketMeta>,
        failed: bool,
    },
    Tickers {
        context: Context,
        rows: Vec<TickerSeed>,
        failed: bool,
        revision: u64,
    },
    Depth {
        context: Context,
        symbol: String,
        revision: u64,
        generation: u64,
    },
    Candles {
        context: Context,
        command: Option<CommandId>,
        symbol: String,
        interval: Interval,
        rows: Vec<Candle>,
        failed: bool,
        revision: u64,
        generation: Option<u64>,
    },
}
#[derive(Clone, Debug, Default)]
pub struct MarketMeta {
    pub size_decimals: u32,
    pub price_decimals: u32,
    pub min_quote: f64,
    pub margin_mode: u8,
    pub initial_margin_fraction: f64,
    pub maintenance_margin_fraction: f64,
    pub initial_last_price: f64,
    /// The leverage the venue applies until the account sets one: its default
    /// fraction, which can sit far below the maximum (robinhood: 2x of 20x).
    pub default_leverage: Option<f64>,
}
const TICKER_TOPICS_PER_SECOND: usize = 2;
/// One managed feed; the engine owns its epochs, deadlines, pings and backoff.
#[derive(Default)]
struct Connection {
    feed: Option<FeedId>,
    /// The current epoch's socket, from connect until retirement.
    socket: Option<SocketId>,
    open: bool,
    /// Retired: only the engine's Reconnect (never, once stopped) connects it again.
    parked: bool,
    /// Lighter answers a restricted IP read-only on `?readonly=true`; it never reverts.
    read_only: bool,
    /// Read-only, legacy pinged every 20 s: every other engine ping is skipped.
    ping_skipped: bool,
    /// Public only: when it opened, whether it carried a message, and failed connects.
    connected_at: f64,
    received: bool,
    failures: u32,
}
impl Connection {
    /// Neither connected nor waiting for the engine's retry.
    fn idle(&self) -> bool {
        self.socket.is_none() && !self.parked
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Channel {
    Public,
    Private,
}
/// The legacy supervisors' timings: a 10 s ping, a 1 s to 16 s backoff, and
/// connect and silence bounds of two minutes (public) or three (private).
fn feed_policy(channel: Channel) -> FeedPolicy {
    let (role, bound) = match channel {
        Channel::Public => (SocketChannel::Public, 120_000.0),
        Channel::Private => (SocketChannel::Private, 180_000.0),
    };
    FeedPolicy {
        role,
        supervision: Config {
            connect_timeout_ms: bound,
            idle_timeout_ms: bound,
            ping_interval_ms: Some(10_000.0),
            backoff_base_ms: 1_000.0,
            backoff_cap_ms: 16_000.0,
            ..Config::default()
        },
        // The private subscriptions carry their own auth token; no feed logs in.
        auth: AuthMode::None,
        recovery: AuthRecovery::Reconnect,
        permanent_refusal_group: None,
        traffic: TrafficPolicy::AnyText,
        controls: ControlPolicy::None,
        invalidation: Invalidation::Required,
        subscription_interval_ms: 0.0,
        // 1013 (try again later) waits 30 s on both feeds, as the TS onClose overrides do.
        close_floors: &[(1013, 30_000.0)],
        data_silence: None,
    }
}
fn socket_failed(cx: &mut Cx<'_, Pending>, error: SocketError) {
    cx.notice(
        safe_cex_engine::Level::Error,
        code::SUBSCRIPTION_REJECTED,
        format!("Lighter socket admission failed: {error:?}"),
    );
}
#[derive(Default)]
struct DepthState {
    generation: u64,
    book: Book,
    nonce: Option<u64>,
    subscribers: u32,
    revision: u64,
    last_received: f64,
    waiting: bool,
    in_flight: bool,
    rest_retry_at: f64,
}
#[derive(Default)]
struct CandleState {
    generation: u64,
    revision: u64,
    subscribers: u32,
    last: Option<Candle>,
    last_received: f64,
    in_flight: bool,
}
/// The channel every book subscribe, unsubscribe and repair names.
fn book_channel(store: &Store, symbol: &str) -> Option<String> {
    Some(format!("order_book/{}", store.market(symbol)?.id))
}
/// The channel every candle subscribe, unsubscribe and repair names.
fn candle_channel(store: &Store, symbol: &str, interval: Interval) -> Option<String> {
    Some(format!("candle/{}/{interval}", store.market(symbol)?.id))
}
pub struct Lighter {
    protection: trading::protection::ProtectionState,
    options: Options,
    account: account::Account,
    trading: trading::Trading,
    limits: limits::Limits,
    metadata: HashMap<String, MarketMeta>,
    symbols: HashMap<String, String>,
    /// Native ids and symbols of spot markets, whose private rows belong to another product.
    spot_markets: HashSet<String>,
    public: Connection,
    books: HashMap<String, DepthState>,
    candles: HashMap<(String, Interval), CandleState>,
    // Pending reads must distinguish subscriptions whose revisions restart at zero.
    subscription_generation: u64,
    ticker_revision: u64,
    ticker_sources: HashMap<String, u64>,
    ticker_in_flight: bool,
    ticker_topics: std::collections::VecDeque<String>,
    /// Ticker channels paced onto the open public feed so far.
    ticker_live: Vec<String>,
    ticker_pace: Option<TimerId>,
    startup: safe_cex_engine::startup::Backoff<bool>,
    poll: Option<TimerId>,
}
// Lighter's resolutions are the TS spellings.
fn supported(interval: Interval) -> bool {
    use Interval::*;
    matches!(interval, M1 | M5 | M15 | M30 | H1 | H4 | H12 | D1)
}
impl Lighter {
    /// Whether the registry built this account builder-fee exempt (`builderFeeExempt`).
    pub fn skip_builder_fee(&self) -> bool {
        self.options.skip_builder_fee
    }
    /// Whether the venue refuses cross margin on the market.
    pub(crate) fn isolated_only(&self, symbol: &str) -> bool {
        (self.metadata.get(symbol)).is_some_and(|meta| meta.margin_mode == 1)
    }
    /// What the venue applies to `market` until the account sets a leverage.
    pub(crate) fn default_leverage(&self, market: &Market) -> f64 {
        self.metadata
            .get(&market.symbol)
            .and_then(|meta| meta.default_leverage)
            .and_then(|default| {
                // Fallible: a malformed catalogue row (min above max) must not panic.
                safe_cex_engine::num::clamp_leverage(
                    default,
                    market.limits.leverage.min,
                    market.limits.leverage.max,
                )
                .ok()
            })
            .unwrap_or(market.limits.leverage.max)
    }
    pub fn new(options: Options) -> Self {
        Self {
            protection: Default::default(),
            options,
            account: account::Account::default(),
            trading: trading::Trading::default(),
            limits: limits::Limits::default(),
            metadata: HashMap::new(),
            symbols: HashMap::new(),
            spot_markets: HashSet::new(),
            public: Connection::default(),
            books: HashMap::new(),
            candles: HashMap::new(),
            subscription_generation: 0,
            ticker_revision: 0,
            ticker_sources: HashMap::new(),
            ticker_in_flight: false,
            ticker_topics: Default::default(),
            ticker_live: Vec::new(),
            ticker_pace: None,
            startup: Default::default(),
            poll: None,
        }
    }
    fn host(&self) -> &'static str {
        registration::Network::from_options(self.options.robinhood, self.options.testnet).origin()
    }
    fn chain_id(&self) -> u32 {
        sign::chain_id(self.options.robinhood, self.options.testnet)
    }
    /// Legacy lighter.ws-public.ts: a connect that failed, closed early without a
    /// message, or closed as restricted counts; two on the direct route go read-only.
    fn note_public_close(&mut self, cx: &mut Cx<'_, Pending>, code: u16) {
        let public = &mut self.public;
        let early = public.open && !public.received && cx.now - public.connected_at <= 12_000.0;
        let failed = !public.open || early || matches!(code, 1006 | 1008 | 1011 | 1013);
        public.failures = if failed {
            public.failures + 1
        } else if code == 1000 {
            0
        } else {
            public.failures.saturating_sub(1)
        };
        if failed && public.failures >= 2 && !public.read_only && !self.options.ws_routed {
            public.read_only = true;
            cx.notice(
                safe_cex_engine::Level::Warn,
                code::WS_RECONNECT,
                format!(
                    "Lighter public WS switching to readonly direct route after {} direct-route failures",
                    public.failures
                ),
            );
        }
    }
    /// Legacy's degraded mode: Lighter answers a restricted IP read-only on this query.
    fn socket_url(&self, read_only: bool) -> String {
        if read_only {
            format!("{}?readonly=true", self.ws_url())
        } else {
            self.ws_url().into()
        }
    }
    fn ws_url(&self) -> &'static str {
        match (self.options.robinhood, self.options.testnet) {
            (false, false) => "wss://mainnet.zklighter.elliot.ai/stream",
            (false, true) => "wss://testnet.zklighter.elliot.ai/stream",
            (true, false) => "wss://api.rh.lighter.xyz/stream",
            (true, true) => "wss://api.rh-testnet.lighter.xyz/stream",
        }
    }
    fn quote(&self) -> &'static str {
        if self.options.robinhood {
            "USDG"
        } else {
            "USDC"
        }
    }
    fn spot_market(&self, id_or_symbol: &str) -> bool {
        !id_or_symbol.is_empty() && self.spot_markets.contains(id_or_symbol)
    }
    fn symbol_for_id(&self, id: &str) -> Option<&str> {
        self.symbols.get(id).map(String::as_str)
    }
    fn markets(&mut self, cx: &mut Cx<'_, Pending>, fallback: bool) {
        let Ok(context) = cx.http_context(
            Scope::Background,
            Policy {
                operation: Operation::Read,
                credential: None,
                timeout_ms: 20_000,
                pacing: None,
                retry: RetryPolicy::Never,
            },
        ) else {
            self.startup.failed(cx, true);
            return;
        };
        let path = if fallback {
            "orderBooks"
        } else {
            "orderBookDetails"
        };
        match cx.request_managed(
            context.clone(),
            None,
            Method::Get,
            format!("{}/api/v1/{path}", self.host()),
            None,
            Pending::Markets {
                context,
                fallback,
                rows: vec![],
                metadata: HashMap::new(),
                failed: false,
            },
        ) {
            Ok(request) => cx.stream_response(
                request,
                ArrayAt::Envelope(&[&["order_book_details"], &["order_books"]]),
            ),
            Err((pending, _)) => {
                self.public_failed(cx, pending, "Lighter catalog preparation failed")
            }
        }
    }
    fn connection(&mut self, channel: Channel) -> &mut Connection {
        match channel {
            Channel::Public => &mut self.public,
            Channel::Private => &mut self.account.connection.stream,
        }
    }
    fn connection_ref(&self, channel: Channel) -> &Connection {
        match channel {
            Channel::Public => &self.public,
            Channel::Private => &self.account.connection.stream,
        }
    }
    fn channel_of_feed(&self, feed: FeedId) -> Option<Channel> {
        [Channel::Public, Channel::Private]
            .into_iter()
            .find(|&channel| self.connection_ref(channel).feed == Some(feed))
    }
    fn open_feed(&mut self, cx: &mut Cx<'_, Pending>, channel: Channel) {
        // Suppressed public feeds never register, so they never churn retries.
        if channel == Channel::Public && cx.public_feed_policy() != PublicFeedPolicy::Direct {
            return;
        }
        let read_only = self.connection_ref(channel).read_only;
        let feed = match self.connection_ref(channel).feed {
            Some(feed) => feed,
            None => match cx.register_socket_feed(feed_policy(channel)) {
                Ok(feed) => {
                    self.connection(channel).feed = Some(feed);
                    feed
                }
                Err(error) => return socket_failed(cx, error),
            },
        };
        if self.connection_ref(channel).parked || cx.socket_epoch(feed).is_some() {
            return;
        }
        let url = self.socket_url(read_only);
        match cx.connect_socket(feed, safe_cex_engine::SocketSpec::new(url)) {
            Ok(epoch) => {
                let connection = self.connection(channel);
                connection.socket = Some(epoch.socket());
                connection.open = false;
            }
            Err(error) => socket_failed(cx, error),
        }
    }
    /// Retire the channel's live epoch; the engine then backs off and reconnects.
    fn retire(&mut self, cx: &mut Cx<'_, Pending>, channel: Channel) {
        if let Some(feed) = self.connection_ref(channel).feed {
            cx.retire_socket(feed, RetireReason::Closed);
        }
    }
    /// The public feed's desired channels; the engine replays them on every
    /// open and sends only the changes while connected.
    fn public_interests(&self, cx: &Cx<'_, Pending>) -> Vec<Interest> {
        let mut channels = vec!["market_stats/all".to_owned()];
        let mut seen = BTreeSet::new();
        for (symbol, state) in &self.books {
            if state.subscribers > 0
                && let Some(channel) = book_channel(cx.store, symbol)
            {
                channels.push(channel);
            }
        }
        for ((symbol, interval), state) in &self.candles {
            if state.subscribers > 0
                && let (Some(market), Some(channel)) = (
                    cx.store.market(symbol),
                    candle_channel(cx.store, symbol, *interval),
                )
            {
                channels.push(channel);
                if !self.options.public_data_only && seen.insert(market.id.clone()) {
                    channels.push(format!("trade/{}", market.id));
                }
            }
        }
        channels.extend(self.ticker_live.iter().cloned());
        channels.into_iter().map(Interest::from_wire_args).collect()
    }
    fn sync_interests(&mut self, cx: &mut Cx<'_, Pending>) {
        let Some(feed) = self.public.feed else {
            return;
        };
        let interests = self.public_interests(cx);
        if let Err(error) = cx.set_socket_interests(feed, interests) {
            socket_failed(cx, error);
        }
    }
    /// The venue closes a socket sending too many messages (30009): at most
    /// 120 ticker subscribes a minute, leaving room for the rest of its traffic.
    fn pace_ticker_topics(&mut self, cx: &mut Cx<'_, Pending>) {
        let paced = TICKER_TOPICS_PER_SECOND.min(self.ticker_topics.len());
        if paced == 0 {
            return;
        }
        self.ticker_live.extend(self.ticker_topics.drain(..paced));
        self.sync_interests(cx);
        if !self.ticker_topics.is_empty() {
            self.ticker_pace = Some(cx.set_timer(1_000.0));
        }
    }
    /// Native unsubscribe then subscribe of one unchanged book channel.
    fn resubscribe_book(&mut self, cx: &mut Cx<'_, Pending>, channel: String) {
        if let Some(feed) = self.public.feed
            && let Err(error) = cx.repair_socket_interests(feed, vec![channel])
        {
            socket_failed(cx, error);
        }
    }
    fn ticker_seed(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.ticker_in_flight || self.startup.waiting(&false) {
            return;
        }
        let Ok(context) = cx.http_live_context(
            Scope::Background,
            Policy {
                operation: Operation::Read,
                credential: None,
                timeout_ms: 20_000,
                pacing: None,
                retry: RetryPolicy::Never,
            },
        ) else {
            self.startup.failed(cx, false);
            return;
        };
        self.ticker_in_flight = true;
        let pending = Pending::Tickers {
            context: context.clone(),
            rows: vec![],
            failed: false,
            revision: self.ticker_revision,
        };
        match cx.request_managed(
            context,
            None,
            Method::Get,
            format!("{}/api/v1/exchangeStats", self.host()),
            None,
            pending,
        ) {
            Ok(request) => cx.stream_response(
                request,
                ArrayAt::Envelope(&[
                    &["order_book_stats"],
                    &["data", "order_book_stats"],
                    &["result", "order_book_stats"],
                    &["tickers"],
                    &["data", "tickers"],
                    &["result", "tickers"],
                ]),
            ),
            Err((pending, error)) => {
                self.public_failed(cx, pending, &error.venue_error().message);
            }
        }
    }
    fn depth_seed(&mut self, cx: &mut Cx<'_, Pending>, symbol: &str) {
        let Some(market) = cx.store.market(symbol) else {
            return;
        };
        let id = market.id.clone();
        let host = self.host();
        let Some(state) = self.books.get_mut(symbol) else {
            return;
        };
        if state.in_flight || cx.now < state.rest_retry_at {
            return;
        }
        let Ok(context) = cx.http_live_context(
            Scope::Background,
            Policy {
                operation: Operation::Read,
                credential: None,
                timeout_ms: 20_000,
                pacing: None,
                retry: RetryPolicy::Never,
            },
        ) else {
            state.rest_retry_at = cx.now + 2_000.0;
            return;
        };
        state.in_flight = true;
        let pending = Pending::Depth {
            context: context.clone(),
            symbol: symbol.into(),
            revision: state.revision,
            generation: state.generation,
        };
        if let Err((pending, error)) = cx.request_managed(
            context,
            None,
            Method::Get,
            format!("{}/api/v1/orderBookOrders?market_id={}&limit=100", host, id),
            None,
            pending,
        ) {
            self.public_failed(cx, pending, &error.venue_error().message);
        }
    }
    #[allow(clippy::too_many_arguments)]
    fn fetch_candles(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: Option<CommandId>,
        symbol: String,
        interval: Interval,
        limit: Option<u32>,
        from: Option<f64>,
        to: Option<f64>,
    ) {
        let generation = self
            .candles
            .get(&(symbol.clone(), interval))
            .map(|state| state.generation);
        let revision = self
            .candles
            .get(&(symbol.clone(), interval))
            .map_or(0, |state| state.revision);
        let policy = Policy {
            operation: Operation::Read,
            credential: None,
            timeout_ms: 20_000,
            pacing: None,
            retry: RetryPolicy::Never,
        };
        let context = if command.is_some() {
            let Ok(context) = cx.admit_http_command(policy) else {
                return;
            };
            context
        } else {
            match cx.http_live_context(Scope::Background, policy) {
                Ok(context) => context,
                Err(_) => {
                    if let Some(state) = self
                        .candles
                        .get_mut(&(symbol, interval))
                        .filter(|state| Some(state.generation) == generation)
                    {
                        state.in_flight = false;
                    }
                    return;
                }
            }
        };
        let result = (|| {
            if !supported(interval) {
                return Err(interval.unsupported("Lighter"));
            }
            let duration = interval.ms();
            let market = cx.store.market(&symbol).ok_or("Market not found")?;
            if from
                .into_iter()
                .chain(to)
                .any(|t| !t.is_finite() || t < 0.0)
            {
                return Err("Invalid candle time range".to_owned());
            }
            let count = limit.filter(|n| *n > 0).unwrap_or(500).min(1500);
            let end = to.unwrap_or(cx.protocol_now());
            let start = if limit.is_none() {
                from.unwrap_or(end - duration * f64::from(count))
            } else {
                end - duration * f64::from(count)
            }
            .max(0.0);
            if start > end {
                return Err("Invalid candle time range".to_owned());
            }
            Ok(format!(
                "{}/api/v1/candles?market_id={}&resolution={interval}&start_timestamp={start:.0}&end_timestamp={end:.0}&count_back={count}",
                self.host(),
                market.id
            ))
        })();
        let pending = Pending::Candles {
            context: context.clone(),
            command,
            symbol,
            interval,
            rows: vec![],
            failed: false,
            revision,
            generation,
        };
        match result {
            Ok(url) => match cx.request_managed(context, None, Method::Get, url, None, pending) {
                Ok(request) => cx.stream_response(
                    request,
                    ArrayAt::Envelope(&[&["c"], &["candles"], &["candlesticks"]]),
                ),
                Err((pending, _)) => self.on_sign_error(
                    cx,
                    pending,
                    VenueError::new("Lighter candle preparation is unavailable")
                        .kind(ErrorKind::Internal),
                ),
            },
            Err(error) => self.on_sign_error(cx, pending, error.into()),
        }
    }
    fn apply_stats(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        stats: &Stats<'_>,
        channel_id: Option<&str>,
        is_stats: bool,
    ) {
        let id = stats.market_id.map(|n| format!("{n:.0}"));
        let symbol = if cx.store.ticker(&stats.symbol).is_some() {
            Some(stats.symbol.as_ref())
        } else {
            id.as_deref()
                .or(channel_id)
                .and_then(|id| self.symbol_for_id(id))
        };
        let Some(symbol) = symbol.map(str::to_owned) else {
            return;
        };
        self.observe_mark(&symbol, stats.mark_price, cx.now);
        self.ticker_revision += 1;
        self.ticker_sources
            .insert(symbol.clone(), self.ticker_revision);
        cx.store.update_ticker(&symbol, |t| {
            if let Some(v) = stats.mark_price {
                t.mark = v;
            }
            if let Some(v) = stats.index_price {
                t.index = v;
                if !is_stats && stats.mark_price.is_none() {
                    t.mark = v;
                }
            }
            if let Some(v) = stats.last_trade_price {
                t.last = v;
            }
            if let Some(v) = stats
                .best_bid_price
                .as_ref()
                .or(stats.b.as_ref())
                .and_then(BestPrice::price)
            {
                t.bid = v;
            }
            if let Some(v) = stats
                .best_ask_price
                .as_ref()
                .or(stats.a.as_ref())
                .and_then(BestPrice::price)
            {
                t.ask = v;
            }
            if let Some(v) = stats.open_interest.or(stats.open_interest_usd) {
                t.open_interest = v;
            }
            if let Some(v) = stats.current_funding_rate.or(stats.funding_rate) {
                t.funding_rate = if v == 0.0012 { 0.0001 } else { v * 8.0 / 100.0 };
            }
            if let Some(v) = stats.daily_base_token_volume {
                t.volume = v;
            }
            if let Some(v) = stats.daily_quote_token_volume {
                t.quote_volume = v;
            }
            if let Some(v) = stats.daily_price_change {
                t.percentage = v;
            }
        });
        // A carried value that held still was observed too, so a quiet mark stays fresh.
        let carried = |field: Option<f64>, bit: u16| if field.is_some() { 1 << bit } else { 0 };
        let mark = stats.mark_price.or(stats.index_price.filter(|_| !is_stats));
        cx.store.observe_ticker_fields(
            &symbol,
            carried(stats.last_trade_price, 2) | carried(mark, 3) | carried(stats.index_price, 4),
        );
        if !is_stats {
            let reference = stats
                .mark_price
                .or(stats.index_price)
                .filter(|p| *p > 0.0)
                .or(stats.last_trade_price.filter(|p| *p > 0.0));
            if let Some(price) = reference {
                cx.store.update_positions(|position| {
                    if position.symbol == symbol {
                        revalue_position(position, price);
                    }
                });
            }
        }
    }
    fn stats_message(&mut self, cx: &mut Cx<'_, Pending>, text: &str) {
        #[derive(serde::Deserialize)]
        struct Nested<'a> {
            #[serde(borrow)]
            market_stats: &'a serde_json::value::RawValue,
        }
        if let Ok(nested) = serde_json::from_str::<Nested<'_>>(text) {
            self.stats_message(cx, nested.market_stats.get());
            return;
        }
        // Distinguish keyed maps before decoding the optional-field stats record.
        let probe = serde_json::from_str::<Stats<'_>>(text).ok();
        if let Some(stats) = probe.filter(|s| !s.symbol.is_empty() || s.market_id.is_some()) {
            self.apply_stats(cx, &stats, None, true);
            return;
        }
        let _ = wire::each_stats_map(text, |id, row| {
            if let Ok(stats) = row {
                self.apply_stats(cx, &stats, Some(id), true);
            }
        });
    }
    fn apply_depth(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        symbol: &str,
        depth: Depth,
        snapshot: bool,
    ) {
        if depth.code.is_some_and(|code| code != 0 && code != 200) {
            return;
        }
        let Some(state) = self.books.get_mut(symbol).filter(|s| s.subscribers > 0) else {
            return;
        };
        if !snapshot {
            if let (Some(old), Some(new)) = (state.nonce, depth.nonce)
                && new <= old
            {
                return;
            }
            if state.waiting
                || matches!((state.nonce,depth.begin_nonce),(Some(old),Some(begin))if old!=begin)
            {
                state.waiting = true;
                state.revision += 1;
                state.nonce = None;
                state.book.clear();
                cx.book_changed(symbol);
                let channel = book_channel(cx.store, symbol).unwrap();
                self.resubscribe_book(cx, channel);
                return;
            }
        } else {
            state.book.clear();
            state.waiting = depth.nonce.is_none();
        }
        let amount_scale = self
            .metadata
            .get(symbol)
            .map(|m| 10_f64.powi(m.size_decimals as i32));
        for (side, levels) in [(BookSide::Bids, &depth.bids), (BookSide::Asks, &depth.asks)] {
            if snapshot {
                let mut pairs: Vec<(f64, f64)> = levels
                    .iter()
                    .map(Level::pair)
                    .filter(|(p, n)| *p > 0.0 && *n > 0.0)
                    .collect();
                pairs.sort_unstable_by(|a, b| match side {
                    BookSide::Bids => b.0.total_cmp(&a.0),
                    BookSide::Asks => a.0.total_cmp(&b.0),
                });
                let mut count = 0;
                for i in 0..pairs.len() {
                    if count > 0 && pairs[count - 1].0 == pairs[i].0 {
                        pairs[count - 1].1 += pairs[i].1;
                    } else {
                        pairs[count] = pairs[i];
                        count += 1;
                    }
                }
                pairs.truncate(count);
                if let Some(scale) = amount_scale {
                    for (_, amount) in &mut pairs {
                        let lots = *amount * scale;
                        if lots.is_finite() {
                            *amount = lots.round() / scale;
                        }
                    }
                }
                state.book.load_sorted_owned(side, pairs);
            } else {
                for level in levels {
                    let (p, n) = level.pair();
                    if p > 0.0 && n >= 0.0 {
                        // Deltas replace the complete native size; only snapshots add sizes.
                        state.book.apply(side, p, n);
                    }
                }
            }
        }
        state.nonce = depth.nonce;
        state.revision += 1;
        state.last_received = cx.now;
        cx.book_changed(symbol);
    }
    fn emit_candle(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        symbol: &str,
        interval: Interval,
        candle: Candle,
    ) {
        if let Some(state) = self
            .candles
            .get_mut(&(symbol.into(), interval))
            .filter(|s| s.subscribers > 0)
        {
            if state
                .last
                .is_some_and(|last| last.timestamp > candle.timestamp)
            {
                return;
            }
            state.last_received = cx.now;
            state.revision += 1;
            if state.last != Some(candle) {
                state.last = Some(candle);
                cx.candle(symbol, interval, candle);
            }
        }
    }
    fn public_opened(&mut self, cx: &mut Cx<'_, Pending>, feed: FeedId) {
        self.public.connected_at = cx.now;
        self.public.received = false;
        self.sync_interests(cx);
        if let Err(error) = cx.send_after_socket_interests(feed, r#"{"type":"ping"}"#.into()) {
            socket_failed(cx, error);
        }
        // Displayed symbols first: the full list takes about a minute at this pace.
        let mut markets: Vec<_> = cx.store.markets().iter().collect();
        markets.sort_by_key(|market| !self.books.contains_key(&market.symbol));
        self.ticker_topics = markets
            .iter()
            .map(|market| format!("ticker/{}", market.id))
            .collect();
        self.pace_ticker_topics(cx);
        let symbols: Vec<_> = self
            .books
            .iter()
            .filter_map(|(symbol, state)| {
                (state.subscribers > 0 && cx.store.market(symbol).is_some())
                    .then_some(symbol.clone())
            })
            .collect();
        for symbol in symbols {
            self.depth_seed(cx, &symbol);
        }
        self.ticker_seed(cx);
    }
    fn public_retired(&mut self, cx: &mut Cx<'_, Pending>) {
        // A reopened feed paces its tickers again rather than replaying them at once.
        self.ticker_topics.clear();
        self.ticker_live.clear();
        self.sync_interests(cx);
        for (symbol, state) in &mut self.books {
            state.waiting = true;
            state.revision += 1;
            state.nonce = None;
            state.book.clear();
            cx.book_changed(symbol);
        }
        let symbols: Vec<_> = self.books.keys().cloned().collect();
        for symbol in symbols {
            if self.books[&symbol].subscribers > 0 {
                self.depth_seed(cx, &symbol);
            }
        }
    }
    fn public_failed(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending, error: &str) {
        match pending {
            Pending::Identity(request) => self.identity_failed(cx, request, error),
            Pending::Account { context, request } => {
                if cx.validate_http_context(&context).is_ok() {
                    let _ = cx.finish_http_context(&context);
                    self.account_failed(cx, request, error);
                }
            }
            Pending::Tier { plan, .. } => {
                let _ = cx.fail_plan(&plan, error);
            }
            Pending::Trade(request) => self.trade_failed(cx, request, error),
            Pending::Proof { context, read } => {
                let _ = cx.finish_http_context(&context);
                self.proof_failed(cx, read);
            }
            Pending::History(request) => self.history_failed(cx, request, error),
            Pending::Markets {
                context, fallback, ..
            } => {
                let _ = cx.finish_http_context(&context);
                if fallback {
                    self.startup.failed(cx, true);
                } else {
                    self.markets(cx, true);
                }
            }
            Pending::Tickers { context, .. } => {
                let _ = cx.finish_http_context(&context);
                self.ticker_in_flight = false;
                self.startup.failed(cx, false);
            }
            Pending::Depth {
                context,
                symbol,
                generation,
                ..
            } => {
                let _ = cx.finish_http_context(&context);
                if let Some(s) = self
                    .books
                    .get_mut(&symbol)
                    .filter(|s| s.generation == generation)
                {
                    s.in_flight = false;
                    s.rest_retry_at = cx.now + 2_000.0;
                }
            }
            pending @ Pending::Candles { .. } => self.on_sign_error(cx, pending, error.into()),
        }
    }
}
impl Venue for Lighter {
    /// Every command write is a managed request its command owns (TEAL-872).
    fn fences_command_writes() -> bool {
        true
    }

    fn display_name(&self) -> Option<&str> {
        Some("Lighter")
    }
    fn http_pacing(&self) -> &[safe_cex_engine::request_context::Pacing] {
        &trading::PRICE_READ_PACING
    }
    // lighter.exchange.ts:2540-2549 exempts market orders: Lighter accepts them below minimums.
    fn order_minimum(
        &self,
        market: &safe_cex_engine::model::Market,
        kind: safe_cex_engine::model::OrderType,
    ) -> safe_cex_engine::order_minimum::OrderMinimum {
        let minimum = safe_cex_engine::order_minimum::OrderMinimum::of_market(market);
        if kind == safe_cex_engine::model::OrderType::Market {
            safe_cex_engine::order_minimum::OrderMinimum {
                amount: 0.0,
                ..minimum
            }
        } else {
            safe_cex_engine::order_minimum::OrderMinimum {
                value: self
                    .metadata
                    .get(&market.symbol)
                    .map_or(0.0, |meta| meta.min_quote),
                ..minimum
            }
        }
    }
    fn unknown_outcome_telemetry() -> Option<safe_cex_engine::UnknownOutcomeTelemetry> {
        Some(telemetry::engine_unknown)
    }

    fn http_read_class(&self, pending: &Pending) -> safe_cex_engine::HttpReadClass {
        match pending {
            Pending::Account { .. } => safe_cex_engine::HttpReadClass::Reconciliation,
            _ => safe_cex_engine::HttpReadClass::Normal,
        }
    }

    /// A repair re-sends the topic's book or candle channel; a book resubscribe
    /// answers with a full snapshot, which replaces the book.
    fn subscription_interest(
        &self,
        store: &Store,
        topic: &SubscriptionTopic,
    ) -> Option<(FeedId, String)> {
        let channel = match topic {
            SubscriptionTopic::Candles { symbol, interval } => {
                candle_channel(store, symbol, *interval)
            }
            SubscriptionTopic::OrderBook { symbol } => book_channel(store, symbol),
        }?;
        Some((self.public.feed?, channel))
    }
    fn on_http_owner_retired_preflight(
        &mut self,
        owner: &safe_cex_engine::request_context::HttpOwnerRetirement,
    ) -> Option<safe_cex_engine::request_context::Preflight> {
        self.trade_retired(owner)
    }
    fn independent_write_plans() -> bool {
        true
    }
    fn independent_write_expired(
        &mut self,
        _: &Cx<'_, Pending>,
        owner: safe_cex_engine::request_context::Owner,
        error: VenueError,
    ) -> VenueError {
        self.sweep_expired(owner, error)
    }
    fn on_condition_wait_expired(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        owner: &safe_cex_engine::request_context::ConditionOwner,
        error: VenueError,
    ) {
        self.trade_condition_expired(cx, owner, error);
    }
    fn reconcile_uncertain(&mut self, cx: &mut Cx<'_, Pending>, _: Option<&[String]>) {
        self.settle_retired_trades(cx);
        self.refresh_account(cx);
        self.reconcile_orders(cx);
    }
    // Every orders read is the one account-wide census, which lands through
    // `commit_orders_read_from` or owes a follow-up census that does.
    fn refreshes_orders(&self) -> bool {
        true
    }
    fn capture_http_reconciliation(
        &self,
        pending: &Pending,
    ) -> Result<
        safe_cex_engine::request_context::ReconciliationData,
        safe_cex_engine::request_context::Error,
    > {
        if !matches!(
            pending,
            Pending::Trade(trading::Request::Submit(_)) | Pending::Tier { .. }
        ) {
            return Err(safe_cex_engine::request_context::Error::Invalid);
        }
        safe_cex_engine::request_context::ReconciliationData::new(String::new())
    }
    fn http_release_veto(
        &self,
        store: &Store,
        pending: &Pending,
        release: &safe_cex_engine::request_context::HttpRelease,
    ) -> Result<(), VenueError> {
        if matches!(pending, Pending::Trade(trading::Request::Submit(_))) {
            self.protective_account_veto()?;
        }
        self.protective_release_veto(store, pending, release.time.raw_ms)
    }
    fn cancel_needs_stored_order(&self) -> bool {
        true
    }
    /// `None` until the account lookup or a tier read has something to carry.
    fn export_venue_state(&self) -> Option<Vec<u8>> {
        let state = venue_state::VenueState {
            account_index: self.account.account_index,
            tier: self.limits_tier_code(),
            originals: {
                let mut rows: Vec<_> = self
                    .protection
                    .originals
                    .values()
                    .filter(|o| {
                        !o.frame.is_empty()
                            && o.observed.status == safe_cex_engine::model::OrderStatus::Open
                    })
                    .collect();
                rows.sort_by(|a, b| a.observed.id.cmp(&b.observed.id));
                rows.into_iter().map(|o| o.frame.clone()).collect()
            },
        };
        (state != venue_state::VenueState::default()).then(|| state.encode())
    }
    fn apply_venue_state(&mut self, cx: &mut Cx<'_, Pending>, bytes: &[u8]) {
        // An unreadable state still replaces the rows before it, so nothing it superseded
        // can keep granting protective provenance (F7X).
        self.protection.originals.clear();
        self.protection.frame_originals.clear();
        let Some(state) = venue_state::VenueState::decode(bytes) else {
            cx.venue_state_unreadable("Unreadable Lighter venue state from the data source");
            return;
        };
        if let Some(account) = state.account_index
            && !self.apply_account_index(cx, account)
        {
            self.invalidate_protective_account();
            return;
        }
        if state.account_index != self.account.account_index {
            self.invalidate_protective_account();
            return;
        }
        self.apply_limits_tier_code(state.tier);
        if state.account_index.is_some() {
            self.protection.frame_originals = state.originals;
        }
    }
    fn on_frame_ingested(&mut self, cx: &mut Cx<'_, Pending>) {
        self.ingest_frame_originals(cx.store);
        self.trade_setting_ingested(cx);
    }
    /// Data source: re-read the account snapshot, which carries each market's
    /// leverage and margin type. Never a write; the tier is the source's own
    /// write (a frame-fed engine refuses it), so it needs no refresh.
    fn refresh_settings(&mut self, cx: &mut Cx<'_, Pending>, _symbol: Option<&str>) {
        self.refresh_account(cx);
    }

    fn capabilities(&self) -> safe_cex_engine::Capabilities {
        safe_cex_engine::Capabilities {
            reduce_only_market: true,
            fill_history_time: safe_cex_engine::FillHistoryTime::SecondsOrMilliseconds,
            account_tier: true,
            account: safe_cex_engine::AccountLookup::Query,
            fresh_positions: true,
            symbol_cancel_misses_unseen: true,
            order_read_covers: true,
            // `prepare_native` signs reduce_only, legs included; the venue cancels what remains once the
            // position reaches zero (docs.lighter.xyz order-types-and-matching, TEAL-486). Robinhood
            // runs on Lighter's matching engine, so it relies on those same docs.
            enforces_reduce_only: true,
            nuke_account_cancel: true,
            ..safe_cex_engine::Capabilities::BASE
        }
    }
    fn read_root_retired(
        &mut self,
        owner: safe_cex_engine::request_context::Owner,
        _pending: Vec<Pending>,
    ) {
        self.account.fresh_positions.retired(owner);
    }
    /// Its cancel names the orders of our own list: the exchange has no request for a whole symbol.
    fn symbol_cancel_needs_list(&self) -> bool {
        true
    }
    /// A cancel of everything ends a placement whose next orders wait for the last one's proof.
    fn order_limit(&self) -> Option<safe_cex_engine::OrderLimit> {
        Some(safe_cex_engine::OrderLimit::UNSPACED)
    }
    /// Its list leaves out an order Lighter's rows showed cancelled.
    fn symbol_cancel_passes_cancelled(&self) -> bool {
        true
    }
    fn guard_order_mutations(&self) -> bool {
        true
    }
    // An unproven (Unknown) placement may have rested; the engine fences its
    // symbol until a complete orders snapshot reconciles it.
    fn guard_pending_placements(&self) -> bool {
        true
    }
    // reconcile_uncertain reads all active orders at once, so a placement or
    // amend may wait for that read instead of duplicating an unproven one.
    fn fence_uncertain_placements(&self) -> bool {
        true
    }
    /// One `ModifyOrder` while the stop waits on the mark price; any other edit cancels first.
    fn moves_stop_in_place(
        &self,
        _store: &safe_cex_engine::Store,
        order: &safe_cex_engine::model::Order,
        _amount: Option<f64>,
    ) -> bool {
        use safe_cex_engine::model::OrderType;
        (self.protection.originals.get(&order.id)).is_some_and(|original| {
            original.observed == *order
                && original.waiting_mark
                && matches!(
                    (order.kind, original.native.order_type),
                    (OrderType::StopLoss, 2 | 3) | (OrderType::TakeProfit, 4 | 5)
                )
        })
    }

    type Pending = Pending;
    fn startup_reads(pending: &Pending) -> safe_cex_engine::startup::Sections {
        use safe_cex_engine::startup::Sections as S;
        match pending {
            Pending::Markets { .. } => S::MARKETS,
            Pending::Tickers { .. } => S::TICKERS,
            Pending::Account { request, .. } => request.startup_sections(),
            _ => S::NONE,
        }
    }

    fn on_http_preflight_ready(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        preflight: &safe_cex_engine::request_context::Preflight,
    ) {
        self.trade_preflight_ready(cx, preflight);
    }
    fn on_http_plan_ready(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        plan: &safe_cex_engine::request_context::Plan,
    ) {
        self.trade_plan_ready(cx, plan);
    }
    fn on_public_feed(&mut self, cx: &mut Cx<'_, Pending>) {
        if !cx.store.loaded().positions {
            return;
        }
        let references: HashMap<_, _> = cx
            .store
            .tickers()
            .iter()
            .filter_map(|ticker| {
                // Direct tickers fold index into mark only when mark is absent.
                // An explicit zero mark falls through to last, not index.
                [ticker.mark, ticker.last]
                    .into_iter()
                    .find(|price| *price > 0.0)
                    .map(|price| (ticker.symbol.clone(), price))
            })
            .collect();
        if !references.is_empty() {
            cx.store.update_positions(|position| {
                if let Some(price) = references.get(&position.symbol) {
                    revalue_position(position, *price);
                }
            });
        }
    }
    fn start(&mut self, cx: &mut Cx<'_, Pending>) {
        self.markets(cx, false);
    }
    // Both feeds are engine-managed: opens, closes and liveness arrive as socket events.
    fn on_open(&mut self, _: &mut Cx<'_, Pending>, _: SocketId) {}
    /// The engine delivers only frames of an open, current, unexpired epoch.
    fn on_message(&mut self, cx: &mut Cx<'_, Pending>, socket: SocketId, text: &str) {
        if self.account_message(cx, socket, text) {
            return;
        }
        if self.public.socket != Some(socket) || !self.public.open {
            return;
        }
        self.public.received = true;
        let Ok(frame) = serde_json::from_str::<Envelope<'_>>(text) else {
            return;
        };
        if frame.kind == "ping" {
            cx.send(socket, ControlFrame::heartbeat(r#"{"type":"pong"}"#));
            return;
        }
        if let Some(error) = frame.error {
            cx.notice(
                safe_cex_engine::Level::Warn,
                code::SUBSCRIPTION_REJECTED,
                format!("Lighter WS {}: {}", error.code, error.message),
            );
            return;
        }
        let mut parts = frame.channel.split([':', '/']);
        let channel = parts.next().unwrap_or("");
        let id = parts.next();
        if let Some(id) = id {
            if channel == "candle" {
                if let Some(interval) = parts.clone().next() {
                    cx.record_socket_topic(&[channel, "/", id, "/", interval]);
                }
            } else {
                cx.record_socket_topic(&[channel, "/", id]);
            }
        } else {
            cx.record_socket_topic(&[channel]);
        }
        match channel {
            "market_stats" => {
                if let Some(raw) = frame.market_stats.or(frame.data) {
                    self.stats_message(cx, raw.get());
                }
            }
            "ticker" => {
                if let Ok(stats) = serde_json::from_str::<Stats<'_>>(
                    frame.ticker.or(frame.data).map_or(text, |v| v.get()),
                ) {
                    self.apply_stats(cx, &stats, id, false);
                }
            }
            "tickers" => {
                if let Some(data) = frame.data {
                    let _ = safe_cex_engine::json::each::<Stats<'_>>(data.get(), |s| {
                        self.apply_stats(cx, &s, None, false)
                    });
                }
            }
            "order_book" => {
                if let (Some(symbol), Some(raw)) = (
                    id.and_then(|v| self.symbol_for_id(v)).map(str::to_owned),
                    frame.order_book.or(frame.data),
                ) && let Ok(depth) = serde_json::from_str::<Depth>(raw.get())
                {
                    let snapshot =
                        frame.kind.contains("subscribed") || frame.kind.contains("snapshot");
                    self.apply_depth(cx, &symbol, depth, snapshot);
                }
            }
            "candle" => {
                if let (Some(symbol), Some(interval)) = (
                    id.and_then(|v| self.symbol_for_id(v)).map(str::to_owned),
                    parts.next().and_then(Interval::parse),
                ) && let Ok(rows) =
                    serde_json::from_str::<CandleMessage>(frame.data.map_or(text, |v| v.get()))
                {
                    for row in rows.candles.into_iter().chain(rows.candle) {
                        self.emit_candle(cx, &symbol, interval, row.candle());
                    }
                }
            }
            "trade" => {
                if let Some(symbol) = id.and_then(|v| self.symbol_for_id(v)).map(str::to_owned)
                    && let Ok(rows) =
                        serde_json::from_str::<TradeMessage>(frame.data.map_or(text, |v| v.get()))
                {
                    for trade in rows.trades.into_iter().chain(rows.trade) {
                        let time = if trade.timestamp > 10_000_000_000.0 {
                            trade.timestamp / 1000.0
                        } else {
                            trade.timestamp
                        };
                        let updates: Vec<_> = self
                            .candles
                            .iter()
                            .filter(|((s, _), state)| *s == symbol && state.subscribers > 0)
                            .filter_map(|((_, i), state)| {
                                let mut c = state.last?;
                                let duration = i.ms() / 1000.0;
                                let start = (time / duration).floor() * duration;
                                if start < c.timestamp || trade.price <= 0.0 || trade.size < 0.0 {
                                    return None;
                                }
                                if start > c.timestamp {
                                    c = Candle {
                                        timestamp: start,
                                        open: c.close,
                                        high: c.close,
                                        low: c.close,
                                        close: c.close,
                                        volume: 0.0,
                                    };
                                }
                                c.high = c.high.max(trade.price);
                                c.low = c.low.min(trade.price);
                                c.close = trade.price;
                                c.volume += trade.size;
                                Some((*i, c))
                            })
                            .collect();
                        for (i, c) in updates {
                            self.emit_candle(cx, &symbol, i, c);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    fn on_close(&mut self, _: &mut Cx<'_, Pending>, _: SocketId, _: u16) {}

    fn managed_sockets() -> bool {
        true
    }

    fn socket_capabilities() -> SocketCapabilities {
        // No Lighter work waits on a subscription release; continuations compile out.
        SocketCapabilities { handoff: false }
    }

    fn on_socket_event(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        event: LifecycleEvent,
    ) -> Result<(), SocketError> {
        let feed = match &event {
            LifecycleEvent::Opened(epoch)
            | LifecycleEvent::Ready { epoch, .. }
            | LifecycleEvent::Authenticated { epoch, .. }
            | LifecycleEvent::AuthFailure { epoch, .. }
            | LifecycleEvent::Retired { epoch, .. }
            | LifecycleEvent::Ping(epoch)
            | LifecycleEvent::RetryLogin(epoch) => epoch.feed(),
            LifecycleEvent::Reconnect(feed)
            | LifecycleEvent::InterestsCommitted { feed, .. }
            | LifecycleEvent::InterestsRefused { feed, .. } => *feed,
        };
        let Some(channel) = self.channel_of_feed(feed) else {
            return Err(SocketError::Stale);
        };
        match event {
            LifecycleEvent::Opened(epoch) => {
                let connection = self.connection(channel);
                connection.socket = Some(epoch.socket());
                connection.open = true;
                match channel {
                    Channel::Public => self.public_opened(cx, feed),
                    Channel::Private => self.account_open(cx, epoch.socket()),
                }
            }
            LifecycleEvent::Ping(epoch) => match channel {
                Channel::Public => cx.send(
                    epoch.socket(),
                    ControlFrame::heartbeat(r#"{"type":"ping"}"#),
                ),
                Channel::Private => {
                    let stream = &mut self.account.connection.stream;
                    stream.ping_skipped = stream.read_only && !stream.ping_skipped;
                    if !stream.ping_skipped {
                        self.private_heartbeat(cx, epoch.socket());
                    }
                }
            },
            LifecycleEvent::Reconnect(_) => {
                self.connection(channel).parked = false;
                self.open_feed(cx, channel);
            }
            LifecycleEvent::Retired {
                reason, close_code, ..
            } => {
                // Legacy counted refused and early-closed connects toward read-only; a
                // connect or idle timeout reads as 1006, as its supervisors closed one.
                // A silent reconnect is the engine's repair, never Lighter refusing us.
                if matches!(
                    reason,
                    RetireReason::Closed | RetireReason::Timeout(Timeout::Connect | Timeout::Idle)
                ) {
                    let code = close_code.unwrap_or(1006);
                    match channel {
                        Channel::Public => self.note_public_close(cx, code),
                        Channel::Private => self.note_private_close(cx, code),
                    }
                }
                let connection = self.connection(channel);
                connection.socket = None;
                connection.open = false;
                connection.parked = true;
                match channel {
                    Channel::Public => self.public_retired(cx),
                    Channel::Private => self.account_retired(cx),
                }
                let message = match reason {
                    RetireReason::Timeout(Timeout::Idle) => {
                        "Lighter socket closed (idle timeout); reconnecting"
                    }
                    RetireReason::Timeout(_) => "Lighter socket timed out; reconnecting",
                    RetireReason::Authentication => {
                        "Lighter socket authentication failed; reconnecting"
                    }
                    RetireReason::Closed => "Lighter socket closed; reconnecting",
                    RetireReason::Stopped => "Lighter socket stopped",
                    RetireReason::RouteExhausted => "Lighter socket refused on every route",
                    RetireReason::RouteRefused => "Lighter socket route refused; trying another",
                };
                cx.notice(safe_cex_engine::Level::Warn, code::WS_DISCONNECTED, message);
            }
            LifecycleEvent::InterestsRefused { error, .. } => socket_failed(cx, error),
            _ => {}
        }
        Ok(())
    }

    /// One `{"type","channel"}` frame per channel, as Lighter accepts them.
    fn encode_socket_interests(
        &self,
        _store: &safe_cex_engine::Store,
        _feed: FeedId,
        subscribe: bool,
        interests: &[Interest],
        emit: &mut dyn FnMut(EncodedBatch) -> Result<(), SocketError>,
    ) -> Result<(), SocketError> {
        #[derive(serde::Serialize)]
        struct Subscription<'a> {
            #[serde(rename = "type")]
            kind: &'a str,
            channel: &'a str,
        }
        let kind = if subscribe {
            "subscribe"
        } else {
            "unsubscribe"
        };
        for interest in interests {
            emit(EncodedBatch {
                text: serde_json::to_string(&Subscription {
                    kind,
                    channel: &interest.wire_args,
                })
                .map_err(|_| SocketError::InvalidInterest)?,
                covered_keys: vec![interest.key.clone()],
            })?;
        }
        Ok(())
    }
    fn on_item(&mut self, cx: &mut Cx<'_, Pending>, pending: &mut Pending, item: &str) {
        match pending {
            Pending::Tier { .. } => {}
            Pending::Account { context, request } => {
                if cx.validate_background_read_http_delivery(context).is_ok() {
                    self.account_item(cx, request, item);
                }
            }
            Pending::Trade(trading::Request::Reference(read)) => read.item(cx, item),
            Pending::Trade(_) | Pending::Identity(_) | Pending::Proof { .. } => {}
            Pending::History(request) => self.history_item(cx, request, item),
            Pending::Markets {
                context,
                rows,
                metadata,
                ..
            } => {
                if cx.validate_background_read_http_delivery(context).is_err() {
                    return;
                }
                match serde_json::from_str::<Instrument<'_>>(item) {
                    Ok(m) => {
                        if m.market_type.eq_ignore_ascii_case("spot") {
                            self.spot_markets.insert(format!("{:.0}", m.market_id));
                            self.spot_markets.insert(m.symbol.to_string());
                            return;
                        }
                        if m.status != "active" {
                            return;
                        }
                        let size = m
                            .supported_size_decimals
                            .filter(|n| *n >= 0.0)
                            .unwrap_or(3.0) as u32;
                        let price = m
                            .supported_price_decimals
                            .filter(|n| *n >= 0.0)
                            .unwrap_or(2.0) as u32;
                        if size > 18
                            || price > 18
                            || m.market_id < 0.0
                            || m.market_id > 32767.0
                            || m.market_id == 255.0
                            || m.market_id.fract() != 0.0
                        {
                            safe_cex_engine::startup::skipped_row(cx);
                            return;
                        }
                        let fraction = m
                            .min_initial_margin_fraction
                            .or(m.default_initial_margin_fraction)
                            .unwrap_or(0.0);
                        let (base, quote) = if let Some((b, q)) = m.symbol.split_once('/') {
                            (
                                b,
                                q.split('/')
                                    .next()
                                    .filter(|q| !q.is_empty())
                                    .unwrap_or(self.quote()),
                            )
                        } else if let Some(q) = ["USDT", "USDC", "USDG"]
                            .into_iter()
                            .find(|q| m.symbol.ends_with(q))
                        {
                            (&m.symbol[..m.symbol.len() - q.len()], q)
                        } else {
                            (m.symbol.as_ref(), self.quote())
                        };
                        let symbol = m.symbol.to_string();
                        metadata.insert(
                            symbol.clone(),
                            MarketMeta {
                                initial_last_price: m.last_trade_price.unwrap_or(0.0),
                                size_decimals: size,
                                price_decimals: price,
                                min_quote: m.min_quote_amount,
                                margin_mode: m.market_config.map_or(0, |m| m.market_margin_mode),
                                initial_margin_fraction: fraction / 10000.0,
                                maintenance_margin_fraction: m.maintenance_margin_fraction
                                    / 10000.0,
                                default_leverage: m
                                    .default_initial_margin_fraction
                                    .filter(|default| *default > 0.0)
                                    .map(|default| 10_000.0 / default),
                            },
                        );
                        rows.push(Market {
                            id: format!("{:.0}", m.market_id),
                            symbol: symbol.clone(),
                            base: base.into(),
                            quote: quote.into(),
                            pretty_symbol: None,
                            active: true,
                            precision: Precision {
                                amount: 10_f64.powi(-(size as i32)),
                                price: 10_f64.powi(-(price as i32)),
                            },
                            limits: Limits {
                                amount: MinMax {
                                    min: m.min_base_amount,
                                    max: m.order_quote_limit.unwrap_or(1_000_000.0),
                                },
                                leverage: MinMax {
                                    min: 1.0,
                                    max: if fraction > 0.0 {
                                        10_000.0 / fraction
                                    } else {
                                        50.0
                                    },
                                },
                                price: None,
                            },
                            contract_size: None,
                            is_expiring: Some(false),
                            is_inverse: None,
                            is_spot: Some(false),
                            is_perpetual: None,
                            is_read_only: None,
                            isolated_only: None,
                            reduce_only_market: true,
                            taker_fee: None,
                            maker_fee: None,
                        });
                    }
                    Err(_) => safe_cex_engine::startup::skipped_row(cx),
                }
            }
            Pending::Tickers {
                context,
                rows,
                failed,
                ..
            } => {
                if cx.validate_http_context(context).is_err() {
                    return;
                }
                match serde_json::from_str::<Stats<'_>>(item) {
                    Ok(stats) => {
                        let id = stats.market_id.map(|v| format!("{v:.0}"));
                        if let Some(symbol) = self
                            .symbol_for_id(id.as_deref().unwrap_or(""))
                            .or_else(|| cx.store.ticker(&stats.symbol).map(|t| t.symbol.as_str()))
                        {
                            let mut ticker = cx.store.ticker(symbol).cloned().unwrap();
                            if let Some(v) = stats.mark_price {
                                ticker.mark = v;
                            }
                            if let Some(v) = stats.index_price {
                                ticker.index = v;
                                if stats.mark_price.is_none() {
                                    ticker.mark = v;
                                }
                            }
                            if let Some(v) = stats.last_trade_price {
                                ticker.last = v;
                            }
                            if let Some(v) = stats
                                .best_bid_price
                                .as_ref()
                                .or(stats.b.as_ref())
                                .and_then(BestPrice::price)
                            {
                                ticker.bid = v;
                            }
                            if let Some(v) = stats
                                .best_ask_price
                                .as_ref()
                                .or(stats.a.as_ref())
                                .and_then(BestPrice::price)
                            {
                                ticker.ask = v;
                            }
                            if let Some(v) = stats.open_interest.or(stats.open_interest_usd) {
                                ticker.open_interest = v;
                            }
                            if let Some(v) = stats.current_funding_rate.or(stats.funding_rate) {
                                ticker.funding_rate =
                                    if v == 0.0012 { 0.0001 } else { v * 8.0 / 100.0 };
                            }
                            if let Some(v) = stats.daily_base_token_volume {
                                ticker.volume = v;
                            }
                            if let Some(v) = stats.daily_quote_token_volume {
                                ticker.quote_volume = v;
                            }
                            if let Some(v) = stats.daily_price_change {
                                ticker.percentage = v;
                            }
                            rows.push((
                                symbol.into(),
                                ticker,
                                stats.mark_price.map(|v| (v, cx.now)),
                            ));
                        } else {
                            *failed = true;
                            safe_cex_engine::startup::skipped_row(cx);
                        }
                    }
                    Err(_) => {
                        *failed = true;
                        safe_cex_engine::startup::skipped_row(cx);
                    }
                }
            }
            Pending::Candles { rows, failed, .. } => {
                match serde_json::from_str::<CandleRow>(item) {
                    Ok(row) => rows.push(row.candle()),
                    Err(_) => *failed = true,
                }
            }
            _ => {}
        }
    }
    fn on_response(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending, response: Response<'_>) {
        if let Pending::Markets { context, .. } = &pending
            && cx.validate_background_read_http_delivery(context).is_err()
        {
            return;
        }
        let pending = match pending {
            Pending::Identity(request) => {
                self.identity_response(cx, request, response);
                return;
            }
            Pending::Account { context, request } => {
                if cx.validate_background_read_http_delivery(&context).is_ok() {
                    self.account_response(cx, request, response);
                }
                let _ = cx.finish_http_context(&context);
                return;
            }
            Pending::Tier {
                plan,
                slot,
                context,
            } => {
                self.tier_changed(cx, plan, slot, context, response);
                return;
            }
            Pending::Trade(request) => {
                self.trade_response(cx, request, response);
                return;
            }
            Pending::Proof { context, read } => {
                let valid = cx.validate_background_read_http_delivery(&context).is_ok();
                let _ = cx.finish_http_context(&context);
                if valid {
                    self.proof_response(cx, read, response);
                } else {
                    // An undeliverable read proves nothing; the next one follows.
                    self.proof_failed(cx, read);
                }
                return;
            }
            Pending::History(request) => {
                self.history_response(cx, request, response);
                return;
            }
            other => other,
        };
        let status = serde_json::from_str::<Status<'_>>(response.body);
        if !(200..300).contains(&response.status) || status.as_ref().is_ok_and(|s| s.code != 200) {
            let edge_throttle = status.is_err() && matches!(response.status, 405 | 429);
            let error = status.ok().map_or_else(
                || format!("Lighter HTTP {}", response.status),
                |s| format!("Lighter {}: {}", s.code, s.message),
            );
            // Lighter's edge answers a throttled read with a 405 or 429 page, not API JSON:
            // RateLimited, like the account and trading paths (TEALSTREET-NEXT-E81).
            if edge_throttle && matches!(pending, Pending::Candles { .. }) {
                let error = VenueError::new(error).kind(ErrorKind::RateLimited);
                self.on_sign_error(cx, pending, error);
                return;
            }
            self.public_failed(cx, pending, &error);
            return;
        }
        match pending {
            Pending::Account { .. }
            | Pending::Tier { .. }
            | Pending::Trade(_)
            | Pending::Proof { .. }
            | Pending::History(_)
            | Pending::Identity(_) => unreachable!(),
            Pending::Markets {
                context,
                fallback,
                rows,
                metadata,
                failed,
            } => {
                if failed || rows.is_empty() {
                    self.public_failed(
                        cx,
                        Pending::Markets {
                            context,
                            fallback,
                            rows,
                            metadata,
                            failed,
                        },
                        "Invalid Lighter market snapshot",
                    );
                    return;
                }
                self.startup.succeeded(cx, &true);
                self.symbols = rows
                    .iter()
                    .map(|m| (m.id.clone(), m.symbol.clone()))
                    .collect();
                self.metadata = metadata;
                cx.store.set_tickers(
                    rows.iter()
                        .map(|m| Ticker {
                            id: m.id.clone(),
                            symbol: m.symbol.clone(),
                            last: self.metadata[&m.symbol].initial_last_price,
                            ..Ticker::default()
                        })
                        .collect(),
                );
                cx.store.set_markets(rows);
                let _ = cx.finish_http_context(&context);
                // Frame-fed engines load only the market catalogue: no ticker
                // seed, socket or poll; their data source streams the rest.
                if cx.frame_fed() {
                    self.account_start(cx);
                    return;
                }
                self.ticker_seed(cx);
                self.account_start(cx);
                if self.public.idle() {
                    self.open_feed(cx, Channel::Public);
                }
                self.poll = Some(cx.set_timer(2_000.0));
            }
            Pending::Tickers {
                context,
                rows,
                failed,
                revision,
            } => {
                let live = cx.validate_http_context(&context).is_ok();
                let _ = cx.finish_http_context(&context);
                self.ticker_in_flight = false;
                if !live || failed && rows.is_empty() {
                    self.startup.failed(cx, false);
                    return;
                }
                self.startup.succeeded(cx, &false);
                let genuine = !failed
                    && (200..300).contains(&response.status)
                    && trading::protection::accepted_envelope(response.body);
                for (symbol, ticker, mark) in rows {
                    if self.ticker_sources.get(&symbol).copied().unwrap_or(0) <= revision {
                        cx.store.update_ticker(&symbol, |t| *t = ticker);
                        if genuine && let Some((value, at)) = mark {
                            self.observe_mark(&symbol, Some(value), at);
                        }
                    }
                }
            }
            Pending::Depth {
                context,
                symbol,
                revision,
                generation,
            } => {
                let live = cx.validate_http_context(&context).is_ok();
                let _ = cx.finish_http_context(&context);
                let Some(s) = self
                    .books
                    .get_mut(&symbol)
                    .filter(|s| s.generation == generation)
                else {
                    return;
                };
                s.in_flight = false;
                s.rest_retry_at = cx.now + 2_000.0;
                if !live || s.revision != revision {
                    return;
                }
                #[derive(serde::Deserialize)]
                struct RestDepth {
                    bids: Vec<Level>,
                    asks: Vec<Level>,
                }
                if let Ok(depth) = serde_json::from_str::<RestDepth>(response.body) {
                    self.apply_depth(
                        cx,
                        &symbol,
                        Depth {
                            bids: depth.bids,
                            asks: depth.asks,
                            nonce: None,
                            begin_nonce: None,
                            code: None,
                        },
                        true,
                    );
                }
            }
            Pending::Candles {
                context,
                command,
                symbol,
                interval,
                mut rows,
                failed,
                revision,
                generation,
            } => {
                if command.is_some() {
                    if cx.validate_read_http_delivery(&context, &context).is_err() {
                        return;
                    }
                } else {
                    let _ = cx.finish_http_context(&context);
                }
                if command.is_none()
                    && !self
                        .candles
                        .get(&(symbol.clone(), interval))
                        .is_some_and(|s| Some(s.generation) == generation)
                {
                    return;
                }
                if failed {
                    self.public_failed(
                        cx,
                        Pending::Candles {
                            context,
                            command,
                            symbol,
                            interval,
                            rows,
                            failed,
                            revision,
                            generation,
                        },
                        "Invalid Lighter candles",
                    );
                    return;
                }
                safe_cex_engine::model::sort_candles_by_time(&mut rows);
                if command.is_some() {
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
                } else {
                    if let Some(s) = self.candles.get_mut(&(symbol.clone(), interval)) {
                        s.in_flight = false;
                    }
                    if self
                        .candles
                        .get(&(symbol.clone(), interval))
                        .is_some_and(|state| state.revision != revision)
                    {
                        return;
                    }
                    if let Some(c) = rows.last() {
                        self.emit_candle(cx, &symbol, interval, *c);
                    }
                }
            }
        }
    }
    fn on_stream_error(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        pending: Pending,
        response: Response<'_>,
    ) {
        if let Pending::Markets { context, .. } = &pending
            && cx.validate_background_read_http_delivery(context).is_err()
        {
            return;
        }
        if let Pending::Account { context, request } = pending {
            if cx.validate_background_read_http_delivery(&context).is_ok() {
                self.account_stream_error(cx, request, response);
            }
            let _ = cx.finish_http_context(&context);
            return;
        }
        // An error in place of the price: its own code says whether to read again.
        let pending = match pending {
            Pending::Trade(trading::Request::Reference(read)) => {
                self.trade_reference_unlisted(cx, *read, &response);
                return;
            }
            other => other,
        };
        self.public_failed(
            cx,
            pending,
            &format!("Missing Lighter response list: {}", response.status),
        );
    }
    fn on_stream_malformed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        pending: Pending,
        status: u16,
        _headers: &str,
        error: &str,
    ) {
        // These reasons are logged, and a price read's is shown: no raw page in them.
        let error = match &pending {
            Pending::Account { .. } | Pending::Trade(_) => {
                format!("unreadable answer, HTTP {status}")
            }
            _ => error.to_owned(),
        };
        self.on_http_failed(
            cx,
            pending,
            VenueError::new(error).kind(ErrorKind::Internal),
        );
    }
    fn on_request_failed(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending, error: &str) {
        self.public_failed(cx, pending, error);
    }
    fn on_http_failed(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending, error: VenueError) {
        match pending {
            Pending::Identity(request) => self.identity_failed(cx, request, error),
            Pending::Trade(request) => self.trade_error(cx, request, error),
            Pending::Account { context, request } => {
                let _ = cx.finish_http_context(&context);
                self.account.read_error = Some(error.clone());
                self.account_failed(cx, request, &error.message);
                self.account.read_error = None;
            }
            Pending::History(request) => self.history_transport_failed(cx, request, error),
            Pending::Tier { plan, .. } => {
                let _ = cx.fail_plan(&plan, error);
            }
            other => self.on_request_failed(cx, other, &error.message),
        }
    }
    fn on_http_preparation_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        pending: Pending,
        _reason: safe_cex_engine::request_context::Error,
        error: VenueError,
    ) {
        cx.with_startup_request_failure(pending, error, |cx, pending, error| match pending {
            Pending::Identity(request) => self.identity_rejected(cx, request, error),
            other => self.on_sign_error(cx, other, error),
        });
    }
    fn on_sign_error(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending, error: VenueError) {
        cx.with_startup_request_failure(pending, error, |cx, pending, error| match pending {
            Pending::Identity(request) => self.identity_rejected(cx, request, error),
            Pending::Trade(request) => self.trade_error(cx, request, error),
            Pending::Account { context, request } => {
                let _ = cx.finish_http_context(&context);
                self.account_failed(cx, request, &error.message);
            }
            Pending::History(request) => self.history_rejected(cx, request, error),
            Pending::Tier { plan, .. } => {
                let _ = cx.fail_plan(&plan, error);
            }
            Pending::Candles {
                context,
                command,
                symbol,
                interval,
                generation,
                ..
            } => {
                if command.is_some() {
                    let _ = cx.fail_context(&context, error);
                } else {
                    let _ = cx.finish_http_context(&context);
                    if let Some(state) = self
                        .candles
                        .get_mut(&(symbol, interval))
                        .filter(|state| Some(state.generation) == generation)
                    {
                        state.in_flight = false;
                    }
                }
            }
            pending => self.public_failed(cx, pending, &error.message),
        });
    }
    fn on_builder_fee(&mut self, fee: safe_cex_engine::builder_fee::BuilderFee) {
        self.options.builder_fee.update(fee);
    }
    fn on_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) {
        self.settle_retired_trades(cx);
        if self.ticker_pace == Some(timer) {
            self.ticker_pace = None;
            self.pace_ticker_topics(cx);
            return;
        }
        if let Some(markets) = self.startup.on_timer(timer) {
            if markets {
                self.markets(cx, false);
            } else {
                self.ticker_seed(cx);
            }
            return;
        }
        if self.account_timer(cx, timer) || self.trade_timer(cx, timer) {
            return;
        }
        if self.poll == Some(timer) {
            self.poll = Some(cx.set_timer(2_000.0));
            if !self.public.open
                || !cx.store.tickers().iter().any(|t| {
                    [t.mark, t.last, t.index, t.bid, t.ask]
                        .iter()
                        .any(|v| *v > 0.0)
                })
            {
                self.ticker_seed(cx);
            }
            let symbols: Vec<_> = self
                .books
                .iter_mut()
                .filter_map(|(symbol, s)| {
                    if s.subscribers == 0 {
                        return None;
                    }
                    if cx.now - s.last_received > 90_000.0 {
                        s.waiting = true;
                        if !s.book.is_empty() {
                            s.book.clear();
                            s.nonce = None;
                            s.revision += 1;
                            cx.book_changed(symbol);
                        }
                    }
                    if s.waiting {
                        Some(symbol.clone())
                    } else {
                        None
                    }
                })
                .collect();
            for s in symbols {
                self.depth_seed(cx, &s);
            }
            let candles: Vec<_> = self
                .candles
                .iter_mut()
                .filter_map(|((s, i), state)| {
                    if state.subscribers > 0
                        && !state.in_flight
                        && cx.now - state.last_received >= 120_000.0
                    {
                        state.in_flight = true;
                        Some((s.clone(), *i))
                    } else {
                        None
                    }
                })
                .collect();
            for (s, i) in candles {
                self.fetch_candles(cx, None, s, i, Some(1), None, None);
            }
        }
    }
    fn on_venue_action(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: safe_cex_engine::CommandId,
        action: safe_cex_engine::VenueAction,
    ) {
        if matches!(action, safe_cex_engine::VenueAction::ReadPositions) {
            self.read_positions(cx);
            return;
        }
        self.tier_action(cx, command, action);
    }
    fn on_command(&mut self, cx: &mut Cx<'_, Pending>, command: Command) {
        let refresh = self.restore_retired_trades(cx.frame_fed());
        self.command(cx, command);
        if refresh {
            self.refresh_account(cx);
            self.refresh_orders(cx);
        }
    }
    fn book(&self, symbol: &str) -> Option<&Book> {
        self.books.get(symbol).map(|s| &s.book)
    }
    fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
        Box::new(self.books.iter().map(|(s, b)| (s.as_str(), &b.book)))
    }
}
impl Lighter {
    fn command(&mut self, cx: &mut Cx<'_, Pending>, command: Command) {
        match command {
            Command::FetchAccount { .. } => self.fetch_identity(cx),
            Command::SetTickerSymbols { .. } => {}
            Command::SubscribeOrderBook { symbol } => {
                if cx.store.loaded().markets && cx.store.market(&symbol).is_none() {
                    cx.notice(
                        safe_cex_engine::Level::Error,
                        code::COMMAND_UNSUPPORTED,
                        "Lighter order book market not found",
                    );
                    return;
                }
                // A symbol opened while the paced list is still going goes next.
                if let Some(market) = cx.store.market(&symbol) {
                    let topic = format!("ticker/{}", market.id);
                    if let Some(index) = self.ticker_topics.iter().position(|t| *t == topic) {
                        self.ticker_topics.remove(index);
                        self.ticker_topics.push_front(topic);
                    }
                }
                let state = self.books.entry(symbol.clone()).or_default();
                state.subscribers += 1;
                if state.subscribers == 1 {
                    self.subscription_generation = self.subscription_generation.wrapping_add(1);
                    state.generation = self.subscription_generation;
                    state.waiting = true;
                    state.last_received = cx.now;
                    if cx.store.market(&symbol).is_some() {
                        self.sync_interests(cx);
                        self.depth_seed(cx, &symbol);
                    }
                }
            }
            Command::UnsubscribeOrderBook { symbol } => {
                if let Some(s) = self.books.get_mut(&symbol) {
                    s.subscribers = s.subscribers.saturating_sub(1);
                    if s.subscribers == 0 {
                        self.books.remove(&symbol);
                        self.sync_interests(cx);
                    }
                }
            }
            Command::SubscribeCandles { symbol, interval } => {
                if !supported(interval) {
                    cx.notice(
                        safe_cex_engine::Level::Error,
                        code::COMMAND_UNSUPPORTED,
                        interval.unsupported("Lighter"),
                    );
                    return;
                }
                if cx.store.market(&symbol).is_none() {
                    return;
                }
                let state = self.candles.entry((symbol.clone(), interval)).or_default();
                state.subscribers += 1;
                if state.subscribers == 1 {
                    self.subscription_generation = self.subscription_generation.wrapping_add(1);
                    state.generation = self.subscription_generation;
                    state.last_received = cx.now;
                    self.sync_interests(cx);
                }
            }
            Command::UnsubscribeCandles { symbol, interval } => {
                if let Some(s) = self.candles.get_mut(&(symbol.clone(), interval)) {
                    s.subscribers = s.subscribers.saturating_sub(1);
                    if s.subscribers == 0 {
                        self.candles.remove(&(symbol.clone(), interval));
                        self.sync_interests(cx);
                    }
                }
            }
            Command::FetchCandles {
                command,
                symbol,
                interval,
                limit,
                from_ms,
                to_ms,
            } => self.fetch_candles(cx, Some(command), symbol, interval, limit, from_ms, to_ms),
            Command::FetchLeverage { symbol, .. } => {
                let Ok(context) = cx.admit_http_command(Policy {
                    operation: Operation::Read,
                    credential: None,
                    timeout_ms: 20_000,
                    pacing: None,
                    retry: RetryPolicy::Never,
                }) else {
                    return;
                };
                #[derive(serde::Serialize)]
                #[serde(rename_all = "camelCase")]
                struct Leverage {
                    buy_leverage: f64,
                    sell_leverage: f64,
                }
                let result = cx
                    .store
                    .setting(&symbol)
                    .ok_or_else(|| "Lighter leverage is not loaded".to_owned())
                    .and_then(|setting| {
                        serde_json::to_string(&Leverage {
                            buy_leverage: setting.leverage,
                            sell_leverage: setting.leverage,
                        })
                        .map_err(|e| e.to_string())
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
            Command::Query { command, query } => self.history_query(cx, command, query),
            other => self.trade_command(cx, other),
        }
    }
}

#[cfg(test)]
mod deployment_tests {
    use super::{Lighter, Options};
    use crate::reference_signer::Signer;
    use crate::sign::Transaction;
    use safe_cex_crypto::lighter::{SchnorrNonce, public_key, schnorr_verify};

    #[test]
    fn deployment_transactions_bind_the_selected_chain_and_auth_tokens_do_not() {
        let key = format!("01{}", "00".repeat(39));
        let mut raw_key = [0; 40];
        raw_key[0] = 1;
        let public = public_key(&raw_key).unwrap();
        let mut tokens = Vec::new();
        for (robinhood, testnet, chain) in [
            (false, false, 304_u64),
            (false, true, 300),
            (true, false, 466_324),
            (true, true, 300),
        ] {
            let venue = Lighter::new(Options {
                robinhood,
                testnet,
                ..Options::default()
            });
            let signer = Signer::new(&key, venue.chain_id(), 42, 3).unwrap();
            let signed = signer
                .sign_with_nonce(
                    &Transaction::Cancel {
                        market_id: 1,
                        order_id: 99,
                    },
                    7,
                    1_700_000_000_000,
                    SchnorrNonce::from_bytes(&[66; 40]).unwrap(),
                )
                .unwrap();
            assert_eq!(
                u64::from_le_bytes(signed.data[..8].try_into().unwrap()),
                chain
            );
            let signature = signed
                .signature
                .as_bytes()
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
                .collect::<Vec<_>>();
            assert!(schnorr_verify(&signed.data, &public, &signature).unwrap());
            for other_chain in [300_u64, 304, 466_324]
                .into_iter()
                .filter(|other| *other != chain)
            {
                let mut cross_chain = signed.data.clone();
                cross_chain[..8].copy_from_slice(&other_chain.to_le_bytes());
                assert!(!schnorr_verify(&cross_chain, &public, &signature).unwrap());
            }
            tokens.push(
                signer
                    .auth_token_with_nonce(
                        1_700_000_060,
                        SchnorrNonce::from_bytes(&[66; 40]).unwrap(),
                    )
                    .unwrap(),
            );
        }
        assert!(tokens.windows(2).all(|pair| pair[0] == pair[1]));
    }
}

fn primary_credential(
    identity: &safe_cex_engine::signing::Identity,
) -> safe_cex_engine::request_context::Credential {
    safe_cex_engine::request_context::Credential {
        slot: safe_cex_engine::CredentialSlot::Primary,
        reference: identity.credential.clone(),
    }
}

#[cfg(test)]
extern crate self as safe_cex_venue_lighter;
#[cfg(test)]
#[path = "../tests/support/reference_signer.rs"]
mod reference_signer;
