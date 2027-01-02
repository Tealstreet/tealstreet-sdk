//! OKX swaps and EEA X-Perps on the sans-I/O engine.
mod account;
mod closed;
/// Opaque canonical recipes signed by the injected dispatch provider.
#[path = "sign/dispatch.rs"]
pub mod dispatch_signing;
mod gone_order;
mod history;
mod sign;
mod socket_codec;
mod spot;
mod trading;
mod unknown_telemetry;
mod wire;

use safe_cex_engine::Level;
use safe_cex_engine::book::{Book, BookSide};
use safe_cex_engine::credential_selection::{CredentialRole, SlotPolicy, Slots};
use safe_cex_engine::json::{self, ArrayAt};
use safe_cex_engine::log::code;
use safe_cex_engine::model::{Candle, Interval, Limits, Market, MinMax, Precision, Ticker};
use safe_cex_engine::request_context::{
    Context, Credential, Operation, Policy, RetryPolicy, Scope,
};
use safe_cex_engine::selected_read::{BackgroundReadError, ReadRequest, ReadRole, SelectedRead};
use safe_cex_engine::signing::Identity;
use safe_cex_engine::socket::Config;
use safe_cex_engine::startup::{DiscoveryRead, PublicRetries};
use safe_cex_engine::{
    Command, CommandId, CredentialSlot, Cx, Method, PublicFeedPolicy, Response, SocketId, TimerId,
    Venue, num,
};
use socket_codec::MissingTopic;
use std::collections::{HashMap, HashSet};

const PUBLIC: usize = 0;
const BUSINESS: usize = 2;
/// A burst of refusals for one delisted instrument asks for one catalogue read.
const RETIRED_REFRESH_MS: f64 = 60_000.;

#[derive(Clone, Default, Debug)]
pub struct Options {
    pub testnet: bool,
    pub eea: bool,
    pub public_data_only: bool,
    pub credentials: Option<Identity>,
    pub read_credentials: Option<Identity>,
    /// A per-account broker code (an OKX sub-broker) for order attribution.
    /// Anything that is not a valid OKX `tag` is ignored in favour of the main code.
    pub broker_id: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum InstrumentType {
    Swap,
    Futures,
    Spot,
}
impl InstrumentType {
    fn as_str(self) -> &'static str {
        match self {
            Self::Swap => "SWAP",
            Self::Futures => "FUTURES",
            Self::Spot => "SPOT",
        }
    }
}
/// A catalogue row's routing metadata, staged with its chain until it settles.
pub struct Product {
    kind: InstrumentType,
    underlying: String,
    settle_ccy: String,
}

struct Connection {
    feed: Option<safe_cex_engine::socket_lifecycle::FeedId>,
    order_gap: bool,
    pending_order_topics: Option<socket_codec::PendingOrderTopics>,
}
impl Connection {
    fn new(login: bool) -> Self {
        Self {
            feed: None,
            order_gap: login,
            pending_order_topics: None,
        }
    }
}

#[derive(Default)]
struct BookState {
    subscribers: u32,
    sequence: Option<i64>,
    recovering: bool,
    book: Book,
}

pub enum Pending {
    SocketRefresh {
        reopened: bool,
    },
    Account(account::Request),
    History(Box<history::Request>),
    Closed(Box<closed::Request>),
    Trade(trading::Request),
    GoneOrder(gone_order::Request),
    Markets {
        /// This physical discovery read's Background Context, once admitted.
        context: Option<Context>,
        kind: InstrumentType,
        rows: Vec<Market>,
        products: HashMap<String, Product>,
        scope_start: usize,
        incomplete: bool,
        /// An earlier product page of this chain skipped a malformed row.
        partial: bool,
        /// The `load_catalogue` that started this chain.
        generation: u64,
        invalid: bool,
    },
    Tickers {
        context: Option<Context>,
        kind: InstrumentType,
        rows: Vec<Ticker>,
        scope_start: usize,
        incomplete: bool,
        invalid: bool,
        /// A row for a market the account does not list: OKX answers with every market of the kind.
        unlisted: bool,
        seeded: u32,
    },
    /// One physical candle read (`leg`) under the command's admitted `root`.
    Candles {
        root: Context,
        leg: Context,
        rows: Vec<Candle>,
        invalid: bool,
        read: CandleRead,
    },
}

pub struct CandleRead {
    instrument: String,
    interval: Interval,
    limit: u32,
    before: f64,
    after: f64,
    historical: bool,
    force_history: bool,
}

pub struct Okx {
    options: Options,
    spot: Option<spot::SpotBalances>,
    credentials: Option<Identity>,
    account: account::AccountState,
    trading: trading::TradingState,
    history: history::HistoryState,
    closed: closed::ClosedState,
    connections: [Connection; 3],
    /// Exact missing public topics stay retired across socket reconnections
    /// while the catalogue keeps their instrument: interest key to the `instId`.
    refused_public_topics: HashMap<String, String>,
    /// Held instruments the last complete catalogue omitted, kept in the store
    /// for their position or order. They stream as before; their relisting
    /// releases what OKX refused meanwhile.
    unlisted_instruments: HashSet<String>,
    /// Instrument ids and underlyings a catalogue removed. OKX's refusals of
    /// their topics, still in flight, name nothing we stream (TEALSTREET-NEXT-E76).
    departed_instruments: HashSet<String>,
    /// When a retired topic last asked for a catalogue refresh.
    retired_refresh_at: Option<f64>,
    /// A retirement inside the refresh window reads the catalogue at its end.
    retired_refresh_timer: Option<TimerId>,
    books: HashMap<String, BookState>,
    marks: HashSet<String>,
    indexes: HashSet<String>,
    candles: HashMap<(String, Interval), u32>,
    products: HashMap<String, Product>,
    underlying_products: HashMap<String, Vec<String>>,
    price_tickers: HashMap<String, Option<u32>>,
    startup: PublicRetries,
    /// Discovery retries wait out a rate-limit window the venue announced.
    discovery_paused_until: f64,
    catalogue_incomplete: bool,
    /// Only the newest catalogue chain may prune what it does not list.
    catalogue_generation: u64,
    ticker_reading: bool,
    ticker_refresh_pending: bool,
    live_tickers: safe_cex_engine::startup::LiveTickers,
    skipped_instruments: HashSet<String>,
    /// Instruments skipped as malformed by the catalogue read in flight.
    skipping_instruments: HashSet<String>,
}

fn discovery_read_policy() -> safe_cex_engine::selected_read::ReadPolicy {
    safe_cex_engine::selected_read::ReadPolicy {
        timeout_ms: 20_000,
        pacing: None,
        retry: RetryPolicy::Never,
    }
}

fn discovery_context(pending: &Pending) -> Option<Context> {
    match pending {
        Pending::Markets { context, .. } | Pending::Tickers { context, .. } => context.clone(),
        _ => None,
    }
}

/// A discovery read decodes and publishes only its own exact Background
/// delivery; without an admitted Context it has no authority (fail closed).
fn discovery_delivered(cx: &Cx<'_, Pending>, pending: &Pending) -> bool {
    match pending {
        Pending::Markets { context, .. } | Pending::Tickers { context, .. } => context
            .as_ref()
            .is_some_and(|context| cx.validate_background_read_http_delivery(context).is_ok()),
        _ => true,
    }
}

fn with_discovery_context(mut pending: Pending, admitted: Context) -> Pending {
    if let Pending::Markets { context, .. } | Pending::Tickers { context, .. } = &mut pending {
        *context = Some(admitted);
    }
    pending
}

fn discovery_error(response: &Response<'_>) -> safe_cex_engine::VenueError {
    let envelope = serde_json::from_str::<wire::Envelope<'_>>(response.body).ok();
    let rejection = envelope.as_ref().filter(|e| e.code != "0");
    safe_cex_engine::startup::public_response_error(
        response.status,
        rejection.map(|e| e.code),
        rejection.map(|e| e.msg),
    )
}

impl Okx {
    /// The code every create is attributed to: the account's broker override, else ours.
    pub(crate) fn broker_tag(&self) -> &str {
        self.options.broker_id.as_deref().unwrap_or(trading::BROKER)
    }

