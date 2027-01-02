//! Bybit V5 products and compatible HyroTrader accounts on the sans-I/O engine.
use safe_cex_engine::ControlFrame;
mod account;
mod candles;
mod closed;
mod history;
pub mod hosted_signing;
mod hyro;
mod identity;
mod leverage;
mod option_stream;
mod options;
mod pacing;
mod paths;
mod policy;
mod refresh;
mod sign;
mod ticker_interest;
mod trading;
mod venue_state;

/// Frame-fed: a held position-mode switch, per product category code.
const MODE_HOLD: &str = "bybit.position_mode";

fn mode_hold(category: u8) -> SettingKey {
    SettingKey::Venue(MODE_HOLD, category.to_string())
}

/// A mode switch covers every inverse coin, and on linear only USDT perps.
fn switched_with_mode(category: u8, quote: &str) -> bool {
    category == venue_state::category_code(Category::Inverse) || quote == "USDT"
}
mod wire;

use paths::Paths;
pub use paths::{Category, Endpoints, Variant};
use safe_cex_engine::Level;
use safe_cex_engine::book::{Book, BookSide};
use safe_cex_engine::credential_selection::{CredentialRole, Selection, SlotPolicy, Slots};
use safe_cex_engine::json::ArrayAt;
use safe_cex_engine::log::code;
use safe_cex_engine::model::{
    Candle, DerivativeProduct, InstrumentClassification, Interval, Limits, Market, MinMax,
    OrderStatus, Precision, ProductKind, Ticker,
};
use safe_cex_engine::setting_holds::SettingKey;
use safe_cex_engine::socket::{Config, Timeout};
use safe_cex_engine::socket_lifecycle::{
    AuthMode, AuthRecovery, Control, ControlPolicy, DataSilence, EncodedBatch, FeedId, FeedPolicy,
    Interest, Invalidation, LifecycleEvent, MAX_INTERESTS, RetireReason, SocketCapabilities,
    SocketError, TrafficPolicy,
};
use safe_cex_engine::time;
use safe_cex_engine::{
    Command, Cx, Method, PublicFeedPolicy, Response, SocketId, SubscriptionTopic, TimerId, Venue,
};
use safe_cex_engine::{ErrorKind, VenueError};
use sign::{Credentials, Query};
use std::collections::{HashMap, HashSet};
use wire::*;

/// What a signed request's key is for; `BybitLinear::select_key` turns it
/// into an engine `Slots::select` role.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyUse {
    /// Any configured key, the read key first.
    Read,
    /// The read key only beside a primary (option Greeks, ordinary Plan reads).
    AccountRead,
    Write,
}

/// Bybit answers pings on public and private sockets alike; a socket silent
/// for the idle timeout is treated as dead, since a half-open socket never closes.
const SOCKET: Config = Config {
    connect_timeout_ms: 10_000.0,
    auth_timeout_ms: None,
    idle_timeout_ms: 20_000.0,
    ping_interval_ms: Some(10_000.0),
    backoff_base_ms: 500.0,
    backoff_cap_ms: 30_000.0,
    stable_ms: 30_000.0,
};
/// A book that skipped an update is unsubscribed, then subscribed again for a
/// fresh snapshot this long after.
const RESUBSCRIBE_DELAY_MS: f64 = 100.0;
/// Bybit closes a public socket that subscribes too fast: ten topics per
/// message, one message per pace interval.
const TOPICS_PER_SUBSCRIBE: usize = 10;
/// Hyro's public socket refuses every subscribe past 32 topics on one
/// connection ("at most 32 topics per connection", live 2026-11-28, TEAL-20).
const HYRO_TOPICS_PER_CONNECTION: usize = 32;
const SUBSCRIBE_PACE_MS: f64 = 10.0;
const MARKETS_PAGE_LIMIT: u32 = 1000;
/// The smallest page a slow link is brought down to, a quarter at a time (TEAL-119).
const MARKETS_PAGE_LIMIT_FLOOR: u32 = 50;
/// A full page gives way early, so that one smaller page also fits in the 120 s without a
/// finished read after which the worker starts over. Together with the retry pause: 111 s.
const FULL_PAGE_TIMEOUT_MS: u32 = 45_000;
const SMALLER_PAGE_TIMEOUT_MS: u32 = 65_000;
/// A page with no answer for this long was too big for the link, not merely cut off. Below
/// the shortest timeout, as a host's timer may fire a moment before the engine's.
const SLOW_PAGE_MS: f64 = 40_000.0;
const PRELAUNCH_STARTUP_GRACE_MS: f64 = 1_500.0;
const MARKETS_PATH: &[&str] = &["result", "list"];
/// Diagnostics must not leave a definitive startup rejection waiting on another host.
const ENVIRONMENT_PROBE_TIMEOUT_MS: u32 = 2_000;
/// Legacy virtualClock's threshold: an answer within a second of the
/// calibrated clock is network delay, so it never moves the signing clock.
const CLOCK_DRIFT_MS: f64 = 1_000.0;
const AUTH_CLOCK_TIMEOUT_MS: u32 = 5_000;

#[derive(Clone, Default)]
pub struct Options {
    pub signing_policy: safe_cex_engine::signing_policy::RemoteSigningPolicy,
    /// Optional tighter signing receive window in milliseconds.
    pub recv_window: Option<u32>,
    pub read_credentials: Option<safe_cex_engine::signing::Identity>,
    pub variant: Variant,
    pub endpoints: Option<Endpoints>,
    pub testnet: bool,
    /// Regional accounts must never send an auth diagnostic to a global environment.
    pub bybit_site_id: Option<String>,
    /// Cross-environment diagnostics are limited to ordinary local signing.
    pub remote_signing: bool,
    pub enable_inverse_markets: bool,
    pub enable_option_markets: bool,
    /// Markets, tickers, books and candles only; no account.
    pub public_data_only: bool,
    pub credentials: Option<safe_cex_engine::signing::Identity>,
}
safe_cex_crypto::redacted_debug!(Options);
/// One REST request as sent, kept so a rejected signature can be re-read.
pub struct Rest {
    path: &'static str,
    /// The query string of a GET, the JSON body of a POST.
    payload: String,
    stream: bool,
    signed: bool,
    resent: bool,
}

impl Rest {
    fn get(path: &'static str, query: Query) -> Self {
        Self {
            path,
            payload: query.into_string(),
            stream: false,
            signed: false,
            resent: false,
        }
    }

    /// A GET whose `result.list` streams in element by element.
    fn streamed(mut self) -> Self {
        self.stream = true;
        self
    }

    fn signed(mut self) -> Self {
        self.signed = true;
        self
    }
}

/// What to do with a response. Startup lists and klines stream in element by
/// element (see `Cx::request_streamed`); their continuations collect the rows.
pub enum Then {
    Identity(safe_cex_engine::request_context::Context),
    Leverage(leverage::Read),
    Markets {
        prelaunch: bool,
        markets: Vec<Market>,
        rejected: bool,
        /// Rows Bybit sent, kept by us or not.
        rows: usize,
    },
    Fees(HashMap<String, (f64, f64)>),
    RefreshMarkets(refresh::Page),
    /// Diagnostic only: bypass ordinary retries, startup and account success handling.
    EnvironmentProbe,
    /// Bybit's public clock, read once after a private auth refusal.
    AuthClock,
    Tickers(Vec<Ticker>),
    /// Tickers that do not stream, read again (`ticker_interest.rs`).
    TickerRefresh(Vec<Ticker>),
    /// One price an algo is about to trade on (`ticker_interest.rs`).
    TickerRead(ticker_interest::Read),
    OptionSeed {
        base_coin: String,
        tickers: Vec<Ticker>,
    },
    Options(options::Request),
    Candles(candles::Read),
    Account(account::Request),
    /// A Hyro link-filtered reconcile read.
    Hyro(hyro::Lookup),
    /// An ordinary write or mode read on the engine's Preflight/Plan core.
    Ordinary(trading::ordinary::Request),
    History(history::Request),
    Closed(Box<closed::Request>),
}

impl Then {
    /// Public list reads: they share the discovery rate-limit pause, and a retired one
    /// still fails through so its in-flight flag clears.
    fn is_discovery(&self) -> bool {
        matches!(
            self,
            Self::Markets { .. }
                | Self::Tickers(_)
                | Self::TickerRefresh(_)
                | Self::OptionSeed { .. }
        )
    }

    fn reads_account_snapshot(&self) -> bool {
        matches!(self, Self::Account(request) if request.is_snapshot_read())
    }
}

pub struct Pending {
    category: Category,
    rest: Rest,
    then: Then,
    /// Background Read authority of a managed discovery request.
    read: Option<safe_cex_engine::request_context::Context>,
}

struct EnvironmentProbe {
    category: Category,
    /// Background Read authority with the probe's native 2 s window.
    context: safe_cex_engine::request_context::Context,
    message: String,
}

/// A refused auth's clock read; a socket opened meanwhile waits for it to settle.
struct AuthClock {
    context: safe_cex_engine::request_context::Context,
    waiting: Option<SocketId>,
}

// Require native integer success before attributing a key to another environment.
#[derive(serde::Deserialize)]
struct EnvironmentProbeStatus {
    #[serde(rename = "retCode")]
    ret_code: i64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Channel {
    Public,
    Private,
}

/// One managed feed; the engine owns its epochs, timers, retries and pacing.
struct Connection {
    socket: Option<SocketId>,
    open: bool,
    feed: Option<FeedId>,
    /// Whether this Ready's ticker cap was already reported.
    tickers_capped: bool,
    /// Reference values established by this socket's ticker snapshot lineage.
    ticker_references: HashMap<String, [Option<f64>; 3]>,
    /// Subscribed tickers whose snapshot this socket has delivered.
    heard_tickers: HashSet<String>,
    /// This feed's busiest market. It streams beside any other, because a feed that
    /// hears nothing for a minute is redialled, and one quiet market alone would be.
    ticker_anchor: Option<String>,
    /// When the `Then::TickerRefresh` read still in flight was sent.
    refreshing_tickers: Option<f64>,
    /// Topics Bybit refused as unknown ("handler not found", e.g. an expired
    /// dated contract): not replayed on this feed's reconnects while the
    /// catalogue keeps their market.
    refused_topics: HashSet<String>,
}

impl Connection {
    fn new() -> Self {
        Self {
            socket: None,
            open: false,
            feed: None,
            tickers_capped: false,
            ticker_references: HashMap::new(),
            heard_tickers: HashSet::new(),
            ticker_anchor: None,
            refreshing_tickers: None,
            refused_topics: HashSet::new(),
        }
    }
}

enum Sync {
    /// Subscribed; waiting for the snapshot.
    Waiting,
    Synced {
        last_update: u64,
    },
    /// Unsubscribed after a gap; subscribes again when the timer fires.
    Resubscribing(TimerId),
}

struct BookState {
    subscribers: u32,
    book: Book,
    sync: Sync,
    /// `public_opened` when the first subscriber arrived: Hyro's capped feed keeps the newest.
    opened: u64,
}

/// The Trading list while its pages come in. A page that gets no answer leaves the finished
/// ones and the cursor in place, so the next try asks only for what is missing (TEAL-119).
struct TradingPages {
    markets: Vec<Market>,
    rejected: bool,
    cursor: Option<String>,
    limit: u32,
    asked_at: f64,
    /// Pages were read either side of a failure: each later page must prove it carries on.
    resumed: bool,
}
impl Default for TradingPages {
    fn default() -> Self {
        Self {
            markets: Vec::new(),
            rejected: false,
            cursor: None,
            limit: MARKETS_PAGE_LIMIT,
            asked_at: 0.0,
            resumed: false,
        }
    }
}
impl TradingPages {
    /// Forget the rows, not what the link can carry.
    fn start_over(&mut self) {
        *self = Self {
            limit: self.limit,
            asked_at: self.asked_at,
            ..Self::default()
        };
    }

    fn unanswered(&mut self, now: f64) {
        self.resumed = self.cursor.is_some();
        if now - self.asked_at >= SLOW_PAGE_MS {
            self.limit = (self.limit / 4).max(MARKETS_PAGE_LIMIT_FLOOR);
        }
    }

    /// Whether a page continues the held ones. Bybit's cursor names the last symbol sent, so a
    /// true continuation has rows, repeats none and moves the cursor on.
    fn continued_by(&self, page: &[Market], rows: usize, next: Option<&str>) -> bool {
        let held: HashSet<&str> = self.markets.iter().map(|m| m.symbol.as_str()).collect();
        rows > 0
            && (next.is_none() || next != self.cursor.as_deref())
            && !page.iter().any(|m| held.contains(m.symbol.as_str()))
    }
}

/// The lists startup waits for before markets and tickers go into the store.
#[derive(Default)]
struct Startup {
    trading: Option<Vec<Market>>,
    prelaunch: Option<Vec<Market>>,
    trading_pages: TradingPages,
    /// Pages of a list whose later pages are still in flight.
    prelaunch_pages: Vec<Market>,
    fees: Option<HashMap<String, (f64, f64)>>,
    tickers: Option<Vec<Ticker>>,
    markets_loaded: bool,
    tickers_loaded: bool,
    trading_in_flight: bool,
    prelaunch_in_flight: bool,
    prelaunch_grace: Option<TimerId>,
    fees_in_flight: bool,
    tickers_in_flight: bool,
    account_info: bool,
    option_tickers_pending: HashSet<String>,
    option_tickers: HashMap<String, Vec<Ticker>>,
    backoff: safe_cex_engine::startup::Backoff<()>,
}

struct ProductState {
    category: Category,
    public: Connection,
    startup: Startup,
    account: account::AccountState,
}

#[derive(Clone, Copy)]
struct OrderCaps {
    limit: f64,
    market: f64,
}

impl OrderCaps {
    fn from_wire(row: &Instrument<'_>) -> Option<Self> {
        let lot = row.lot_size_filter.as_ref()?;
        let limit = float_of(&lot.max_order_qty);
        let market = present(&lot.max_mkt_order_qty)
            .map(float)
            .filter(|cap| cap.is_finite() && *cap > 0.0)
            .unwrap_or(limit);
        Some(Self { limit, market })
    }

    fn shared(self) -> f64 {
        if self.market.is_finite() && self.market > 0.0 {
            self.limit.min(self.market)
        } else {
            0.0
        }
    }

    fn for_order(self, shared: f64, market: bool) -> f64 {
        // Expand only our own conservative publication for limits. A tighter
        // store override or source frame remains a bound for either kind.
        if market {
            shared.min(self.shared())
        } else if shared == self.shared() {
            self.limit
        } else {
            shared
        }
    }
}

pub struct BybitLinear {
    /// A Bybit Brazil (`BRA_BTL`) account: REST writes publish their own order
    /// rows, as on Demo, until its proxied private WS is venue-validated.
    brazil_site: bool,
    signing_policy: safe_cex_engine::signing_policy::RemoteSigningPolicy,
    recv_window: Option<u32>,
    category: Category,
    primary_category: Category,
    products: Vec<ProductState>,
    catalogs: HashMap<Category, Vec<Market>>,
    ticker_seeds: HashMap<Category, Vec<Ticker>>,
    catalog_ready: bool,
    tickers_ready: bool,
    /// The optional option product failed to load; the others publish without it.
    option_degraded: bool,
    published_catalogs: usize,
    published_seeds: usize,
    classification: HashMap<String, InstrumentClassification>,
    derivatives: HashMap<String, DerivativeProduct>,
    order_caps: HashMap<String, OrderCaps>,
    /// `minNotionalValue`/`minOrderAmt` by symbol. Market limits carry no value minimum.
    min_order_value: HashMap<String, f64>,
    wallet: Option<account::Wallet>,
    /// Each position's mark and engine time when its unrealized PnL was read
    /// (`account::open_upnl`).
    valued_at: HashMap<String, (f64, f64)>,
    /// Each open position's wallet mark, rebased for added contracts (`account::wallet_moved`).
    wallet_marks: HashMap<String, f64>,
    /// When the current wallet arrived, to tell a positions read sent alongside it.
    wallet_arrived_at: f64,
    /// When the current wallet's REST read was sent (infinite for a push).
    wallet_sent_at: f64,
    /// When the in-flight wallet read was sent.
    wallet_read_sent_at: f64,
    /// Each open position's PnL as the current wallet saw it; `None` before positions load.
    wallet_values: Option<HashMap<String, f64>>,
    orders_loaded: HashSet<Category>,
    positions_loaded: HashSet<Category>,
    /// Each category whose last list was whole, with the symbols it could not show.
    positions_clean: HashMap<Category, Vec<String>>,
    variant: Variant,
    paths: Paths,
    config_error: Option<String>,
    credentials: Option<Credentials>,
    read_credentials: Option<safe_cex_engine::signing::Identity>,
    /// Set once a startup read proved the key unusable; startup never retries it.
    credentials_rejected: bool,
    private_startup_timer: Option<TimerId>,
    private_startup_error: Option<VenueError>,
    private_startup_failed: bool,
    environment_probe_origin: Option<&'static str>,
    environment_probe_attempted: bool,
    environment_probe: Option<EnvironmentProbe>,
    auth_clock: Option<AuthClock>,
    public: Connection,
    private: Connection,
    books: HashMap<String, BookState>,
    book_levels: BookLevels,
    /// Kline subscriptions by (symbol, interval): subscriber count and `public_opened` order.
    candles: HashMap<(String, Interval), (u32, u64)>,
    /// Live bar per subscription, extended by trades between native klines.
    live_candles: HashMap<(String, Interval), Candle>,
    trade_subscribers: HashMap<String, u32>,
    /// The symbols the host last named with `SetTickerSymbols`; only their options stream.
    option_requests: Vec<String>,
    /// The option ticker topics the option feed was last synced with (`sync_public_interests`).
    option_streams: Vec<String>,
    /// Which linear, inverse and spot tickers stream (`ticker_interest.rs`).
    ticker_interest: ticker_interest::State,
    /// Opening order of public books and klines, so a feed capped at Hyro's
    /// per-connection limit keeps the newest rather than HashMap order.
    public_opened: u64,
    startup: Startup,
    /// Discovery retries wait out a rate-limit or IP ban across all products.
    discovery_paused_until: f64,
    /// Kline reads wait out a refused one's rate limit or IP ban together, sending nothing.
    candles_paused_until: f64,
    account: account::AccountState,
    trading: trading::TradingState,
    history: history::HistoryState,
    /// The raw first account of the last good REST wallet read: TS `balance.info`.
    balance_info: Option<String>,
    market_refresh: refresh::State,
    fresh_positions: safe_cex_engine::fresh_positions::FreshPositions,
    fresh_positions_timer: Option<TimerId>,
}

/// Bybit kline interval codes.
fn interval_code(interval: Interval) -> Option<&'static str> {
    use Interval::*;
    Some(match interval {
        M1 => "1",
        M3 => "3",
        M5 => "5",
        M15 => "15",
        M30 => "30",
        H1 => "60",
        H2 => "120",
        H4 => "240",
        H6 => "360",
        H12 => "720",
        D1 => "D",
        W1 => "W",
        Mo1 => "M",
        _ => return None,
    })
}

/// Order book depth per category.
fn book_depth_for(category: Category) -> u32 {
    match category {
        Category::Option => 25,
        Category::Spot => 200,
        Category::Linear | Category::Inverse => 1000,
    }
}

/// Seconds intervals have no native kline; they are built from trades alone.
fn seconds_interval(interval: Interval) -> Option<f64> {
    use Interval::*;
    matches!(interval, S1 | S5 | S15 | S30).then(|| interval.ms() / 1000.0)
}

/// The bar start (seconds) holding `time`: Monday weeks and UTC calendar months
/// for `1w`/`1M`, matching the native `W`/`M` klines; epoch floors otherwise.
fn candle_start(interval: Interval, time: f64) -> f64 {
    const DAY: f64 = 86_400.0;
    match interval {
        Interval::W1 => ((time - 4.0 * DAY) / (7.0 * DAY)).floor() * 7.0 * DAY + 4.0 * DAY,
        Interval::Mo1 => {
            let (year, month, _) = time::civil_from_days((time / DAY).floor() as i64);
            time::days_from_civil(year, month, 1) as f64 * DAY
        }
        _ => {
            let step = interval.ms() / 1000.0;
            (time / step).floor() * step
        }
    }
}

/// Definitive key rejections: invalid key, bad signature after the re-signed
/// resend, IP not allowed, expired key. 10005 (permission) is left out: a key
/// lacking only this read's scope may still trade.
const CREDENTIAL_REJECTIONS: [i64; 4] = [10003, 10004, 10010, 33004];
/// Bybit's 10010 "Unmatched IP" refusal: the key's IP allowlist excludes this egress.
const IP_REFUSED_HINT: &str = "Bybit refused this API key from this IP address: the key is restricted to other IPs. Add the current Tealstreet IPs to the key's IP allowlist on Bybit, or create a new key";

/// A command read's native refusal, classified so it keeps its kind.
pub(crate) fn read_refusal(response: &Response<'_>, prefix: &str) -> Option<VenueError> {
    use safe_cex_engine::classify::{self, Native, NativeCode, Released};
    let (code, message) = venue_error(response)?;
    // Only a parsed retCode is native evidence; a bare HTTP error is not.
    let parsed = serde_json::from_str::<Status>(response.body)
        .ok()
        .and_then(|status| status.ret_code)
        .is_some();
    let native = parsed.then_some(Native {
        code: NativeCode::Int(code),
        message: &message,
    });
    Some(
        classify::read(
            &trading::codes::BYBIT,
            Released::Response(response),
            native.as_ref(),
            format!("{prefix}{message}"),
        )
        .error,
    )
}

/// A page failure that reached the public dispatch as text.
fn page_failure(response: Result<Response<'_>, &str>) -> VenueError {
    match response {
        Err(error) => VenueError::new(error).kind(ErrorKind::Network),
        Ok(_) => VenueError::new("Bybit page answer lost its read leg").kind(ErrorKind::Internal),
    }
}

/// Each page of a command read has its own window inside the caller's.
pub(crate) const PAGE_WINDOW_MS: u32 = 20_000;

/// Bybit's message for a rejected request, from any envelope or body.
pub(crate) fn venue_error(response: &Response<'_>) -> Option<(i64, String)> {
    let status = serde_json::from_str::<Status>(response.body).ok();
    match status.as_ref().and_then(|s| s.ret_code) {
        Some(0) if (200..300).contains(&response.status) => None,
        Some(code) => {
            let message = status
                .and_then(|s| s.ret_msg.map(|m| m.into_owned()))
                .filter(|m| !m.is_empty())
                .unwrap_or_else(|| format!("retCode {code}"));
            // Signature diagnostics can contain the complete signed origin string.
            Some((code, signing_rejection(code, &message).unwrap_or(message)))
        }
        None => Some((
            i64::from(response.status),
            format!("HTTP {}", response.status),
        )),
    }
}

pub(crate) fn venue_rate_limit_pause_ms(response: &Response<'_>, now: f64) -> f64 {
    use safe_cex_engine::startup::{
        MAX_RATE_LIMIT_PAUSE_MS, from_tealstreet_edge, rate_limit_pause_ms,
    };

    // HTTP403 is Bybit's ten-minute IP ban; 10006 is its API rate-limit code.
    // https://bybit-exchange.github.io/docs/v5/rate-limit
    // Our own edge answers 403 too; that one retries on the normal backoff.
    let http_pause = if response.status == 403 && !from_tealstreet_edge(response) {
        600_000.0
    } else {
        rate_limit_pause_ms(response, 10_000.0)
    };
    if !matches!(venue_error(response), Some((10006, _))) {
        return http_pause;
    }
    let reset = response
        .header("x-bapi-limit-reset-timestamp")
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|at| at.is_finite() && *at > now)
        .map(|at| (at - now).min(MAX_RATE_LIMIT_PAUSE_MS));
    // Reuse the HTTP rate-limit parser for an envelope-level limit without
    // changing the original response passed to the venue's continuation.
    let limited = Response {
        status: 429,
        headers: response.headers,
        body: response.body,
    };
    rate_limit_pause_ms(&limited, reset.unwrap_or(10_000.0))
        .max(reset.unwrap_or(0.0))
        .max(http_pause)
}

pub(crate) fn signing_rejection(code: i64, message: &str) -> Option<String> {
    let reason = if code == 10004 || message.to_ascii_lowercase().contains("error sign") {
        "request signature rejected"
    } else if code == 10002 || message.to_ascii_lowercase().contains("recv_window") {
        "request timestamp outside receive window"
    } else {
        return None;
    };
    Some(format!("Bybit {reason} (retCode {code})"))
}

impl BybitLinear {
    pub fn new(options: Options) -> Self {
        let mut options = options;
        let category = match options.variant {
            Variant::Inverse => Category::Inverse,
            Variant::Spot => Category::Spot,
            _ => Category::Linear,
        };
        let mut products = Vec::new();
        if options.variant == Variant::Linear {
            for (enabled, category) in [
                (options.enable_inverse_markets, Category::Inverse),
                (options.enable_option_markets, Category::Option),
            ] {
                if enabled {
                    products.push(ProductState {
                        category,
                        public: Connection::new(),
                        startup: Startup {
                            prelaunch: (category == Category::Option).then(Vec::new),
                            fees: (category == Category::Option).then(HashMap::new),
                            ..Startup::default()
                        },
                        account: account::AccountState::new(),
                    });
                }
            }
        }
        let paths = Paths::for_options(&options);
        let config_error = options.validate().err();
        let environment_probe_origin = if !options.testnet
            && !options.remote_signing
            && options.endpoints.is_none()
            && options.bybit_site_id.as_deref().is_none_or(str::is_empty)
        {
            match (options.variant, paths.rest.as_str()) {
                (Variant::Linear, "https://api.bybit.com") => Some("https://api-demo.bybit.com"),
                (Variant::Demo, "https://api-demo.bybit.com") => Some("https://api.bybit.com"),
                _ => None,
            }
        } else {
            None
        };
        let credentials = (!options.public_data_only)
            .then(|| options.credentials.take())
            .flatten()
            .filter(|identity| identity.validate().is_ok());
        Self {
            signing_policy: options.signing_policy,
            category,
            primary_category: category,
            products,
            catalogs: HashMap::new(),
            ticker_seeds: HashMap::new(),
            catalog_ready: false,
            tickers_ready: false,
            option_degraded: false,
            published_catalogs: 0,
            published_seeds: 0,
            classification: HashMap::new(),
            derivatives: HashMap::new(),
            order_caps: HashMap::new(),
            min_order_value: HashMap::new(),
            wallet: None,
            valued_at: HashMap::new(),
            wallet_marks: HashMap::new(),
            wallet_arrived_at: f64::NEG_INFINITY,
            wallet_sent_at: f64::INFINITY,
            wallet_read_sent_at: f64::NEG_INFINITY,
            wallet_values: None,
            orders_loaded: HashSet::new(),
            positions_loaded: HashSet::new(),
            positions_clean: HashMap::new(),
            variant: options.variant,
            paths,
            config_error,
            recv_window: options.recv_window,
            credentials,
            read_credentials: options.read_credentials.take(),
            credentials_rejected: false,
            private_startup_timer: None,
            private_startup_error: None,
            private_startup_failed: false,
            environment_probe_origin,
            brazil_site: options.bybit_site_id.as_deref() == Some("BRA_BTL"),
            environment_probe_attempted: false,
            environment_probe: None,
            auth_clock: None,
            public: Connection::new(),
            private: Connection::new(),
            books: HashMap::new(),
            book_levels: BookLevels::default(),
            candles: HashMap::new(),
            live_candles: HashMap::new(),
            trade_subscribers: HashMap::new(),
            option_requests: Vec::new(),
            option_streams: Vec::new(),
            ticker_interest: Default::default(),
            public_opened: 0,
            startup: Startup {
                prelaunch: options.variant.is_spot().then(Vec::new),
                fees: (options.variant.is_spot() || options.variant.is_hyro()).then(HashMap::new),
                ..Startup::default()
            },
            discovery_paused_until: 0.0,
            candles_paused_until: 0.0,
            account: account::AccountState::new(),
            trading: trading::TradingState::default(),
            history: history::HistoryState::default(),
            balance_info: None,
            market_refresh: refresh::State::default(),
            fresh_positions: Default::default(),
            fresh_positions_timer: None,
        }
    }

    fn categories(&self) -> Vec<Category> {
        let mut categories = vec![self.category];
        categories.extend(self.products.iter().map(|state| state.category));
        categories.sort_by_key(|category| match category {
            Category::Linear => 0,
            Category::Inverse => 1,
            Category::Spot => 2,
            Category::Option => 3,
        });
        categories
    }

    fn select_category(&mut self, category: Category) {
        if category == self.category {
            return;
        }
        let state = self
            .products
            .iter_mut()
            .find(|state| state.category == category)
            .expect("enabled category");
        std::mem::swap(&mut self.category, &mut state.category);
        std::mem::swap(&mut self.public, &mut state.public);
        std::mem::swap(&mut self.startup, &mut state.startup);
        std::mem::swap(&mut self.account, &mut state.account);
        self.paths.category = self.category.as_str();
        if let Some((prefix, _)) = self.paths.public_ws.rsplit_once('/') {
            self.paths.public_ws = format!("{prefix}/{}", self.paths.category);
        }
        self.paths.book_depth = book_depth_for(self.category);
    }

    /// The public feed and interest key `topic` streams on, whichever
    /// category is selected now; `None` when its product has no live feed.
    fn topic_interest(&self, topic: &SubscriptionTopic) -> Option<(FeedId, String)> {
        let symbol = match topic {
            SubscriptionTopic::Candles { symbol, .. } | SubscriptionTopic::OrderBook { symbol } => {
                symbol
            }
        };
        let category = self.category_for(symbol);
        let selected = category == self.category;
        let key = match topic {
            SubscriptionTopic::OrderBook { symbol } => {
                let depth = if selected {
                    self.paths.book_depth
                } else {
                    book_depth_for(category)
                };
                Self::book_topic(depth, symbol)
            }
            // Seconds bars are built from trades alone.
            SubscriptionTopic::Candles { symbol, interval } => Self::kline_topic(symbol, *interval)
                .or_else(|| {
                    (!self.variant.is_hyro() && seconds_interval(*interval).is_some())
                        .then(|| format!("publicTrade.{symbol}"))
                })?,
        };
        let connection = if selected {
            &self.public
        } else {
            &self
                .products
                .iter()
                .find(|state| state.category == category)?
                .public
        };
        Some((connection.feed?, key))
    }

    fn category_for(&self, symbol: &str) -> Category {
        if self.variant.is_spot() {
            Category::Spot
        } else {
            Category::for_symbol(symbol)
        }
    }

    /// The account state `symbol` belongs to, whichever category is selected.
    pub(crate) fn account_of(&self, symbol: &str) -> &account::AccountState {
        let category = self.category_for(symbol);
        self.products
            .iter()
            .find(|state| state.category == category)
            .map_or(&self.account, |state| &state.account)
    }

    fn category_enabled(&self, category: Category) -> bool {
        self.category == category || self.products.iter().any(|state| state.category == category)
    }

    fn owns_symbol(&self, symbol: &str) -> bool {
        self.category_for(symbol) == self.category
    }

    fn spot_orders_symbol(&self, symbol: &str) -> bool {
        self.catalogs
            .get(&Category::Spot)
            .is_some_and(|markets| markets.iter().any(|market| market.symbol == symbol))
    }

    fn owns_orders_symbol(&self, symbol: &str) -> bool {
        if self.variant.is_spot() {
            self.spot_orders_symbol(symbol)
        } else {
            self.owns_symbol(symbol)
        }
    }

    fn any_hedged(&self) -> bool {
        self.account.has_hedged() || self.products.iter().any(|state| state.account.has_hedged())
    }

    /// Frame-fed: a confirmed switch sets every symbol it moved, since no
    /// positions read follows to re-learn them, and holds that over the source.
    /// `kept` stayed on its old mode: the source keeps speaking for it.
    pub(crate) fn hold_position_mode(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        hedged: bool,
        kept: &[String],
    ) {
        let symbols: HashSet<String> = self
            .mode_switch_symbols(cx)
            .into_iter()
            .filter(|symbol| !kept.contains(symbol))
            .collect();
        for symbol in &symbols {
            self.account.position_modes.insert(symbol.clone(), hedged);
        }
        let category = self.category;
        self.account.held_mode = Some(account::HeldMode { hedged, symbols });
        cx.hold_setting(SettingKey::Hedged);
        cx.hold_setting(mode_hold(venue_state::category_code(category)));
    }

    /// The symbols a switch of the selected category covers.
    fn mode_switch_symbols(&self, cx: &Cx<'_, Pending>) -> Vec<String> {
        let category = self.category;
        cx.store
            .markets()
            .iter()
            .filter(|market| {
                self.category_for(&market.symbol) == category
                    && switched_with_mode(venue_state::category_code(category), &market.quote)
            })
            .map(|market| market.symbol.clone())
            .collect()
    }