    fn public_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        markets: bool,
        error: safe_cex_engine::VenueError,
    ) {
        if !markets {
            self.ticker_reading = false;
            self.ticker_refresh_pending = false;
        }
        let pause = self.discovery_paused_until - cx.now;
        self.startup.failed_after(
            cx,
            if markets {
                DiscoveryRead::Markets
            } else {
                DiscoveryRead::Tickers
            },
            pause,
            error,
        );
    }

    pub fn new(mut options: Options) -> Self {
        options.broker_id = options
            .broker_id
            .filter(|id| trading::valid_broker_code(id));
        let credentials = options
            .credentials
            .clone()
            .filter(|identity| !options.public_data_only && identity.validate().is_ok());
        let login = credentials.is_some();
        Self {
            options,
            spot: None,
            credentials,
            account: account::AccountState::default(),
            trading: trading::TradingState::default(),
            history: history::HistoryState::default(),
            closed: closed::ClosedState::default(),
            connections: std::array::from_fn(|channel| Connection::new(channel != PUBLIC && login)),
            books: HashMap::new(),
            marks: HashSet::new(),
            indexes: HashSet::new(),
            candles: HashMap::new(),
            products: HashMap::new(),
            underlying_products: HashMap::new(),
            price_tickers: HashMap::new(),
            startup: Default::default(),
            discovery_paused_until: 0.0,
            catalogue_incomplete: false,
            catalogue_generation: 0,
            ticker_reading: false,
            ticker_refresh_pending: false,
            live_tickers: Default::default(),
            skipped_instruments: HashSet::new(),
            refused_public_topics: HashMap::new(),
            unlisted_instruments: HashSet::new(),
            departed_instruments: HashSet::new(),
            retired_refresh_at: None,
            retired_refresh_timer: None,
            skipping_instruments: HashSet::new(),
        }
    }

    pub(crate) fn instrument_types(&self) -> &'static [InstrumentType] {
        if self.is_spot() {
            &[InstrumentType::Spot]
        } else if self.options.eea {
            &[InstrumentType::Swap, InstrumentType::Futures]
        } else {
            &[InstrumentType::Swap]
        }
    }

    pub(crate) fn instrument_type(&self, id: &str) -> &'static str {
        self.products
            .get(id)
            .map_or(self.instrument_types()[0].as_str(), |p| p.kind.as_str())
    }

    fn ticker_seed(&mut self, cx: &mut Cx<'_, Pending>, catalogue_changed: bool) {
        if self.ticker_reading {
            self.ticker_refresh_pending |= catalogue_changed;
            return;
        }
        self.ticker_reading = true;
        self.live_tickers.begin();
        self.load_tickers(cx, self.instrument_types()[0], Vec::new(), false, 0);
    }

    fn next_instrument_type(&self, kind: InstrumentType) -> Option<InstrumentType> {
        (self.options.eea && kind == InstrumentType::Swap).then_some(InstrumentType::Futures)
    }

    fn reference_price(&self, cx: &Cx<'_, Pending>, market: &Market, reference: f64) -> f64 {
        if reference.is_finite() && reference > 0.0 {
            return reference;
        }
        cx.store.ticker(&market.symbol).map_or(0.0, |t| {
            if t.mark.is_finite() && t.mark > 0.0 {
                t.mark
            } else if t.last.is_finite() && t.last > 0.0 {
                t.last
            } else {
                0.0
            }
        })
    }

    pub(crate) fn contracts_to_base(
        &self,
        cx: &Cx<'_, Pending>,
        market: &Market,
        native: f64,
        reference: f64,
    ) -> f64 {
        let value = scaled(native, market.contract_size.unwrap_or(1.0));
        if market.is_inverse == Some(true) {
            let price = self.reference_price(cx, market, reference);
            if price > 0.0 { value / price } else { 0.0 }
        } else {
            value
        }
    }

    fn rest(&self) -> &'static str {
        match (self.options.eea, self.options.testnet) {
            (true, _) => "https://eea.okx.com",
            (false, true) => "https://openapi.okx.com",
            (false, false) => "https://www.okx.com",
        }
    }

    fn socket_url(&self, channel: usize) -> String {
        let host = match (self.options.eea, self.options.testnet) {
            (true, true) => "wseeapap.okx.com",
            (true, false) => "wseea.okx.com",
            (false, true) => "wspap.okx.com",
            (false, false) => "ws.okx.com",
        };
        let path = ["public", "private", "business"][channel];
        format!("wss://{host}/ws/v5/{path}")
    }

    /// One physical discovery read under its own Background Read: public reads
    /// unsigned with the native static headers, the EEA account catalogue on the
    /// selected key. A refused admission or queue is a pre-send discovery failure.
    fn discovery_read(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        path: &str,
        private: bool,
        pending: Pending,
    ) {
        let markets = matches!(pending, Pending::Markets { .. });
        let url = format!("{}{path}", self.rest());
        let stream = ArrayAt::EnvelopeField("data");
        if private {
            let slots = self.read_slots(SlotPolicy::default());
            let selected = SelectedRead::select(&slots, ReadRole::Read { scope: None });
            let read = match SelectedRead::background(cx, selected, discovery_read_policy()) {
                Ok(read) => read,
                Err(BackgroundReadError::Selection(_)) => {
                    let error = safe_cex_engine::VenueError::new(
                        "OKX account catalogue requires credentials",
                    );
                    self.public_failed(cx, markets, error);
                    return;
                }
                Err(BackgroundReadError::Admission(error)) => {
                    self.public_failed(cx, markets, error.read_venue_error());
                    return;
                }
            };
            let pending = with_discovery_context(pending, read.context().clone());
            let demo = self.options.testnet;
            let queued = read.queue(
                cx,
                ReadRequest {
                    method: Method::Get,
                    url,
                    body: None,
                    stream: Some(stream),
                },
                |identity| {
                    Box::new(sign::Http::new(Some(identity.clone()), path.into()).demo(demo))
                },
                |_| pending,
            );
            // The refused page's Context retires before the native failure path.
            if let Err((pending, error)) = queued {
                Self::retire_discovery(cx, &pending);
                self.public_failed(cx, markets, error.read_venue_error());
            }
            return;
        }
        let policy = Policy {
            operation: Operation::Read,
            credential: None,
            timeout_ms: 20_000,
            pacing: None,
            retry: RetryPolicy::Never,
        };
        let issue = if !markets {
            Cx::http_live_context
        } else {
            Cx::http_context
        };
        let context = match issue(cx, Scope::Background, policy) {
            Ok(context) => context,
            Err(error) => {
                self.public_failed(cx, markets, error.read_venue_error());
                return;
            }
        };
        let pending = with_discovery_context(pending, context.clone());
        let headers: &'static [(&'static str, &'static str)] = if self.options.testnet {
            &[("x-simulated-trading", "1")]
        } else {
            &[]
        };
        match cx.request_managed_with_headers(
            context.clone(),
            None,
            Method::Get,
            url,
            headers,
            None,
            pending,
        ) {
            Ok(id) => cx.stream_response(id, stream),
            Err((_, error)) => {
                let _ = cx.finish_http_context(&context);
                self.public_failed(cx, markets, error.read_venue_error());
            }
        }
    }

    /// Retire a failed discovery read's Context before the native failure path.
    /// A failure (including its own deadline) always belongs to that read; only
    /// successful deliveries are gated on live custody.
    fn retire_discovery(cx: &mut Cx<'_, Pending>, pending: &Pending) {
        if let Some(context) = discovery_context(pending) {
            let _ = cx.finish_http_context(&context);
        }
    }

    /// Product chains carry earlier products' rows so a later failure republishes nothing.
    #[allow(clippy::too_many_arguments)]
    fn load_markets(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        kind: InstrumentType,
        rows: Vec<Market>,
        products: HashMap<String, Product>,
        incomplete: bool,
        partial: bool,
        generation: u64,
    ) {
        let private = self.options.eea && self.credentials.is_some();
        let scope = if private { "account" } else { "public" };
        self.discovery_read(
            cx,
            &format!("/api/v5/{scope}/instruments?instType={}", kind.as_str()),
            private,
            Pending::Markets {
                context: None,
                kind,
                scope_start: rows.len(),
                incomplete,
                partial,
                generation,
                rows,
                products,
                invalid: false,
            },
        );
    }

    /// A newly retired topic reads the catalogue at most once a minute; one
    /// inside the window reads it when the window ends, never not at all.
    fn refresh_for_retired(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.retired_refresh_timer.is_some() {
            return;
        }
        match self.retired_refresh_at {
            Some(at) if cx.now - at < RETIRED_REFRESH_MS => {
                let delay = at + RETIRED_REFRESH_MS - cx.now;
                self.retired_refresh_timer = Some(cx.set_timer(delay));
            }
            _ => {
                self.retired_refresh_at = Some(cx.now);
                self.load_catalogue(cx);
            }
        }
    }

    fn load_catalogue(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.account.startup_rejected {
            return;
        }
        if self.eea_config_required(cx) {
            self.account_start(cx);
            return;
        }
        self.skipping_instruments.clear();
        self.catalogue_generation += 1;
        let generation = self.catalogue_generation;
        self.load_markets(
            cx,
            self.instrument_types()[0],
            Vec::new(),
            HashMap::new(),
            false,
            false,
            generation,
        );
    }

    fn load_tickers(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        kind: InstrumentType,
        rows: Vec<Ticker>,
        incomplete: bool,
        seeded: u32,
    ) {
        self.discovery_read(
            cx,
            &format!("/api/v5/market/tickers?instType={}", kind.as_str()),
            false,
            Pending::Tickers {
                context: None,
                kind,
                scope_start: rows.len(),
                incomplete,
                rows,
                invalid: false,
                unlisted: false,
                seeded,
            },
        );
    }

    /// Both keys behind one role-based selection; each caller passes its native gate.
    pub(crate) fn read_slots(&self, policy: SlotPolicy) -> Slots<Identity> {
        Slots::new(
            self.credentials.clone(),
            self.options.read_credentials.clone(),
            policy,
        )
    }

    /// Private reads prefer the read-only key; the primary key is the fallback.
    pub(crate) fn read_credential(&self) -> Option<Credential> {
        self.read_slots(SlotPolicy::default())
            .select(CredentialRole::Read { scope: None })
            .ok()
            .map(|(selection, identity)| selection.credential(identity.credential.clone()))
    }

    /// One signed private GET under engine-issued Read authority. A queue
    /// refusal is a pre-send failure, as a provider refusal is.
    pub(crate) fn managed_get(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        context: Context,
        path: &str,
        pending: Pending,
    ) {
        let identity = match context.credential().map(|c| c.slot) {
            Some(CredentialSlot::Secondary) => self.options.read_credentials.clone(),
            _ => self.credentials.clone(),
        };
        let recipe = sign::Http::new(identity, path.into()).demo(self.options.testnet);
        if let Err((pending, error)) = cx.request_signed_managed(
            context,
            None,
            Method::Get,
            format!("{}{path}", self.rest()),
            None,
            Box::new(recipe),
            pending,
        ) {
            self.on_sign_error(cx, pending, error.venue_error());
        }
    }

    /// The recent page is sent on the admitted root; the history fallback on
    /// a leg of it, so both share the command's original deadline and a
    /// command holds at most two of the registry's shared Context slots.
    fn history_candles(&mut self, cx: &mut Cx<'_, Pending>, root: Context, read: CandleRead) {
        match cx.http_leg_context(&root, candle_policy()) {
            Ok(leg) => self.send_candles(cx, root, leg, read),
            // The recent page already went out: keep the native soft shape.
            Err(reason) => {
                let message = reason.venue_error().message;
                if cx.command_error_context(&root, message).is_ok() {
                    let _ = cx.done_context(&root, "[]".into());
                }
            }
        }
    }

    /// Candles are public: unsigned on every alias, demo header on demo.
    fn send_candles(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        root: Context,
        leg: Context,
        read: CandleRead,
    ) {
        let url = format!("{}{}", self.rest(), read.path());
        let pending = Pending::Candles {
            root,
            leg: leg.clone(),
            rows: Vec::new(),
            invalid: false,
            read,
        };
        let sent = if self.options.testnet {
            cx.request_managed_with_headers(
                leg,
                None,
                Method::Get,
                url,
                sign::DEMO_HEADERS,
                None,
                pending,
            )
        } else {
            cx.request_managed(leg, None, Method::Get, url, None, pending)
        };
        match sent {
            Ok(id) => cx.stream_response(id, ArrayAt::EnvelopeField("data")),
            Err((pending, reason)) => self.on_sign_error(cx, pending, reason.venue_error()),
        }
    }

    fn ensure_feed(&mut self, cx: &mut Cx<'_, Pending>, channel: usize) {
        if let Err(error) = self.managed_connect(cx, channel) {
            cx.notice(
                Level::Error,
                code::STREAM_UNAVAILABLE,
                format!("Managed socket connect refused: {error:?}"),
            );
        }
    }
    fn channel(&self, cx: &Cx<'_, Pending>, socket: SocketId) -> Option<usize> {
        self.connections.iter().position(|c| {
            c.feed
                .and_then(|f| cx.socket_epoch(f))
                .is_some_and(|e| e.socket() == socket)
        })
    }
    fn topics(&self, cx: &mut Cx<'_, Pending>, channel: usize, _op: &str, _args: &[Topic<'_>]) {
        self.subscribe(cx, channel);
    }
    fn subscribe(&self, cx: &mut Cx<'_, Pending>, channel: usize) {
        if let Err(error) = self.propose_interests(cx, channel) {
            cx.notice(
                Level::Error,
                code::SUBSCRIPTION_REJECTED,
                format!("Managed socket interest admission refused: {error:?}"),
            );
            if let Some(feed) = self.connections[channel].feed {
                cx.stop_socket_feed(feed);
            }
        }
    }
    fn propose_interests(
        &self,
        cx: &mut Cx<'_, Pending>,
        channel: usize,
    ) -> Result<(), safe_cex_engine::socket_lifecycle::SocketError> {
        if let Some(feed) = self.connections[channel].feed {
            let desired = self.desired_socket_interests(cx.store, channel);
            cx.set_socket_interests(feed, desired)?;
        }
        Ok(())
    }

    /// One public price row: the generic serde path and the fixed-shape scanner share it.
    fn price_row(&mut self, cx: &mut Cx<'_, Pending>, channel: PriceChannel, p: wire::Prices<'_>) {
        // Each non-blank tickers field is validated and parsed in one pass.
        let mut parsed = [0.0; 6];
        if channel == PriceChannel::Tickers {
            let fields = [
                p.last,
                p.open24h,
                p.bid_px,
                p.ask_px,
                p.vol_ccy24h,
                p.vol24h,
            ];
            for (slot, value) in parsed.iter_mut().zip(fields) {
                if !value.is_empty() {
                    let Some(value) = strict_decimal(value) else {
                        return;
                    };
                    *slot = value;
                }
            }
        }
        let spot = self.is_spot();
        if spot {
            parsed.swap(4, 5);
        }
        // The last field is Spot's quote volume, and a derivative's contract count.
        let [last, open24h, bid, ask, volume, traded] = parsed;
        let mut update = |id: &str| {
            let Some(index) = self.price_tickers.get(id).copied() else {
                return;
            };
            if channel == PriceChannel::Mark && !self.marks.contains(id) {
                self.marks.insert(id.to_owned());
            }
            if channel == PriceChannel::Index && !self.indexes.contains(id) {
                self.indexes.insert(id.to_owned());
            }
            // Like TS, live prices only update rows the REST ticker read listed.
            let Some(index) = index else {
                return;
            };
            // The price a message carries was seen now even when it did not change.
            let seen = match channel {
                PriceChannel::Tickers if last > 0.0 => {
                    if spot {
                        7 << 2
                    } else {
                        1 << 2
                    }
                }
                PriceChannel::Mark if num::parse(p.mark_px) > 0.0 => 1 << 3,
                PriceChannel::Index if num::parse(p.idx_px) > 0.0 => 1 << 4,
                _ => 0,
            };
            let contract = (channel == PriceChannel::Tickers && !spot)
                .then(|| cx.store.market_by_id(id).map(ContractValue::of))
                .flatten();
            cx.store
                .update_ticker_at_observed(index, seen, |t| match channel {
                    PriceChannel::Tickers => {
                        t.bid = bid;
                        t.ask = ask;
                        if !p.last.is_empty() {
                            t.last = last;
                            if spot {
                                t.mark = last;
                                t.index = last;
                            }
                        }
                        if !p.last.is_empty() && !p.open24h.is_empty() {
                            t.percentage = change(last, open24h);
                        }
                        t.volume = volume;
                        t.quote_volume = match contract {
                            Some(contract) => contract.quote_volume(traded, t.last),
                            None => traded,
                        };
                    }
                    // A blank or null live value keeps the last good one.
                    PriceChannel::Mark if !p.mark_px.is_empty() => t.mark = num::parse(p.mark_px),
                    PriceChannel::Index if !p.idx_px.is_empty() => t.index = num::parse(p.idx_px),
                    PriceChannel::OpenInterest if !p.oi_ccy.is_empty() => {
                        t.open_interest = num::parse(p.oi_ccy)
                    }
                    PriceChannel::Funding => {
                        if !p.funding_rate.is_empty() {
                            t.funding_rate = num::parse(p.funding_rate);
                        }
                        if !p.funding_time.is_empty() {
                            t.funding_time = num::parse(p.funding_time);
                        }
                    }
                    _ => {}
                });
            let mask = match channel {
                PriceChannel::Tickers => {
                    3 | (1 << 9)
                        | (1 << 10)
                        | if p.last.is_empty() {
                            0
                        } else if spot {
                            7 << 2
                        } else {
                            1 << 2
                        }
                        | if !p.last.is_empty() && !p.open24h.is_empty() {
                            1 << 5
                        } else {
                            0
                        }
                }
                PriceChannel::Mark => 1 << 3,
                PriceChannel::Index => 1 << 4,
                PriceChannel::OpenInterest => 1 << 6,
                PriceChannel::Funding => (1 << 7) | (1 << 8),
                PriceChannel::Other => 0,
            };
            if let Some(ticker) = cx.store.tickers().get(index as usize) {
                self.live_tickers.record(cx.store, &ticker.symbol, mask);
            }
        };
        if channel == PriceChannel::Index {
            if let Some(ids) = self.underlying_products.get(p.inst_id) {
                for id in ids {
                    update(id);
                }
            }
        } else {
            update(p.inst_id);
        }
    }

    fn public_message(&mut self, cx: &mut Cx<'_, Pending>, message: wire::Message<'_>) {
        let Some(data) = message.data else {
            return;
        };
        let channel = message.arg.channel;
        if channel == "books" {
            let Some(m) = cx.store.market_by_id(message.arg.inst_id) else {
                return;
            };
            let symbol = m.symbol.clone();
            let Some(state) = self.books.get_mut(&symbol) else {
                return;
            };
            if state.recovering && message.action != "snapshot" {
                return;
            }
            let decoded = serde_json::from_str::<Vec<wire::Depth<'_>>>(data.get());
            let valid = decoded.as_ref().is_ok_and(|rows| {
                !rows.is_empty()
                    && rows.iter().all(|d| {
                        d.bids.iter().chain(&d.asks).all(|row| {
                            row.len() >= 2
                                && row[0]
                                    .parse::<f64>()
                                    .is_ok_and(|v| v.is_finite() && v > 0.0)
                                && row[1]
                                    .parse::<f64>()
                                    .is_ok_and(|v| v.is_finite() && v >= 0.0)
                        })
                    })
            });
            let mut gap = !valid || !matches!(message.action, "snapshot" | "update");
            if !gap {
                for d in decoded.expect("validated depth") {
                    if message.action == "snapshot" {
                        state.book.clear();
                        state.sequence = Some(d.seq_id);
                        state.recovering = false;
                    } else if state.recovering {
                        return;
                    } else if state.sequence.is_none() || d.prev_seq_id != state.sequence {
                        gap = true;
                        break;
                    } else {
                        state.sequence = Some(d.seq_id);
                    }
                    for (side, rows) in [(BookSide::Bids, d.bids), (BookSide::Asks, d.asks)] {
                        for row in rows {
                            state
                                .book
                                .apply(side, num::parse(row[0]), num::parse(row[1]));
                        }
                    }
                    cx.book_changed(&symbol);
                }
            }
            if gap {
                state.sequence = None;
                state.recovering = true;
            }
            if gap {
                let id = message.arg.inst_id;
                if let Some(feed) = self.connections[PUBLIC].feed {
                    let key = socket_codec::interest_key(&socket_codec::book_topic(id));
                    if let Err(error) = cx.repair_socket_interests(feed, vec![key]) {
                        cx.notice(
                            Level::Error,
                            code::SUBSCRIPTION_REJECTED,
                            format!("Managed socket repair refused: {error:?}"),
                        );
                        cx.stop_socket_feed(feed);
                    }
                }
            }
            return;
        }
        if let Some(interval) = channel.strip_prefix("candle") {
            let Some(interval) = interval_for_bar(interval) else {
                return;
            };
            if let Some(m) = cx.store.market_by_id(message.arg.inst_id) {
                let symbol = m.symbol.clone();
                if !self.candles.contains_key(&(symbol.clone(), interval)) {
                    return;
                }
                let _ = json::each::<Vec<&str>>(data.get(), |row| {
                    if let Some(c) = wire::candle(&row) {
                        cx.candle(&symbol, interval, c);
                    }
                });
            }
            return;
        }
        let channel = PriceChannel::of(channel);
        let _ = json::each::<wire::Prices<'_>>(data.get(), |p| self.price_row(cx, channel, p));
        self.account_prices(cx);
    }

    fn request_failed(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending, error: &str) {
        if let Pending::Account(request) = pending {
            let error =
                safe_cex_engine::VenueError::new(error).kind(safe_cex_engine::ErrorKind::Network);
            self.account_failed(cx, request, error);
        } else if let Pending::GoneOrder(request) = pending {
            Self::gone_order_response(cx, request, None);
        } else if let Pending::Trade(request) = pending {
            self.trade_lost(cx, request, error);
        } else if let Pending::History(request) = pending {
            self.history_failed(cx, *request, error);
        } else if let Pending::Closed(request) = pending {
            Self::closed_failed(cx, *request, error);
        } else if let Pending::Candles { root, .. } = pending {
            // Native soft shape for any post-send failure, deadline included.
            // Not gated on read delivery: an expired leg would never finish.
            if cx.command_error_context(&root, error).is_ok() {
                let _ = cx.done_context(&root, "[]".into());
            }
        } else {
            self.public_failed(
                cx,
                matches!(pending, Pending::Markets { .. }),
                safe_cex_engine::VenueError::new(error).kind(safe_cex_engine::ErrorKind::Network),
            );
        }
    }
}