    /// What a switch may have left on its old mode: Bybit skips a linear USDT
    /// symbol (the only ones the request names) with open orders or a position.
    pub(crate) fn mode_switch_kept(&self, cx: &Cx<'_, Pending>) -> Vec<String> {
        let mut kept: Vec<String> = cx
            .store
            .markets()
            .iter()
            .filter(|market| {
                self.category_for(&market.symbol) == Category::Linear && market.quote == "USDT"
            })
            .map(|market| market.symbol.clone())
            .filter(|symbol| {
                cx.store.orders().iter().any(|order| {
                    order.symbol == *symbol
                        && !matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled)
                }) || cx
                    .store
                    .positions()
                    .iter()
                    .any(|position| position.symbol == *symbol && position.contracts != 0.0)
            })
            .collect();
        kept.sort();
        kept
    }

    fn symbol_mode(&self, symbol: &str) -> Option<bool> {
        let category = self.category_for(symbol);
        if category == Category::Option || category == Category::Spot {
            return Some(false);
        }
        if category == self.category {
            self.account.position_modes.get(symbol).copied()
        } else {
            self.products
                .iter()
                .find(|state| state.category == category)?
                .account
                .position_modes
                .get(symbol)
                .copied()
        }
    }

    fn connection(&mut self, channel: Channel) -> &mut Connection {
        match channel {
            Channel::Public => &mut self.public,
            Channel::Private => &mut self.private,
        }
    }

    fn select_socket_category(&mut self, socket: SocketId) {
        let category = if self.private.socket == Some(socket) {
            Some(self.primary_category)
        } else if self.public.socket == Some(socket) {
            Some(self.category)
        } else {
            self.products
                .iter()
                .find(|state| state.public.socket == Some(socket))
                .map(|state| state.category)
        };
        if let Some(category) = category {
            self.select_category(category);
        }
    }

    fn channel_of(&self, socket: SocketId) -> Option<Channel> {
        if self.public.socket == Some(socket) {
            Some(Channel::Public)
        } else if self.private.socket == Some(socket) {
            Some(Channel::Private)
        } else {
            None
        }
    }

    /// Public startup discovery on its own Background Read with a 20 s window.
    fn send_discovery(&mut self, cx: &mut Cx<'_, Pending>, rest: Rest, then: Then) {
        self.send_read(cx, rest, then);
    }

    /// One Background Read with a 20 s window: public, or signed with the read
    /// key for GETs (else the primary). A read that cannot be admitted (invalid
    /// options, no key, refused admission or queue) fails into the caller's path.
    fn send_read(&mut self, cx: &mut Cx<'_, Pending>, rest: Rest, then: Then) {
        use safe_cex_engine::request_context::Scope;
        if self.config_error.is_some() {
            return self.on_public_response(cx, then, Err("Bybit options are invalid"));
        }
        let timeout_ms = match &then {
            Then::Hyro(read) => {
                let remaining = (read.deadline - cx.now).floor() as u32;
                if remaining == 0 {
                    return self.on_public_response(
                        cx,
                        then,
                        Err("Hyro reconciliation deadline expired"),
                    );
                }
                remaining.min(policy::read_policy().timeout_ms)
            }
            // Spot has no pages to shrink, so its one read keeps the discovery window.
            Then::Markets {
                prelaunch: false, ..
            } if !self.variant.is_spot() => {
                if self.startup.trading_pages.limit == MARKETS_PAGE_LIMIT {
                    FULL_PAGE_TIMEOUT_MS
                } else {
                    SMALLER_PAGE_TIMEOUT_MS
                }
            }
            _ => policy::read_policy().timeout_ms,
        };
        let Some(policy) = self.read_policy(rest.signed, timeout_ms) else {
            cx.startup_admission_refused(
                then.startup_sections(),
                &VenueError::new("").kind(ErrorKind::AuthInvalid),
            );
            return self.on_public_response(
                cx,
                then,
                Err("Bybit has no API key for a signed read"),
            );
        };
        let issue = if matches!(
            &then,
            Then::Tickers(_) | Then::TickerRefresh(_) | Then::OptionSeed { .. } | Then::Candles(_)
        ) {
            Cx::http_live_context
        } else {
            Cx::http_context
        };
        let context = match issue(cx, Scope::Background, policy) {
            Ok(context) => context,
            Err(error) => {
                cx.startup_admission_refused(then.startup_sections(), &error.read_venue_error());
                self.note_local_read_refusal();
                return self.on_public_response(cx, then, Err(&error.venue_error().message));
            }
        };
        self.queue_read(cx, context, rest, then);
    }

    /// Read authority: public, or signed with the read key for GETs (else the
    /// primary); `None` when a signed read has no credential. A signed read is
    /// re-read once after a native signature refusal.
    pub(crate) fn read_policy(
        &self,
        signed: bool,
        timeout_ms: u32,
    ) -> Option<safe_cex_engine::request_context::Policy> {
        use safe_cex_engine::request_context::{Policy, RetryPolicy};
        let credential = if signed {
            let (selection, identity) = self.select_key(KeyUse::Read)?;
            Some(selection.credential(identity.credential.clone()))
        } else {
            None
        };
        Some(Policy {
            credential,
            timeout_ms,
            retry: if signed {
                RetryPolicy::ReadFailure
            } else {
                RetryPolicy::Never
            },
            ..policy::read_policy()
        })
    }

    /// A command read's caller root: the receipt deadline bounds every page.
    /// `None` when admission already answered the command.
    pub(crate) fn caller_read_root(
        &self,
        cx: &mut Cx<'_, Pending>,
        signed: bool,
    ) -> Option<safe_cex_engine::request_context::Context> {
        use safe_cex_engine::request_context::CommandEntryError;
        let credential = self
            .read_policy(signed, 1)
            .and_then(|policy| policy.credential);
        match cx.admit_caller_read_root(credential, None) {
            Ok(root) => Some(root),
            Err(CommandEntryError::Rejected(_)) => None,
            Err(CommandEntryError::Revoked) => {
                let _ =
                    cx.reject_expired_command(safe_cex_engine::request_context::Operation::Read);
                None
            }
        }
    }

    /// One page of a command read: a 20 s managed leg of its caller root.
    pub(crate) fn page_leg(
        &self,
        cx: &mut Cx<'_, Pending>,
        root: &safe_cex_engine::request_context::Context,
        signed: bool,
    ) -> Result<safe_cex_engine::request_context::Context, VenueError> {
        self.page_leg_paced(cx, root, signed, None)
    }

    fn page_leg_paced(
        &self,
        cx: &mut Cx<'_, Pending>,
        root: &safe_cex_engine::request_context::Context,
        signed: bool,
        pacing: Option<safe_cex_engine::request_context::Pacing>,
    ) -> Result<safe_cex_engine::request_context::Context, VenueError> {
        let mut policy = self.read_policy(signed, PAGE_WINDOW_MS).ok_or_else(|| {
            VenueError::new("Bybit signed read has no credential").kind(ErrorKind::AuthInvalid)
        })?;
        policy.pacing = pacing;
        cx.http_leg_context(root, policy)
            .map_err(|error| error.venue_error())
    }

    /// Bybit's broker attribution header for unsigned reads. Hyro is not Bybit:
    /// its CORS allowlist omits `X-Referer`, so a browser refuses any Hyro
    /// request that carries it (TEAL-22). The paper venue carries no broker id.
    pub(crate) fn public_headers(&self) -> &'static [(&'static str, &'static str)] {
        if self.variant.is_hyro() || self.variant.is_paper() {
            &[]
        } else {
            &[("X-Referer", sign::BROKER_ID)]
        }
    }

    /// The dispatch signer for one REST request, under the same Hyro header rule.
    pub(crate) fn http_signer(&self, credentials: Credentials, payload: String) -> sign::Http {
        let signer = sign::Http::new(credentials, payload, self.recv_window)
            .with_header_policy(self.signing_policy.header_policy());
        if self.variant.is_hyro() || self.variant.is_paper() {
            signer.without_broker_referer()
        } else {
            signer
        }
    }

    /// The read key signs GETs when one is set; the primary signs the rest.
    pub(crate) fn signing_identity(
        &self,
        method: Method,
    ) -> Option<&safe_cex_engine::signing::Identity> {
        let key = if method == Method::Get {
            KeyUse::Read
        } else {
            KeyUse::Write
        };
        self.select_key(key).map(|(_, identity)| identity)
    }

    /// The only key choice: the engine's slot rules over Bybit's two keys.
    pub(crate) fn select_key(
        &self,
        key: KeyUse,
    ) -> Option<(Selection, &safe_cex_engine::signing::Identity)> {
        let policy = SlotPolicy {
            secondary_requires_primary: key == KeyUse::AccountRead,
        };
        let role = match key {
            KeyUse::Read | KeyUse::AccountRead => CredentialRole::Read { scope: None },
            KeyUse::Write => CredentialRole::Mutation,
        };
        let slots = Slots::new(
            self.credentials.as_ref(),
            self.read_credentials.as_ref(),
            policy,
        );
        let (selection, identity) = slots.select(role).ok()?;
        Some((selection, *identity))
    }

    pub(crate) fn queue_read(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        context: safe_cex_engine::request_context::Context,
        rest: Rest,
        then: Then,
    ) {
        let mut url = format!("{}{}", self.paths.rest, rest.path);
        if !rest.payload.is_empty() {
            url.push('?');
            url.push_str(&rest.payload);
        }
        let signing = rest.signed.then(|| {
            let identity = self
                .signing_identity(Method::Get)
                .expect("a signed read was admitted with a credential");
            self.http_signer(identity.clone(), rest.payload.clone())
        });
        let stream = rest.stream;
        let pending = Pending {
            category: self.category,
            rest,
            then,
            read: Some(context.clone()),
        };
        let queued = match signing {
            Some(signing) => cx.request_signed_managed(
                context,
                None,
                Method::Get,
                url,
                None,
                Box::new(signing),
                pending,
            ),
            None => cx.request_managed_with_headers(
                context,
                None,
                Method::Get,
                url,
                self.public_headers(),
                None,
                pending,
            ),
        };
        match queued {
            Ok(request) if stream => cx.stream_response(request, ArrayAt::Path(MARKETS_PATH)),
            Ok(_) => {}
            Err((pending, error)) => match pending.then {
                // Nothing was sent: the typed refusal is the command's.
                Then::Identity(context) => {
                    let error = error
                        .venue_error()
                        .outcome(safe_cex_engine::Outcome::NotSent);
                    self.identity_response(cx, context, Err(error));
                }
                Then::Leverage(read) => {
                    let error = error
                        .venue_error()
                        .outcome(safe_cex_engine::Outcome::NotSent);
                    self.leverage_response(cx, read, Err(error));
                }
                Then::TickerRead(read) => self.on_ticker_read(cx, read, None),
                // A page refused before any send keeps the engine's typed error.
                Then::History(request) => {
                    let error = error
                        .venue_error()
                        .outcome(safe_cex_engine::Outcome::NotSent);
                    self.on_history_failed(cx, request, error);
                }
                Then::Closed(request) => {
                    let error = error
                        .venue_error()
                        .outcome(safe_cex_engine::Outcome::NotSent);
                    self.on_closed_failed(cx, *request, error);
                }
                then => {
                    self.note_local_read_refusal();
                    self.on_public_response(cx, then, Err(&error.venue_error().message));
                }
            },
        }
    }

    /// Re-read a signed read once on a native 10002/10004 refusal, through the
    /// shared classifier; text alone never re-reads.
    fn reread(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        pending: &mut Option<Pending>,
        response: &Response<'_>,
    ) -> bool {
        use safe_cex_engine::classify::{self, Native, NativeCode, ReadRetry, Released};
        use safe_cex_engine::request_context::RetryEvidence;
        let Some(current) = pending.as_ref().filter(|p| p.rest.signed && !p.rest.resent) else {
            return false;
        };
        let Some(read) = current.read.clone() else {
            return false;
        };
        let Some((code, message)) = venue_error(response) else {
            return false;
        };
        let parsed = serde_json::from_str::<Status>(response.body)
            .ok()
            .and_then(|status| status.ret_code)
            .is_some();
        let native = parsed.then_some(Native {
            code: NativeCode::Int(code),
            message: &message,
        });
        let failure = classify::read(
            &trading::codes::BYBIT,
            Released::Response(response),
            native.as_ref(),
            message.clone(),
        );
        cx.startup_read_failure(current.then.startup_sections(), &failure.error);
        if failure.retry != Some(ReadRetry::NativeResend) {
            return false;
        }
        let Ok(retry) = cx.http_retry_context(&read, RetryEvidence::ReadFailure) else {
            return false;
        };
        // Bybit names its own clock in the raw refusal, before any sanitizing.
        if let Some(server) = trading::ordinary::server_time(response.body) {
            Self::observe_clock(cx, server);
        }
        let mut taken = pending.take().expect("checked above");
        taken.rest.resent = true;
        self.queue_read(cx, retry, taken.rest, taken.then);
        true
    }

    /// Only protocol time changes; hosts receive numeric evidence for clock-sync advice.
    pub(crate) fn observe_clock(cx: &mut Cx<'_, Pending>, server: f64) {
        let changed = (server - cx.protocol_now()).abs() >= CLOCK_DRIFT_MS;
        let offset = server - cx.now;
        if cx.observe_protocol_time(server) && changed && offset.abs() >= CLOCK_DRIFT_MS {
            cx.event(
                Level::Info,
                "bybit.clock.corrected",
                "Bybit protocol clock corrected",
                vec![("offsetMs", offset.into())],
            );
        }
    }

    /// Calibrate from an answer's own `time` only past network delay, so
    /// ordinary jitter never moves the clock or restales pending signatures.
    /// Whether the answer carried Bybit's time, so the clock now agrees with it.
    fn observe_answer_time(cx: &mut Cx<'_, Pending>, body: &str) -> bool {
        let Some(server) = serde_json::from_str::<ServerStamp>(body)
            .ok()
            .and_then(|stamp| stamp.time)
            .filter(|server| *server > 0.0)
        else {
            return false;
        };
        if (server - cx.protocol_now()).abs() >= CLOCK_DRIFT_MS {
            cx.observe_protocol_time(server);
        }
        true
    }

    /// One unsigned read of Bybit's public clock per private auth refusal.
    /// Hyro's own origin is not Bybit's, so it keeps the existing clock.
    pub(crate) fn read_auth_clock(&mut self, cx: &mut Cx<'_, Pending>) {
        use safe_cex_engine::request_context::{Policy, Scope};
        if self.auth_clock.is_some() || self.variant.is_hyro() {
            return;
        }
        let policy = Policy {
            timeout_ms: AUTH_CLOCK_TIMEOUT_MS,
            ..policy::read_policy()
        };
        let Ok(context) = cx.http_context(Scope::Background, policy) else {
            return;
        };
        let pending = Pending {
            category: self.category,
            rest: Rest::get("/v5/market/time", Query::new()),
            then: Then::AuthClock,
            read: Some(context.clone()),
        };
        if cx
            .request_managed_with_headers(
                context.clone(),
                None,
                Method::Get,
                format!("{}/v5/market/time", self.paths.rest),
                self.public_headers(),
                None,
                pending,
            )
            .is_err()
        {
            let _ = cx.finish_http_context(&context);
            return;
        }
        self.auth_clock = Some(AuthClock {
            context,
            waiting: None,
        });
    }

    /// Whether a private socket's auth must wait for the refusal's clock read.
    pub(crate) fn auth_waits_for_clock(&mut self, socket: SocketId) -> bool {
        self.auth_clock
            .as_mut()
            .map(|clock| clock.waiting = Some(socket))
            .is_some()
    }

    /// Settle the one clock read, then send any auth that waited for it;
    /// a failed read re-auths on the existing clock.
    fn settle_auth_clock(&mut self, cx: &mut Cx<'_, Pending>, answered: bool) {
        let Some(clock) = self.auth_clock.take() else {
            return;
        };
        // The private socket's auth state lives on the primary category, whatever
        // product's traffic selected another while the read was out.
        self.select_category(self.primary_category);
        self.account.auth_clock_verified = answered;
        let _ = cx.finish_http_context(&clock.context);
        if let Some(socket) = clock
            .waiting
            .filter(|socket| self.private.socket == Some(*socket) && self.private.open)
        {
            self.on_private_open(cx, socket);
        }
    }

    fn open_feed(&mut self, cx: &mut Cx<'_, Pending>, channel: Channel) {
        if channel == Channel::Private && !cx.private_feed_policy().streaming() {
            return;
        }
        if channel == Channel::Public && cx.public_feed_policy() != PublicFeedPolicy::Direct {
            return;
        }
        let url = match channel {
            Channel::Public => self.paths.public_ws.clone(),
            Channel::Private => self.paths.private_ws.clone(),
        };
        let feed = match self.connection(channel).feed {
            Some(feed) => {
                if cx.socket_epoch(feed).is_some() {
                    return;
                }
                feed
            }
            None => {
                let registered = cx.register_socket_feed(FeedPolicy {
                    role: match channel {
                        Channel::Public => safe_cex_engine::SocketChannel::Public,
                        Channel::Private => safe_cex_engine::SocketChannel::Private,
                    },
                    supervision: SOCKET,
                    auth: AuthMode::None,
                    recovery: AuthRecovery::Reconnect,
                    permanent_refusal_group: None,
                    traffic: TrafficPolicy::AnyText,
                    controls: ControlPolicy::Native,
                    invalidation: Invalidation::Required,
                    subscription_interval_ms: SUBSCRIBE_PACE_MS,
                    close_floors: &[],
                    // Tickers and books stream all session; a socket with only those gone quiet is dead.
                    data_silence: matches!(channel, Channel::Public).then_some(DataSilence {
                        after_ms: DataSilence::AFTER_MS,
                        streams: &["tickers.", "orderbook."],
                    }),
                });
                match registered {
                    Ok(feed) => {
                        self.connection(channel).feed = Some(feed);
                        feed
                    }
                    Err(error) => return self.socket_failed(cx, error),
                }
            }
        };
        if let Err(error) = cx.connect_socket(feed, url) {
            self.socket_failed(cx, error);
        }
    }

    fn socket_failed(&self, cx: &mut Cx<'_, Pending>, error: SocketError) {
        cx.notice(
            Level::Error,
            code::SUBSCRIPTION_REJECTED,
            format!("Bybit socket admission failed: {error:?}"),
        );
    }

    fn on_socket_retired(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        channel: Channel,
        reason: RetireReason,
        close_code: Option<u16>,
    ) {
        let connection = self.connection(channel);
        connection.socket = None;
        connection.open = false;
        connection.heard_tickers.clear();
        if channel == Channel::Private {
            let category = self.category;
            for other in self.categories() {
                self.select_category(other);
                self.on_private_closed(cx);
            }
            self.select_category(category);
        }
        let message = match (reason, close_code) {
            (RetireReason::Closed, Some(code)) => {
                format!("Bybit socket closed ({code}); reconnecting")
            }
            (RetireReason::Timeout(Timeout::Idle), _) => {
                "Bybit socket closed (idle timeout); reconnecting".into()
            }
            (RetireReason::Timeout(Timeout::Silent), _) => {
                "Bybit public stream carried no data; reconnecting".into()
            }
            (RetireReason::Timeout(_), _) => "Bybit socket timed out; reconnecting".into(),
            (RetireReason::Authentication, _) => {
                "Bybit socket authentication failed; reconnecting".into()
            }
            (RetireReason::Closed, None) => "Bybit socket closed; reconnecting".into(),
            (RetireReason::Stopped, _) => "Bybit socket stopped".into(),
            (RetireReason::RouteExhausted, _) => "Bybit socket refused on every route".into(),
            (RetireReason::RouteRefused, _) => {
                "Bybit socket route refused; trying the next route".into()
            }
        };
        cx.notice(Level::Warn, code::WS_DISCONNECTED, message);
    }

    /// The feed's channel, with its category selected.
    fn select_feed(&mut self, feed: FeedId) -> Option<Channel> {
        if self.private.feed == Some(feed) {
            self.select_category(self.primary_category);
            return Some(Channel::Private);
        }
        if self.public.feed == Some(feed) {
            return Some(Channel::Public);
        }
        let category = self
            .products
            .iter()
            .find(|state| state.public.feed == Some(feed))
            .map(|state| state.category)?;
        self.select_category(category);
        Some(Channel::Public)
    }

    /// The current category's ticker topics from the store. Under Hyro's
    /// connection cap, symbols the account is using come first: order sizing
    /// reads their ticker.
    fn ticker_topics(&self, cx: &Cx<'_, Pending>) -> Vec<String> {
        // An expired option keeps its row for the positions on it, but no stream.
        let markets = cx.store.markets().iter().filter(|m| {
            self.owns_symbol(&m.symbol)
                && (m.active || !self.is_option(&m.symbol))
                && self.ticker_streams(&m.symbol)
        });
        if !self.variant.is_hyro() {
            return markets.map(|m| format!("tickers.{}", m.symbol)).collect();
        }
        let in_use = |symbol: &str| {
            self.books.contains_key(symbol)
                || self.candles.keys().any(|(s, _)| s == symbol)
                || self.trade_subscribers.contains_key(symbol)
                || cx.store.positions().iter().any(|p| p.symbol == symbol)
                || cx.store.orders().iter().any(|o| o.symbol == symbol)
        };
        let (mut used, rest): (Vec<_>, Vec<_>) = markets.partition(|m| in_use(&m.symbol));
        used.extend(rest);
        used.into_iter()
            .map(|m| format!("tickers.{}", m.symbol))
            .collect()
    }

    /// The current category's public topics: live books, candles, trades, then
    /// tickers. Tickers are capped so the requested topics always fit the
    /// engine's interest bound; the bool reports a cap. A view on a market the
    /// catalogue no longer lists waits, unsubscribed, for its relisting.
    fn public_interests(&self, cx: &Cx<'_, Pending>) -> (Vec<Interest>, bool) {
        if self.variant.is_hyro() {
            return self.hyro_public_interests(cx);
        }
        let mut topics: Vec<String> = Vec::new();
        let spot = self.variant.is_spot();
        // Retained expired options resolve holdings, but cannot restore public streams.
        let listed = |symbol: &str| {
            cx.store
                .market(symbol)
                .is_some_and(|market| market.active || !self.is_option(symbol))
        };
        for (symbol, state) in &self.books {
            if (!spot && Category::for_symbol(symbol) != self.category)
                || matches!(state.sync, Sync::Resubscribing(_))
                || !listed(symbol)
            {
                continue;
            }
            topics.push(Self::book_topic(self.paths.book_depth, symbol));
        }
        topics.extend(
            self.candles
                .keys()
                .filter(|(symbol, _)| self.owns_symbol(symbol) && listed(symbol))
                .filter_map(|(symbol, interval)| Self::kline_topic(symbol, *interval)),
        );
        topics.extend(
            self.trade_subscribers
                .keys()
                .filter(|symbol| self.owns_symbol(symbol) && listed(symbol))
                .map(|symbol| format!("publicTrade.{symbol}")),
        );
        let mut tickers = if self.category == Category::Option {
            self.option_ticker_topics(cx)
        } else {
            self.ticker_topics(cx)
        };
        topics.retain(|topic| !self.public.refused_topics.contains(topic));
        tickers.retain(|topic| !self.public.refused_topics.contains(topic));
        let room = MAX_INTERESTS.saturating_sub(topics.len());
        let capped = tickers.len() > room;
        topics.extend(tickers.into_iter().take(room));
        (
            topics.into_iter().map(Interest::from_wire_args).collect(),
            capped,
        )
    }

    /// Hyro holds 32 topics per connection. The newest books and klines
    /// keep their slots, each book or kline with its own symbol's ticker beside
    /// it; tickers for other symbols in use, then idle markets, fill the rest.
    /// A book resubscribing after a sequence gap is out of the set only for its
    /// fresh snapshot, so its slot is held and its ticker kept: the gap costs
    /// the book's own unsubscribe and subscribe, nothing else. The bool
    /// reports that something was left out.
    fn hyro_public_interests(&self, cx: &Cx<'_, Pending>) -> (Vec<Interest>, bool) {
        // (opened, topic, symbol whose ticker rides beside it, slot held empty)
        let mut streams: Vec<(u64, String, Option<&str>, bool)> = Vec::new();
        let listed = |symbol: &str| cx.store.market(symbol).is_some();
        for (symbol, state) in &self.books {
            if Category::for_symbol(symbol) == self.category && listed(symbol) {
                streams.push((
                    state.opened,
                    Self::book_topic(self.paths.book_depth, symbol),
                    Some(symbol),
                    matches!(state.sync, Sync::Resubscribing(_)),
                ));
            }
        }
        // Hyro has no trade feed (`fetch_candles` subscribes none), so only books and klines.
        for ((symbol, interval), (_, opened)) in &self.candles {
            if let Some(topic) = Self::kline_topic(symbol, *interval)
                && self.owns_symbol(symbol)
                && listed(symbol)
            {
                streams.push((*opened, topic, Some(symbol), false));
            }
        }
        streams.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let mut topics: Vec<String> = Vec::new();
        let mut held = 0;
        let mut capped = false;
        let refused = &self.public.refused_topics;
        for (_, topic, symbol, resubscribing) in streams {
            // A refused stream or ticker takes no slot.
            let stream = !refused.contains(&topic);
            let ticker = symbol
                .map(|symbol| format!("tickers.{symbol}"))
                .filter(|ticker| !topics.contains(ticker) && !refused.contains(ticker));
            // An older stream never displaces a newer one, nor its ticker.
            if topics.len() + held + usize::from(stream) + usize::from(ticker.is_some())
                > HYRO_TOPICS_PER_CONNECTION
            {
                capped = true;
                break;
            }
            if stream && resubscribing {
                held += 1;
            } else if stream {
                topics.push(topic);
            }
            topics.extend(ticker);
        }
        for ticker in self.ticker_topics(cx) {
            if topics.contains(&ticker) || self.public.refused_topics.contains(&ticker) {
                continue;
            }
            if topics.len() + held == HYRO_TOPICS_PER_CONNECTION {
                capped = true;
                break;
            }
            topics.push(ticker);
        }
        (
            topics.into_iter().map(Interest::from_wire_args).collect(),
            capped,
        )
    }

    fn drop_delivered_markets(&mut self, cx: &mut Cx<'_, Pending>) {
        let now = cx.protocol_now();
        self.expire_options(cx, now);
        let expired: HashSet<_> = self
            .derivatives
            .iter()
            .filter(|(_, product)| {
                product.kind == ProductKind::Future
                    && product.expiry.is_some_and(|expiry| expiry <= now)
            })
            .map(|(symbol, _)| symbol.as_str())
            .collect();
        if !cx
            .store
            .markets()
            .iter()
            .any(|market| expired.contains(market.symbol.as_str()))
        {
            return;
        }
        // Cached Trading rows can outlive delivery during sleep; catalogue absence
        // also keeps open views out of the reconnect's desired interest set.
        for markets in self.catalogs.values_mut() {
            markets.retain(|market| !expired.contains(market.symbol.as_str()));
        }
        let markets = cx
            .store
            .markets()
            .iter()
            .filter(|market| !expired.contains(market.symbol.as_str()))
            .cloned()
            .collect();
        cx.store.set_markets(markets);
        let tickers = cx
            .store
            .tickers()
            .iter()
            .filter(|ticker| !expired.contains(ticker.symbol.as_str()))
            .cloned()
            .collect();
        cx.store.set_tickers(tickers);
        for tickers in self.ticker_seeds.values_mut() {
            tickers.retain(|ticker| !expired.contains(ticker.symbol.as_str()));
        }
        publish_product_metadata(cx.store, &self.classification, &self.derivatives);
    }

    /// An option past its expiry goes inactive in place and leaves the listed
    /// catalogue, so it streams no more; positions and orders keep resolving it.
    fn expire_options(&mut self, cx: &mut Cx<'_, Pending>, now: f64) {
        let expired = |symbol: &str| {
            self.derivatives.get(symbol).is_some_and(|product| {
                product.kind != ProductKind::Future
                    && product.expiry.is_some_and(|expiry| expiry <= now)
            })
        };
        if let Some(listed) = self.catalogs.get_mut(&Category::Option) {
            listed.retain(|market| !expired(&market.symbol));
        }
        if !cx
            .store
            .markets()
            .iter()
            .any(|market| market.active && expired(&market.symbol))
        {
            return;
        }
        let markets = cx
            .store
            .markets()
            .iter()
            .map(|market| Market {
                active: market.active && !expired(&market.symbol),
                ..market.clone()
            })
            .collect();
        cx.store.set_markets(markets);
        publish_product_metadata(cx.store, &self.classification, &self.derivatives);
    }

    fn sync_public_interests(&mut self, cx: &mut Cx<'_, Pending>) {
        self.drop_delivered_markets(cx);
        self.publish_public_interests(cx);
    }

    fn publish_public_interests(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.category == Category::Option {
            // Every option-feed sync records its tickers, so a book or candle change
            // cannot leave `sync_option_streams` comparing against a stale set.
            self.option_streams = self.option_ticker_topics(cx);
        }
        let Some(feed) = self.public.feed.filter(|_| self.public.open) else {
            return;
        };
        let (interests, capped) = self.public_interests(cx);
        if capped && !self.public.tickers_capped {
            self.public.tickers_capped = true;
            // Every Hyro catalogue exceeds its 32-topic connection, so the cap
            // is expected there rather than a warning.
            if self.variant.is_hyro() {
                cx.notice(
                    Level::Info,
                    code::SUBSCRIPTION_REJECTED,
                    "HyroTrader streams at most 32 public topics per connection; tickers for symbols not in use are not streamed",
                );
            } else {
                cx.notice(
                    Level::Warn,
                    code::SUBSCRIPTION_REJECTED,
                    "Bybit public ticker subscriptions exceed the socket interest limit; some tickers are not streamed",
                );
            }
        }
        if let Err(error) = cx.set_socket_interests(feed, interests) {
            self.socket_failed(cx, error);
        }
    }

    /// Topic changes reach the venue as one desired set; the engine encodes
    /// and paces the subscribe/unsubscribe deltas.
    fn subscribe(&mut self, cx: &mut Cx<'_, Pending>, _op: &str, _topics: &[String]) {
        self.sync_ticker_streams(cx);
        self.sync_public_interests(cx);
    }

    fn book_topic(depth: u32, symbol: &str) -> String {
        format!("orderbook.{depth}.{symbol}")
    }

    fn kline_topic(symbol: &str, interval: Interval) -> Option<String> {
        Some(format!("kline.{}.{symbol}", interval_code(interval)?))
    }

    fn request_markets(&mut self, cx: &mut Cx<'_, Pending>, prelaunch: bool, cursor: Option<&str>) {
        let mut query = Query::new().str("category", self.paths.category);
        if self.category == Category::Option {
            query = query.str("baseCoin", "All");
        }
        let limit = if prelaunch {
            MARKETS_PAGE_LIMIT
        } else {
            self.startup.trading_pages.asked_at = cx.now;
            self.startup.trading_pages.limit
        };
        if !self.variant.is_spot() {
            query = query
                .num("limit", f64::from(limit))
                .opt_str("status", prelaunch.then_some("PreLaunch"))
                .opt_str("cursor", cursor);
        }
        let markets = Vec::new();
        self.send_discovery(
            cx,
            Rest::get("/v5/market/instruments-info", query).streamed(),
            Then::Markets {
                prelaunch,
                markets,
                rejected: false,
                rows: 0,
            },
        );
    }

    fn request_startup(&mut self, cx: &mut Cx<'_, Pending>) {
        if !self.startup.markets_loaded
            && self.startup.trading.is_none()
            && !self.startup.trading_in_flight
        {
            self.startup.trading_in_flight = true;
            let cursor = self.startup.trading_pages.cursor.clone();
            self.request_markets(cx, false, cursor.as_deref());
        }
        if !self.startup.markets_loaded
            && self.startup.prelaunch.is_none()
            && !self.startup.prelaunch_in_flight
        {
            self.startup.prelaunch_in_flight = true;
            self.request_markets(cx, true, None);
        }
        if cx.frame_fed() {
            return;
        }
        if self.category == Category::Option && self.startup.markets_loaded {
            self.request_option_seeds(cx);
        }
        if self.category != Category::Option
            && !self.startup.tickers_loaded
            && self.startup.tickers.is_none()
            && !self.startup.tickers_in_flight
        {
            self.startup.tickers_in_flight = true;
            let query = Query::new().str("category", self.paths.category);
            self.send_discovery(
                cx,
                Rest::get("/v5/market/tickers", query).streamed(),
                Then::Tickers(Vec::new()),
            );
        }
        if !self.startup.markets_loaded
            && self.credentials.is_some()
            && !self.credentials_rejected
            && self.environment_probe.is_none()
            && self.startup.fees.is_none()
            && !self.startup.fees_in_flight
        {
            self.startup.fees_in_flight = true;
            let query = Query::new().str("category", self.paths.category);
            self.send_read(
                cx,
                Rest::get("/v5/account/fee-rate", query).streamed().signed(),
                Then::Fees(HashMap::new()),
            );
        }
    }

    /// The signed startup fee read proved the key unusable; retrying cannot
    /// fix it, so startup fails instead of waiting for an account that never loads.
    /// Only the trading key's own invalid, bad-signature or expired verdicts
    /// deactivate: an IP mismatch or a rejected read-only key leaves it usable.
    fn reject_credentials(&mut self, cx: &mut Cx<'_, Pending>, code: i64, message: &str) {
        let hint = (code == 10010).then_some(IP_REFUSED_HINT);
        self.reject_credentials_with_hint(cx, code, message, hint);
    }

    fn reject_credentials_with_hint(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        code: i64,
        message: &str,
        hint: Option<&str>,
    ) {
        if std::mem::replace(&mut self.credentials_rejected, true) {
            return;
        }
        if let Some(probe) = self.environment_probe.take() {
            let _ = cx.finish_http_context(&probe.context);
        }
        let kind = match code {
            33004 => ErrorKind::AuthExpired,
            10010 => ErrorKind::AuthPermission,
            _ => ErrorKind::AuthInvalid,
        };
        // Signed GETs use the read-only key when one is configured.
        let read_key = self.read_credentials.is_some();
        let which = if read_key {
            "read-only API key"
        } else {
            "API key"
        };
        let diagnostic =
            hint.map_or_else(|| message.to_owned(), |hint| format!("{hint} [{message}]"));
        let text = format!("Bybit rejected the {which} ({code}): {diagnostic}");
        let error = VenueError::new(text)
            .kind(kind)
            .venue_code(code.to_string())
            .venue_message(message);
        cx.notice_error(Level::Error, code::AUTH_REJECTED, &error);
        cx.startup_failed(error);
        if !read_key && code != 10010 {
            cx.deactivate();
        }
    }

    /// Probe only the credential used by the rejected startup GET. Never switch origins
    /// for normal reads or writes, and never log the probe's key-bearing response.
    fn probe_rejected_environment(&mut self, cx: &mut Cx<'_, Pending>, message: &str) -> bool {
        if self.environment_probe.is_some() {
            return true; // Concurrent product fee reads share the same rejected GET key.
        }
        if self.credentials_rejected || self.environment_probe_attempted {
            return false;
        }
        let Some(origin) = self.environment_probe_origin else {
            return false;
        };
        // Owned, so the probe can mark its attempt while it holds the key.
        let Some((selection, credentials)) = self
            .select_key(KeyUse::Read)
            .map(|(selection, identity)| (selection, identity.clone()))
        else {
            return false;
        };
        if credentials.validate().is_err() {
            return false;
        }
        let signing = self.http_signer(credentials.clone(), String::new());
        self.environment_probe_attempted = true;
        use safe_cex_engine::request_context::{Operation, Policy, RetryPolicy, Scope};
        let Ok(context) = cx.http_context(
            Scope::Background,
            Policy {
                operation: Operation::Read,
                credential: Some(selection.credential(credentials.credential.clone())),
                timeout_ms: ENVIRONMENT_PROBE_TIMEOUT_MS,
                pacing: None,
                retry: RetryPolicy::Never,
            },
        ) else {
            return false;
        };
        let pending = Pending {
            category: self.category,
            rest: Rest::get("/v5/user/query-api", Query::new()).signed(),
            then: Then::EnvironmentProbe,
            read: None,
        };
        if cx
            .request_signed_managed(
                context.clone(),
                None,
                Method::Get,
                format!("{origin}/v5/user/query-api"),
                None,
                Box::new(signing),
                pending,
            )
            .is_err()
        {
            let _ = cx.finish_http_context(&context);
            return false;
        }
        self.environment_probe = Some(EnvironmentProbe {
            category: self.category,
            context,
            message: message.to_owned(),
        });
        true
    }

    fn finish_environment_probe(&mut self, cx: &mut Cx<'_, Pending>, confirmed: bool) {
        // Taking the state retires timeout/late HTTP races before any terminal notice.
        let Some(probe) = self.environment_probe.take() else {
            return;
        };
        let _ = cx.finish_http_context(&probe.context);
        self.select_category(probe.category);
        let hint = confirmed.then_some(if self.variant == Variant::Demo {
            "Bybit API key environment mismatch: this key is valid for live Bybit, but this account is configured for Bybit Demo Trading. Create a Demo Trading API key or switch the account to live Bybit."
        } else {
            "Bybit API key environment mismatch: this key is valid for Bybit Demo Trading, but this account is configured for live Bybit. Create a live Bybit API key or switch the account to Bybit Demo Trading."
        });
        self.reject_credentials_with_hint(cx, 10003, &probe.message, hint);
    }

    /// A required startup list failed: try the missing ones again, backing off.
    fn retry_startup(&mut self, cx: &mut Cx<'_, Pending>, what: &str, error: &str) {
        cx.notice(
            Level::Warn,
            code::REQUEST_FAILED,
            format!("Failed to fetch Bybit {what}: {error}"),
        );
        if self.category == Category::Option && !self.option_degraded {
            self.option_degraded = true;
            self.positions_clean.remove(&Category::Option);
            cx.store.invalidate_positions();
            // Publish the working products now; options join when they load.
            let category = self.category;
            for other in self.categories() {
                self.select_category(other);
                self.try_publish_catalogs(cx);
                self.try_load_tickers(cx);
            }
            self.select_category(category);
            // Seeds already loaded elsewhere skip try_load_tickers; publish them too.
            self.try_publish_tickers(cx);
        }
        let pause = self.discovery_paused_until - cx.now;
        self.startup.backoff.failed_after(cx, (), pause);
    }

    fn on_markets(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        prelaunch: bool,
        mut markets: Vec<Market>,
        rejected: bool,
        rows: usize,
        response: Result<Response<'_>, &str>,
    ) {
        if self.market_refresh.retired_startup {
            return;
        }
        if prelaunch && (self.startup.markets_loaded || self.startup.prelaunch.is_some()) {
            return;
        }
        let body = match response {
            Ok(response) => match venue_error(&response) {
                None => response.body,
                Some((_, message)) => {
                    // Busy or rate limited says nothing about the pages; any other refusal may be
                    // of the cursor itself.
                    let passing = read_refusal(&response, "").is_some_and(|error| {
                        matches!(
                            error.kind,
                            Some(
                                ErrorKind::RateLimited
                                    | ErrorKind::VenueUnavailable
                                    | ErrorKind::Timeout
                                    | ErrorKind::Network
                            )
                        )
                    });
                    if !prelaunch && passing {
                        self.startup.trading_pages.unanswered(cx.now);
                    } else if !prelaunch {
                        self.startup.trading_pages.start_over();
                    }
                    return self.markets_failed(cx, prelaunch, &message);
                }
            },
            Err(error) => {
                if !prelaunch {
                    self.startup.trading_pages.unanswered(cx.now);
                }
                return self.markets_failed(cx, prelaunch, error);
            }
        };
        let cursor = serde_json::from_str::<PageEnvelope>(body)
            .ok()
            .and_then(|page| page.result)
            .and_then(|result| result.next_page_cursor)
            .filter(|cursor| !cursor.is_empty())
            .map(|cursor| cursor.into_owned());
        if !prelaunch
            && self.startup.trading_pages.resumed
            && !self
                .startup
                .trading_pages
                .continued_by(&markets, rows, cursor.as_deref())
        {
            // A list stitched across a failure is whole only if its paging shows it.
            self.startup.trading_pages.start_over();
            self.markets_failed(cx, false, "a resumed page did not carry on the list");
            return;
        }
        let pages = if prelaunch {
            &mut self.startup.prelaunch_pages
        } else {
            self.startup.trading_pages.rejected |= rejected;
            &mut self.startup.trading_pages.markets
        };
        pages.append(&mut markets);
        if let Some(cursor) = cursor.filter(|_| !self.variant.is_spot()) {
            if !prelaunch {
                self.startup.trading_pages.cursor = Some(cursor.clone());
            }
            self.request_markets(cx, prelaunch, Some(&cursor));
            return;
        }
        let list = std::mem::take(pages);
        if !prelaunch {
            let rejected = self.startup.trading_pages.rejected;
            self.startup.trading_pages.start_over();
            if list.is_empty() && rejected {
                self.markets_failed(cx, false, "Trading catalogue has no usable markets");
                return;
            }
        }
        if prelaunch {
            if let Some(timer) = self.startup.prelaunch_grace.take() {
                cx.clear_timer(timer);
            }
            self.startup.prelaunch_in_flight = false;
            self.startup.prelaunch = Some(list);
        } else {
            self.startup.trading_in_flight = false;
            self.startup.trading = Some(list);
            // The optional read gets its grace after Trading completes, as in
            // the TS helper. A slow Trading request must not consume that grace.
            if self.startup.prelaunch.is_none() && self.startup.prelaunch_grace.is_none() {
                self.startup.prelaunch_grace = Some(cx.set_timer(PRELAUNCH_STARTUP_GRACE_MS));
            }
        }
        self.try_load_markets(cx);
    }

    /// Trading markets are required; PreLaunch markets are optional.
    fn markets_failed(&mut self, cx: &mut Cx<'_, Pending>, prelaunch: bool, error: &str) {
        if prelaunch {
            if self.startup.markets_loaded || self.startup.prelaunch.is_some() {
                return;
            }
            if let Some(timer) = self.startup.prelaunch_grace.take() {
                cx.clear_timer(timer);
            }
            self.startup.prelaunch_in_flight = false;
            self.startup.prelaunch_pages.clear();
            cx.notice(Level::Warn, code::REQUEST_FAILED,
                format!("Failed to fetch Bybit PreLaunch markets, continuing with Trading markets: {error}"),
            );
            self.startup.prelaunch = Some(Vec::new());
            self.try_load_markets(cx);
        } else {
            self.startup.trading_in_flight = false;
            self.retry_startup(cx, "Trading markets", error);
        }
    }

    fn try_load_markets(&mut self, cx: &mut Cx<'_, Pending>) {
        let startup = &mut self.startup;
        let fees_ready = self.credentials.is_none() || startup.fees.is_some() || cx.frame_fed();
        if startup.markets_loaded
            || startup.trading.is_none()
            || startup.prelaunch.is_none()
            || !fees_ready
        {
            return;
        }
        startup.markets_loaded = true;
        let fees = startup.fees.take().unwrap_or_default();
        let mut markets = startup.trading.take().unwrap_or_default();
        markets.append(&mut startup.prelaunch.take().unwrap_or_default());
        if self.variant.is_hyro() {
            let mut indices = HashMap::new();
            let mut unique = Vec::with_capacity(markets.len());
            for market in markets {
                if let Some(&index) = indices.get(&market.symbol) {
                    unique[index] = market;
                } else {
                    indices.insert(market.symbol.clone(), unique.len());
                    unique.push(market);
                }
            }
            markets = unique;
        }
        for market in &mut markets {
            if let Some(&(taker, maker)) = fees.get(&market.symbol) {
                market.taker_fee = Some(taker);
                market.maker_fee = Some(maker);
            }
        }
        cx.notice(
            Level::Info,
            code::STARTUP_PROGRESS,
            format!("Loaded {} Bybit markets", markets.len()),
        );
        self.catalogs.insert(self.category, markets);
        if self.category == Category::Option && !cx.frame_fed() {
            self.request_option_seeds(cx);
        }
        self.try_publish_catalogs(cx);
    }

    /// Categories whose public data must be in before publishing: every enabled
    /// one, except a failed option product, which joins later.
    pub(crate) fn required_categories(&self) -> Vec<Category> {
        self.categories()
            .into_iter()
            .filter(|c| !(self.option_degraded && *c == Category::Option))
            .collect()
    }

    fn try_publish_catalogs(&mut self, cx: &mut Cx<'_, Pending>) {
        let complete = self.catalogs.len() == self.products.len() + 1;
        let usable = self
            .required_categories()
            .iter()
            .all(|c| self.catalogs.contains_key(c));
        // Option sorts last, so a late option catalog only appends market indexes.
        let late_option = self.catalog_ready && complete;
        if !usable
            || (self.catalog_ready && !late_option)
            || self.published_catalogs == self.catalogs.len()
        {
            return;
        }
        self.published_catalogs = self.catalogs.len();
        {
            let mut markets = Vec::new();
            for category in self.categories() {
                markets.extend(self.catalogs.get(&category).into_iter().flatten().cloned());
            }
            cx.store.set_markets(markets);
            publish_product_metadata(cx.store, &self.classification, &self.derivatives);
            self.drop_delivered_markets(cx);
            self.catalog_ready = true;
            if self.catalogs.contains_key(&Category::Option) {
                self.options_listed(cx);
            }
            if cx.frame_fed() {
                return;
            }
            let category = self.category;
            for other in self.categories() {
                self.select_category(other);
                self.try_start_account(cx);
                self.try_load_tickers(cx);
            }
            self.select_category(category);
        }
    }

    fn request_option_seeds(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.startup.tickers_loaded || self.startup.tickers.is_some() {
            return;
        }
        let mut bases = std::collections::BTreeSet::new();
        for market in self.catalogs.get(&Category::Option).into_iter().flatten() {
            bases.insert(market.base.clone());
        }
        if bases.is_empty() {
            self.startup.tickers = Some(Vec::new());
            self.try_load_tickers(cx);
            return;
        }
        for base_coin in bases {
            if self.startup.option_tickers.contains_key(&base_coin)
                || !self
                    .startup
                    .option_tickers_pending
                    .insert(base_coin.clone())
            {
                continue;
            }
            let query = Query::new()
                .str("category", "option")
                .str("baseCoin", &base_coin);
            self.send_discovery(
                cx,
                Rest::get("/v5/market/tickers", query).streamed(),
                Then::OptionSeed {
                    base_coin,
                    tickers: Vec::new(),
                },
            );
        }
    }

    fn try_load_tickers(&mut self, cx: &mut Cx<'_, Pending>) {
        if !self.catalog_ready || !self.startup.markets_loaded || self.startup.tickers_loaded {
            return;
        }
        let Some(rows) = self.startup.tickers.take() else {
            return;
        };
        self.startup.tickers_loaded = true;
        self.startup.backoff.succeeded(cx, &());
        let tickers: Vec<Ticker> = rows
            .into_iter()
            .filter_map(|ticker| self.listed_ticker(cx.store, ticker))
            .collect();
        self.ticker_seeds.insert(self.category, tickers);
        self.try_publish_tickers(cx);
    }

    /// A REST ticker row as its catalogue market publishes it; `None` when unlisted.
    fn listed_ticker(&self, store: &safe_cex_engine::Store, mut ticker: Ticker) -> Option<Ticker> {
        let market = store.market(&ticker.symbol)?;
        if market.is_expiring == Some(true) || self.variant.is_spot() {
            ticker.funding_rate = 0.0;
            ticker.funding_time = 0.0;
        }
        ticker.id = market.id.clone();
        Some(ticker)
    }

    fn try_publish_tickers(&mut self, cx: &mut Cx<'_, Pending>) {
        let usable = self
            .required_categories()
            .iter()
            .all(|c| self.ticker_seeds.contains_key(c));
        let late_option = self.tickers_ready
            && self.ticker_seeds.len() == self.products.len() + 1
            && self.published_seeds < self.ticker_seeds.len();
        if !usable
            || (self.tickers_ready && !late_option)
            || self.published_seeds == self.ticker_seeds.len()
        {
            return;
        }
        self.published_seeds = self.ticker_seeds.len();
        if self.option_degraded && self.ticker_seeds.contains_key(&Category::Option) {
            self.option_degraded = false;
            cx.notice(
                Level::Info,
                code::STARTUP_PROGRESS,
                "Bybit option markets recovered",
            );
        }
        // Published categories keep their live rows; a late option only appends.
        let mut tickers = if late_option {
            cx.store.tickers().to_vec()
        } else {
            Vec::new()
        };
        for category in self.categories() {
            if late_option && category != Category::Option {
                continue;
            }
            tickers.extend(
                self.ticker_seeds
                    .get(&category)
                    .into_iter()
                    .flatten()
                    .cloned(),
            );
        }
        cx.store.set_tickers(tickers);
        self.tickers_ready = true;
        self.reclassify_unpriced_tpsl(cx, None);
        let category = self.category;
        for other in self.categories() {
            // A category without seeded data waits; a connected one is already live.
            if !self.ticker_seeds.contains_key(&other) || (late_option && other != Category::Option)
            {
                continue;
            }
            self.select_category(other);
            self.open_feed(cx, Channel::Public);
            if self.credentials.is_some() {
                self.try_start_account(cx);
            }
        }
        self.select_category(category);
        if self.credentials.is_none() {
            cx.store.set_orders(Vec::new());
            cx.store.set_positions(Vec::new());
            cx.store.set_balance(Default::default());
        }
    }

    /// Bybit's `handler not found, topic:<topic>` refuses a topic it does not
    /// know, such as an expired dated contract's ticker. Each desired topic it
    /// names is retired for this feed; `Some(true)` when one is newly retired,
    /// `Some(false)` when all were already, `None` when it names none we want.
    fn retire_unknown_topics(&mut self, cx: &Cx<'_, Pending>, message: &str) -> Option<bool> {
        if !message.contains("handler not found") {
            return None;
        }
        let named: Vec<&str> = message
            .split("topic:")
            .skip(1)
            .filter_map(|rest| {
                let topic = rest.split([',', ' ']).next()?.trim();
                (!topic.is_empty()).then_some(topic)
            })
            .collect();
        if named.is_empty() {
            return None;
        }
        if named
            .iter()
            .all(|topic| self.public.refused_topics.contains(*topic))
        {
            return Some(false);
        }
        // Bind the refusal to a real desired interest, never arbitrary wire input.
        let desired = self.public_interests(cx).0;
        let mut retired = false;
        for topic in named {
            if desired
                .iter()
                .any(|interest| interest.key.as_ref() == topic)
            {
                retired |= self.public.refused_topics.insert(topic.to_owned());
            }
        }
        retired.then_some(true)
    }

    fn on_public_frame(&mut self, cx: &mut Cx<'_, Pending>, text: &str) {
        let Some(topic) = topic(text) else {
            if let Ok(frame) = serde_json::from_str::<OpFrame>(text)
                && frame.success == Some(false)
            {
                let op = frame.op.as_deref().unwrap_or_default();
                let message = frame.ret_msg.as_deref().unwrap_or_default();
                match self.retire_unknown_topics(cx, message) {
                    // Already reported: a reconnect race or the unsubscribe's own refusal.
                    Some(false) => return,
                    Some(true) => {
                        self.sync_public_interests(cx);
                        cx.event(
                            Level::Warn,
                            code::SUBSCRIPTION_REJECTED,
                            "Bybit public subscription topic is no longer available",
                            vec![("venueMessage", message.into()), ("op", op.into())],
                        );
                        return;
                    }
                    None => {}
                }
                cx.notice(
                    Level::Error,
                    code::SUBSCRIPTION_REJECTED,
                    format!("[WS]{op}:{message}"),
                );
            }
            return;
        };
        if topic
            .rsplit('.')
            .next()
            .is_some_and(|symbol| !self.owns_symbol(symbol))
        {
            return;
        }
        if let Some(symbol) = topic.strip_prefix("tickers.") {
            if let Ok(event) = serde_json::from_str::<TickerEvent>(text) {
                if symbol != event.data.symbol.as_ref() {
                    self.public.ticker_references.remove(symbol);
                    return;
                }
                let inherited = self.inherited_ticker_references(cx, &event);
                on_ticker(cx, &event.data, self.variant);
                cx.store
                    .observe_ticker_fields(&event.data.symbol, inherited);
                if event.kind.as_deref() == Some("snapshot") {
                    self.note_ticker_heard(cx, symbol);
                }
                if event.data.mark_price.value.is_some() {
                    self.on_mark(cx, symbol);
                }
            } else {
                self.public.ticker_references.remove(symbol);
            }
        } else if topic.starts_with("orderbook.") {
            if let Ok(event) = self.book_levels.decode(text) {
                self.on_book(cx, event);
            }
        } else if topic.starts_with("kline.")
            && let Ok(event) = serde_json::from_str::<KlineEvent>(text)
        {
            self.on_kline(cx, &event);
        } else if topic.starts_with("publicTrade.")
            && let Ok(event) = serde_json::from_str::<TradeEvent>(text)
        {
            self.on_trades(cx, &event);
        }
    }

    fn inherited_ticker_references(
        &mut self,
        cx: &Cx<'_, Pending>,
        event: &TickerEvent<'_>,
    ) -> u16 {
        if self.variant.is_spot() || self.variant.is_hyro() || self.category == Category::Option {
            return 0;
        }
        let symbol = event.data.symbol.as_ref();
        if cx.store.ticker(symbol).is_none() {
            return 0;
        }
        let updates = [
            event.data.last_price,
            event.data.mark_price,
            event.data.index_price,
        ];
        let valid = |value: f64| value.is_finite() && value > 0.0;
        match event.kind.as_deref() {
            Some("snapshot") => {
                self.public.ticker_references.insert(
                    symbol.to_owned(),
                    updates.map(|update| update.value.filter(|value| valid(*value))),
                );
                0
            }
            Some("delta") => {
                let Some(known) = self.public.ticker_references.get_mut(symbol) else {
                    return 0;
                };
                let Some(ticker) = cx.store.ticker(symbol) else {
                    return 0;
                };
                let prices = [ticker.last, ticker.mark, ticker.index];
                let mut inherited = 0;
                // Bybit omits unchanged fields. Only this socket's snapshot lineage,
                // still matching the stored value, can confirm an omitted reference.
                for (slot, update) in updates.into_iter().enumerate() {
                    if update.present {
                        known[slot] = update.value.filter(|value| valid(*value));
                    } else if known[slot].is_some_and(|value| value == prices[slot]) {
                        inherited |= 1 << (slot + 2);
                    } else {
                        known[slot] = None;
                    }
                }
                inherited
            }
            _ => {
                self.public.ticker_references.remove(symbol);
                0
            }
        }
    }

    fn on_book(&mut self, cx: &mut Cx<'_, Pending>, event: BookMessage<'_>) {
        let BookMessage {
            kind,
            symbol,
            update,
        } = event;
        let Some(state) = self.books.get_mut(symbol.as_ref()) else {
            return;
        };
        match (kind.as_ref(), &state.sync) {
            (_, Sync::Resubscribing(_)) => {}
            ("snapshot", _) => {
                state
                    .book
                    .load_sorted(BookSide::Bids, self.book_levels.bids.iter().copied());
                state
                    .book
                    .load_sorted(BookSide::Asks, self.book_levels.asks.iter().copied());
                state.sync = Sync::Synced {
                    last_update: update,
                };
                cx.book_changed(&symbol);
            }
            ("delta", Sync::Synced { last_update }) => {
                let last = *last_update;
                if update <= last {
                    return;
                }
                if update > last + 1 {
                    // A skipped update: drop the book and subscribe again for a snapshot.
                    state.book.clear();
                    state.sync = Sync::Resubscribing(cx.set_timer(RESUBSCRIBE_DELAY_MS));
                    let topic = Self::book_topic(self.paths.book_depth, &symbol);
                    self.subscribe(cx, "unsubscribe", &[topic]);
                    return;
                }
                for (price, amount) in self.book_levels.bids.iter().copied() {
                    state.book.apply(BookSide::Bids, price, amount);
                }
                for (price, amount) in self.book_levels.asks.iter().copied() {
                    state.book.apply(BookSide::Asks, price, amount);
                }
                state.sync = Sync::Synced {
                    last_update: update,
                };
                cx.book_changed(&symbol);
            }
            _ => {}
        }
    }

    fn on_kline(&mut self, cx: &mut Cx<'_, Pending>, event: &KlineEvent<'_>) {
        let mut parts = event.topic.splitn(3, '.');
        let (Some(_), Some(code), Some(symbol)) = (parts.next(), parts.next(), parts.next()) else {
            return;
        };
        let Some(interval) = self
            .candles
            .keys()
            .find(|(s, i)| s == symbol && interval_code(*i) == Some(code))
            .map(|(_, interval)| *interval)
        else {
            return;
        };
        let key = (symbol.to_owned(), interval);
        for k in &event.data {
            let native = Candle {
                timestamp: k.start / 1000.0,
                open: float(&k.open),
                high: float(&k.high),
                low: float(&k.low),
                close: float(&k.close),
                volume: float(&k.volume),
            };
            let candle = match self.live_candles.get(&key) {
                // Never move a live bar backwards.
                Some(live) if live.timestamp > native.timestamp => continue,
                // Keep trade extremes the kline has not caught up with; its volume is cumulative.
                Some(live) if live.timestamp == native.timestamp => Candle {
                    high: live.high.max(native.high),
                    low: live.low.min(native.low),
                    ..native
                },
                _ => native,
            };
            self.live_candles.insert(key.clone(), candle);
            cx.candle(symbol, key.1, candle);
        }
    }

    /// Extend each live bar of this symbol with every trade in the packet, in order.
    fn on_trades(&mut self, cx: &mut Cx<'_, Pending>, event: &TradeEvent<'_>) {
        let Some(symbol) = event.topic.strip_prefix("publicTrade.") else {
            return;
        };
        let trades: Vec<(f64, f64, f64)> = event
            .data
            .iter()
            .map(|t| (t.time / 1000.0, float(&t.price), float(&t.size)))
            .collect();
        if trades.iter().any(|(time, price, size)| {
            !(time.is_finite() && price.is_finite() && *price > 0.0 && size.is_finite())
        }) {
            return;
        }
        let intervals: Vec<Interval> = self
            .candles
            .keys()
            .filter(|(s, _)| s == symbol)
            .map(|(_, interval)| *interval)
            .collect();
        for interval in intervals {
            let key = (symbol.to_owned(), interval);
            let seconds = seconds_interval(key.1).is_some();
            let mut live = self.live_candles.get(&key).copied();
            let before = live;
            for &(time, price, size) in &trades {
                let start = candle_start(key.1, time);
                let bar = match live {
                    // Minute and longer bars start from a native kline.
                    None if !seconds => continue,
                    None => Candle {
                        timestamp: start,
                        open: price,
                        high: price,
                        low: price,
                        close: price,
                        volume: 0.0,
                    },
                    Some(bar) if bar.timestamp > start => continue,
                    Some(bar) if bar.timestamp < start => Candle {
                        timestamp: start,
                        open: bar.close,
                        high: bar.close,
                        low: bar.close,
                        close: bar.close,
                        volume: 0.0,
                    },
                    Some(bar) => bar,
                };
                live = Some(Candle {
                    high: bar.high.max(price),
                    low: bar.low.min(price),
                    close: price,
                    volume: bar.volume + size,
                    ..bar
                });
            }
            if let Some(candle) = live.filter(|c| Some(*c) != before) {
                self.live_candles.insert(key.clone(), candle);
                cx.candle(symbol, key.1, candle);
            }
        }
    }

    fn subscribe_book(&mut self, cx: &mut Cx<'_, Pending>, symbol: String) {
        let state = self
            .books
            .entry(symbol.clone())
            .or_insert_with(|| BookState {
                subscribers: 0,
                book: Book::default(),
                sync: Sync::Waiting,
                opened: 0,
            });
        state.subscribers += 1;
        if state.subscribers == 1 {
            self.public_opened += 1;
            state.opened = self.public_opened;
            self.subscribe(
                cx,
                "subscribe",
                &[Self::book_topic(self.paths.book_depth, &symbol)],
            );
        }
    }

    fn unsubscribe_book(&mut self, cx: &mut Cx<'_, Pending>, symbol: &str) {
        let Some(state) = self.books.get_mut(symbol) else {
            return;
        };
        state.subscribers -= 1;
        if state.subscribers == 0 {
            if let Some(BookState {
                sync: Sync::Resubscribing(timer),
                ..
            }) = self.books.remove(symbol)
            {
                cx.clear_timer(timer);
            }
            self.subscribe(
                cx,
                "unsubscribe",
                &[Self::book_topic(self.paths.book_depth, symbol)],
            );
        }
    }

    fn on_candle_command(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        symbol: String,
        interval: Interval,
        add: bool,
    ) {
        if self.category_for(&symbol) == Category::Option
            || !self.category_enabled(self.category_for(&symbol))
        {
            cx.notice(
                Level::Warn,
                code::COMMAND_UNSUPPORTED,
                "Bybit has no candles for this product",
            );
            return;
        }
        let trades = !self.variant.is_hyro();
        let kline = Self::kline_topic(&symbol, interval);
        // Hyro has no trade feed, so its seconds intervals stay unsupported.
        if kline.is_none() && !(trades && seconds_interval(interval).is_some()) {
            cx.notice(
                Level::Error,
                code::COMMAND_UNSUPPORTED,
                interval.unsupported("Bybit"),
            );
            return;
        }
        let key = (symbol.clone(), interval);
        if add {
            let count = self.candles.entry(key).or_insert((0, 0));
            count.0 += 1;
            if count.0 == 1 {
                self.public_opened += 1;
                count.1 = self.public_opened;
                let mut topics: Vec<String> = kline.into_iter().collect();
                if trades {
                    let subscribers = self.trade_subscribers.entry(symbol.clone()).or_insert(0);
                    *subscribers += 1;
                    if *subscribers == 1 {
                        topics.push(format!("publicTrade.{symbol}"));
                    }
                }
                self.subscribe(cx, "subscribe", &topics);
            }
        } else if let Some(count) = self.candles.get_mut(&key) {
            count.0 -= 1;
            if count.0 == 0 {
                self.candles.remove(&key);
                self.live_candles.remove(&key);
                let mut topics: Vec<String> = kline.into_iter().collect();
                if trades && let Some(subscribers) = self.trade_subscribers.get_mut(&symbol) {
                    *subscribers -= 1;
                    if *subscribers == 0 {
                        self.trade_subscribers.remove(&symbol);
                        topics.push(format!("publicTrade.{symbol}"));
                    }
                }
                self.subscribe(cx, "unsubscribe", &topics);
            }
        }
    }
}

fn on_item_public(
    cx: &mut Cx<'_, Pending>,
    then: &mut Then,
    item: &str,
    variant: Variant,
    category: Category,
) {
    {
        let refresh = matches!(then, Then::TickerRefresh(_));
        match then {
            Then::Markets {
                markets,
                rejected,
                rows,
                ..
            } => {
                *rows += 1;
                let Ok(m) = decode_instrument(item) else {
                    *rejected = true;
                    safe_cex_engine::startup::skipped_row(cx);
                    return;
                };
                if variant.keeps_linear_row(&m.quote_coin, &m.contract_type, &m.status)
                    && (category != Category::Option
                        || (m.status == "Trading" && derivative_from_wire(&m, category).is_some()))
                {
                    let market = market_from_wire(&m, variant, category);
                    if !market.precision.is_tradable() {
                        *rejected = true;
                        safe_cex_engine::startup::skipped_row(cx);
                        return;
                    }
                    markets.push(market);
                }
            }
            Then::Fees(fees) => {
                if let Ok(f) = serde_json::from_str::<FeeRate>(item) {
                    fees.insert(
                        f.symbol.into_owned(),
                        (float_of(&f.taker_fee_rate), float_of(&f.maker_fee_rate)),
                    );
                }
            }
            Then::Tickers(tickers)
            | Then::TickerRefresh(tickers)
            | Then::OptionSeed { tickers, .. } => {
                let Ok(t) = serde_json::from_str::<TickerRow>(item) else {
                    // A malformed row keeps its last price until the next refresh.
                    if !refresh {
                        safe_cex_engine::startup::skipped_row(cx);
                    }
                    return;
                };
                let inverse = variant == Variant::Linear && category == Category::Inverse;
                tickers.push(if refresh {
                    ticker_as_streamed(&t, inverse)
                } else {
                    ticker_from_rest(&t, inverse)
                });
            }
            _ => {}
        }
    }
}