impl Venue for Okx {
    /// Every working order a census or stream row cannot read is told (TEAL-935).
    fn reports_unreadable_orders() -> bool {
        true
    }

    /// Every command write is a managed request its command owns (TEAL-872).
    fn fences_command_writes() -> bool {
        true
    }

    fn splits_cancels() -> bool {
        true
    }
    fn cancel_group(
        &self,
        _order: &safe_cex_engine::model::Order,
    ) -> safe_cex_engine::cancel_split::CancelGroup {
        trading::SHARED_CANCEL
    }
    fn cancel_family(&self, order: &safe_cex_engine::model::Order) -> Option<String> {
        self.bracket_stem(order)
    }
    fn acknowledged_cancel_family(&self, id: &str) -> Option<String> {
        self.acknowledged_stem(id)
    }

    fn unknown_outcome_telemetry() -> Option<safe_cex_engine::UnknownOutcomeTelemetry> {
        Some(unknown_telemetry::project)
    }

    fn places_stop_limits(&self) -> bool {
        true
    }

    // Hedge mode holds a reduce-only trigger; `order_payload` refuses it in one-way mode (TEAL-1232).
    // Spot holds no position: it refuses such a buy itself and sends the sell without the flag.
    fn trigger_entries(&self) -> safe_cex_engine::model::TriggerEntries {
        safe_cex_engine::model::TriggerEntries::Conditional {
            reduce_only: true,
            time_in_force: false,
        }
    }
    fn display_name(&self) -> Option<&str> {
        Some("OKX")
    }
    // OKX orders count contracts; `limits.amount.min` keeps the legacy `minSz * ctVal`.
    fn order_minimum(
        &self,
        market: &safe_cex_engine::model::Market,
        _kind: safe_cex_engine::model::OrderType,
    ) -> safe_cex_engine::order_minimum::OrderMinimum {
        safe_cex_engine::order_minimum::OrderMinimum::in_contracts(market)
    }
    fn http_release_veto(
        &self,
        store: &safe_cex_engine::Store,
        pending: &Pending,
        release: &safe_cex_engine::request_context::HttpRelease,
    ) -> Result<(), safe_cex_engine::VenueError> {
        self.swap_release_veto(store, pending, release)
    }
    fn managed_sockets() -> bool {
        true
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
    fn socket_startup_ready(&self, _store: &safe_cex_engine::Store) -> bool {
        self.socket_account_is_ready()
    }
    fn on_socket_event(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        event: safe_cex_engine::socket_lifecycle::LifecycleEvent,
    ) -> Result<(), safe_cex_engine::socket_lifecycle::SocketError> {
        self.managed_event(cx, event)
    }
    fn on_socket_interests_released(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        epoch: safe_cex_engine::socket_lifecycle::Epoch,
        pending: Pending,
    ) -> Result<(), safe_cex_engine::socket_lifecycle::SocketError> {
        if let Pending::SocketRefresh { reopened } = pending {
            self.await_order_subscriptions(cx, epoch);
            self.socket_account_ready(cx, reopened);
        }
        Ok(())
    }

    fn subscription_interest(
        &self,
        store: &safe_cex_engine::Store,
        topic: &safe_cex_engine::SubscriptionTopic,
    ) -> Option<(safe_cex_engine::socket_lifecycle::FeedId, String)> {
        self.topic_interest(store, topic)
    }

    fn encode_socket_interests(
        &self,
        store: &safe_cex_engine::Store,
        feed: safe_cex_engine::socket_lifecycle::FeedId,
        subscribe: bool,
        items: &[safe_cex_engine::socket_lifecycle::Interest],
        emit: &mut dyn FnMut(
            safe_cex_engine::socket_lifecycle::EncodedBatch,
        ) -> Result<(), safe_cex_engine::socket_lifecycle::SocketError>,
    ) -> Result<(), safe_cex_engine::socket_lifecycle::SocketError> {
        self.managed_encode(store, feed, subscribe, items, emit)
    }

    fn guard_pending_placements(&self) -> bool {
        true
    }
    // reconcile_uncertain reads the uncertain symbols' orders at once.
    fn fence_uncertain_placements(&self) -> bool {
        true
    }
    /// `amend-algos` keeps the algo and its flags. Hedge mode ignores `reduceOnly`: only the
    /// row's own `posSide` says what it closes (TEAL-487).
    fn moves_stop_in_place(
        &self,
        store: &safe_cex_engine::Store,
        order: &safe_cex_engine::model::Order,
        _amount: Option<f64>,
    ) -> bool {
        use safe_cex_engine::model::{OrderSide, PositionSide};
        let closes = order.extra.as_ref().and_then(|extra| extra.position_side);
        match (closes, order.side) {
            (Some(PositionSide::Long), OrderSide::Sell)
            | (Some(PositionSide::Short), OrderSide::Buy) => true,
            (None, _) => !store.hedged(),
            _ => false,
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
            Pending::Trade(request) => trading::trade_reconciliation(request),
            _ => Err(safe_cex_engine::request_context::Error::Invalid),
        }
    }

    fn unproven_http_evidence(
        &self,
        pending: &Pending,
        _response: Response<'_>,
        evidence: &mut safe_cex_engine::request_context::UnprovenEvidence,
    ) {
        if let Pending::Trade(request) = pending {
            self.trading_unproven_evidence(request, evidence);
        }
    }

    fn on_http_owner_retired(
        &mut self,
        owner: &safe_cex_engine::request_context::HttpOwnerRetirement,
    ) {
        self.retire_trading(owner);
    }

    /// The engine asks once per uncertain seal; the fresh account snapshot
    /// reports through `orders_reconciled`.
    fn reconcile_uncertain(&mut self, cx: &mut Cx<'_, Pending>, _symbols: Option<&[String]>) {
        self.account_after_uncertain_write(cx);
    }

    /// VENUE_STATE v1: `[1, acctLv]`, 0 while unread, then the `SecondPosition` rows as JSON if there
    /// are any; older readers skip them. The page needs the level to refuse a hedge switch a spot-mode
    /// account cannot take.
    fn export_venue_state(&self) -> Option<Vec<u8>> {
        let mut state = vec![1, self.account.account_level];
        let second = self.account.second_rows();
        if !second.is_empty() {
            state.extend(serde_json::to_vec(&second).unwrap_or_default());
        }
        Some(state)
    }
    /// An empty list says "none", so it goes out only while the position list is whole and current.
    /// Otherwise nothing follows the level, as from an older server: the page can't tell.
    fn export_venue_state_for(&self, store: &safe_cex_engine::Store) -> Option<Vec<u8>> {
        let mut state = self.export_venue_state()?;
        if state.len() == 2 && self.account.lists_every_position(store) {
            state.extend_from_slice(b"[]");
        }
        Some(state)
    }
    fn apply_venue_state(&mut self, cx: &mut Cx<'_, Pending>, state: &[u8]) {
        let [1, level, second @ ..] = state else {
            return cx.venue_state_unreadable("Unreadable OKX venue state from the data source");
        };
        if *level != 0 {
            self.account.account_level = *level;
        }
        let second = if second.is_empty() {
            Ok(Vec::new())
        } else {
            serde_json::from_slice(second)
        };
        match second {
            Ok(second) => cx.store.set_second_positions(second),
            Err(_) => cx.venue_state_unreadable("Unreadable OKX venue state from the data source"),
        }
    }

    // Frame-fed: the data source reads the config before its orders and
    // positions, so once both have arrived the hedged flag is the account's.
    fn refresh_settings(&mut self, cx: &mut Cx<'_, Pending>, symbol: Option<&str>) {
        if !self.is_spot() {
            self.account_refresh_settings(cx, symbol);
        }
    }
    fn on_frame_ingested(&mut self, cx: &mut Cx<'_, Pending>) {
        let loaded = cx.store.loaded();
        self.account.ready = loaded.orders
            && if self.is_spot() {
                loaded.balance
            } else {
                loaded.positions
            };
        // An acknowledged placement the store now holds cancels through the store.
        let stored: std::collections::HashSet<&str> = cx
            .store
            .orders()
            .iter()
            .map(|order| order.id.as_str())
            .collect();
        self.trading
            .acknowledged
            .retain(|id, _| !stored.contains(id.as_str()));
        self.trading
            .algo_orders
            .retain(|id, _| stored.contains(id.as_str()));
    }

    fn guard_order_mutations(&self) -> bool {
        true
    }

    type Pending = Pending;
    fn startup_reads(pending: &Pending) -> safe_cex_engine::startup::Sections {
        use safe_cex_engine::startup::Sections as S;
        match pending {
            Pending::Markets { .. } => S::MARKETS,
            Pending::Tickers { .. } => S::TICKERS,
            Pending::Account(request) => request.startup_sections(),
            _ => S::NONE,
        }
    }

    /// Its cancel names the orders of our own list: the exchange has no request for a whole symbol.
    fn symbol_cancel_needs_list(&self) -> bool {
        true
    }
    /// It also cancels the accepted orders it has no row of.
    fn symbol_cancel_names_accepted(&self) -> bool {
        true
    }
    fn capabilities(&self) -> safe_cex_engine::Capabilities {
        if self.is_spot() {
            return safe_cex_engine::Capabilities {
                income_history: false,
                cancel_all: safe_cex_engine::CancelAll::EachPlacedSymbol,
                client_order_lookup: true,
                symbol_cancel_misses_unseen: true,
                order_read_covers: true,
                linked_sell_exits: true,
                links_resting_exits: true,
                ..safe_cex_engine::Capabilities::BASE
            };
        }
        safe_cex_engine::Capabilities {
            reduce_only_market: true,
            position_history: safe_cex_engine::PositionHistory::Okx,
            closed_position_format: safe_cex_engine::ClosedPositionFormat::Okx,
            quantity_units: safe_cex_engine::QuantityUnits::ContractCount,
            cancel_all: safe_cex_engine::CancelAll::EachPlacedSymbol,
            client_order_lookup: true,
            leverage_query: safe_cex_engine::LeverageQuery::OnRead,
            closed_positions: true,
            fresh_positions: true,
            symbol_cancel_misses_unseen: true,
            order_read_covers: true,
            // Hedge-mode closes name their side, one-way ones carry `reduceOnly`, which OKX promises for
            // futures and multi-currency accounts only (API v5, Place order): unread and portfolio are out.
            closing_orders_only_close: matches!(self.account.account_level, 2 | 3),
            ..safe_cex_engine::Capabilities::BASE
        }
    }
    // Every census commits its cover (`commit_orders_read_from`).
    fn read_gone_order(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        read: safe_cex_engine::gone_order::GoneRead,
    ) {
        self.gone_order_get(cx, read);
    }

    fn refreshes_orders(&self) -> bool {
        true
    }
    fn on_public_feed(&mut self, cx: &mut Cx<'_, Pending>) {
        self.account_prices(cx);
    }
    fn start(&mut self, cx: &mut Cx<'_, Pending>) {
        self.live_tickers.begin();
        let validation = self
            .credentials
            .iter()
            .chain(self.options.read_credentials.iter())
            .try_for_each(|identity| {
                identity.validate().and_then(|_| {
                    identity
                        .passphrase
                        .as_ref()
                        .filter(|r| !r.0.is_empty())
                        .map(|_| ())
                        .ok_or("OKX signing credentials require a passphrase")
                })
            });
        if let Err(error) = validation {
            cx.notice(Level::Error, code::CONFIG_INVALID, error);
            self.account.startup_rejected = true;
            cx.startup_failed(
                safe_cex_engine::VenueError::new(error)
                    .kind(safe_cex_engine::ErrorKind::InvalidInput),
            );
            return;
        }
        self.load_catalogue(cx);
    }

    fn on_open(&mut self, _cx: &mut Cx<'_, Pending>, _socket: SocketId) {}
    fn on_message(&mut self, cx: &mut Cx<'_, Pending>, socket: SocketId, text: &str) {
        let Some(channel) = self.channel(cx, socket) else {
            return;
        };
        // The hot price pushes skip serde; anything off their fixed shape takes it.
        if let Some((name, row)) = wire::scan_price(text)
            && let price @ (PriceChannel::Tickers | PriceChannel::Mark | PriceChannel::Index) =
                PriceChannel::of(name)
        {
            cx.record_socket_topic(&[
                "{\"channel\":\"",
                name,
                "\",\"instId\":\"",
                row.inst_id,
                "\"}",
            ]);
            self.price_row(cx, price, row);
            self.account_prices(cx);
            return;
        }
        #[derive(serde::Deserialize)]
        struct PositionTopic<'a> {
            #[serde(default, borrow)]
            event: Option<&'a serde_json::value::RawValue>,
            #[serde(borrow)]
            arg: PositionChannel<'a>,
        }
        #[derive(serde::Deserialize)]
        struct PositionChannel<'a> {
            channel: &'a str,
        }
        let positions_push = self.connections[channel]
            .feed
            .is_some_and(|feed| cx.socket_authenticated(feed))
            && serde_json::from_str::<PositionTopic<'_>>(text).is_ok_and(|message| {
                message.arg.channel == "positions"
                    && message.event.is_none_or(|event| {
                        !matches!(
                            event.get(),
                            r#""subscribe""# | r#""unsubscribe""# | r#""error""# | r#""login""#
                        )
                    })
            });
        if positions_push {
            self.account.revision += 1;
            self.account.positions_heard += 1;
        }
        let message = serde_json::from_str::<wire::Message<'_>>(text);
        if positions_push && !message.as_ref().is_ok_and(|m| m.data.is_some()) {
            self.positions_unproven(cx);
        }
        let Ok(message) = message else {
            return;
        };
        if message.event == "channel-conn-count-error"
            && self.order_channel_terminated(cx, channel, message.channel)
        {
            return;
        }
        if message.event == "subscribe" {
            self.ack_order_subscription(cx, channel, &message.arg);
        }
        if message.event == "error" {
            if channel == PUBLIC && self.dropped_topic_unsubscribe_refused(cx.store, &message) {
                return;
            }
            let missing = if channel == PUBLIC {
                self.retire_missing_public_topic(cx, &message)
            } else {
                None
            };
            let level = match missing {
                // Already reported: a reconnect race or the unsubscribe's own refusal.
                Some(MissingTopic::Repeat) => return,
                Some(MissingTopic::Retired { reported }) => {
                    self.subscribe(cx, PUBLIC);
                    self.refresh_for_retired(cx);
                    // One warning per instrument, however many of its channels OKX refuses.
                    if reported {
                        return;
                    }
                    Level::Warn
                }
                None => Level::Error,
            };
            cx.notice(
                level,
                code::SUBSCRIPTION_REJECTED,
                format!("OKX {}: {}", message.code, message.msg),
            );
            return;
        }
        if message.data.is_some() {
            let topic = message.arg.channel;
            cx.record_socket_topic(&["{\"channel\":\"", topic, "\"}"]);
            cx.record_socket_topic(&[
                "{\"channel\":\"",
                topic,
                "\",\"instId\":\"",
                message.arg.inst_id,
                "\"}",
            ]);
            cx.record_socket_topic(&["{\"channel\":\"", topic, "\",\"instType\":\"ANY\"}"]);
            cx.record_socket_topic(&[
                "{\"channel\":\"",
                topic,
                "\",\"instType\":\"",
                message.arg.inst_type,
                "\"}",
            ]);
        }
        if channel != PUBLIC
            && (message.event == "login"
                || matches!(
                    message.arg.channel,
                    "positions" | "orders" | "orders-algo" | "algo-advance" | "account"
                ))
        {
            self.private_message(cx, channel, message);
        } else {
            self.public_message(cx, message);
        }
    }

    fn on_close(&mut self, _cx: &mut Cx<'_, Pending>, _socket: SocketId, _code: u16) {}
    fn on_item(&mut self, cx: &mut Cx<'_, Pending>, pending: &mut Pending, item: &str) {
        // A discovery row decodes only for its own exact Background delivery.
        if !discovery_delivered(cx, pending) {
            return;
        }
        match pending {
            Pending::SocketRefresh { .. } => (),
            Pending::Account(request) => self.account_item(cx, request, item),
            Pending::Trade(_) | Pending::GoneOrder(_) => {}
            Pending::History(request) => self.history_item(cx, request, item),
            Pending::Closed(request) => Self::closed_item(cx, request, item),
            Pending::Markets {
                kind,
                rows,
                products,
                invalid,
                ..
            } => match serde_json::from_str::<wire::Instrument<'_>>(item) {
                Ok(m) => {
                    if m.inst_id.is_empty() {
                        *invalid = true;
                        safe_cex_engine::startup::skipped_row(cx);
                        return;
                    }
                    if *kind == InstrumentType::Spot {
                        if m.state == "preopen"
                            && [
                                m.base_ccy,
                                m.quote_ccy,
                                m.lot_sz,
                                m.tick_sz,
                                m.min_sz,
                                m.max_lmt_sz,
                            ]
                            .iter()
                            .all(|field| field.is_empty())
                        {
                            return;
                        }
                        if !m.inst_type.is_empty() && m.inst_type != kind.as_str() {
                            return;
                        }
                        if m.inst_type == kind.as_str()
                            && !products.contains_key(m.inst_id)
                            && let Some((market, product)) = spot::market(&m)
                        {
                            products.insert(market.id.clone(), product);
                            rows.push(market);
                        } else {
                            *invalid = true;
                            self.skipping_instruments.insert(m.inst_id.into());
                            safe_cex_engine::startup::skipped_row(cx);
                        }
                        return;
                    }
                    if (!m.ct_type.is_empty() && !matches!(m.ct_type, "linear" | "inverse"))
                        || (!m.inst_type.is_empty() && m.inst_type != kind.as_str())
                        || (*kind == InstrumentType::Futures
                            && !m.rule_type.is_empty()
                            && m.rule_type != "xperp")
                    {
                        return;
                    }
                    // A blank or null classifier is malformed, not a different product.
                    if m.inst_type.is_empty()
                        || m.ct_type.is_empty()
                        || (*kind == InstrumentType::Futures && m.rule_type.is_empty())
                    {
                        *invalid = true;
                        safe_cex_engine::startup::skipped_row(cx);
                        self.skipping_instruments.insert(m.inst_id.into());
                        return;
                    }
                    let inverse = m.ct_type == "inverse";
                    let underlying = if !m.uly.is_empty() {
                        m.uly
                    } else if !m.inst_family.is_empty() {
                        m.inst_family
                    } else {
                        m.inst_id.strip_suffix("-SWAP").unwrap_or(m.inst_id)
                    };
                    let mut family = if !m.uly.is_empty() {
                        m.uly
                    } else {
                        m.inst_family
                    }
                    .split('-');
                    let family_base = family.next().unwrap_or_default();
                    let family_quote = family.next().unwrap_or_default();
                    let base = if !m.base_ccy.is_empty() {
                        m.base_ccy
                    } else if inverse {
                        m.settle_ccy
                    } else {
                        m.ct_val_ccy
                    };
                    let quote = if !m.quote_ccy.is_empty() {
                        m.quote_ccy
                    } else if inverse {
                        m.ct_val_ccy
                    } else {
                        m.settle_ccy
                    };
                    let base = if base.is_empty() { family_base } else { base };
                    let quote = if quote.is_empty() {
                        family_quote
                    } else {
                        quote
                    };
                    if m.inst_id.is_empty()
                        || rows.iter().any(|row| row.id == m.inst_id)
                        || base.is_empty()
                        || quote.is_empty()
                        || (*kind == InstrumentType::Swap && !m.inst_id.ends_with("-SWAP"))
                        || [m.ct_val, m.lot_sz, m.tick_sz, m.min_sz, m.lever]
                            .iter()
                            .any(|n| {
                                n.parse::<f64>()
                                    .ok()
                                    .is_none_or(|value| !value.is_finite() || value <= 0.0)
                            })
                    {
                        {
                            *invalid = true;
                            safe_cex_engine::startup::skipped_row(cx);
                        };
                        self.skipping_instruments.insert(m.inst_id.into());
                        return;
                    }
                    let contract_size = num::parse(m.ct_val);
                    let caps = [
                        m.max_iceberg_sz,
                        m.max_lmt_sz,
                        m.max_mkt_sz,
                        m.max_stop_sz,
                        m.max_trigger_sz,
                        m.max_twap_sz,
                    ];
                    if caps.iter().any(|cap| {
                        !cap.is_empty()
                            && cap
                                .parse::<f64>()
                                .ok()
                                .is_none_or(|value| !value.is_finite() || value <= 0.0)
                    }) {
                        {
                            *invalid = true;
                            safe_cex_engine::startup::skipped_row(cx);
                        };
                        self.skipping_instruments.insert(m.inst_id.into());
                        return;
                    }
                    let max = caps
                        .into_iter()
                        .filter(|cap| !cap.is_empty())
                        .map(num::parse)
                        .fold(f64::INFINITY, f64::min);
                    if max <= 0.0 || !max.is_finite() {
                        {
                            *invalid = true;
                            safe_cex_engine::startup::skipped_row(cx);
                        };
                        self.skipping_instruments.insert(m.inst_id.into());
                        return;
                    }
                    products.insert(
                        m.inst_id.into(),
                        Product {
                            kind: *kind,
                            underlying: underlying.into(),
                            settle_ccy: m.settle_ccy.into(),
                        },
                    );
                    rows.push(Market {
                        id: m.inst_id.into(),
                        symbol: if *kind == InstrumentType::Futures {
                            m.inst_id.replace('-', "")
                        } else {
                            m.inst_id
                                .strip_suffix("-SWAP")
                                .unwrap_or(m.inst_id)
                                .replace('-', "")
                        },
                        pretty_symbol: (*kind == InstrumentType::Futures)
                            .then(|| format!("{base}/{quote} XPERP")),
                        base: base.to_uppercase(),
                        quote: quote.to_uppercase(),
                        active: m.state == "live",
                        precision: Precision {
                            amount: num::parse(m.lot_sz),
                            price: num::parse(m.tick_sz),
                        },
                        limits: Limits {
                            amount: MinMax {
                                min: scaled(num::parse(m.min_sz), contract_size),
                                max,
                            },
                            leverage: MinMax {
                                min: 1.0,
                                max: num::parse(m.lever),
                            },
                            price: None,
                        },
                        contract_size: Some(contract_size),
                        is_inverse: Some(inverse),
                        is_expiring: None,
                        is_spot: None,
                        is_perpetual: None,
                        is_read_only: None,
                        isolated_only: None,
                        reduce_only_market: matches!(
                            kind,
                            InstrumentType::Swap | InstrumentType::Futures
                        ),
                        taker_fee: None,
                        maker_fee: None,
                    });
                }
                Err(_) => {
                    *invalid = true;
                    safe_cex_engine::startup::skipped_row(cx);
                    if let Ok(row) = serde_json::from_str::<wire::InstrumentId<'_>>(item)
                        && !row.inst_id.is_empty()
                    {
                        self.skipping_instruments.insert(row.inst_id.into());
                    }
                }
            },
            Pending::Tickers {
                kind,
                rows,
                invalid,
                unlisted,
                seeded,
                ..
            } => match serde_json::from_str::<wire::Prices<'_>>(item) {
                Ok(p) => {
                    if let Some(m) = cx.store.market_by_id(p.inst_id) {
                        if self.instrument_type(&m.id) != kind.as_str() {
                            return;
                        }
                        // Untraded rows carry blank quotes; seed unusable values as zero
                        // so the market keeps a row for live updates to patch.
                        if [
                            p.last,
                            p.open24h,
                            p.bid_px,
                            p.ask_px,
                            p.vol_ccy24h,
                            p.vol24h,
                        ]
                        .iter()
                        .any(|value| {
                            !value.is_empty()
                                && safe_cex_engine::startup::number_or_zero(value).is_none()
                        }) {
                            *seeded += 1;
                        }
                        let last = num::parse(p.last);
                        rows.push(Ticker {
                            id: m.id.clone(),
                            symbol: m.symbol.clone(),
                            bid: num::parse(p.bid_px),
                            ask: num::parse(p.ask_px),
                            last,
                            mark: last,
                            index: last,
                            percentage: percentage(p.last, p.open24h),
                            volume: num::parse(if self.is_spot() {
                                p.vol24h
                            } else {
                                p.vol_ccy24h
                            }),
                            quote_volume: if self.is_spot() {
                                num::parse(p.vol_ccy24h)
                            } else {
                                ContractValue::of(m).quote_volume(num::parse(p.vol24h), last)
                            },
                            ..Ticker::default()
                        });
                    } else if p.inst_id.is_empty() {
                        *invalid = true;
                        safe_cex_engine::startup::skipped_row(cx);
                    } else {
                        *unlisted = true;
                    }
                }
                Err(_) => {
                    *invalid = true;
                    safe_cex_engine::startup::skipped_row(cx);
                }
            },
            Pending::Candles {
                root,
                leg,
                rows,
                invalid,
                ..
            } => {
                if cx.validate_read_http_delivery(root, leg).is_err() {
                    return;
                }
                match serde_json::from_str::<Vec<&str>>(item)
                    .ok()
                    .and_then(|r| wire::candle(&r))
                {
                    Some(c) => rows.push(c),
                    None => *invalid = true,
                }
            }
        }
    }

    fn on_response(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending, response: Response<'_>) {
        if let Pending::Closed(read) = &pending
            && !read.valid_delivery(cx)
        {
            return;
        }
        if let Pending::GoneOrder(request) = pending {
            return Self::gone_order_response(cx, request, Some(response));
        }
        if let Pending::History(read) = &pending
            && !read.valid_delivery(cx)
        {
            return;
        }
        if let Pending::Account(account::Request::Config { context, .. }) = &pending {
            let current = cx.validate_background_read_http_delivery(context).is_ok();
            if !self.eea_authenticating(cx) || !current {
                let _ = cx.finish_http_context(context);
            }
            if !current {
                return;
            }
        }
        if let Pending::Account(account::Request::LeverageRefresh { context, .. }) = &pending {
            let delivered = cx.validate_background_read_http_delivery(context).is_ok();
            let _ = cx.finish_http_context(context);
            if !delivered {
                return;
            }
        }
        // An account-cycle page passes custody and generation before any codec,
        // publishes, then retires; a stale or unauthorized one only retires.
        let page = match &pending {
            Pending::Account(request) => request.page_context().cloned(),
            _ => None,
        };
        if let Pending::Account(request) = &pending
            && !self.account_delivery_current(cx, request)
        {
            account::retire(cx, page.as_ref());
            return;
        }
        let authentication_reply = response.status < 500 && !matches!(response.status, 418 | 429);
        if let Pending::Account(account::Request::Config { context, .. }) = &pending {
            if authentication_reply {
                if self.config_rejected(cx, response.body) {
                    let _ = cx.finish_http_context(context);
                    return;
                }
            } else {
                self.config_unanswered();
            }
        }
        if let Pending::Trade(request) = pending {
            self.trade_response(cx, request, response);
            return;
        }
        let pending = match pending {
            Pending::History(request) if request.is_lookup() => {
                self.history_lookup_response(cx, *request, response);
                return;
            }
            other => other,
        };
        if matches!(pending, Pending::Markets { .. } | Pending::Tickers { .. }) {
            let pause = safe_cex_engine::startup::rate_limit_pause_ms(&response, 10_000.0);
            self.discovery_paused_until = self.discovery_paused_until.max(cx.now + pause);
        }
        // Gate before the envelope; the Context retires after publication below.
        let discovery = discovery_context(&pending);
        if !discovery_delivered(cx, &pending) {
            Self::retire_discovery(cx, &pending);
            return;
        }
        if let Pending::Markets { kind, .. } = &pending {
            if authentication_reply {
                if self.catalogue_rejected(cx, *kind, response.body) {
                    Self::retire_discovery(cx, &pending);
                    return;
                }
            } else {
                self.catalogue_unanswered(*kind);
            }
        }
        if let Pending::Account(account::Request::Config { .. }) = &pending {
            self.account.config_pause_ms =
                safe_cex_engine::startup::rate_limit_pause_ms(&response, 10_000.0);
        }
        let result = if (200..300).contains(&response.status) {
            wire::envelope(response.body).map(|_| ())
        } else {
            Err(format!("OKX HTTP {}: {}", response.status, response.body))
        };
        if let Err(error) = result {
            if let Some(context) = &discovery {
                let _ = cx.finish_http_context(context);
            }
            // EEA's keyed catalogue is signed: a refused key is refused, not a retry.
            if matches!(pending, Pending::Markets { .. })
                && self.options.eea
                && self.credentials.is_some()
                && !self.eea_authenticating(cx)
                && let Some((code, msg)) = serde_json::from_str::<wire::Envelope<'_>>(response.body)
                    .ok()
                    .map(|e| (e.code.to_owned(), e.msg.to_owned()))
                && code != "50113"
                && let Some(kind) = account::rest_key_rejection(&code)
            {
                let refused = account::rejection("API key", &code, &msg, kind);
                self.reject_startup(cx, refused, kind == safe_cex_engine::ErrorKind::AuthInvalid);
                return;
            }
            if matches!(pending, Pending::Markets { .. } | Pending::Tickers { .. }) {
                self.public_failed(
                    cx,
                    matches!(pending, Pending::Markets { .. }),
                    discovery_error(&response),
                );
                return;
            }
            // Account reads take the table's kind from the reply itself.
            match pending {
                Pending::Account(request) => {
                    let error = match &request {
                        account::Request::Config { .. }
                            if self.eea_authenticating(cx) && !authentication_reply =>
                        {
                            // An unproven EEA config reply cannot authenticate its body.
                            // Retain HTTP rate/transport diagnosis instead of a key refusal.
                            safe_cex_engine::classify::read(
                                &trading::CODES,
                                safe_cex_engine::classify::Released::Response(&response),
                                None,
                                error,
                            )
                            .error
                        }
                        _ => account::read_error(&response, error),
                    };
                    self.account_failed(cx, request, error);
                }
                Pending::History(request) => {
                    self.history_refused(cx, *request, &response, error);
                }
                pending => self.request_failed(cx, pending, &error),
            }
            return;
        }
        match pending {
            Pending::SocketRefresh { .. } => (),
            Pending::Account(request) => {
                self.account_response(cx, request, response);
                account::retire(cx, page.as_ref());
                self.account_read_again(cx);
            }
            Pending::Trade(request) => self.trade_response(cx, request, response),
            Pending::GoneOrder(request) => Self::gone_order_response(cx, request, Some(response)),
            Pending::History(request) => self.history_response(cx, *request, response),
            Pending::Closed(request) => self.closed_response(cx, *request),
            Pending::Markets {
                kind,
                rows,
                products,
                invalid,
                scope_start,
                incomplete,
                partial,
                generation,
                ..
            } => 'settle: {
                let incomplete = incomplete || (invalid && rows.len() == scope_start);
                // Partiality belongs to this chain: a newer load never clears it.
                let partial = partial || invalid;
                if let Some(next) = self.next_instrument_type(kind) {
                    // The settled product retires before the next one is admitted.
                    if let Some(context) = &discovery {
                        let _ = cx.finish_http_context(context);
                    }
                    self.load_markets(cx, next, rows, products, incomplete, partial, generation);
                    break 'settle;
                }
                self.catalogue_incomplete = incomplete;
                let newest = generation == self.catalogue_generation;
                if rows.is_empty() && !cx.store.loaded().markets {
                    if let Some(context) = &discovery {
                        let _ = cx.finish_http_context(context);
                    }
                    self.public_failed(
                        cx,
                        true,
                        safe_cex_engine::VenueError::new("Empty OKX catalogue")
                            .kind(safe_cex_engine::ErrorKind::VenueUnavailable),
                    );
                    break 'settle;
                }
                // A partial catalogue commits so private reads start, and is re-read.
                if incomplete || partial {
                    self.public_failed(
                        cx,
                        true,
                        safe_cex_engine::VenueError::new("Incomplete OKX catalogue")
                            .kind(safe_cex_engine::ErrorKind::VenueUnavailable),
                    );
                } else if newest {
                    // A superseded chain must not cancel a newer chain's re-read.
                    self.startup.succeeded(cx, DiscoveryRead::Markets);
                }
                if rows.is_empty() && incomplete {
                    break 'settle;
                }
                let was_loaded = cx.store.loaded().markets;
                // The newest complete catalogue drops what OKX no longer lists (a
                // delisting); a superseded chain only adds and updates. An instrument
                // the account still holds a position or order in stays.
                let rows_listed: HashSet<String> = rows.iter().map(|row| row.id.clone()).collect();
                let listed = (newest && !incomplete && !partial).then_some(&rows_listed);
                let mut merged = cx.store.markets().to_vec();
                let mut dropped: HashSet<String> = HashSet::new();
                if let Some(listed) = &listed {
                    let store = &*cx.store;
                    merged.retain(|market| {
                        let kept = listed.contains(&market.id)
                            || store.positions().iter().any(|p| p.symbol == market.symbol)
                            || store.orders().iter().any(|o| o.symbol == market.symbol);
                        if !kept {
                            dropped.insert(market.symbol.clone());
                        }
                        kept
                    });
                }
                let removed = !dropped.is_empty();
                let mut added = false;
                for row in rows {
                    if let Some(old) = merged.iter_mut().find(|old| old.id == row.id) {
                        *old = row;
                    } else {
                        merged.push(row);
                        added = true;
                    }
                }
                cx.store.set_markets(merged);
                // A position on a market listed only now has no row yet.
                if cx.store.positions_outlisted() {
                    self.reread_positions(cx);
                }
                // A dropped market's last quote leaves with it.
                if cx
                    .store
                    .tickers()
                    .iter()
                    .any(|t| dropped.contains(&t.symbol))
                {
                    let tickers = cx
                        .store
                        .tickers()
                        .iter()
                        .filter(|t| !dropped.contains(&t.symbol))
                        .cloned()
                        .collect();
                    cx.store.set_tickers(tickers);
                }
                self.startup.ready(cx);
                let mut skipped = std::mem::take(&mut self.skipping_instruments);
                skipped.retain(|id| cx.store.market_by_id(id).is_none());
                self.skipped_instruments = skipped;
                let known: Vec<String> = self
                    .products
                    .keys()
                    .chain(self.underlying_products.keys())
                    .cloned()
                    .collect();
                self.products.extend(products);
                self.products
                    .retain(|id, _| cx.store.market_by_id(id).is_some());
                self.price_tickers = price_ticker_indexes(cx.store);
                self.underlying_products.clear();
                for market in cx.store.markets() {
                    if let Some(product) = self.products.get(&market.id) {
                        self.underlying_products
                            .entry(product.underlying.clone())
                            .or_default()
                            .push(market.id.clone());
                    }
                }
                let present = |id: &str| {
                    cx.store.market_by_id(id).is_some() || self.underlying_products.contains_key(id)
                };
                self.departed_instruments.retain(|id| !present(id));
                self.departed_instruments
                    .extend(known.into_iter().filter(|id| !present(id)));
                // A held instrument OKX omits keeps streaming; only what OKX refuses
                // retires. Its relisting, or its leaving the store, releases those.
                // A superseded chain's listing is stale and relists nothing.
                let refused_before = self.refused_public_topics.len();
                let relisted: HashSet<String> = if newest {
                    self.unlisted_instruments
                        .intersection(&rows_listed)
                        .cloned()
                        .collect()
                } else {
                    HashSet::new()
                };
                if let Some(listed) = listed {
                    self.unlisted_instruments = cx
                        .store
                        .markets()
                        .iter()
                        .filter(|market| !listed.contains(&market.id))
                        .map(|market| market.id.clone())
                        .collect();
                } else {
                    self.unlisted_instruments
                        .retain(|id| !relisted.contains(id));
                }
                let relisted_underlyings: HashSet<&str> = relisted
                    .iter()
                    .filter_map(|id| self.products.get(id))
                    .map(|product| product.underlying.as_str())
                    .collect();
                let underlying_products = &self.underlying_products;
                self.refused_public_topics.retain(|_, id| {
                    let kept =
                        cx.store.market_by_id(id).is_some() || underlying_products.contains_key(id);
                    kept && !relisted.contains(id) && !relisted_underlyings.contains(id.as_str())
                });
                let streams_changed = self.refused_public_topics.len() != refused_before;
                let authenticated = match self.finish_eea_config(cx) {
                    Some(Ok(())) => true,
                    Some(Err(())) => break 'settle,
                    None => false,
                };
                // A frame-fed engine loads public instrument metadata only.
                if cx.frame_fed() {
                } else if !was_loaded || authenticated {
                    self.ticker_seed(cx, false);
                    if !authenticated {
                        self.account_start(cx);
                    }
                } else if added || removed || streams_changed {
                    if added {
                        self.ticker_seed(cx, true);
                    }
                    if self.connections[PUBLIC]
                        .feed
                        .and_then(|f| cx.socket_epoch(f))
                        .is_some()
                    {
                        self.subscribe(cx, PUBLIC);
                    }
                    if self.connections[BUSINESS]
                        .feed
                        .and_then(|f| cx.socket_epoch(f))
                        .is_some()
                    {
                        self.subscribe(cx, BUSINESS);
                    }
                }
            }
            Pending::Tickers {
                kind,
                rows,
                invalid,
                unlisted,
                scope_start,
                incomplete,
                seeded,
                ..
            } => 'settle: {
                // No row matched. That is a whole answer when the account lists no such market, as
                // an EU account with only X-Perps, asked for perpetual swaps.
                let unmatched = unlisted
                    && cx
                        .store
                        .markets()
                        .iter()
                        .any(|market| self.instrument_type(&market.id) == kind.as_str());
                let incomplete =
                    incomplete || ((invalid || unmatched) && rows.len() == scope_start);
                if let Some(next) = self.next_instrument_type(kind) {
                    if let Some(context) = &discovery {
                        let _ = cx.finish_http_context(context);
                    }
                    self.load_tickers(cx, next, rows, incomplete, seeded);
                    break 'settle;
                }
                if seeded > 0 {
                    cx.notice(
                        Level::Warn,
                        code::ROW_SKIPPED,
                        format!("OKX seeded {seeded} malformed ticker rows as zero"),
                    );
                }
                self.ticker_reading = false;
                let refresh = std::mem::take(&mut self.ticker_refresh_pending);
                if incomplete {
                    self.public_failed(
                        cx,
                        false,
                        safe_cex_engine::VenueError::new("Incomplete OKX tickers")
                            .kind(safe_cex_engine::ErrorKind::VenueUnavailable),
                    );
                } else {
                    self.startup.succeeded(cx, DiscoveryRead::Tickers);
                }
                if rows.is_empty() && incomplete {
                    if refresh {
                        self.ticker_seed(cx, false);
                    }
                    break 'settle;
                }
                let mut rows = rows;
                // The read has no mark or index, only its last price in their place.
                for row in &mut rows {
                    if let Some(old) = cx.store.ticker(&row.symbol) {
                        if self.marks.contains(&row.id) && old.mark > 0.0 {
                            row.mark = old.mark;
                        }
                        if self.indexes.contains(&row.id) && old.index > 0.0 {
                            row.index = old.index;
                        }
                    }
                }
                if incomplete || self.catalogue_incomplete || refresh {
                    for old in cx.store.tickers() {
                        if !rows.iter().any(|row| row.id == old.id) {
                            rows.push(old.clone());
                        }
                    }
                    self.live_tickers.overlay(cx.store, &mut rows);
                } else {
                    self.live_tickers.finish(cx.store, &mut rows);
                }
                cx.store.set_tickers(rows);
                self.startup.ready(cx);
                self.price_tickers = price_ticker_indexes(cx.store);
                self.account_prices(cx);
                if self.connections[PUBLIC].feed.is_none() {
                    self.ensure_feed(cx, PUBLIC);
                }
                if self.connections[BUSINESS].feed.is_none() {
                    self.ensure_feed(cx, BUSINESS);
                }
                if refresh {
                    self.ticker_seed(cx, false);
                }
            }
            Pending::Candles {
                root,
                leg,
                mut rows,
                invalid: false,
                mut read,
            } => {
                if cx.validate_read_http_delivery(&root, &leg).is_err() {
                    return;
                }
                if !read.historical && (rows.is_empty() || read.force_history) {
                    read.historical = true;
                    self.history_candles(cx, root, read);
                    return;
                }
                safe_cex_engine::model::sort_candles_by_time(&mut rows);
                let _ = match serde_json::to_string(&rows) {
                    Ok(data) => cx.done_context(&root, data),
                    Err(error) => cx.fail_context(&root, error.to_string()),
                };
            }
            other => self.on_request_failed(cx, other, "malformed OKX list item"),
        }
        if let Some(context) = &discovery {
            let _ = cx.finish_http_context(context);
        }
    }

    fn on_stream_malformed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        pending: Pending,
        status: u16,
        _headers: &str,
        error: &str,
    ) {
        if let Pending::Markets { kind, .. } = &pending {
            self.catalogue_unanswered(*kind);
        }
        if matches!(pending, Pending::Markets { .. } | Pending::Tickers { .. }) {
            Self::retire_discovery(cx, &pending);
            self.public_failed(
                cx,
                matches!(pending, Pending::Markets { .. }),
                safe_cex_engine::startup::public_response_error(status, None, None),
            );
        } else if let Pending::History(read) = pending {
            self.history_unanswered(cx, *read, history::unusable(status));
        } else {
            self.on_request_failed(cx, pending, error);
        }
    }
    fn on_stream_error(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        pending: Pending,
        response: Response<'_>,
    ) {
        if let Pending::Markets { kind, .. } = &pending {
            let authentication_reply =
                response.status < 500 && !matches!(response.status, 418 | 429);
            if authentication_reply {
                if self.catalogue_rejected(cx, *kind, response.body) {
                    Self::retire_discovery(cx, &pending);
                    return;
                }
            } else {
                self.catalogue_unanswered(*kind);
            }
        }
        if matches!(pending, Pending::Markets { .. } | Pending::Tickers { .. }) {
            let pause = safe_cex_engine::startup::rate_limit_pause_ms(&response, 10_000.0);
            self.discovery_paused_until = self.discovery_paused_until.max(cx.now + pause);
            Self::retire_discovery(cx, &pending);
            self.public_failed(
                cx,
                matches!(pending, Pending::Markets { .. }),
                discovery_error(&response),
            );
        } else {
            self.on_request_failed(
                cx,
                pending,
                &format!(
                    "response did not contain the expected list: {}",
                    response.body
                ),
            );
        }
    }
    fn on_sign_error(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        pending: Pending,
        error: safe_cex_engine::VenueError,
    ) {
        cx.with_startup_request_failure(pending, error, |cx, pending, error| match pending {
            Pending::Trade(request) => self.trade_sign_failed(cx, request, error),
            Pending::Closed(request) => Self::closed_sign_failed(cx, *request, error),
            Pending::Account(account::Request::Leverage { context, .. }) => {
                let _ = cx.fail_context(&context, error);
            }
            Pending::Candles { root, .. } => {
                let _ = cx.fail_context(&root, error);
            }
            Pending::History(read) => self.history_sign_failed(cx, *read, error),
            pending => self.on_request_failed(cx, pending, &error.message),
        });
    }

    fn read_root_retired(
        &mut self,
        owner: safe_cex_engine::request_context::Owner,
        _pending: Vec<Pending>,
    ) {
        self.retire_history(owner);
        self.retire_closed(owner);
        self.account.fresh_positions.retired(owner);
    }

    /// The managed leverage read keeps the engine's typed failure, e.g. Timeout.
    fn independent_write_plans() -> bool {
        true
    }

    fn independent_write_expired(
        &mut self,
        _cx: &Cx<'_, Pending>,
        owner: safe_cex_engine::request_context::Owner,
        error: safe_cex_engine::VenueError,
    ) -> safe_cex_engine::VenueError {
        self.independent_cleanup_expired(owner, error)
    }

    fn on_http_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        pending: Pending,
        error: safe_cex_engine::VenueError,
    ) {
        match pending {
            // A lost connection is tried once more; a read that used its 20 s, or never left, is not.
            Pending::History(read)
                if error.kind == Some(safe_cex_engine::ErrorKind::Network)
                    && error.outcome != Some(safe_cex_engine::Outcome::NotSent) =>
            {
                self.history_unanswered(cx, *read, error);
            }
            Pending::History(read) => self.history_failed(cx, *read, error),
            Pending::Closed(read) => Self::closed_http_failed(cx, *read, error),
            Pending::Account(account::Request::Leverage { context, .. }) => {
                let _ = cx.fail_context(&context, error);
            }
            pending => self.on_request_failed(cx, pending, &error.message),
        }
    }

    fn on_request_failed(&mut self, cx: &mut Cx<'_, Pending>, pending: Pending, error: &str) {
        // A failed discovery read retires first, then takes the native failure path.
        if matches!(pending, Pending::Markets { .. } | Pending::Tickers { .. }) {
            Self::retire_discovery(cx, &pending);
        }
        if let Pending::Markets { kind, .. } = &pending {
            self.catalogue_unanswered(*kind);
        }
        if let Pending::Account(account::Request::Config { context, .. }) = &pending {
            let _ = cx.finish_http_context(context);
            self.config_unanswered();
        }
        if let Pending::Account(account::Request::LeverageRefresh { context, .. }) = &pending {
            let _ = cx.finish_http_context(context);
        }
        self.request_failed(cx, pending, error);
    }

    fn on_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) {
        if self.order_subscription_timed_out(cx, timer) {
            return;
        }
        if self.retired_refresh_timer == Some(timer) {
            self.retired_refresh_timer = None;
            self.retired_refresh_at = Some(cx.now);
            self.load_catalogue(cx);
            return;
        }
        if let Some(read) = self.startup.on_timer(timer) {
            if read == DiscoveryRead::Markets && cx.store.loaded().markets {
                self.load_catalogue(cx);
            } else if read == DiscoveryRead::Markets {
                self.start(cx);
            } else if !cx.frame_fed() {
                self.ticker_seed(cx, false);
            }
            return;
        }
        if self.history_timer(cx, timer) || self.closed_timer(cx, timer) {
            return;
        }
        self.account_timer(cx, timer);
    }

    fn on_venue_action(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        action: safe_cex_engine::VenueAction,
    ) {
        if self.is_spot() {
            safe_cex_engine::unsupported_venue_action(cx, command);
            return;
        }
        match action {
            safe_cex_engine::VenueAction::ReadPositions => self.read_positions(cx),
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
            _ => safe_cex_engine::unsupported_venue_action(cx, command),
        }
    }

    fn on_command(&mut self, cx: &mut Cx<'_, Pending>, command: Command) {
        match command {
            Command::SubscribeOrderBook { symbol } => {
                let state = self.books.entry(symbol.clone()).or_default();
                state.subscribers += 1;
                if state.subscribers == 1
                    && let Some(m) = cx.store.market(&symbol)
                {
                    let id = m.id.clone();
                    self.topics(cx, PUBLIC, "subscribe", &[Topic::instrument("books", &id)]);
                }
            }
            Command::UnsubscribeOrderBook { symbol } => {
                if let Some(state) = self.books.get_mut(&symbol) {
                    state.subscribers = state.subscribers.saturating_sub(1);
                    if state.subscribers > 0 {
                        return;
                    }
                }
                self.books.remove(&symbol);
                if let Some(m) = cx.store.market(&symbol) {
                    let id = m.id.clone();
                    self.topics(
                        cx,
                        PUBLIC,
                        "unsubscribe",
                        &[Topic::instrument("books", &id)],
                    );
                }
            }
            Command::SubscribeCandles { symbol, interval } => {
                let Some(bar) = bar(interval) else {
                    cx.notice(
                        Level::Error,
                        code::COMMAND_UNSUPPORTED,
                        interval.unsupported("OKX"),
                    );
                    return;
                };
                let count = self.candles.entry((symbol.clone(), interval)).or_default();
                *count += 1;
                if *count == 1
                    && let Some(m) = cx.store.market(&symbol)
                {
                    let id = m.id.clone();
                    let name = format!("candle{bar}");
                    self.topics(cx, BUSINESS, "subscribe", &[Topic::instrument(&name, &id)]);
                }
            }
            Command::UnsubscribeCandles { symbol, interval } => {
                if let Some(count) = self.candles.get_mut(&(symbol.clone(), interval)) {
                    *count = count.saturating_sub(1);
                    if *count > 0 {
                        return;
                    }
                }
                self.candles.remove(&(symbol.clone(), interval));
                if let Some(m) = cx.store.market(&symbol)
                    && let Some(bar) = bar(interval)
                {
                    let id = m.id.clone();
                    let name = format!("candle{bar}");
                    self.topics(
                        cx,
                        BUSINESS,
                        "unsubscribe",
                        &[Topic::instrument(&name, &id)],
                    );
                }
            }
            Command::FetchCandles {
                command: _,
                symbol,
                interval,
                limit,
                from_ms,
                to_ms,
            } => {
                // A rejected admission already published the command's typed failure.
                let Ok(root) = cx.admit_http_command(candle_policy()) else {
                    return;
                };
                let Some(m) = cx.store.market(&symbol) else {
                    let _ = cx.done_context(&root, "[]".into());
                    return;
                };
                if [from_ms, to_ms]
                    .into_iter()
                    .flatten()
                    .any(|v| !v.is_finite())
                {
                    let _ = cx.fail_context(&root, "invalid candle time bounds");
                    return;
                }
                let explicit_limit = limit.filter(|n| *n > 0);
                let limit = explicit_limit.unwrap_or(300).min(300);
                let end = to_ms.unwrap_or(cx.protocol_now());
                let Some(default_start) = subtract_bars(end, interval, limit) else {
                    let _ = cx.fail_context(&root, interval.unsupported("OKX"));
                    return;
                };
                let before = if explicit_limit.is_none() {
                    from_ms.unwrap_or(default_start)
                } else {
                    default_start
                };
                if before > end {
                    let _ = cx.fail_context(&root, "invalid candle time bounds");
                    return;
                }
                let read = CandleRead {
                    instrument: m.id.clone(),
                    interval,
                    limit,
                    before,
                    after: end,
                    historical: false,
                    force_history: to_ms.is_some_and(|to| {
                        subtract_bars(cx.protocol_now(), interval, 1440)
                            .is_some_and(|oldest| to < oldest)
                    }),
                };
                self.send_candles(cx, root.clone(), root, read);
            }
            Command::Query { command, query } => self.start_query(cx, command, query),
            other => self.trade_command(cx, other),
        }
    }

    fn book(&self, symbol: &str) -> Option<&Book> {
        self.books
            .get(symbol)
            .filter(|b| b.sequence.is_some())
            .map(|b| &b.book)
    }
    fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
        Box::new(self.books.iter().map(|(s, b)| (s.as_str(), &b.book)))
    }
}