impl BybitLinear {
    fn on_public_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        then: Then,
        response: Result<Response<'_>, &str>,
    ) {
        if let Ok(response) = &response
            && then.startup_sections() != safe_cex_engine::startup::Sections::NONE
            && let Some(error) = read_refusal(response, "")
        {
            cx.startup_read_failure(then.startup_sections(), &error);
        }
        let failure = match &response {
            Ok(response) => venue_error(response).map(|(_, message)| message),
            Err(error) => Some((*error).to_owned()),
        };
        if let Ok(response) = &response
            && then.is_discovery()
        {
            let pause = venue_rate_limit_pause_ms(response, cx.protocol_now());
            // One window per streak: a repeat refusal while it runs does not extend it.
            if pause > 0.0 && cx.now >= self.discovery_paused_until {
                self.discovery_paused_until = cx.now + pause;
                let remaining = self.discovery_paused_until - cx.now;
                // Categories share this limit. Extend already-armed retries;
                // waiting entries retain their attempt count and longer waits.
                for startup in std::iter::once(&mut self.startup)
                    .chain(self.products.iter_mut().map(|product| &mut product.startup))
                {
                    if startup.backoff.waiting(&()) {
                        startup.backoff.failed_after(cx, (), remaining);
                    }
                }
            }
        }
        match then {
            Then::RefreshMarkets(page) => match response {
                Ok(response) => self.refresh_response(cx, page, response),
                Err(error) => self.refresh_failed(cx, page, error),
            },
            Then::EnvironmentProbe => self.finish_environment_probe(cx, false),
            Then::Identity(context) => {
                let response =
                    response.map_err(|error| VenueError::new(error).kind(ErrorKind::Internal));
                self.identity_response(cx, context, response)
            }
            Then::Leverage(read) => {
                let response =
                    response.map_err(|error| VenueError::new(error).kind(ErrorKind::Internal));
                self.leverage_response(cx, read, response)
            }
            Then::Markets {
                prelaunch,
                markets,
                rejected,
                rows,
            } => self.on_markets(cx, prelaunch, markets, rejected, rows, response),
            Then::Fees(fees) => {
                self.startup.fees_in_flight = false;
                let rejected = response
                    .as_ref()
                    .ok()
                    .and_then(venue_error)
                    .filter(|(code, _)| CREDENTIAL_REJECTIONS.contains(code));
                if let Some((code, message)) = rejected {
                    if code == 10003 && self.probe_rejected_environment(cx, &message) {
                        return;
                    }
                    return self.reject_credentials(cx, code, &message);
                }
                if let Some(error) = failure {
                    cx.notice(
                        Level::Warn,
                        code::REQUEST_FAILED,
                        format!("Bybit fee rates: {error}"),
                    );
                }
                self.startup.fees = Some(fees);
                self.try_load_markets(cx);
            }
            Then::Tickers(tickers) => {
                self.startup.tickers_in_flight = false;
                match failure {
                    Some(error) => self.retry_startup(cx, "tickers", &error),
                    None if tickers.is_empty() => {
                        self.retry_startup(cx, "tickers", "No usable ticker rows")
                    }
                    None => {
                        self.startup.tickers = Some(tickers);
                        self.try_load_tickers(cx);
                    }
                }
            }
            Then::TickerRefresh(tickers) => self.on_ticker_refresh(cx, tickers, failure),
            Then::TickerRead(read) => self.on_ticker_read(cx, read, response.as_ref().ok()),
            Then::OptionSeed { base_coin, tickers } => {
                self.startup.option_tickers_pending.remove(&base_coin);
                if let Some(error) = failure {
                    self.retry_startup(cx, "option tickers", &error);
                } else {
                    self.startup.option_tickers.insert(base_coin, tickers);
                    let bases: HashSet<&str> = self
                        .catalogs
                        .get(&Category::Option)
                        .into_iter()
                        .flatten()
                        .map(|market| market.base.as_str())
                        .collect();
                    if bases
                        .iter()
                        .all(|base| self.startup.option_tickers.contains_key(*base))
                    {
                        self.startup.tickers = Some(
                            self.startup
                                .option_tickers
                                .values()
                                .flatten()
                                .cloned()
                                .collect(),
                        );
                        self.try_load_tickers(cx);
                    }
                }
            }
            // Managed option reads settle in on_options_response before this
            // public path; kept typed so no caller can leave one unanswered.
            Then::Options(request) => {
                let response =
                    response.map_err(|error| VenueError::new(error).kind(ErrorKind::Internal));
                self.on_options_response(cx, request, response)
            }
            // Managed kline reads never reach the legacy public path.
            Then::Candles(_) => {}
            Then::Account(request) => self.on_account_response(cx, request, response),
            Then::Hyro(read) => self.on_hyro_response(cx, read, response),
            // Ordinary responses and failures never reach the public path,
            // nor does the auth clock read, settled wherever it is delivered.
            Then::Ordinary(_) | Then::AuthClock => {}
            // Answers arrive with their page leg in on_response; only failures here.
            Then::History(request) => self.on_history_failed(cx, request, page_failure(response)),
            Then::Closed(request) => self.on_closed_failed(cx, *request, page_failure(response)),
        }
    }
}

/// Open interest with each contract counted once, as most exchanges do. Bybit's
/// `openInterest` "is the sum of both sides" and its `singleOpenInterest` is the
/// one-sided number, sent with it since June 2026 (TEAL-1595). Halving covers a
/// feed that leaves it out. Options have only `openInterest`, kept as sent.
fn one_sided_open_interest(
    single: Option<f64>,
    both_sides: Option<f64>,
    category: Category,
) -> Option<f64> {
    if category == Category::Option {
        return both_sides;
    }
    single.or_else(|| both_sides.map(|sent| sent / 2.0))
}

fn on_ticker(cx: &mut Cx<'_, Pending>, d: &TickerDelta<'_>, variant: Variant) {
    let percentage = d.price24h_pcnt.or(d.change24h).map(|p| p * 100.0);
    let open_interest = one_sided_open_interest(
        d.single_open_interest,
        d.open_interest,
        Category::for_symbol(&d.symbol),
    );
    let funding_rate = if variant.is_spot() {
        Some(0.0)
    } else {
        d.funding_rate
    };
    let funding_time = if variant.is_spot() {
        Some(0.0)
    } else {
        d.next_funding_time
    };
    let inverse =
        variant == Variant::Linear && Category::for_symbol(&d.symbol) == Category::Inverse;
    let volume = if inverse { d.turnover24h } else { d.volume24h };
    let quote_volume = if inverse { d.volume24h } else { d.turnover24h };
    cx.store.update_ticker(&d.symbol, |t| {
        let set = |slot: &mut f64, value: Option<f64>| {
            if let Some(value) = value {
                *slot = value;
            }
        };
        set(&mut t.bid, d.bid1_price.or(d.bid_price));
        set(&mut t.ask, d.ask1_price.or(d.ask_price));
        set(&mut t.last, d.last_price.value);
        set(&mut t.mark, d.mark_price.value);
        set(&mut t.index, d.index_price.value);
        set(&mut t.percentage, percentage);
        set(&mut t.open_interest, open_interest);
        set(&mut t.funding_rate, funding_rate);
        set(&mut t.funding_time, funding_time);
        set(&mut t.volume, volume);
        set(&mut t.quote_volume, quote_volume);
    });
    // Explicit fields are observations even when unchanged. The caller separately
    // attests omitted references only when their stream snapshot proves them.
    let observed = [
        (2, d.last_price.value),
        (3, d.mark_price.value),
        (4, d.index_price.value),
    ]
    .into_iter()
    .filter(|(_, value)| value.is_some())
    .fold(0u16, |mask, (bit, _)| mask | (1 << bit));
    cx.store.observe_ticker_fields(&d.symbol, observed);
}

fn ticker_from_rest(t: &TickerRow<'_>, inverse: bool) -> Ticker {
    let last = float_of(&t.last_price);
    let volume = if inverse {
        float_of(&t.turnover24h)
    } else {
        float_of(&t.volume24h)
    };
    Ticker {
        id: t.symbol.to_string(),
        symbol: t.symbol.to_string(),
        bid: float_of(&t.bid1_price),
        ask: float_of(&t.ask1_price),
        last,
        mark: float_of(&t.mark_price),
        index: float_of(&t.index_price),
        mid_price: None,
        percentage: present(&t.price24h_pcnt)
            .map_or_else(|| float_of(&t.change24h), |_| float_of(&t.price24h_pcnt))
            * 100.0,
        open_interest: one_sided_open_interest(
            present(&t.single_open_interest).map(|_| float_of(&t.single_open_interest)),
            present(&t.open_interest).map(|_| float_of(&t.open_interest)),
            Category::for_symbol(&t.symbol),
        )
        .unwrap_or(f64::NAN),
        funding_rate: float_of(&t.funding_rate),
        funding_time: float_of(&t.next_funding_time),
        volume,
        // REST reports turnover too, but TS seeds quote volume as volume x last
        // and the stream then replaces it with turnover; kept identical.
        quote_volume: if inverse {
            float_of(&t.volume24h)
        } else {
            volume * last
        },
    }
}

/// A row read after startup, with the quote volume the stream reports.
fn ticker_as_streamed(t: &TickerRow<'_>, inverse: bool) -> Ticker {
    let mut ticker = ticker_from_rest(t, inverse);
    if !inverse {
        ticker.quote_volume = float_of(&t.turnover24h);
    }
    ticker
}

// Startup and explicit refresh use one decoder without sharing their admission policy.
#[inline(never)]
fn decode_instrument(item: &str) -> serde_json::Result<Instrument<'_>> {
    serde_json::from_str(item)
}

#[inline(never)]
fn min_order_value(row: &Instrument<'_>) -> f64 {
    row.lot_size_filter
        .as_ref()
        .and_then(|lot| present(&lot.min_notional_value))
        .map_or(0.0, float)
}

fn classification_from_wire(row: &Instrument<'_>) -> InstrumentClassification {
    InstrumentClassification {
        market: 0,
        symbol_type: row.symbol_type.as_ref().map(ToString::to_string),
        market_region: row.market_region.as_ref().map(ToString::to_string),
        underlying_ticker: row.underlying_ticker.as_ref().map(ToString::to_string),
    }
}

// Keep metadata aligned with the just-published market table in both discovery paths.
#[inline(never)]
fn publish_product_metadata(
    store: &mut safe_cex_engine::Store,
    classifications: &HashMap<String, InstrumentClassification>,
    derivatives: &HashMap<String, DerivativeProduct>,
) {
    let classifications = store
        .markets()
        .iter()
        .enumerate()
        .filter_map(|(index, market)| {
            let mut row = classifications.get(&market.symbol)?.clone();
            row.market = index as u32;
            Some(row)
        })
        .collect();
    store.set_instrument_classifications(classifications);
    let derivatives = store
        .markets()
        .iter()
        .enumerate()
        .filter_map(|(index, market)| {
            let mut row = derivatives.get(&market.symbol)?.clone();
            row.market = index as u32;
            Some(row)
        })
        .collect();
    store.set_derivative_products(derivatives);
}

fn market_from_wire(m: &Instrument<'_>, variant: Variant, category: Category) -> Market {
    let lot = m.lot_size_filter.as_ref();
    let leverage = m.leverage_filter.as_ref();
    let expiring = !variant.is_spot()
        && m.delivery_time
            .as_deref()
            .map(float)
            .is_some_and(|t| t != 0.0 && !t.is_nan());
    Market {
        id: m.symbol.to_string(),
        symbol: m.symbol.to_string(),
        pretty_symbol: None,
        base: m.base_coin.to_string(),
        quote: m.quote_coin.to_string(),
        active: m.status == "Trading" || (!variant.is_spot() && m.status == "PreLaunch"),
        precision: Precision {
            amount: lot.map_or(f64::NAN, |l| {
                if variant.is_spot() {
                    present(&l.qty_step)
                        .or_else(|| present(&l.base_precision))
                        .map_or(f64::NAN, float)
                } else {
                    float_of(&l.qty_step)
                }
            }),
            price: m
                .price_filter
                .as_ref()
                .map_or(f64::NAN, |p| float_of(&p.tick_size)),
        },
        limits: Limits {
            amount: MinMax {
                min: lot.map_or(f64::NAN, |l| float_of(&l.min_order_qty)),
                max: lot.map_or(f64::NAN, |l| {
                    if variant.is_spot() {
                        [
                            &l.max_limit_order_qty,
                            &l.max_market_order_qty,
                            &l.max_order_qty,
                        ]
                        .into_iter()
                        .filter_map(|v| present(v).map(float))
                        .filter(|n| n.is_finite() && *n > 0.0)
                        .reduce(f64::min)
                        .unwrap_or(f64::NAN)
                    } else {
                        OrderCaps::from_wire(m).map_or(f64::NAN, OrderCaps::shared)
                    }
                }),
            },
            leverage: MinMax {
                min: if variant.is_spot() || category == Category::Option {
                    1.0
                } else {
                    leverage.map_or(f64::NAN, |l| float_of(&l.min_leverage))
                },
                max: if variant.is_spot() || category == Category::Option {
                    1.0
                } else {
                    leverage.map_or(f64::NAN, |l| float_of(&l.max_leverage))
                },
            },
            price: if category == Category::Option {
                m.price_filter.as_ref().and_then(|price| {
                    let min = float_of(&price.min_price);
                    min.is_finite()
                        .then_some(safe_cex_engine::model::Min { min })
                })
            } else {
                None
            },
        },
        contract_size: (category == Category::Option).then_some(1.0),
        is_expiring: Some(expiring || category == Category::Option),
        // A USDT option is a fixed size of the underlying, never an inverse contract.
        is_inverse: match category {
            Category::Inverse => Some(true),
            Category::Option => Some(false),
            _ => None,
        },
        is_spot: variant.is_spot().then_some(true),
        is_perpetual: Some(!variant.is_spot() && category != Category::Option && !expiring),
        is_read_only: None,
        isolated_only: None,
        reduce_only_market: !variant.is_spot() && !variant.is_hyro(),
        taker_fee: None,
        maker_fee: None,
    }
}

fn derivative_from_wire(row: &Instrument<'_>, category: Category) -> Option<DerivativeProduct> {
    let kind = if category == Category::Option {
        match row.options_type.as_deref()? {
            "Call" => ProductKind::Call,
            "Put" => ProductKind::Put,
            _ => return None,
        }
    } else if row.contract_type.ends_with("Futures") {
        ProductKind::Future
    } else {
        return None;
    };
    let strike = if category == Category::Option {
        let strike = row
            .symbol
            .split('-')
            .nth(2)?
            .replace('d', ".")
            .parse::<f64>()
            .ok()?;
        if !strike.is_finite() || strike <= 0.0 {
            return None;
        }
        Some(strike)
    } else {
        None
    };
    let option = category == Category::Option;
    let settle = row
        .settle_coin
        .as_deref()
        .unwrap_or(row.quote_coin.as_ref());
    Some(DerivativeProduct {
        market: 0,
        kind,
        // Bybit names no chain or index: one chain per base and settle coin (its display
        // name's `BTCUSDT-` family), settling against the base coin's index in the quote coin.
        chain: option.then(|| format!("{}{settle}", row.base_coin)),
        index: option.then(|| format!("{}{}", row.base_coin, row.quote_coin)),
        // The catalogue lists live options only; none has settled.
        settlement_price: None,
        underlying: row.base_coin.to_string(),
        expiry: present(&row.delivery_time)
            .map(float)
            .filter(|expiry| expiry.is_finite() && *expiry > 0.0),
        strike,
        settlement_asset: row.settle_coin.as_ref().map(ToString::to_string),
        premium_asset: (category == Category::Option).then(|| row.quote_coin.to_string()),
        style: (category == Category::Option).then(|| "european".into()),
        settlement: (category == Category::Option).then(|| "cash".into()),
    })
}

impl BybitLinear {
    fn on_category_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) {
        let mut resubscribe = Vec::new();
        for (symbol, state) in &mut self.books {
            if !self.variant.is_spot() && Category::for_symbol(symbol) != self.category {
                continue;
            }
            if matches!(state.sync, Sync::Resubscribing(t) if t == timer) {
                state.sync = Sync::Waiting;
                resubscribe.push(Self::book_topic(self.paths.book_depth, symbol));
            }
        }
        if !resubscribe.is_empty() {
            self.subscribe(cx, "subscribe", &resubscribe);
        }
        if self.startup.backoff.on_timer(timer).is_some() {
            self.request_startup(cx);
        }
        if self.startup.prelaunch_grace == Some(timer) {
            self.startup.prelaunch_grace = None;
            self.startup.prelaunch_in_flight = false;
            self.startup.prelaunch_pages.clear();
            self.startup.prelaunch = Some(Vec::new());
            cx.notice(
                Level::Warn,
                code::REQUEST_FAILED,
                "Timed out waiting for Bybit PreLaunch markets, continuing with Trading markets",
            );
            self.try_load_markets(cx);
        }
        self.on_account_timer(cx, timer);
    }

    fn respond(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending, response: Response<'_>) {
        // Every answer, the auth clock read's included, calibrates here.
        let answered = Self::observe_answer_time(cx, response.body);
        if let Then::AuthClock = pending.then {
            return self.settle_auth_clock(cx, answered);
        }
        if matches!(&pending.then, Then::RefreshMarkets(_)) {
            self.select_category(pending.category);
            let Then::RefreshMarkets(page) = pending.then else {
                unreachable!()
            };
            self.refresh_response(cx, page, response);
            return;
        }
        if matches!(&pending.then, Then::EnvironmentProbe) {
            // Only the live probe's own delivery may attribute the key; any
            // other answer leaves it unconfirmed, never hanging startup.
            if self
                .environment_probe
                .as_ref()
                .is_none_or(|probe| cx.validate_http_context(&probe.context).is_err())
            {
                self.finish_environment_probe(cx, false);
                return;
            }
            let confirmed = (200..300).contains(&response.status)
                && serde_json::from_str::<EnvironmentProbeStatus>(response.body)
                    .is_ok_and(|status| status.ret_code == 0);
            self.finish_environment_probe(cx, confirmed);
            return;
        }
        self.select_category(pending.category);
        // Ordinary writes resend only on a classified grant, never on text.
        if let Then::Ordinary(request) = pending.then {
            self.on_ordinary_response(cx, request, response);
            return;
        }
        if let Then::Candles(read) = pending.then {
            self.candles_response(cx, read, &response);
            return;
        }
        if let Then::Options(request) = pending.then {
            self.on_options_response(cx, request, Ok(response));
            return;
        }
        if matches!(pending.then, Then::History(_) | Then::Closed(_)) {
            // A page answers on its own leg; the owner validates that delivery.
            let Some(read) = pending.read.clone() else {
                return;
            };
            let mut pending = Some(pending);
            // A native re-read continues on this leg's retry attempt.
            if self.reread(cx, &mut pending, &response) {
                return;
            }
            match pending.map(|pending| pending.then) {
                Some(Then::History(request)) => {
                    self.on_history_response(cx, request, &read, response);
                }
                Some(Then::Closed(request)) => {
                    self.on_closed_response(cx, *request, &read, response);
                }
                _ => {}
            }
            // The page is handled; its leg retires so a long walk never fills capacity.
            let _ = cx.finish_http_context(&read);
            return;
        }
        if let Some(read) = pending.read.clone() {
            // Only a live Background read may publish; the engine never
            // delivers an answer for a retired attempt. A discovery read still
            // fails through, so its in-flight flag clears and it is retried.
            if cx.validate_http_context(&read).is_err() {
                if pending.then.is_discovery() {
                    self.on_public_response(cx, pending.then, Err("discovery read retired"));
                }
                return;
            }
            let mut pending = Some(pending);
            if self.reread(cx, &mut pending, &response) {
                return;
            }
            let Some(pending) = pending else {
                return;
            };
            self.on_public_response(cx, pending.then, Ok(response));
            let _ = cx.finish_http_context(&read);
            return;
        }
        self.on_public_response(cx, pending.then, Ok(response));
    }
}

impl Venue for BybitLinear {
    /// Every command write is a managed request its command owns (TEAL-872).
    fn fences_command_writes() -> bool {
        true
    }

    fn trigger_entries(&self) -> safe_cex_engine::model::TriggerEntries {
        safe_cex_engine::model::TriggerEntries::Conditional {
            reduce_only: true,
            time_in_force: true,
        }
    }
    fn display_name(&self) -> Option<&str> {
        Some(if self.variant.is_hyro() {
            "HyroTrader"
        } else if self.variant.is_paper() {
            "Tealstreet Demo"
        } else {
            "Bybit"
        })
    }
    /// Market limits as they are, plus the published minimum order value.
    fn order_minimum(
        &self,
        market: &safe_cex_engine::model::Market,
        _kind: safe_cex_engine::model::OrderType,
    ) -> safe_cex_engine::order_minimum::OrderMinimum {
        safe_cex_engine::order_minimum::OrderMinimum {
            value: self
                .min_order_value
                .get(&market.symbol)
                .copied()
                .unwrap_or(0.0),
            ..safe_cex_engine::order_minimum::OrderMinimum::of_market(market)
        }
    }
    fn splits_cancels() -> bool {
        true
    }
    fn cancel_group(
        &self,
        order: &safe_cex_engine::model::Order,
    ) -> safe_cex_engine::cancel_split::CancelGroup {
        self.shared_cancel(order)
    }
    /// `on_command` plans or refuses `CancelOrdersWithSymbols` itself.
    fn answers_cancel_with_symbols(&self) -> bool {
        true
    }
    fn http_pacing(&self) -> &[safe_cex_engine::request_context::Pacing] {
        &[history::ORDER_HISTORY_PACING, pacing::WRITE, pacing::BATCH]
    }
    fn http_pacing_sets(&self) -> &[safe_cex_engine::request_context::PacingSet] {
        &pacing::BATCH_SETS
    }
    fn http_release_domain() -> Option<safe_cex_engine::request_context::ReleaseDomain> {
        Some(safe_cex_engine::request_context::ReleaseDomain {
            pacings: &pacing::ADMITTED,
            members: safe_cex_engine::request_context::DomainMembers::Mutations,
        })
    }
    fn http_release_veto(
        &self,
        store: &safe_cex_engine::Store,
        pending: &Pending,
        release: &safe_cex_engine::request_context::HttpRelease,
    ) -> Result<(), VenueError> {
        self.partial_stop_release_veto(store, pending, release)
    }
    fn managed_sockets() -> bool {
        true
    }
    // Bybit never hands work to a subscription release; its continuation paths compile out.
    fn socket_capabilities() -> SocketCapabilities {
        SocketCapabilities { handoff: false }
    }
    fn on_http_preflight_ready(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        preflight: &safe_cex_engine::request_context::Preflight,
    ) {
        self.hyro_waiter_ready(cx, preflight);
    }

    fn on_http_plan_ready(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        plan: &safe_cex_engine::request_context::Plan,
    ) {
        self.on_ordinary_plan_ready(cx, plan);
    }

    fn unproven_http_evidence(
        &self,
        pending: &Pending,
        _response: Response<'_>,
        evidence: &mut safe_cex_engine::request_context::UnprovenEvidence,
    ) {
        self.ordinary_write_evidence(pending, evidence);
        if let Then::Ordinary(request) = &pending.then {
            self.ordinary_cancel_evidence(request, evidence);
        }
    }

    fn on_http_owner_retired(
        &mut self,
        owner: &safe_cex_engine::request_context::HttpOwnerRetirement,
    ) {
        self.on_ordinary_retired(owner);
    }