/// Public candle reads: one physical attempt per leg inside one 20 s command budget.
fn candle_policy() -> Policy {
    Policy {
        operation: Operation::Read,
        credential: None,
        timeout_ms: 20_000,
        pacing: None,
        retry: RetryPolicy::Never,
    }
}

impl Okx {
    /// Whether the ticker row holds `source`'s own price. The REST seed fills mark and index
    /// with the last price until their channels deliver.
    fn price_delivered(&self, id: &str, source: safe_cex_engine::model::StopTriggerType) -> bool {
        use safe_cex_engine::model::StopTriggerType;
        match source {
            StopTriggerType::MarkPrice => self.marks.contains(id),
            StopTriggerType::IndexPrice => self.indexes.contains(id),
            StopTriggerType::LastPrice => true,
        }
    }
}

fn price_ticker_indexes(store: &safe_cex_engine::Store) -> HashMap<String, Option<u32>> {
    // Match Store's last duplicate symbol lookup, independently of either table's order.
    let symbols: HashMap<&str, u32> = store
        .tickers()
        .iter()
        .enumerate()
        .map(|(index, ticker)| (ticker.symbol.as_str(), index as u32))
        .collect();
    store
        .markets()
        .iter()
        .map(|market| {
            (
                market.id.clone(),
                symbols.get(market.symbol.as_str()).copied(),
            )
        })
        .collect()
}