    fn capture_http_reconciliation(
        &self,
        pending: &Pending,
    ) -> Result<
        safe_cex_engine::request_context::ReconciliationData,
        safe_cex_engine::request_context::Error,
    > {
        self.ordinary_reconciliation(pending)
    }

    fn read_root_retired(
        &mut self,
        owner: safe_cex_engine::request_context::Owner,
        _pending: Vec<Pending>,
    ) {
        // Closed-position owners travel in their pending and drop with it.
        self.retire_history(owner);
        self.fresh_positions.retired(owner);
    }

    fn reconcile_http(
        &self,
        _cx: &mut safe_cex_engine::request_context::Reconciliation<'_>,
        data: &safe_cex_engine::request_context::ReconciliationData,
        response: Response<'_>,
    ) {
        self.hyro_late_ack(data.as_str(), &response);
    }

    fn on_http_failed(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending, error: VenueError) {
        match pending.then {
            Then::Ordinary(request) => self.on_ordinary_leg_failed(cx, request, error),
            Then::Candles(read) => Self::candles_failed(cx, read, error),
            Then::Identity(context) => self.identity_response(cx, context, Err(error)),
            Then::Leverage(read) => self.leverage_response(cx, read, Err(error)),
            Then::TickerRead(read) => self.on_ticker_read(cx, read, None),
            Then::Options(request) => self.on_options_response(cx, request, Err(error)),
            Then::History(request) => self.on_history_failed(cx, request, error),
            Then::Closed(request) => self.on_closed_failed(cx, *request, error),
            then => {
                self.select_category(pending.category);
                if then.reads_account_snapshot() {
                    self.keep_read_error(&then, &error);
                }
                self.on_request_failed(
                    cx,
                    Pending {
                        category: pending.category,
                        rest: pending.rest,
                        then,
                        read: pending.read,
                    },
                    &error.message,
                );
            }
        }
    }

    fn reconcile_uncertain(&mut self, cx: &mut Cx<'_, Pending>, _symbols: Option<&[String]>) {
        self.reconcile_ordinary(cx);
    }

    /// By order id Bybit answers any status, up to the last 500 closed orders
    /// (docs/v5/order/open-order).
    fn read_gone_order(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        read: safe_cex_engine::gone_order::GoneRead,
    ) {
        // An unnamed symbol maps to linear, which an inverse-only account does not hold.
        let category = self.category_for(&read.symbol);
        if read.symbol.is_empty() || !self.category_enabled(category) {
            cx.gone_order_read(read.token, None);
            return;
        }
        self.select_category(category);
        let query = sign::Query::new()
            .str("category", self.paths.category)
            .str("symbol", &read.symbol)
            .str("orderId", trading::native_id(&read.id));
        self.send_read(
            cx,
            Rest::get("/v5/order/realtime", query).signed(),
            Then::Account(account::Request::GoneOrder {
                token: read.token,
                id: read.id,
            }),
        );
    }

    fn refreshes_orders(&self) -> bool {
        !self.variant.is_hyro()
    }

    fn refresh_uncovered_orders(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.variant.is_hyro() {
            self.refresh_hyro_snapshot(cx);
        }
    }

    fn refreshes_orders_symbol(&self, symbol: &str) -> bool {
        if self.variant.is_spot() {
            self.spot_orders_symbol(symbol)
        } else {
            self.category_enabled(Category::for_symbol(symbol))
        }
    }

    // reconcile_uncertain reads every product's orders at once; the engine
    // re-asks until a clean fresh read clears the fence. HyroTrader keeps its
    // own same-intent retry, which recovers identity through link reads.
    fn fence_uncertain_placements(&self) -> bool {
        !self.variant.is_hyro()
    }

    /// Partial legs, the default, cover their own entry (`format_lots`). Hyro has no such mode.
    fn entry_stop_covers_position(
        &self,
        _store: &safe_cex_engine::store::Store,
        order: &safe_cex_engine::model::PlaceOrderOpts,
    ) -> bool {
        self.variant.is_hyro()
            || order.attached_stop_scope
                == Some(safe_cex_engine::model::AttachedStopScope::Position)
    }

    /// A Partial position stop falls back to cancel-then-place when its in-place edit is refused.
    fn moves_stop_in_place(
        &self,
        _store: &safe_cex_engine::store::Store,
        order: &safe_cex_engine::model::Order,
        _amount: Option<f64>,
    ) -> bool {
        !self.partial_stop(order)
    }

    fn judges_protective_amend(
        &self,
        _store: &safe_cex_engine::store::Store,
        order: &safe_cex_engine::model::Order,
    ) -> bool {
        self.partial_stop(order)
    }
    /// Bybit has a cancel of a whole symbol; Hyro names each order.
    fn symbol_cancel_passes_cancelled(&self) -> bool {
        !self.variant.is_hyro()
    }
    // A Partial stop edit cancels, then replaces or puts back: no other edit or cancel
    // of that stop, and no cancel-all (its row may already be gone), may overlap it.
    fn guards_order_mutation(
        &self,
        store: &safe_cex_engine::store::Store,
        command: &safe_cex_engine::Command,
    ) -> bool {
        use safe_cex_engine::Command;
        let partial = |id: &str| {
            store
                .order(id)
                .is_some_and(|order| self.partial_stop(order))
        };
        match command {
            Command::AmendOrder { id, .. } | Command::AmendOrderWithSymbol { id, .. } => {
                partial(id)
            }
            Command::CancelOrders { ids, .. } => ids.iter().any(|id| partial(id)),
            Command::CancelOrdersWithSymbols { orders, .. } => {
                orders.iter().any(|order| partial(&order.id))
            }
            Command::CancelSymbolOrders { .. } => true,
            _ => false,
        }
    }
    fn cancel_needs_stored_order(&self) -> bool {
        true
    }

    type Pending = Pending;
    fn startup_reads(pending: &Pending) -> safe_cex_engine::startup::Sections {
        pending.then.startup_sections()
    }

    fn capabilities(&self) -> safe_cex_engine::Capabilities {
        safe_cex_engine::Capabilities {
            // The paper service keeps no closed-PnL ledger.
            position_history: if self.variant.is_spot()
                || self.variant == Variant::Inverse
                || self.variant.is_paper()
            {
                safe_cex_engine::PositionHistory::Unsupported
            } else if self.variant == Variant::Linear {
                safe_cex_engine::PositionHistory::BybitLifecycles
            } else {
                safe_cex_engine::PositionHistory::Bybit
            },
            closed_position_format: if self.variant.is_spot() {
                safe_cex_engine::ClosedPositionFormat::Unsupported
            } else {
                safe_cex_engine::ClosedPositionFormat::Bybit
            },
            bybit_execution_controls: true,
            reject_client_slippage: self.variant.is_hyro(),
            inverse_closed_positions: self.variant == Variant::Inverse,
            options: self
                .category_enabled(Category::Option)
                .then_some(options::OPTION_CAPABILITIES),
            // HyroTrader and the paper venue expose no identity endpoint; `fetch_identity` refuses them.
            account: if self.variant.is_hyro() || self.variant.is_paper() {
                safe_cex_engine::AccountLookup::Unsupported
            } else {
                safe_cex_engine::AccountLookup::Query
            },
            income_history: !self.variant.is_spot()
                && !self.variant.is_hyro()
                && !self.variant.is_paper(),
            closed_positions: !self.variant.is_spot() && !self.variant.is_paper(),
            balance_info: true,
            market_refresh: true,
            fresh_positions: !self.variant.is_spot(),
            // HyroTrader cancels the store's rows; its proxy has no by-symbol cancel here.
            symbol_cancel_misses_unseen: self.variant.is_hyro(),
            // Every orders read commits its covers and answers a refresh ask;
            // HyroTrader's own snapshot path does neither yet.
            order_read_covers: !self.variant.is_hyro(),
            // `format_lots` sends reduceOnly on every derivative order, and position TP/SL are
            // cancelled with the position (help-center Reduce-Only-Order; docs/v5/position/trading-stop).
            // Spot has no positions; HyroTrader's own simulator documents nothing (TEAL-486).
            enforces_reduce_only: !self.variant.is_spot() && !self.variant.is_hyro(),
            reduce_only_market: !self.variant.is_spot() && !self.variant.is_hyro(),
            // Hyro's snapshot replaces every setting, so a flat read would not last.
            leverage_query: if self.variant.is_spot() || self.variant.is_hyro() {
                safe_cex_engine::LeverageQuery::Settings
            } else {
                safe_cex_engine::LeverageQuery::OnReadAndMetadata
            },
            ..safe_cex_engine::Capabilities::BASE
        }
    }

    fn start(&mut self, cx: &mut Cx<'_, Pending>) {
        if let Some(error) = self
            .credentials
            .iter()
            .chain(self.read_credentials.iter())
            .find_map(|identity| identity.validate().err())
        {
            cx.notice(Level::Error, code::CONFIG_INVALID, error);
            return;
        }
        if let Some(error) = &self.config_error {
            cx.notice(Level::Error, code::CONFIG_INVALID, error.clone());
            return;
        }
        if self.category_enabled(Category::Option) {
            // Keep identity stable before an option position first receives Greeks.
            cx.store.retain_position_ids();
        }
        for category in self.categories() {
            self.select_category(category);
            self.request_startup(cx);
        }
        self.select_category(self.primary_category);
        // A frame-fed engine loads public instrument metadata only.
        if self.credentials.is_some() && !cx.frame_fed() {
            self.request_account_info(cx);
        }
    }

    fn export_venue_state(&self) -> Option<Vec<u8>> {
        let mut state = venue_state::VenueState::default();
        let accounts = std::iter::once((self.category, &self.account)).chain(
            self.products
                .iter()
                .map(|product| (product.category, &product.account)),
        );
        for (category, account) in accounts {
            let category = venue_state::category_code(category);
            for (symbol, hedged) in &account.position_modes {
                state.modes.insert((category, symbol.clone()), *hedged);
            }
            state.bound.extend(account.position_bound.iter().cloned());
            state
                .created
                .extend(account.created.iter().map(|(id, time)| (id.clone(), *time)));
            state
                .trailing_profit
                .extend(account.trailing_profit.iter().cloned());
        }
        state.streams = self.streamed_tickers();
        Some(state.encode())
    }

    fn apply_venue_state(&mut self, cx: &mut Cx<'_, Pending>, bytes: &[u8]) {
        let Some(state) = venue_state::VenueState::decode(bytes) else {
            cx.venue_state_unreadable("Unreadable Bybit venue state from the data source");
            return;
        };
        cx.store.set_source_streams(state.streams);
        let accounts = std::iter::once((self.category, &mut self.account)).chain(
            self.products
                .iter_mut()
                .map(|product| (product.category, &mut product.account)),
        );
        let mut released = Vec::new();
        for (category, account) in accounts {
            let category = venue_state::category_code(category);
            let key = mode_hold(category);
            let held = account.held_mode.take().filter(|_| cx.setting_held(&key));
            let (mut seen, mut agrees) = (false, true);
            // The source's modes win, except over a symbol this engine's switch
            // holds; a mode only this engine knows stays.
            for ((code, symbol), hedged) in &state.modes {
                if *code != category {
                    continue;
                }
                if let Some(mine) = &held
                    && mine.symbols.contains(symbol)
                {
                    seen = true;
                    if *hedged != mine.hedged {
                        agrees = false;
                        continue;
                    }
                }
                account.position_modes.insert(symbol.clone(), *hedged);
            }
            if held.is_some() && seen && agrees {
                released.push(key);
            } else {
                account.held_mode = held;
            }
            account.position_bound = state.bound.iter().cloned().collect();
            account.created = state
                .created
                .iter()
                .map(|(id, time)| (id.clone(), *time))
                .collect();
            account.trailing_profit = state.trailing_profit.iter().cloned().collect();
        }
        for key in released {
            cx.release_setting(&key);
        }
    }

    fn refresh_settings(&mut self, cx: &mut Cx<'_, Pending>, _symbol: Option<&str>) {
        // A page engine changed this account's mode: re-learn it as after a
        // switch of our own, so the next VENUE_STATE carries it.
        if cx.frame_fed() || self.credentials.is_none() || self.variant.is_spot() {
            return;
        }
        self.select_category(self.primary_category);
        self.refresh_after_mode_change(cx);
    }

    fn on_open(&mut self, _: &mut Cx<'_, Pending>, _: SocketId) {}

    fn on_message(&mut self, cx: &mut Cx<'_, Pending>, socket: SocketId, text: &str) {
        self.select_socket_category(socket);
        let Some(channel) = self.channel_of(socket) else {
            return;
        };
        if let Some(topic) = topic(text)
            && !cx.record_socket_topic(&[topic])
            && let Some((root, _)) = topic.split_once('.')
        {
            cx.record_socket_topic(&[root]);
        }
        match channel {
            Channel::Public => self.on_public_frame(cx, text),
            Channel::Private => {
                self.on_private_frame(cx, text);
                if topic(text).is_some_and(|topic| !topic.starts_with("wallet")) {
                    for category in self
                        .categories()
                        .into_iter()
                        .filter(|category| *category != self.primary_category)
                        .collect::<Vec<_>>()
                    {
                        self.select_category(category);
                        self.on_private_frame(cx, text);
                    }
                }
                self.sync_option_streams(cx);
                self.sync_ticker_streams(cx);
            }
        }
    }

    fn on_close(&mut self, _: &mut Cx<'_, Pending>, _: SocketId, _: u16) {}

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
        let Some(channel) = self.select_feed(feed) else {
            return Err(SocketError::Stale);
        };
        match event {
            LifecycleEvent::Opened(epoch) => {
                let connection = self.connection(channel);
                connection.socket = Some(epoch.socket());
                connection.open = true;
                if channel == Channel::Private {
                    self.on_private_open(cx, epoch.socket());
                }
            }
            LifecycleEvent::Ready { .. } if channel == Channel::Public => {
                self.public.ticker_references.clear();
                self.public.heard_tickers.clear();
                let category = self.category;
                let spot = self.variant.is_spot();
                for (symbol, state) in &mut self.books {
                    // Only the reopened feed's category resyncs; other feeds stay live.
                    if !spot && Category::for_symbol(symbol) != category {
                        continue;
                    }
                    state.book.clear();
                    if let Sync::Resubscribing(timer) = state.sync {
                        cx.clear_timer(timer);
                    }
                    state.sync = Sync::Waiting;
                }
                self.public.tickers_capped = false;
                self.sync_public_interests(cx);
            }
            LifecycleEvent::Ping(epoch) => {
                cx.send(epoch.socket(), ControlFrame::heartbeat(r#"{"op":"ping"}"#))
            }
            LifecycleEvent::Reconnect(_) => self.open_feed(cx, channel),
            LifecycleEvent::Retired {
                reason, close_code, ..
            } => self.on_socket_retired(cx, channel, reason, close_code),
            LifecycleEvent::InterestsRefused { error, .. } => return Err(error),
            _ => {}
        }
        Ok(())
    }

    fn subscription_interest(
        &self,
        _store: &safe_cex_engine::Store,
        topic: &SubscriptionTopic,
    ) -> Option<(FeedId, String)> {
        self.topic_interest(topic)
    }

    fn encode_socket_interests(
        &self,
        _store: &safe_cex_engine::Store,
        _feed: FeedId,
        subscribe: bool,
        interests: &[Interest],
        emit: &mut dyn FnMut(EncodedBatch) -> Result<(), SocketError>,
    ) -> Result<(), SocketError> {
        let op = if subscribe {
            "subscribe"
        } else {
            "unsubscribe"
        };
        for chunk in interests.chunks(TOPICS_PER_SUBSCRIBE) {
            let topics: Vec<&str> = chunk.iter().map(|i| i.wire_args.as_ref()).collect();
            emit(EncodedBatch {
                text: format!(
                    r#"{{"op":"{op}","args":{}}}"#,
                    serde_json::to_string(&topics).unwrap_or_default()
                ),
                covered_keys: chunk.iter().map(|i| i.key.clone()).collect(),
            })?;
        }
        Ok(())
    }

    fn socket_control(
        &self,
        _: &safe_cex_engine::Store,
        _: FeedId,
        _: bool,
        text: &str,
    ) -> Control {
        if text.contains(r#""op":"pong""#) || text.contains(r#""ret_msg":"pong""#) {
            Control::Pong
        } else {
            Control::Other
        }
    }

    fn on_response(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending, response: Response<'_>) {
        self.respond(cx, pending, response);
        // A read or write answer can open or close a position or order.
        self.sync_option_streams(cx);
        self.sync_ticker_streams(cx);
    }

    fn on_stream_error(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        pending: Pending,
        response: Response<'_>,
    ) {
        Self::observe_answer_time(cx, response.body);
        // A native kline refusal is typed; a success without its list proves nothing.
        if let Then::Candles(read) = pending.then {
            if venue_error(&response).is_some() {
                self.candles_response(cx, read, &response);
            } else {
                let error =
                    VenueError::new("Bybit klines: response did not contain the expected list")
                        .kind(ErrorKind::Internal);
                Self::candles_failed(cx, read, error);
            }
            return;
        }
        // A signed managed read's signature/timestamp refusal carries no list:
        // classify it (one re-read) and fail with the sanitized message.
        if pending.rest.signed
            && pending.read.is_some()
            && matches!(venue_error(&response), Some((10002 | 10004, _)))
        {
            return self.on_response(cx, pending, response);
        }
        // A native option refusal is classified; a success without its list is malformed.
        if let Then::Options(request) = pending.then {
            let response = if venue_error(&response).is_some() {
                Ok(response)
            } else {
                Err(
                    VenueError::new("Bybit options: response did not contain the expected list")
                        .kind(ErrorKind::Internal),
                )
            };
            self.on_options_response(cx, request, response);
            return;
        }
        // A private snapshot with nothing in it can answer `list: null`.
        if pending.then.reads_account_snapshot() && account::success_with_null_list(response.body) {
            return self.on_response(cx, pending, response);
        }
        // A native refusal keeps its classification for the command this read answers.
        if pending.then.reads_account_snapshot()
            && let Some(error) = read_refusal(&response, "Bybit: ")
        {
            self.select_category(pending.category);
            self.keep_read_error(&pending.then, &error);
            if matches!(
                error.kind,
                Some(ErrorKind::AuthInvalid | ErrorKind::AuthExpired | ErrorKind::AuthPermission)
            ) {
                return self.on_response(cx, pending, response);
            }
        }
        // A whole answer without a list is about the request, so its cursor may be dead: a
        // refusal is classified, and a success drops the pages (TEAL-119).
        if matches!(
            pending.then,
            Then::Markets {
                prelaunch: false,
                ..
            }
        ) {
            if venue_error(&response).is_some() {
                return self.on_response(cx, pending, response);
            }
            self.select_category(pending.category);
            self.startup.trading_pages.start_over();
        }
        // Fee, refresh and discovery-limit failures can carry `result: {}`.
        // Preserve typed limit evidence and headers; successful discovery still
        // requires its streamed list.
        if matches!(pending.then, Then::Fees(_) | Then::RefreshMarkets(_))
            || (pending.then.is_discovery() && matches!(venue_error(&response), Some((10006, _))))
        {
            return self.on_response(cx, pending, response);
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

    fn on_item(&mut self, cx: &mut Cx<'_, Pending>, pending: &mut Pending, item: &str) {
        self.select_category(pending.category);
        if let Some(read) = &pending.read
            && cx.validate_http_context(read).is_err()
        {
            return;
        }
        if self.market_refresh.retired_startup && matches!(&pending.then, Then::Markets { .. }) {
            return;
        }
        match &mut pending.then {
            Then::Candles(read) => Self::candles_item(cx, read, item),
            Then::RefreshMarkets(page) => self.refresh_item(cx.store, page, item),
            Then::Account(request) => self.on_account_item(cx, request, item),
            Then::Options(request) => {
                let context = request.context().clone();
                if cx.validate_read_http_delivery(&context, &context).is_ok() {
                    options::on_item(request, item)
                }
            }
            then => {
                if matches!(then, Then::Markets { .. })
                    && let Ok(row) = decode_instrument(item)
                {
                    self.classification
                        .insert(row.symbol.to_string(), classification_from_wire(&row));
                    self.min_order_value
                        .insert(row.symbol.to_string(), min_order_value(&row));
                    if !self.variant.is_spot()
                        && let Some(caps) = OrderCaps::from_wire(&row)
                    {
                        self.order_caps.insert(row.symbol.to_string(), caps);
                    }
                    if let Some(product) = derivative_from_wire(&row, self.category) {
                        self.derivatives.insert(row.symbol.to_string(), product);
                    }
                }
                on_item_public(cx, then, item, self.variant, self.category)
            }
        }
    }

    fn on_sign_error(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending, error: VenueError) {
        cx.with_startup_request_failure(pending, error, |cx, pending, error| {
            if let Then::AuthClock = pending.then {
                return self.settle_auth_clock(cx, false);
            }
            // The engine seals an ordinary preflight or plan unless an
            // independent-order leg retires alone.
            if let Then::Ordinary(request) = pending.then {
                self.on_ordinary_leg_failed(cx, request, error);
                return;
            }
            if let Then::Candles(read) = pending.then {
                Self::candles_failed(cx, read, error);
                return;
            }
            // A managed identity read (first or retried leg) keeps the engine's type.
            if let Then::Identity(context) = pending.then {
                self.identity_response(cx, context, Err(error));
                return;
            }
            if let Then::Leverage(read) = pending.then {
                self.leverage_response(cx, read, Err(error));
                return;
            }
            if let Then::TickerRead(read) = pending.then {
                self.on_ticker_read(cx, read, None);
                return;
            }
            // A page or its re-read keeps the signer's typed error.
            if let Then::History(request) = pending.then {
                self.on_history_failed(cx, request, error);
                return;
            }
            if let Then::Closed(request) = pending.then {
                self.on_closed_failed(cx, *request, error);
                return;
            }
            if pending.rest.resent {
                // This refusal concerns only the retry. The earlier dispatched
                // attempt keeps the existing conservative failure/recovery path.
                self.on_request_failed(cx, pending, "Bybit retry signing failed before dispatch");
                return;
            }
            self.select_category(pending.category);
            match pending.then {
                Then::Hyro(read) => self.on_hyro_response(cx, read, Err(&error.message)),
                Then::Identity(context) => self.identity_response(cx, context, Err(error)),
                Then::EnvironmentProbe => self.finish_environment_probe(cx, false),
                Then::Options(request) => self.on_options_response(cx, request, Err(error)),
                then => self.on_public_response(cx, then, Err(&error.message)),
            }
        });
    }

    fn on_request_failed(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending, error: &str) {
        if let Then::AuthClock = pending.then {
            return self.settle_auth_clock(cx, false);
        }
        if let Then::Ordinary(request) = pending.then {
            // Transport loss arrives typed through on_http_failed; this is a
            // pre-transport (signing) failure.
            let error = VenueError::new(error).outcome(safe_cex_engine::Outcome::NotSent);
            self.on_ordinary_leg_failed(cx, request, error);
            return;
        }
        if let Then::Candles(read) = pending.then {
            let error = VenueError::new(error).outcome(safe_cex_engine::Outcome::NotSent);
            Self::candles_failed(cx, read, error);
            return;
        }
        if matches!(&pending.then, Then::RefreshMarkets(_)) {
            let Then::RefreshMarkets(page) = pending.then else {
                unreachable!()
            };
            self.refresh_failed(cx, page, error);
            return;
        }
        if matches!(&pending.then, Then::EnvironmentProbe) {
            self.finish_environment_probe(cx, false);
            return;
        }
        self.select_category(pending.category);
        let Pending {
            rest, then, read, ..
        } = pending;
        // A rejected retry may arrive as a host error containing the signed origin URL.
        let safe_error = (rest.signed && rest.resent)
            .then_some("Bybit signed request failed after its signature retry");
        self.on_public_response(cx, then, Err(safe_error.unwrap_or(error)));
        if let Some(read) = read {
            let _ = cx.finish_http_context(&read);
        }
    }

    fn on_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) {
        if self.on_unlisted_timer(cx, timer)
            || self.on_close_timer(cx, timer)
            || self.on_option_timer(cx, timer)
            || self.on_ticker_interest_timer(cx, timer)
        {
            return;
        }
        if self.fresh_positions_timer == Some(timer) {
            self.fresh_positions_timer = None;
            self.retry_fresh_positions(cx);
            return;
        }
        for category in self.categories() {
            self.select_category(category);
            self.on_category_timer(cx, timer);
        }
    }

    fn on_venue_action(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: safe_cex_engine::CommandId,
        action: safe_cex_engine::VenueAction,
    ) {
        match action {
            // The engine binds the command when the refresh is admitted.
            safe_cex_engine::VenueAction::RefreshMarkets => self.refresh_markets(cx),
            safe_cex_engine::VenueAction::FetchClosedPnl {
                symbol,
                from_ms,
                to_ms,
                account,
            } => self.start_closed_pnl(cx, command, symbol, from_ms, to_ms, account),
            safe_cex_engine::VenueAction::FetchClosedPositions {
                symbol,
                from_ms,
                to_ms,
            } => self.start_closed_positions(cx, command, symbol, from_ms, to_ms),
            safe_cex_engine::VenueAction::ReadPositions => self.read_positions(cx),
            safe_cex_engine::VenueAction::ReadTicker { symbol } => self.read_ticker(cx, symbol),
            safe_cex_engine::VenueAction::FetchBalanceInfo => {
                // A cached answer still needs this command's own authority.
                let Ok(context) = cx.admit_http_command(policy::read_policy()) else {
                    return;
                };
                let info = self.balance_info.clone().unwrap_or_else(|| "null".into());
                let _ = cx.done_context(&context, info);
            }
            _ => safe_cex_engine::unsupported_venue_action(cx, command),
        }
    }

    fn ticker_stale(&self, store: &safe_cex_engine::Store, symbol: &str, now: f64) -> bool {
        self.ticker_stale(store, symbol, now)
    }

    fn on_ticker_interest(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        interest: safe_cex_engine::ticker_interest::TickerInterest,
    ) {
        self.set_ticker_interest(cx, interest);
    }

    fn on_command(&mut self, cx: &mut Cx<'_, Pending>, command: Command) {
        // The engine binds the command when the read is admitted.
        if let Command::FetchAccount { command: _ } = command {
            self.fetch_identity(cx);
            return;
        }
        if let Command::SetTickerSymbols { symbols } = command {
            self.set_option_requests(cx, symbols);
            return;
        }
        let symbol = match &command {
            Command::SubscribeOrderBook { symbol }
            | Command::UnsubscribeOrderBook { symbol }
            | Command::SubscribeCandles { symbol, .. }
            | Command::UnsubscribeCandles { symbol, .. }
            | Command::FetchCandles { symbol, .. }
            | Command::CancelSymbolOrders { symbol, .. }
            | Command::SetLeverage { symbol, .. }
            | Command::FetchLeverage { symbol, .. }
            | Command::SetMarginType { symbol, .. } => Some(symbol.as_str()),
            Command::AmendOrder { id, .. } => cx.store.order(id).map(|order| order.symbol.as_str()),
            Command::Query { query, .. } => match query {
                safe_cex_engine::Query::Fills { symbol, .. }
                | safe_cex_engine::Query::OrderHistory { symbol, .. }
                | safe_cex_engine::Query::Income { symbol, .. } => symbol.as_deref(),
                safe_cex_engine::Query::PublicTrades { symbol, .. }
                | safe_cex_engine::Query::OrderByClientId { symbol, .. } => Some(symbol.as_str()),
            },
            _ => None,
        };
        let category = symbol.map_or(self.primary_category, |symbol| self.category_for(symbol));
        // An ordinary trade command fails through its own preflight.
        if !self.category_enabled(category) && self.ordinary_command(&command) {
            self.on_trade_command(cx, command);
            return;
        }
        if !self.category_enabled(category) {
            let id = match &command {
                Command::FetchCandles { command, .. }
                | Command::CancelSymbolOrders { command, .. }
                | Command::SetLeverage { command, .. }
                | Command::FetchLeverage { command, .. }
                | Command::SetMarginType { command, .. }
                | Command::AmendOrder { command, .. }
                | Command::Query { command, .. } => Some(*command),
                _ => None,
            };
            if id.is_some() {
                // A refusal before any I/O still needs this command's authority.
                let operation = if matches!(
                    command,
                    Command::FetchCandles { .. }
                        | Command::FetchLeverage { .. }
                        | Command::Query { .. }
                ) {
                    safe_cex_engine::request_context::Operation::Read
                } else {
                    safe_cex_engine::request_context::Operation::Mutation
                };
                if let Ok(context) = cx.admit_http_command(policy::entry_policy(operation)) {
                    // An account-config precondition, not an unavailable command.
                    let error = safe_cex_engine::VenueError::new("Bybit product is not enabled")
                        .kind(ErrorKind::InvalidInput)
                        .outcome(safe_cex_engine::Outcome::NotSent);
                    let _ = cx.fail_context(&context, error);
                }
            } else {
                cx.notice(
                    Level::Warn,
                    code::COMMAND_UNSUPPORTED,
                    "Bybit product is not enabled",
                );
            }
            return;
        }
        self.select_category(category);
        match command {
            // The engine binds the command when each read is admitted.
            Command::FetchOptionChain { command: _, query } => self.fetch_option_chain(cx, query),
            Command::FetchOptionChains { command: _ } => self.fetch_option_chains(cx),
            Command::FetchAccountGreeks { command: _ } => self.fetch_account_greeks(cx),
            Command::SubscribeOrderBook { symbol } => self.subscribe_book(cx, symbol),
            Command::UnsubscribeOrderBook { symbol } => self.unsubscribe_book(cx, &symbol),
            Command::SubscribeCandles { symbol, interval } => {
                self.on_candle_command(cx, symbol, interval, true)
            }
            Command::UnsubscribeCandles { symbol, interval } => {
                self.on_candle_command(cx, symbol, interval, false)
            }
            // The engine binds the command when the read is admitted.
            Command::FetchCandles {
                command: _,
                symbol,
                interval,
                limit,
                from_ms,
                to_ms,
            } => self.fetch_candles(cx, &symbol, interval, (limit, from_ms, to_ms)),
            // The engine binds the command when the read is admitted.
            Command::FetchLeverage { command: _, symbol } => self.fetch_leverage(cx, symbol),
            Command::Query { command, query } => self.start_query(cx, command, query),
            trade => self.on_trade_command(cx, trade),
        }
    }

    fn book(&self, symbol: &str) -> Option<&Book> {
        self.books
            .get(symbol)
            .filter(|state| matches!(state.sync, Sync::Synced { .. }))
            .map(|state| &state.book)
    }

    fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
        Box::new(
            self.books
                .iter()
                .map(|(symbol, state)| (symbol.as_str(), &state.book)),
        )
    }
}

impl Then {
    fn startup_sections(&self) -> safe_cex_engine::startup::Sections {
        use safe_cex_engine::startup::Sections as S;
        match self {
            Then::Markets { .. } | Then::Fees(_) => S::MARKETS,
            Then::Tickers(_) | Then::OptionSeed { .. } => S::TICKERS,
            Then::Account(request) => request.startup_sections(),
            _ => S::NONE,
        }
    }
}

#[cfg(test)]
mod public_decoder_tests {
    use super::*;
    use safe_cex_engine::Event;

    #[test]
    fn an_entrys_stop_covers_the_position_when_asked_and_always_on_hyro() {
        use safe_cex_engine::model::AttachedStopScope::{Order, Position};
        let store = safe_cex_engine::store::Store::default();
        for (variant, scope, covers) in [
            (Variant::Linear, None, false),
            (Variant::Linear, Some(Order), false),
            (Variant::Linear, Some(Position), true),
            (Variant::Hyrotrader, None, true),
            (Variant::Hyrotrader, Some(Order), true),
        ] {
            let venue = BybitLinear::new(Options {
                variant,
                endpoints: variant.is_hyro().then(|| Endpoints {
                    rest: "https://hyro.example.test".into(),
                    public_ws: "wss://hyro.example.test/public".into(),
                    private_ws: "wss://hyro.example.test/private".into(),
                }),
                ..Options::default()
            });
            let order = r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":100,"stopLoss":90}"#;
            let mut order: safe_cex_engine::model::PlaceOrderOpts =
                serde_json::from_str(order).unwrap();
            order.attached_stop_scope = scope;
            let found = venue.entry_stop_covers_position(&store, &order);
            assert_eq!(found, covers, "{variant:?} {scope:?}");
        }
    }

    #[test]
    fn rest_open_interest_is_one_sided_and_unknown_when_absent() {
        let read = |fields: &str| {
            let row = format!(r#"{{"symbol":"BTCUSDT","lastPrice":"1"{fields}}}"#);
            ticker_from_rest(&serde_json::from_str(&row).unwrap(), false).open_interest
        };
        assert_eq!(
            read(r#","openInterest":"65671.839","singleOpenInterest":"32835.92""#),
            32835.92
        );
        assert_eq!(read(r#","openInterest":"65671.839""#), 32835.9195);
        assert!(read("").is_nan());
        assert!(read(r#","openInterest":"""#).is_nan());
    }

    #[test]
    fn numeric_ticker_deltas_preserve_sparse_fields_and_product_conversions() {
        for (variant, category, symbol) in [
            (Variant::Linear, Category::Linear, "BTCUSDT"),
            (Variant::Linear, Category::Inverse, "BTCUSD"),
            (Variant::Linear, Category::Option, "BTC-27MAR26-100000-C"),
            (Variant::Inverse, Category::Inverse, "BTCUSD"),
            (Variant::Spot, Category::Spot, "BTCUSDT"),
            (Variant::Demo, Category::Linear, "BTCUSDT"),
            (Variant::Hyrotrader, Category::Linear, "BTCUSDT"),
        ] {
            let socket = SocketId(1);
            let mut venue = BybitLinear::new(Options {
                variant,
                enable_inverse_markets: category == Category::Inverse && variant == Variant::Linear,
                enable_option_markets: category == Category::Option,
                endpoints: variant.is_hyro().then(|| Endpoints {
                    rest: "https://hyro.example".into(),
                    public_ws: "wss://hyro.example/v5/public/linear".into(),
                    private_ws: "wss://hyro.example/v5/private".into(),
                }),
                public_data_only: true,
                ..Options::default()
            });
            venue.select_category(category);
            venue.public.socket = Some(socket);
            let mut engine = safe_cex_engine::test_support::seeded_engine(venue);
            engine.store_mut().set_tickers(vec![Ticker {
                id: symbol.into(),
                symbol: symbol.into(),
                bid: 9.0,
                ask: 11.0,
                last: 10.0,
                mark: 10.0,
                index: 10.0,
                percentage: 2.0,
                open_interest: 3.0,
                funding_rate: 0.01,
                funding_time: 123.0,
                volume: 4.0,
                quote_volume: 5.0,
                ..Ticker::default()
            }]);
            let delta = format!(
                r#"{{"topic":"tickers.{symbol}","data":{{"symbol":"{symbol}","lastPrice":"\u0031\u0032","bid1Price":null,"ask1Price":"","price24hPcnt":"0.015","volume24h":"30","turnover24h":"60","fundingRate":"0.02","nextFundingTime":"456"}}}}"#
            );
            engine.handle(
                0.0,
                Event::WsMessage {
                    socket,
                    text: &delta,
                },
            );
            let ticker = engine.store().ticker(symbol).unwrap();
            assert_eq!((ticker.bid, ticker.ask, ticker.last), (9.0, 11.0, 12.0));
            assert_eq!(
                (ticker.mark, ticker.index, ticker.open_interest),
                (10.0, 10.0, 3.0)
            );
            assert_eq!(ticker.percentage, 1.5);
            assert_eq!(
                (ticker.volume, ticker.quote_volume),
                if variant == Variant::Linear && category == Category::Inverse {
                    (60.0, 30.0)
                } else {
                    (30.0, 60.0)
                },
                "{variant:?}/{category:?}"
            );
            assert_eq!(
                (ticker.funding_rate, ticker.funding_time),
                if variant.is_spot() {
                    (0.0, 0.0)
                } else {
                    (0.02, 456.0)
                }
            );
            let before = ticker.clone();
            for data in [
                r#""lastPrice":"99","delta":false"#,
                r#""lastPrice":"99","lastPrice":"100""#,
                r#""lastPrice":"99","gamma":null,"gamma":null"#,
                r#""lastPrice":99"#,
            ] {
                let malformed = format!(
                    r#"{{"topic":"tickers.{symbol}","data":{{"symbol":"{symbol}",{data}}}}}"#
                );
                engine.handle(
                    1.0,
                    Event::WsMessage {
                        socket,
                        text: &malformed,
                    },
                );
                assert_eq!(engine.store().ticker(symbol), Some(&before), "{malformed}");
            }
            let whitespace = format!(
                r#"{{"topic":"tickers.{symbol}","data":{{"symbol":"{symbol}","lastPrice":" ","bid1Price":"bad"}}}}"#
            );
            engine.handle(
                2.0,
                Event::WsMessage {
                    socket,
                    text: &whitespace,
                },
            );
            let ticker = engine.store().ticker(symbol).unwrap();
            assert!(ticker.last.is_nan());
            assert!(ticker.bid.is_nan());
            assert_eq!(ticker.ask, 11.0);
        }
    }

    #[test]
    fn malformed_book_data_cannot_partially_change_the_book_or_advance_its_sequence() {
        let socket = SocketId(1);
        let mut venue = BybitLinear::new(Options {
            public_data_only: true,
            ..Options::default()
        });
        venue.public.socket = Some(socket);
        venue.books.insert(
            "BTCUSDT".into(),
            BookState {
                subscribers: 1,
                book: Book::default(),
                sync: Sync::Waiting,
                opened: 0,
            },
        );
        let mut engine = safe_cex_engine::test_support::seeded_engine(venue);
        engine.handle(0.0, Event::WsMessage { socket, text: r#"{"topic":"orderbook.1000.BTCUSDT","type":"snapshot","data":{"s":"BTCUSDT","b":[["100","1"]],"a":[["101","2"]],"u":1}}"# });
        for text in [
            r#"{"topic":"orderbook.1000.BTCUSDT","type":"delta","data":{"s":"BTCUSDT","b":[["100","99"]],"a":[["101",3]],"u":2}}"#,
            r#"{"topic":"orderbook.1000.BTCUSDT","type":"delta","data":{"s":"BTCUSDT","b":[["100","99"]],"a":[],"u":2}} {}"#,
        ] {
            engine.handle(1.0, Event::WsMessage { socket, text });
            let book = engine.book("BTCUSDT").unwrap();
            assert_eq!(book.bids(), [(100.0, 1.0)]);
            assert_eq!(book.asks(), [(101.0, 2.0)]);
        }
        engine.handle(2.0, Event::WsMessage { socket, text: r#"{"topic":"orderbook.1000.BTCUSDT","type":"delta","data":{"s":"BTCUSDT","b":[["100","3"]],"u":2}}"# });
        let book = engine.book("BTCUSDT").unwrap();
        assert_eq!(book.bids(), [(100.0, 3.0)]);
        assert_eq!(book.asks(), [(101.0, 2.0)]);
    }
}

#[cfg(test)]
mod secondary_tests;

#[cfg(test)]
mod candle_start_tests {
    use super::candle_start;
    use safe_cex_engine::model::Interval;

    #[test]
    fn calendar_bars_match_native_week_and_month_boundaries() {
        // 2026-10-20 12:34:56 UTC is a Tuesday.
        let t = 1_792_499_696.0;
        assert_eq!(candle_start(Interval::W1, t), 1_792_368_000.0); // Monday 2026-10-19
        assert_eq!(candle_start(Interval::Mo1, t), 1_790_812_800.0); // 2026-10-01
        assert_eq!(
            candle_start(Interval::Mo1, 1_709_251_199.0),
            1_706_745_600.0
        ); // 2024-02-29 -> 02-01
        assert_eq!(
            candle_start(Interval::Mo1, 1_704_067_200.0),
            1_704_067_200.0
        ); // 2024-01-01
        assert_eq!(candle_start(Interval::D1, t), 1_792_454_400.0);
        assert_eq!(candle_start(Interval::H4, t), 1_792_497_600.0);
        assert_eq!(candle_start(Interval::S15, t), 1_792_499_685.0);
    }
}

#[cfg(test)]
#[path = "startup_cause_tests.rs"]
mod startup_cause_tests;