#[derive(serde::Serialize)]
struct Topic<'a> {
    channel: &'a str,
    #[serde(rename = "instId", skip_serializing_if = "Option::is_none")]
    inst_id: Option<&'a str>,
    #[serde(rename = "instType", skip_serializing_if = "Option::is_none")]
    inst_type: Option<&'a str>,
}
impl<'a> Topic<'a> {
    fn instrument(channel: &'a str, id: &'a str) -> Self {
        Self {
            channel,
            inst_id: Some(id),
            inst_type: None,
        }
    }
}

const BARS: [(Interval, &str); 14] = [
    (Interval::S1, "1s"),
    (Interval::M1, "1m"),
    (Interval::M3, "3m"),
    (Interval::M5, "5m"),
    (Interval::M15, "15m"),
    (Interval::M30, "30m"),
    (Interval::H1, "1H"),
    (Interval::H2, "2H"),
    (Interval::H4, "4H"),
    (Interval::H6, "6H"),
    (Interval::H12, "12H"),
    (Interval::D1, "1D"),
    (Interval::W1, "1W"),
    (Interval::Mo1, "1Mutc"),
];
fn bar(interval: Interval) -> Option<&'static str> {
    BARS.iter()
        .find(|(i, _)| *i == interval)
        .map(|(_, bar)| *bar)
}
fn interval_for_bar(value: &str) -> Option<Interval> {
    BARS.iter().find(|(_, bar)| *bar == value).map(|(i, _)| *i)
}
fn percentage(last: &str, open: &str) -> f64 {
    match last.parse::<f64>() {
        Ok(last) if last.is_finite() => change(last, num::parse(open)),
        _ => 0.0,
    }
}
/// The 24h change in percent from a finite last price; 0 without an open.
fn change(last: f64, open: f64) -> f64 {
    if open != 0.0 {
        usd((last - open) / open * 100.0)
    } else {
        0.0
    }
}
/// What one derivative contract is worth: coins when linear, quote currency when inverse.
#[derive(Clone, Copy)]
struct ContractValue {
    size: f64,
    inverse: bool,
}
impl ContractValue {
    fn of(market: &Market) -> Self {
        Self {
            size: market.contract_size.unwrap_or(1.0),
            inverse: market.is_inverse == Some(true),
        }
    }
    /// OKX sends no quote volume for derivatives. Its coin volume (`volCcy24h`) loses the
    /// fractions of a coin on X-Perps, so the value comes from the contract count.
    fn quote_volume(self, contracts: f64, last: f64) -> f64 {
        let value = contracts * self.size;
        if self.inverse { value } else { value * last }
    }
}
/// What `str::parse::<f64>` accepts as finite, valued exactly as `num::parse`.
fn strict_decimal(text: &str) -> Option<f64> {
    (text.trim().len() == text.len())
        .then(|| num::parse_decimal(text))
        .flatten()
}
/// A public price channel, decided once per message rather than per row.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PriceChannel {
    Tickers,
    Mark,
    Index,
    OpenInterest,
    Funding,
    Other,
}
impl PriceChannel {
    fn of(channel: &str) -> Self {
        match channel {
            "tickers" => Self::Tickers,
            "mark-price" => Self::Mark,
            "index-tickers" => Self::Index,
            "open-interest" => Self::OpenInterest,
            "funding-rate" => Self::Funding,
            _ => Self::Other,
        }
    }
}
fn usd(value: f64) -> f64 {
    num::round_half_up(value * 100.0) / 100.0
}
fn scaled(value: f64, factor: f64) -> f64 {
    let digits = num::decimals(value) + num::decimals(factor);
    let scale = 10f64.powi(digits.min(15) as i32);
    (value * factor * scale).round() / scale
}

impl CandleRead {
    fn path(&self) -> String {
        let endpoint = if self.historical {
            "history-candles"
        } else {
            "candles"
        };
        format!(
            "/api/v5/market/{endpoint}?instId={}&bar={}&limit={}&before={}&after={}",
            self.instrument,
            bar(self.interval).unwrap_or_default(),
            if self.historical {
                self.limit.min(100)
            } else {
                self.limit
            },
            num::format(self.before),
            num::format(self.after)
        )
    }
}

fn subtract_bars(end: f64, interval: Interval, count: u32) -> Option<f64> {
    bar(interval)?;
    let duration = match interval {
        Interval::Mo1 => {
            return Some(safe_cex_engine::time::sub_months(end.floor() as i64, count) as f64);
        }
        _ => interval.ms(),
    };
    Some(end - duration * f64::from(count))
}

#[cfg(test)]
mod price_parse_tests {
    use super::*;

    /// The one-pass parse keeps the old two-pass contract: reject exactly what
    /// `str::parse::<f64>` rejects or reads as non-finite, else `num::parse`'s value.
    #[test]
    fn strict_decimal_matches_validate_then_parse() {
        let long = "1234567890.123456789";
        for text in [
            "1",
            "0",
            "-0",
            "+5",
            ".5",
            "5.",
            "-.5",
            "00012",
            "65000.1",
            "1e5",
            "1E-3",
            long,
            "0.000000000000001",
            "123456789012345",
            "1234567890123456",
            " 1",
            "1 ",
            "\u{a0}1",
            "1.2.3",
            "-",
            ".",
            "+",
            "inf",
            "-inf",
            "infinity",
            "NaN",
            "1e400",
            "0x10",
            "1_000",
            "\u{ff11}",
            "--1",
            "1-",
            "e5",
        ] {
            let valid = text.parse::<f64>().is_ok_and(f64::is_finite);
            let parsed = strict_decimal(text);
            assert_eq!(parsed.is_some(), valid, "{text:?}");
            if let Some(value) = parsed {
                assert_eq!(value.to_bits(), num::parse(text).to_bits(), "{text:?}");
                assert_eq!(
                    value.to_bits(),
                    text.parse::<f64>().unwrap().to_bits(),
                    "{text:?}"
                );
            }
        }
    }

    #[test]
    fn change_matches_the_string_percentage() {
        for (last, open) in [
            ("101", "100"),
            ("99.5", "100"),
            ("1", "0"),
            ("2", ""),
            ("0", "3"),
        ] {
            let last_value = last.parse::<f64>().unwrap();
            assert_eq!(
                change(last_value, num::parse(open)).to_bits(),
                percentage(last, open).to_bits(),
                "{last} {open}"
            );
        }
    }
}

#[cfg(test)]
extern crate self as safe_cex_venue_okx;
#[cfg(test)]
#[allow(dead_code)]
#[path = "../tests/support/mod.rs"]
mod freshness_test_support;
#[cfg(test)]
mod order_freshness_tests;
#[cfg(test)]
mod swap_refusal_tests;

#[cfg(test)]
mod price_index_tests {
    use super::*;
    use safe_cex_engine::{Action, Engine, Event};

    const MARKET: &str = r#"{"instId":"BTC-USDT-SWAP","instType":"SWAP","ctType":"linear","ctVal":"0.01","ctValCcy":"BTC","settleCcy":"USDT","lotSz":"0.01","tickSz":"0.1","minSz":"0.01","maxIcebergSz":"1000","maxLmtSz":"1000","maxMktSz":"1000","maxStopSz":"1000","maxTriggerSz":"1000","maxTwapSz":"1000","lever":"100"}"#;
    fn request(e: &mut Engine<Okx>) -> safe_cex_engine::HttpRequest {
        safe_cex_engine::test_support::prepared_actions(e, 1.0)
            .into_iter()
            .find_map(|a| match a {
                Action::Http(r) => Some(r),
                _ => None,
            })
            .expect("seed request")
    }
    fn reply(e: &mut Engine<Okx>, request: safe_cex_engine::HttpRequest, rows: &str) {
        e.handle(
            1.0,
            Event::HttpResponse {
                request: request.id,
                response: Response {
                    status: 200,
                    headers: "",
                    body: &format!(r#"{{"code":"0","data":[{rows}]}}"#),
                },
            },
        );
    }
    fn engine() -> Engine<Okx> {
        safe_cex_engine::test_support::seeded_engine(Okx::new(Options {
            public_data_only: true,
            ..Options::default()
        }))
    }

    #[test]
    fn successful_catalog_and_ticker_commits_each_rebuild_price_identity() {
        let mut e = engine();
        e.store_mut().set_tickers(vec![
            Ticker {
                symbol: "OTHER".into(),
                ..Ticker::default()
            },
            Ticker {
                symbol: "BTCUSDT".into(),
                ..Ticker::default()
            },
        ]);
        e.start(0.0);
        let r = request(&mut e);
        reply(&mut e, r, MARKET);
        assert_eq!(e.venue().price_tickers.get("BTC-USDT-SWAP"), Some(&Some(1)));
        let r = request(&mut e);
        reply(
            &mut e,
            r,
            r#"{"instId":"BTC-USDT-SWAP","bidPx":"1","askPx":"3","last":"2","open24h":"1","volCcy24h":"4","vol24h":"5"}"#,
        );
        assert_eq!(e.venue().price_tickers.get("BTC-USDT-SWAP"), Some(&Some(0)));
    }

    #[test]
    fn live_prices_after_the_seed_never_create_tickers_the_rest_read_omitted() {
        let mut e = engine();
        e.start(0.0);
        let r = request(&mut e);
        reply(&mut e, r, MARKET);
        let r = request(&mut e);
        reply(&mut e, r, "");
        assert_eq!(e.venue().price_tickers.get("BTC-USDT-SWAP"), Some(&None));
        let socket = e
            .drain_actions()
            .find_map(|a| match a {
                Action::WsConnect { socket, url, .. } if url.ends_with("/public") => Some(socket),
                _ => None,
            })
            .unwrap();
        e.handle(2.0, Event::WsOpened { socket });
        for _ in 0..2 {
            e.handle(3.0, Event::WsMessage { socket, text: r#"{"arg":{"channel":"mark-price"},"data":[{"instId":"BTC-USDT-SWAP","markPx":"2"},{"instId":"UNKNOWN-SWAP","markPx":"3"}]}"# });
            e.handle(3.0, Event::WsMessage { socket, text: r#"{"arg":{"channel":"index-tickers"},"data":[{"instId":"BTC-USDT","idxPx":"4"},{"instId":"UNKNOWN","idxPx":"5"}]}"# });
        }
        assert_eq!(e.venue().marks.len(), 1);
        assert_eq!(e.venue().indexes.len(), 1);
        assert!(e.venue().marks.contains("BTC-USDT-SWAP"));
        assert!(e.venue().indexes.contains("BTC-USDT-SWAP"));
        // TS updates only REST-seeded tickers (gate: CRMLUSDT, MPUSDT index-only rows).
        assert!(e.store().tickers().is_empty());
        assert_eq!(e.venue().price_tickers.get("BTC-USDT-SWAP"), Some(&None));
    }

    #[test]
    fn index_fan_out_after_a_partial_seed_updates_only_rest_listed_tickers() {
        let eth = MARKET.replace("BTC", "ETH");
        let mut e = engine();
        e.start(0.0);
        let r = request(&mut e);
        reply(&mut e, r, &format!("{MARKET},{eth}"));
        let r = request(&mut e);
        reply(
            &mut e,
            r,
            r#"{"instId":"BTC-USDT-SWAP","bidPx":"1","askPx":"3","last":"2","open24h":"1","volCcy24h":"4","vol24h":"5"}"#,
        );
        let socket = e
            .drain_actions()
            .find_map(|a| match a {
                Action::WsConnect { socket, url, .. } if url.ends_with("/public") => Some(socket),
                _ => None,
            })
            .unwrap();
        e.handle(2.0, Event::WsOpened { socket });
        e.handle(3.0, Event::WsMessage { socket, text: r#"{"arg":{"channel":"index-tickers"},"data":[{"instId":"BTC-USDT","idxPx":"4"},{"instId":"ETH-USDT","idxPx":"39.02"}]}"# });
        e.handle(3.0, Event::WsMessage { socket, text: r#"{"arg":{"channel":"mark-price"},"data":[{"instId":"ETH-USDT-SWAP","markPx":"39"}]}"# });
        assert_eq!(e.store().tickers().len(), 1);
        assert_eq!(e.store().ticker("BTCUSDT").unwrap().index, 4.);
        assert!(e.store().ticker("ETHUSDT").is_none());
        assert_eq!(e.venue().price_tickers.get("ETH-USDT-SWAP"), Some(&None));
    }

    #[test]
    fn incomplete_or_failed_catalog_does_not_publish_staged_price_identity() {
        let mut e = engine();
        e.start(0.0);
        let r = request(&mut e);
        e.handle(
            1.0,
            Event::HttpStart {
                request: r.id,
                status: 200,
                headers: "",
            },
        );
        let chunk = format!(r#"{{"code":"50113","data":[{MARKET},"#);
        e.handle(
            2.0,
            Event::HttpChunk {
                request: r.id,
                data: chunk.as_bytes(),
            },
        );
        assert!(e.venue().price_tickers.is_empty());
        assert!(e.store().markets().is_empty());
        e.handle(
            3.0,
            Event::HttpChunk {
                request: r.id,
                data: b"{}]}",
            },
        );
        e.handle(4.0, Event::HttpEnd { request: r.id });
        assert!(e.venue().price_tickers.is_empty());
        assert!(e.store().markets().is_empty());
    }
}
