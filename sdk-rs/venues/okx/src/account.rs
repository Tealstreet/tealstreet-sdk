//! Private streams and atomic REST reconciliation, guarded against newer pushes.
use crate::wire::*;
use crate::{Okx, Pending, scaled, usd};
use safe_cex_engine::ControlFrame;
use safe_cex_engine::Level;
use safe_cex_engine::coverage::SnapshotBuilder;
use safe_cex_engine::credential_selection::SlotPolicy;
use safe_cex_engine::log::code;
use safe_cex_engine::model::*;
use safe_cex_engine::refused_trigger::TriggerRefusal;
use safe_cex_engine::request_context::{
    Context, Credential, Operation, Policy, RetryPolicy, Scope,
};
use safe_cex_engine::selected_read::{
    BackgroundReadError, ReadPolicy, ReadRequest, ReadRole, SelectedRead,
};
use safe_cex_engine::{Cx, ErrorKind, Fill, Method, Response, TimerId, VenueError, json, num};
use std::collections::{HashMap, HashSet};

pub const PRIVATE: usize = 1;
const CONFIG_POLL_MS: f64 = 30_000.0;
pub(crate) const ORDER_KINDS: [&str; 5] = ["", "oco", "conditional", "trigger", "move_order_stop"];
const SKIP_LOG_LIMIT: usize = 4_096;
/// Store-id suffixes one native order row may expand into.
const ORDER_SUFFIXES: [&str; 4] = ["", "_sl", "_tp", "_tsl"];
/// The open-order census's read-cover scope: one census reads the whole account.
const ORDERS_SCOPE: &str = "orders";
/// A census the stream outran is read again no sooner than this after it began.
const CENSUS_FOLLOW_UP_MS: f64 = 2_000.0;
const AMEND_CENSUS_MS: f64 = 250.0;
const AMEND_CONFIRM_MS: f64 = 2_000.0;

// Match the SDK's decimal arithmetic without reducing native coin precision.
fn decimal_result(a: f64, b: f64, result: f64) -> f64 {
    let factor = 10f64.powi(num::decimals(a).max(num::decimals(b)) as i32);
    let scaled = result * factor;
    let floor = scaled.floor();
    // Adding 0.5 first can change an already-integral f64 above 2^52.
    let rounded = if scaled - floor < 0.5 {
        floor
    } else {
        floor + 1.0
    };
    rounded / factor
}

fn add(a: f64, b: f64) -> f64 {
    decimal_result(a, b, a + b)
}

fn subtract(a: f64, b: f64) -> f64 {
    decimal_result(a, b, a - b)
}

fn reserve_leverage(value: &str) -> f64 {
    // Unproven leverage must reserve the full notional; infinity would erase it.
    value
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite())
        .unwrap_or(1.0)
        .max(1.0)
}

/// What a list row that failed to decode still says about its identity.
#[derive(serde::Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct RowIdentity {
    #[serde(deserialize_with = "lenient")]
    pub(crate) inst_id: String,
    #[serde(deserialize_with = "lenient")]
    inst_type: String,
    #[serde(deserialize_with = "lenient")]
    pub(crate) ord_id: String,
    #[serde(deserialize_with = "lenient")]
    pub(crate) algo_id: String,
    #[serde(deserialize_with = "lenient")]
    pub(crate) state: String,
    #[serde(deserialize_with = "lenient")]
    pub(crate) ord_type: String,
    #[serde(deserialize_with = "lenient")]
    pub(crate) td_mode: String,
}

/// A string field, or empty when it holds anything else; one bad field keeps the rest.
fn lenient<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    use serde::Deserialize;
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Field<'a> {
        Text(#[serde(borrow)] std::borrow::Cow<'a, str>),
        Other(serde::de::IgnoredAny),
    }
    Ok(match Field::deserialize(d)? {
        Field::Text(text) => text.into_owned(),
        Field::Other(_) => String::new(),
    })
}

/// `after` pages by the id its endpoint lists: a triggered order on orders-pending
/// also carries its parent algoId, which is not a position in that list.
pub(crate) fn page_cursor<'a>(kind: usize, ord_id: &'a str, algo_id: &'a str) -> &'a str {
    if kind == 0 || algo_id.is_empty() {
        ord_id
    } else {
        algo_id
    }
}

pub(crate) fn terminal_state(state: &str) -> bool {
    matches!(
        state,
        "filled" | "canceled" | "mmp_canceled" | "order_failed" | "partially_failed" | "effective"
    )
}

/// An order's leverage and margin currency, and for an order of ours the margin mode it names.
type OrderMargin = (f64, String, Option<MarginType>);

#[derive(Default)]
pub struct OrderMetadata {
    margins: HashMap<String, OrderMargin>,
    algos: HashMap<String, crate::trading::ObservedAlgo>,
}

pub enum Request {
    Config {
        context: Context,
        mode_version: u64,
    },
    Leverage {
        context: Context,
        symbol: String,
        inst_id: String,
        version: u64,
    },
    /// A data source's background re-read of a symbol's leverage after a
    /// frame-fed engine changed it (`refresh_settings`); it answers no command.
    LeverageRefresh {
        context: Context,
        symbol: String,
        inst_id: String,
        version: u64,
    },
    SpotBalance {
        context: Option<Context>,
        rows: Option<crate::spot::BalanceRows>,
        invalid: bool,
    },
    Balance {
        /// This physical page's Background Read, set once admitted.
        context: Option<Context>,
        generation: u64,
        version: u64,
        equity: SnapshotBuilder<String, (String, f64)>,
        risk_rows: usize,
        invalid: bool,
    },
    Positions {
        context: Option<Context>,
        generation: u64,
        version: u64,
        product: usize,
        rows: SnapshotBuilder<String, (Position, RiskValues)>,
        invalid: bool,
        unlisted: Vec<String>,
    },
    Orders {
        context: Option<Context>,
        generation: u64,
        version: u64,
        /// The order-uncertainty epoch when this census began: its pages run
        /// under separate contexts, so it releases only what its first page saw.
        epoch: u64,
        kind: usize,
        product: usize,
        rows: SnapshotBuilder<String, Order>,
        metadata: Box<OrderMetadata>,
        page_count: usize,
        cursor: String,
        cursors: HashSet<String>,
        invalid: bool,
        /// The earliest release among this census's pages so far.
        read: Option<safe_cex_engine::order_read_cover::OrderReadMark>,
        /// A page answered outside a read: the census proves no cover.
        read_lost: bool,
        started: f64,
    },
}

impl Request {
    /// The physical account-cycle page's Background Read, once admitted.
    pub(crate) fn page_context(&self) -> Option<&Context> {
        match self {
            Self::Balance { context, .. }
            | Self::SpotBalance { context, .. }
            | Self::Positions { context, .. }
            | Self::Orders { context, .. } => context.as_ref(),
            Self::Config { .. } | Self::Leverage { .. } | Self::LeverageRefresh { .. } => None,
        }
    }

    /// An account-cycle page decodes and publishes only its own exact delivery;
    /// without an admitted Context it has no authority (fail closed).
    fn delivered(&self, cx: &Cx<'_, Pending>) -> bool {
        match self {
            Self::Balance { context, .. }
            | Self::SpotBalance { context, .. }
            | Self::Positions { context, .. }
            | Self::Orders { context, .. } => context
                .as_ref()
                .is_some_and(|context| cx.validate_background_read_http_delivery(context).is_ok()),
            Self::Config { .. } | Self::Leverage { .. } | Self::LeverageRefresh { .. } => true,
        }
    }

    fn with_context(mut self, admitted: Context) -> Self {
        if let Self::Balance { context, .. }
        | Self::SpotBalance { context, .. }
        | Self::Positions { context, .. }
        | Self::Orders { context, .. } = &mut self
        {
            *context = Some(admitted);
        }
        self
    }
}

/// Retiring an already-settled page is a no-op.
pub(crate) fn retire(cx: &mut Cx<'_, Pending>, context: Option<&Context>) {
    if let Some(context) = context {
        let _ = cx.finish_http_context(context);
    }
}

#[derive(Clone, Default)]
pub struct RiskValues {
    imr: f64,
    upl: f64,
    currency: String,
    native_imr: f64,
    native_upl: f64,
}
/// The pages so far of one push that lists every position of an instrument type.
struct PositionPages {
    inst_type: String,
    next: u64,
    named: HashSet<String>,
}
struct Join {
    generation: u64,
    /// `positions_heard` when the read was asked for.
    positions_heard: u64,
    /// Owned rows on a market the catalogue does not list.
    unlisted: Vec<String>,
    positions: Option<SnapshotBuilder<String, (Position, RiskValues)>>,
    equity: Option<SnapshotBuilder<String, (String, f64)>>,
    position_version: u64,
    balance_version: u64,
}

// Keep the original read authority until market-dependent settings can apply.
struct EarlyConfig {
    context: Context,
    mode_version: u64,
    hedged: bool,
    level: Option<u8>,
}

#[derive(Default)]
struct SignatureStreak {
    credential: Option<Credential>,
    refusals: u8,
}

fn startup_key_refusal(
    body: &str,
    credential: Option<Credential>,
    streak: &mut SignatureStreak,
    which: &str,
) -> Option<VenueError> {
    if streak.credential != credential {
        streak.credential = credential;
        streak.refusals = 0;
    }
    let envelope = serde_json::from_str::<Envelope<'_>>(body).ok();
    if envelope.as_ref().is_some_and(|e| e.code == "50113") {
        streak.refusals = streak.refusals.saturating_add(1);
    } else {
        streak.refusals = 0;
    }
    let envelope = envelope?;
    let kind = rest_key_rejection(envelope.code)?;
    if envelope.code == "50113" && streak.refusals < 2 {
        return None;
    }
    Some(rejection(which, envelope.code, envelope.msg, kind))
}

#[derive(Default)]
pub struct AccountState {
    pub ready: bool,
    configured: bool,
    config_in_flight: bool,
    /// The first config without a position mode was reported; later reads stay quiet.
    pos_mode_noted: bool,
    config_read_at: f64,
    pub mode_version: u64,
    pub leverage_versions: HashMap<String, u64>,
    skipped_instruments_logged: HashSet<String>,
    unlisted_logged: HashSet<String>,
    /// `position:`/`order:`/`coin:` + identity (empty when unreadable) of skips already logged.
    skip_logged: HashSet<String>,
    /// Symbols of this census's rejected rows that could be an uncertain write:
    /// no stored copy proves them older. Empty text: the row names no market.
    census_unproven: Vec<String>,
    /// Working orders this census listed but could not read: their notices stay up.
    census_unreadable: Vec<String>,
    /// The symbol of every row this census could not read. Empty text: it names no market or order.
    census_held: Vec<String>,
    /// Working orders the stream reported unreadable, with their observation number and symbol: a
    /// census started before it cannot prove them gone.
    stream_unreadable: HashMap<String, (u64, String)>,
    /// Counts stream observations of unreadable orders; a census covers those up to its start.
    unreadable_observations: u64,
    census_observed_through: u64,
    /// OKX acctLv (1 spot, 2 spot and futures, 3 multi-currency, 4 portfolio); 0 until read.
    pub account_level: u8,
    pub revision: u64,
    position_versions: HashMap<String, u64>,
    /// Counts position pushes and stream losses. A read asked for before the latest cannot
    /// prove the list by itself.
    pub(crate) positions_heard: u64,
    positions_live: bool,
    positions_pages: Option<PositionPages>,
    order_versions: HashMap<String, (u64, f64, bool)>,
    balance_version: u64,
    join: Option<Join>,
    read_again: bool,
    generation: u64,
    orders_in_flight: bool,
    source_orders_owed: bool,
    orders_generation: u64,
    risk: HashMap<String, RiskValues>,
    /// Open positions whose ID the listed one in the other margin mode has (TEAL-1317).
    second: HashMap<String, (Position, RiskValues)>,
    order_leverage: HashMap<String, OrderMargin>,
    equity: Vec<(String, f64)>,
    total_equity: Option<f64>,
    /// A currency row was rejected: retained stale equity cannot be summed with fresh rows.
    aggregate_held: bool,
    equity_loaded: bool,
    valuation_pending: bool,
    fills: HashMap<String, f64>,
    tick: Option<TimerId>,
    retry: Option<TimerId>,
    /// Backs off the config read that gates startup; transient failures never end it.
    startup: safe_cex_engine::startup::Backoff<()>,
    /// Pause the latest 418/429 config answer asked for; a transport loss has none.
    pub(crate) config_pause_ms: f64,
    /// Consecutive 50113 answers to the config read; two in a row reject the key.
    signature_rejections: SignatureStreak,
    catalogue_rejections: [SignatureStreak; 2],
    early_config: Option<EarlyConfig>,
    pub startup_rejected: bool,
    pub(crate) fresh_positions: safe_cex_engine::fresh_positions::FreshPositions,
    fresh_positions_timer: Option<TimerId>,
    /// A stream frame left the position list unproven, so it is read again.
    positions_reread: Option<TimerId>,
    census_follow_up: Option<TimerId>,
    unproven_census_streak: u8,
    /// The census an amend burst asks for 250 ms after its last ack (TEAL-226).
    amend_census: Option<TimerId>,
    /// One confirming census 2 s after the burst's last ack, past a lagging replica.
    amend_confirm: Option<TimerId>,
}
impl AccountState {
    pub(crate) fn second_rows(&self) -> Vec<safe_cex_engine::model::SecondPosition> {
        let second = self.second.values().map(|(p, _)| p);
        let mut rows: Vec<_> = second
            .map(|p| safe_cex_engine::model::SecondPosition {
                id: p.id.clone(),
                symbol: p.symbol.clone(),
                side: p.side,
                margin_type: p.margin_type.unwrap_or(MarginType::Cross),
                contracts: p.contracts,
            })
            .collect();
        rows.sort_by(|a, b| (&a.symbol, a.side as u8).cmp(&(&b.symbol, b.side as u8)));
        rows
    }

    /// The position list is whole and current, so a second position missing from it is not open.
    pub(crate) fn lists_every_position(&self, store: &safe_cex_engine::Store) -> bool {
        store.positions_complete()
            && !store.loaded().positions_stale
            && self.positions_pages.is_none()
    }

    /// A stream row about a second position outdates a list read asked for before it.
    fn second_changed(&mut self, id: &str) {
        self.revision += 1;
        self.position_versions.insert(id.into(), self.revision);
    }

    pub(crate) fn order_final(&self, id: &str) -> bool {
        self.order_versions
            .get(id)
            .is_some_and(|(_, _, final_state)| *final_state)
    }
}

/// How soon `readPositions` tries again after a read a stream frame overrode.
const FRESH_POSITIONS_RETRY_MS: f64 = 500.0;
/// How soon the list is read again once a stream frame left it unproven: nothing polls it.
const POSITIONS_REREAD_MS: f64 = 500.0;

fn stable(coin: &str) -> bool {
    ["USD", "USDT", "USDC"]
        .iter()
        .any(|stable| coin.eq_ignore_ascii_case(stable))
}

impl Okx {
    pub(crate) fn account_after_uncertain_write(&mut self, cx: &mut Cx<'_, Pending>) {
        // A frame-fed engine's data source reports the outcome in its frames.
        if cx.frame_fed() {
            return;
        }
        if cx.orders_refresh_pending() && self.account.orders_in_flight {
            self.account.source_orders_owed = true;
            return;
        }
        // A backoff re-ask joins any running read: the seal's own ask already
        // restarted reads, so a running one postdates the write.
        if cx.reconcile_reask() && self.account.orders_in_flight {
            return;
        }
        self.account.join = None;
        self.account.orders_generation += 1;
        self.account.orders_in_flight = false;
        self.account.revision += 1;
        self.account_refresh(cx);
    }

    pub(crate) fn account_after_settings(&mut self, cx: &mut Cx<'_, Pending>) {
        if cx.frame_fed() {
            return;
        }
        self.account.join = None;
        self.account.generation += 1;
        self.account.revision += 1;
        self.reconcile(cx, false);
    }

    /// Data source: re-read the position mode (config) and the positions'
    /// leverage after a frame-fed engine changed them.
    pub(crate) fn account_refresh_settings(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        symbol: Option<&str>,
    ) {
        if cx.frame_fed() || !self.account.configured {
            return;
        }
        self.account_start(cx);
        self.account_after_settings(cx);
        // A flat symbol's leverage is in no position row: read it directly.
        if let Some(symbol) = symbol {
            self.refresh_leverage(cx, symbol);
        }
    }

    /// Re-reads one setting after an unconfirmed settings write: the symbol's
    /// leverage, else the account config (position mode). The engine reconciles the rest.
    pub(crate) fn account_reread_setting(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        symbol: Option<&str>,
    ) {
        if cx.frame_fed() || !self.account.configured {
            return;
        }
        match symbol {
            Some(symbol) => self.refresh_leverage(cx, symbol),
            None => self.account_start(cx),
        }
    }

    fn refresh_leverage(&mut self, cx: &mut Cx<'_, Pending>, symbol: &str) {
        let Some(inst_id) = cx.store.market(symbol).map(|m| m.id.clone()) else {
            return;
        };
        let context = match cx.http_context(Scope::Background, read_policy(self.read_credential()))
        {
            Ok(context) => context,
            Err(error) => {
                cx.notice_error(Level::Warn, code::REQUEST_FAILED, &error.venue_error());
                return;
            }
        };
        let version = self
            .account
            .leverage_versions
            .get(symbol)
            .copied()
            .unwrap_or(0);
        self.managed_get(
            cx,
            context.clone(),
            &format!("/api/v5/account/leverage-info?instId={inst_id}&mgnMode=cross"),
            Pending::Account(Request::LeverageRefresh {
                context,
                symbol: symbol.into(),
                inst_id,
                version,
            }),
        );
    }

    pub(crate) fn account_start(&mut self, cx: &mut Cx<'_, Pending>) {
        if cx.frame_fed()
            || self.credentials.is_none()
            || self.account.config_in_flight
            || self.account.early_config.is_some()
            || self.account.startup_rejected
        {
            return;
        }
        if self.eea_authenticating(cx) {
            self.account.catalogue_rejections = Default::default();
        }
        self.account.config_in_flight = true;
        // The shared deadline ends an unanswered read; startup backoff resends it.
        let context = match cx.http_context(Scope::Background, read_policy(self.read_credential()))
        {
            Ok(context) => context,
            Err(error) => {
                self.config_unanswered();
                self.config_failed(cx, &error.venue_error());
                return;
            }
        };
        self.managed_get(
            cx,
            context.clone(),
            "/api/v5/account/config",
            Pending::Account(Request::Config {
                context,
                mode_version: self.account.mode_version,
            }),
        );
    }

    pub(crate) fn fetch_leverage(&mut self, cx: &mut Cx<'_, Pending>, symbol: String) {
        // A rejected admission already published the command's typed failure.
        let Ok(context) = cx.admit_http_command(read_policy(self.read_credential())) else {
            return;
        };
        let Some(m) = cx.store.market(&symbol) else {
            let _ = cx.fail_context(&context, format!("unknown market {symbol}"));
            return;
        };
        if self.credentials.is_none() {
            let _ = cx.fail_context(&context, "OKX leverage requires credentials");
            return;
        }
        let inst_id = m.id.clone();
        let version = self
            .account
            .leverage_versions
            .get(&symbol)
            .copied()
            .unwrap_or(0);
        self.managed_get(
            cx,
            context.clone(),
            &format!("/api/v5/account/leverage-info?instId={inst_id}&mgnMode=cross"),
            Pending::Account(Request::Leverage {
                context,
                symbol,
                inst_id,
                version,
            }),
        );
    }

    pub(crate) fn account_refresh(&mut self, cx: &mut Cx<'_, Pending>) {
        self.reconcile(cx, true);
    }

    fn reconcile(&mut self, cx: &mut Cx<'_, Pending>, include_orders: bool) {
        if let Some(spot) = &mut self.spot {
            if spot.in_flight {
                spot.reread = true;
            } else {
                spot.begin_read();
                self.account_read(
                    cx,
                    "/api/v5/account/balance",
                    Request::SpotBalance {
                        context: None,
                        rows: None,
                        invalid: false,
                    },
                );
            }
        } else if self.account.join.is_none() {
            let version = self.account.revision;
            self.account.generation += 1;
            let generation = self.account.generation;
            self.account.join = Some(Join {
                generation,
                positions_heard: self.account.positions_heard,
                unlisted: Vec::new(),
                positions: None,
                equity: None,
                position_version: version,
                balance_version: version,
            });
            self.account_read(
                cx,
                "/api/v5/account/account-position-risk?instType=SWAP",
                Request::Balance {
                    context: None,
                    generation,
                    version,
                    equity: SnapshotBuilder::default(),
                    risk_rows: 0,
                    invalid: false,
                },
            );
            self.account_read(
                cx,
                "/api/v5/account/positions?instType=SWAP",
                Request::Positions {
                    context: None,
                    generation,
                    version,
                    product: 0,
                    rows: SnapshotBuilder::default(),
                    invalid: false,
                    unlisted: Vec::new(),
                },
            );
        }
        if include_orders {
            self.census(cx);
        }
    }

    fn census(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.account.orders_in_flight {
            return;
        }
        self.account.source_orders_owed = false;
        self.account.orders_in_flight = true;
        self.account.orders_generation += 1;
        self.account.census_unproven.clear();
        self.account.census_unreadable.clear();
        self.account.census_held.clear();
        self.account.census_observed_through = self.account.unreadable_observations;
        let generation = self.account.orders_generation;
        self.orders_page(
            cx,
            Request::Orders {
                context: None,
                generation,
                version: self.account.revision,
                epoch: cx.order_read_epoch(),
                kind: 0,
                product: 0,
                rows: SnapshotBuilder::default(),
                metadata: Box::default(),
                page_count: 0,
                cursor: String::new(),
                cursors: HashSet::new(),
                invalid: false,
                read: None,
                read_lost: false,
                started: cx.now,
            },
        );
    }

    /// An amend ack proves nothing about the row (OKX settles the edit later in
    /// `amendResult`), so the burst it ends gets a census and a confirming one.
    pub(crate) fn schedule_amend_census(&mut self, cx: &mut Cx<'_, Pending>) {
        if cx.frame_fed() {
            return;
        }
        for timer in [
            self.account.amend_census.take(),
            self.account.amend_confirm.take(),
        ]
        .into_iter()
        .flatten()
        {
            cx.clear_timer(timer);
        }
        self.account.amend_census = Some(cx.set_timer(AMEND_CENSUS_MS));
        self.account.amend_confirm = Some(cx.set_timer(AMEND_CONFIRM_MS));
    }

    /// Coalesce follow-up reads for a census that could not cover the account.
    fn census_follow_up(&mut self, cx: &mut Cx<'_, Pending>, not_before: f64) {
        if self.account.census_follow_up.is_some() {
            return;
        }
        let wait = (not_before - cx.now).max(0.0);
        self.account.census_follow_up = Some(cx.set_timer(wait));
    }

    /// One physical account-cycle page under its own Background Read with the
    /// read key when configured, else the primary key. A refused admission or
    /// queue is a pre-send failure on the native path.
    fn account_read(&mut self, cx: &mut Cx<'_, Pending>, path: &str, request: Request) {
        let slots = self.read_slots(SlotPolicy::default());
        let selected = SelectedRead::select(&slots, ReadRole::Read { scope: None });
        let read = match SelectedRead::background(
            cx,
            selected,
            ReadPolicy {
                timeout_ms: 20_000,
                pacing: None,
                retry: RetryPolicy::Never,
            },
        ) {
            Ok(read) => read,
            Err(BackgroundReadError::Selection(_)) => {
                self.account_failed(
                    cx,
                    request,
                    VenueError::new("OKX account read requires credentials"),
                );
                return;
            }
            Err(BackgroundReadError::Admission(error)) => {
                self.account_failed(cx, request, error.read_venue_error());
                return;
            }
        };
        let request = request.with_context(read.context().clone());
        let demo = self.options.testnet;
        let queued = read.queue(
            cx,
            ReadRequest {
                method: Method::Get,
                url: format!("{}{path}", self.rest()),
                body: None,
                stream: Some(json::ArrayAt::EnvelopeField("data")),
            },
            |identity| {
                Box::new(crate::sign::Http::new(Some(identity.clone()), path.into()).demo(demo))
            },
            |_| Pending::Account(request),
        );
        if let Err((Pending::Account(request), error)) = queued {
            self.account_failed(cx, request, error.venue_error());
        }
    }

    fn orders_page(&mut self, cx: &mut Cx<'_, Pending>, request: Request) {
        let Request::Orders {
            kind,
            product,
            cursor,
            ..
        } = &request
        else {
            return;
        };
        let instrument_type = self.instrument_types()[*product].as_str();
        let mut path = if *kind == 0 {
            format!("/api/v5/trade/orders-pending?instType={instrument_type}")
        } else {
            format!(
                "/api/v5/trade/orders-algo-pending?instType={instrument_type}&ordType={}",
                ORDER_KINDS[*kind]
            )
        };
        if !cursor.is_empty() {
            path.push_str(&format!("&after={cursor}"));
        }
        self.account_read(cx, &path, request);
    }

    pub(crate) fn login(&self, cx: &mut Cx<'_, Pending>, channel: usize) {
        if let (Some(identity), Some(socket)) = (
            &self.credentials,
            self.connections[channel]
                .feed
                .and_then(|f| cx.socket_epoch(f))
                .map(|e| e.socket()),
        ) {
            cx.send_signed(
                socket,
                ControlFrame::authentication(String::new()),
                Box::new(crate::sign::WsLogin::new(
                    identity.clone(),
                    self.socket_url(channel),
                )),
            );
        }
    }

    /// One ingress gate for a delivery: exact Background custody for a cycle
    /// page, plus the native generation fence, before any codec runs.
    pub(crate) fn account_delivery_current(&self, cx: &Cx<'_, Pending>, request: &Request) -> bool {
        request.delivered(cx) && self.account_request_current(request)
    }

    fn account_request_current(&self, request: &Request) -> bool {
        match request {
            Request::SpotBalance { .. } => self.spot.as_ref().is_some_and(|spot| spot.in_flight),
            Request::Balance { generation, .. } | Request::Positions { generation, .. } => self
                .account
                .join
                .as_ref()
                .is_some_and(|join| join.generation == *generation),
            Request::Orders { generation, .. } => self.account.orders_generation == *generation,
            Request::Config { .. } | Request::Leverage { .. } | Request::LeverageRefresh { .. } => {
                true
            }
        }
    }

    fn account_scope(&self, product: usize, inst_id: &str, supplied_type: &str) -> bool {
        let expected = self.instrument_types()[product].as_str();
        (supplied_type.is_empty() || supplied_type == expected)
            && self
                .products
                .get(inst_id)
                .is_none_or(|instrument| instrument.kind.as_str() == expected)
    }

    /// Whether a streamed order row is this account's to hold: Spot holds only cash orders.
    fn streamed_order_in_scope(&self, td_mode: &str, inst_id: &str, inst_type: &str) -> bool {
        !self.is_spot() || (self.cash_order(td_mode) && self.account_scope(0, inst_id, inst_type))
    }

    fn order_margin(&self, row: &OrderRow<'_>) -> OrderMargin {
        let mode = match row.td_mode {
            "cross" => Some(MarginType::Cross),
            "isolated" => Some(MarginType::Isolated),
            _ => None,
        };
        (
            reserve_leverage(row.lever),
            self.order_margin_currency(row),
            mode.filter(|_| row.tag == self.broker_tag()),
        )
    }

    fn order_margin_currency(&self, row: &OrderRow<'_>) -> String {
        if row.ccy.is_empty() {
            self.products
                .get(row.inst_id)
                .map_or("", |instrument| instrument.settle_ccy.as_str())
                .into()
        } else {
            row.ccy.into()
        }
    }

    pub(crate) fn account_item(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: &mut Request,
        item: &str,
    ) {
        if !self.account_delivery_current(cx, request) {
            return;
        }
        let (mut readable_position, mut readable_order) = (None, None);
        match request {
            Request::Config { .. } | Request::Leverage { .. } | Request::LeverageRefresh { .. } => {
            }
            Request::SpotBalance { rows, invalid, .. } => {
                if rows.is_some() {
                    *invalid = true;
                } else {
                    *rows = crate::spot::balance_rows(item);
                    *invalid |= rows.is_none();
                }
            }
            Request::Balance {
                equity,
                risk_rows,
                invalid,
                ..
            } => match serde_json::from_str::<Risk<'_>>(item) {
                Ok(r) => {
                    *risk_rows += 1;
                    if *risk_rows != 1 {
                        *invalid = true;
                    }
                    for e in r.bal_data {
                        if let Ok(eq) = e.eq.parse::<f64>()
                            && eq.is_finite()
                            && !e.ccy.is_empty()
                        {
                            equity.push((e.ccy.into(), eq));
                        } else {
                            // A currency row that cannot be read keeps its stored equity.
                            let message = if e.ccy.is_empty() {
                                "OKX skipped balance row without a currency".into()
                            } else {
                                format!("OKX skipped malformed {} balance row", e.ccy)
                            };
                            self.log_skip(cx, format!("coin:{}", e.ccy), Level::Warn, message);
                            equity.reject((!e.ccy.is_empty()).then(|| e.ccy.to_owned()));
                        }
                    }
                }
                Err(_) => *invalid = true,
            },
            Request::Positions {
                product,
                rows,
                invalid,
                unlisted,
                ..
            } => match serde_json::from_str::<PositionRow<'_>>(
                readable_position
                    .get_or_insert_with(|| {
                        serde_json::from_str::<PositionRow<'_>>(item)
                            .is_err()
                            .then(|| readable_rows(item))
                            .flatten()
                    })
                    .as_deref()
                    .unwrap_or(item),
            ) {
                Ok(p) => {
                    if !self.account_scope(*product, p.inst_id, p.inst_type) {
                        *invalid = true;
                        return;
                    }
                    if cx.store.market_by_id(p.inst_id).is_none()
                        && p.pos.parse::<f64>().ok() != Some(0.0)
                    {
                        if self.unlisted_exposure(cx, p.inst_id) {
                            *invalid = true;
                            cx.notice(Level::Warn, code::SNAPSHOT_DISCARDED, "OKX owned position market unavailable; preserving account snapshot");
                        } else {
                            self.unlisted_skipped(cx, p.inst_id);
                            unlisted.push(p.inst_id.to_owned());
                        }
                        return;
                    }
                    if let Some(row) = self.position(cx, &p) {
                        rows.push(row);
                    } else if mark_pending(cx, &p) {
                        // No price can value it yet; the account snapshot waits for one.
                        *invalid = true;
                    } else if p.inst_id.is_empty() || cx.store.market_by_id(p.inst_id).is_some() {
                        let owned = p.pos.parse::<f64>().ok() != Some(0.0);
                        self.reject_position(cx, rows, p.inst_id, owned);
                    }
                }
                Err(_) => {
                    let row = serde_json::from_str::<RowIdentity>(item).unwrap_or_default();
                    if !self.account_scope(*product, &row.inst_id, &row.inst_type) {
                        *invalid = true;
                        return;
                    }
                    let inst_id = row.inst_id.as_str();
                    if !inst_id.is_empty() && cx.store.market_by_id(inst_id).is_none() {
                        if self.unlisted_exposure(cx, inst_id) {
                            *invalid = true;
                        } else {
                            self.unlisted_skipped(cx, inst_id);
                            unlisted.push(inst_id.to_owned());
                        }
                        return;
                    }
                    self.reject_position(cx, rows, inst_id, true);
                }
            },
            Request::Orders {
                kind,
                product,
                rows,
                metadata,
                page_count,
                cursor,
                invalid,
                ..
            } => match serde_json::from_str::<OrderRow<'_>>(
                readable_order
                    .get_or_insert_with(|| {
                        serde_json::from_str::<OrderRow<'_>>(item)
                            .is_err()
                            .then(|| readable_rows(item))
                            .flatten()
                    })
                    .as_deref()
                    .unwrap_or(item),
            ) {
                Ok(o) => {
                    *page_count += 1;
                    *cursor = page_cursor(*kind, o.ord_id, o.algo_id).into();
                    if !self.cash_order(o.td_mode) {
                        return;
                    }
                    if !self.account_scope(*product, o.inst_id, o.inst_type) {
                        *invalid = true;
                        return;
                    }
                    if o.inst_id.is_empty()
                        || (cx.store.market_by_id(o.inst_id).is_some() && !valid_order(&o))
                    {
                        let working = !terminal_state(o.state);
                        self.reject_order(cx, rows, o.inst_id, o.ord_id, o.algo_id, working);
                        return;
                    }
                    if cx.store.market_by_id(o.inst_id).is_none() && !terminal_state(o.state) {
                        self.unlisted_order(cx, o.inst_id, invalid);
                        return;
                    }
                    let orders = self.orders(cx, &o);
                    // A working row that decodes but maps to no order (an OCO with
                    // no trigger) keeps its stored legs and proves nothing.
                    if orders.is_empty() && !terminal_state(o.state) {
                        self.reject_order(cx, rows, o.inst_id, o.ord_id, o.algo_id, true);
                        return;
                    }
                    for order in orders {
                        if let Some(native) = crate::trading::ObservedAlgo::new(&o, &order) {
                            metadata.algos.insert(order.id.clone(), native);
                        }
                        metadata
                            .margins
                            .insert(order.id.clone(), self.order_margin(&o));
                        rows.push(order);
                    }
                }
                // Still a page row: paging counts it and resumes after its id when readable.
                Err(_) => {
                    *page_count += 1;
                    let row = serde_json::from_str::<RowIdentity>(item).unwrap_or_default();
                    let id = page_cursor(*kind, &row.ord_id, &row.algo_id);
                    if !id.is_empty() {
                        *cursor = id.to_owned();
                    }
                    if !self.cash_order(&row.td_mode) {
                        return;
                    }
                    if !self.account_scope(*product, &row.inst_id, &row.inst_type) {
                        *invalid = true;
                        return;
                    }
                    if !row.inst_id.is_empty() && cx.store.market_by_id(&row.inst_id).is_none() {
                        // An unreadable state may be working, so it is held like one.
                        if !terminal_state(&row.state) {
                            self.unlisted_order(cx, &row.inst_id, invalid);
                        }
                        return;
                    }
                    let working = !terminal_state(&row.state);
                    self.reject_order(cx, rows, &row.inst_id, &row.ord_id, &row.algo_id, working);
                }
            },
        }
    }

    /// Rejects every leg id a position row on `inst_id` may carry; an empty id protects all.
    /// An owned row with no stored copy is reported as an error: it commits as flat.
    fn reject_position(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        rows: &mut SnapshotBuilder<String, (Position, RiskValues)>,
        inst_id: &str,
        owned: bool,
    ) {
        let Some(symbol) = cx.store.market_by_id(inst_id).map(|m| m.symbol.clone()) else {
            let level = if cx.store.positions().is_empty() {
                Level::Error
            } else {
                Level::Warn
            };
            let message = "OKX skipped position row without an instrument";
            self.log_skip(cx, "position:".into(), level, message);
            rows.reject(None);
            return;
        };
        let stored = cx.store.positions().iter().any(|p| p.symbol == symbol);
        let level = if owned && !stored {
            Level::Error
        } else {
            Level::Warn
        };
        let message = format!("OKX skipped unmappable {symbol} position row");
        self.log_skip(cx, format!("position:{symbol}"), level, message);
        for id in [
            symbol.clone(),
            format!("{symbol}:long"),
            format!("{symbol}:short"),
        ] {
            rows.reject(Some(id));
        }
    }

    /// Rejects every store id an order row may expand into; a row with no id protects all.
    fn reject_order(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        rows: &mut SnapshotBuilder<String, Order>,
        inst_id: &str,
        ord_id: &str,
        algo_id: &str,
        working: bool,
    ) {
        let id = [algo_id, ord_id].into_iter().find(|id| !id.is_empty());
        let symbol = cx
            .store
            .market_by_id(inst_id)
            .filter(|_| id.is_some())
            .map(|m| m.symbol.clone())
            .unwrap_or_default();
        // A later page may fail before the census can publish its coverage.
        cx.hold_order_coverage_on(&symbol);
        if working && let Some(id) = id {
            cx.order_unreadable(id, &symbol);
            self.account.census_unreadable.push(id.to_owned());
        }
        self.account.census_held.push(symbol);
        let ids: Vec<&str> = [ord_id, algo_id]
            .into_iter()
            .filter(|id| !id.is_empty())
            .collect();
        let stored = ids.iter().any(|id| {
            ORDER_SUFFIXES
                .iter()
                .any(|suffix| cx.store.order(&format!("{id}{suffix}")).is_some())
        });
        if !stored {
            if inst_id.is_empty() {
                self.account.census_unproven.push(String::new());
            } else if let Some(market) = cx.store.market_by_id(inst_id) {
                // A market this account cannot trade cannot hold its placement.
                self.account.census_unproven.push(market.symbol.clone());
            }
        }
        let Some(first) = ids.first() else {
            let message = "OKX skipped order row without an id";
            self.log_skip(cx, "order:".into(), Level::Warn, message);
            rows.reject(None);
            return;
        };
        let message = format!("OKX skipped unmappable order {first}");
        self.log_skip(cx, format!("order:{first}"), Level::Warn, message);
        for id in ids {
            for suffix in ORDER_SUFFIXES {
                rows.reject(Some(format!("{id}{suffix}")));
            }
        }
    }

    /// Logs a skipped row once per `key` until it maps again; polls would otherwise repeat it.
    fn log_skip(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        key: String,
        level: Level,
        message: impl Into<String>,
    ) {
        let logged = &mut self.account.skip_logged;
        if logged.len() >= SKIP_LOG_LIMIT {
            logged.clear();
        }
        if logged.insert(key) {
            cx.notice(level, code::ROW_SKIPPED, message);
        }
    }

    /// Re-arms the skip logs of `prefix`: all after a clean read, else those `ids` mapped.
    fn rearm_skips<'a>(
        &mut self,
        prefix: &str,
        clean: bool,
        ids: impl IntoIterator<Item = &'a str>,
    ) {
        let logged = &mut self.account.skip_logged;
        if clean {
            logged.retain(|key| !key.starts_with(prefix));
        } else {
            for id in ids {
                logged.remove(&format!("{prefix}{id}"));
            }
        }
    }

    pub(crate) fn account_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        response: Response<'_>,
    ) {
        if !self.account_request_current(&request) {
            return;
        }
        let data = match envelope(response.body) {
            Ok(data) => data,
            Err(e) => {
                self.account_failed(cx, request, read_error(&response, e));
                return;
            }
        };
        match request {
            Request::Leverage {
                context,
                symbol,
                inst_id,
                version,
            } => {
                // Only the live owner's own delivery may publish the setting.
                if cx.validate_read_http_delivery(&context, &context).is_err() {
                    return;
                }
                let _ = match self.leverage_result(cx, data, &symbol, &inst_id, version) {
                    Ok(data) => cx.done_context(&context, data),
                    Err(error) => cx.fail_context(&context, error),
                };
            }
            Request::LeverageRefresh {
                symbol,
                inst_id,
                version,
                ..
            } => {
                if let Err(error) = self.leverage_result(cx, data, &symbol, &inst_id, version) {
                    cx.notice(Level::Warn, code::REQUEST_FAILED, error);
                }
            }
            Request::Config { context, mode_version } => {
                self.account.config_in_flight = false;
                // A 200 answer that cannot be read will not read better on a retry:
                // it ends the start visibly instead of backing off forever.
                let configs = serde_json::from_str::<Vec<Config<'_>>>(data);
                let Some(config) = configs.ok().and_then(|configs| configs.into_iter().next())
                else {
                    let _ = cx.finish_http_context(&context);
                    self.config_unusable(cx, "OKX account config answered with no readable account".into());
                    return;
                };
                let config = match if self.is_spot() { "net_mode" } else { config.pos_mode } {
                    "net_mode" | "long_short_mode" if self.is_spot() => Config { pos_mode: "net_mode", ..config },
                    "net_mode" | "long_short_mode" => config,
                    // Simple (spot) mode accounts report no position mode: they trade one-way.
                    "" => {
                        if !std::mem::replace(&mut self.account.pos_mode_noted, true) {
                            cx.notice(
                                Level::Warn,
                                code::CONFIG_INVALID,
                                format!(
                                    "OKX account config reports no position mode (acctLv {}); trading it as one-way",
                                    config.acct_lv
                                ),
                            );
                        }
                        Config { pos_mode: "net_mode", ..config }
                    }
                    other => {
                        let _ = cx.finish_http_context(&context);
                        self.config_unusable(
                            cx,
                            format!("OKX account reports an unknown position mode '{other}' (acctLv {})", config.acct_lv),
                        );
                        return;
                    }
                };
                self.account.config_read_at = cx.now;
                self.account.startup.succeeded(cx, &());
                let hedged = config.pos_mode == "long_short_mode";
                let level = config.acct_lv.parse().ok();
                if self.eea_authenticating(cx) {
                    self.account.early_config = Some(EarlyConfig { context, mode_version, hedged, level });
                    self.load_catalogue(cx);
                    return;
                }
                let _ = cx.finish_http_context(&context);
                self.apply_config(cx, mode_version, hedged, level);
            }
            Request::SpotBalance { rows: Some(rows), invalid: false, .. } => {
                if let Some(spot) = &mut self.spot {
                    spot.in_flight = false;
                    spot.replace(rows);
                    spot.publish(cx.store);
                    cx.store.currency_balances_read();
                    if !cx.store.loaded().positions {
                        cx.store.set_no_positions();
                    }
                    self.account.ready = cx.store.loaded().orders && cx.store.loaded().balance;
                    if std::mem::take(&mut spot.reread) {
                        self.reconcile(cx, false);
                    }
                }
            }
            Request::Balance {
                generation,
                version,
                equity,
                risk_rows,
                invalid: false,
                ..
            // No row at all must not hang a start; once loaded it keeps the last snapshot.
            } if risk_rows == 1 || !cx.store.loaded().balance => {
                if let Some(join) = &mut self.account.join
                    && join.generation == generation
                {
                    join.equity = Some(equity);
                    join.balance_version = version;
                }
                self.finish_join(cx);
            }
            Request::Positions {
                context,
                generation,
                version,
                product,
                rows,
                invalid: false,
                unlisted,
            } => {
                let product = product + 1;
                if let Some(kind) = self.instrument_types().get(product) {
                    // The settled page retires before the next one is admitted.
                    retire(cx, context.as_ref());
                    self.account_read(
                        cx,
                        &format!("/api/v5/account/positions?instType={}", kind.as_str()),
                        Request::Positions {
                            context: None,
                            generation,
                            version,
                            product,
                            rows,
                            invalid: false,
                            unlisted,
                        },
                    );
                    return;
                }
                if let Some(join) = &mut self.account.join
                    && join.generation == generation
                {
                    join.unlisted = unlisted;
                    join.positions = Some(rows);
                    join.position_version = version;
                }
                self.finish_join(cx);
            }
            Request::Orders {
                context,
                generation,
                version,
                epoch,
                mut kind,
                mut product,
                rows,
                metadata,
                page_count,
                cursor,
                mut cursors,
                invalid: false,
                mut read,
                mut read_lost,
                started,
            } => {
                match cx.order_read_mark() {
                    Some(mark) => read = Some(read.map_or(mark, |earliest| earliest.earliest(mark))),
                    None => read_lost = true,
                }
                if page_count >= 100 {
                    if cursor.is_empty() || cursors.len() >= 200 || !cursors.insert(cursor.clone())
                    {
                        self.account.orders_in_flight = false;
                        cx.retried_failure("okx.account:664", "OKX order paging did not advance");
                        if self.account.retry.is_none() {
                            self.account.retry = Some(cx.set_timer(5_000.0));
                        }
                        return;
                    }
                    retire(cx, context.as_ref());
                    self.orders_page(
                        cx,
                        Request::Orders {
                            context: None,
                            generation,
                            version,
                            epoch,
                            kind,
                            product,
                            rows,
                            metadata,
                            page_count: 0,
                            cursor,
                            cursors,
                            invalid: false,
                            read,
                            read_lost,
                            started,
                        },
                    );
                    return;
                }
                kind += 1;
                if kind == ORDER_KINDS.len() {
                    product += 1;
                    kind = 0;
                }
                if product < self.instrument_types().len() {
                    retire(cx, context.as_ref());
                    self.orders_page(
                        cx,
                        Request::Orders {
                            context: None,
                            generation,
                            version,
                            epoch,
                            kind,
                            product,
                            rows,
                            metadata,
                            page_count: 0,
                            cursor: String::new(),
                            cursors: HashSet::new(),
                            invalid: false,
                            read,
                            read_lost,
                            started,
                        },
                    );
                    return;
                }
                self.account.orders_in_flight = false;
                let OrderMetadata { margins, algos } = *metadata;
                let clean = rows.rejected() == 0;
                let mapped: Vec<String> = rows
                    .rows()
                    .iter()
                    .filter(|o| rows.allows_absence(&o.id))
                    .map(|o| o.id.clone())
                    .collect();
                self.rearm_skips("order:", clean, mapped.iter().map(String::as_str));
                // Rejected rows keep their stored copies; versions and terminals still apply.
                let mut rows: Vec<_> = rows
                    .commit(cx.store.orders().iter().cloned(), |o| o.id.clone())
                    .into_iter()
                    .filter(|o| {
                        !self
                            .account
                            .order_versions
                            .get(&o.id)
                            .is_some_and(|(v, _, terminal)| *v > version || *terminal)
                    })
                    .collect();
                rows.extend(
                    cx.store
                        .orders()
                        .iter()
                        .filter(|o| {
                            self.account
                                .order_versions
                                .get(&o.id)
                                .is_some_and(|(v, _, _)| *v > version)
                        })
                        .cloned(),
                );
                for row in &mut rows {
                    keep_client_order_id(cx.store, row);
                }
                // What this census may replace, decided before any per-order state
                // moves (docs/plans/RUST_FRAME_FED_READ_COVER.md §4.1).
                let scope = safe_cex_engine::order_read_cover::OrderReadScope::Account {
                    key: ORDERS_SCOPE,
                    account: &[ORDERS_SCOPE],
                };
                let refused = read.filter(|_| !read_lost).and_then(|earliest| {
                    cx.orders_read_refusals_from(earliest, scope, |_| true, &rows)
                        .map(|refused| (earliest, refused))
                });
                let Some((earliest, refused)) = refused else {
                    // Refused whole, or unprovable: newer rows already stand, and
                    // another census follows to prove what they cannot (absences).
                    self.census_follow_up(cx, started + CENSUS_FOLLOW_UP_MS);
                    return;
                };
                if !refused.is_empty() {
                    self.census_follow_up(cx, started + CENSUS_FOLLOW_UP_MS);
                }
                let admitted = |id: &str| {
                    rows.iter()
                        .find(|row| row.id == id)
                        .is_some_and(|row| !refused.contains(&row.symbol))
                };
                for (id, leverage) in margins {
                    if admitted(&id)
                        && !self
                            .account
                            .order_versions
                            .get(&id)
                            .is_some_and(|(v, _, _)| *v > version)
                    {
                        self.account.order_leverage.insert(id, leverage);
                    }
                }
                let first_orders = !cx.store.loaded().orders;
                // Keep the fences and cancel routes the census cannot resolve.
                let mut unproven = std::mem::take(&mut self.account.census_unproven);
                let stream_gap = self.connections.iter().any(|connection| connection.order_gap);
                let whole_account = [String::new()];
                let uncovered = if !clean || stream_gap { &whole_account[..] } else { &unproven };
                if cx
                    .commit_orders_read_from(earliest, scope, |_| true, rows, uncovered)
                    .is_none()
                {
                    self.census_follow_up(cx, started + CENSUS_FOLLOW_UP_MS);
                    return;
                }
                // A committed census lists every working order: an unreadable one it no longer lists is gone.
                let account = &mut self.account;
                let through = account.census_observed_through;
                account.stream_unreadable.retain(|_, (seen, _)| *seen > through);
                let still: Vec<&str> = account
                    .census_unreadable
                    .iter()
                    .chain(account.stream_unreadable.keys())
                    .map(String::as_str)
                    .collect();
                cx.unreadable_orders_listed(&still);
                let incomplete_first_list = !cx.store.loaded().orders && !refused.is_empty();
                cx.store.set_orders_loaded();
                // One the stream reported since this census began still rests, whatever it listed.
                let resting = account.stream_unreadable.values().map(|(_, symbol)| symbol.clone());
                let mut held = std::mem::take(&mut account.census_held);
                held.extend(resting);
                if stream_gap || incomplete_first_list || (!uncovered.is_empty() && held.is_empty()) {
                    cx.hold_order_coverage();
                } else if !refused.is_empty() {
                    // It proves no refused symbol's absences, so it frees none already held.
                    held.iter().for_each(|symbol| cx.hold_order_coverage_on(symbol));
                } else if !held.is_empty() {
                    cx.hold_order_coverage_only_on(earliest.sent, &held);
                }
                if !stream_gap && !uncovered.is_empty() {
                    let delay = CENSUS_FOLLOW_UP_MS * f64::from(1 << self.account.unproven_census_streak.min(4));
                    self.account.unproven_census_streak = self.account.unproven_census_streak.saturating_add(1);
                    self.census_follow_up(cx, cx.now + delay);
                } else if !stream_gap {
                    self.account.unproven_census_streak = 0;
                }
                unproven.extend(refused.iter().cloned());
                // A census sent after a write settles it whatever the stream missed since.
                cx.orders_reconciled_except(&unproven, epoch);
                for (id, observed) in algos {
                    if cx.store.order(&id) == Some(&observed.order)
                        && !self.account.order_versions.get(&id).is_some_and(|(v, _, _)| *v > version)
                    {
                        self.trading.algo_orders.insert(id, observed);
                    }
                }
                self.trading.algo_orders.retain(|id, _| cx.store.order(id)
                    .is_some_and(|o| matches!(o.status, OrderStatus::Open | OrderStatus::Updating | OrderStatus::Canceling)));
                self.trading
                    .acknowledged
                    .retain(|_, order| {
                        order.version > version
                            || !clean
                            || stream_gap
                            || unproven.iter().any(|symbol| symbol.is_empty() || symbol == &order.symbol)
                    });
                self.account.ready = cx.store.loaded().positions && cx.store.loaded().balance;
                if first_orders {
                    self.relist_by_orders(cx);
                }
                let ids: HashSet<_> = cx.store.orders().iter().map(|o| o.id.as_str()).collect();
                self.account
                    .order_leverage
                    .retain(|id, _| ids.contains(id.as_str()));
                self.account.order_versions.retain(|id, (v, _, terminal)| {
                    *v > version || *terminal || ids.contains(id.as_str())
                });
                self.recalculate(cx);
            }
            other => self.account_failed(cx, other, VenueError::new("malformed OKX account list")),
        }
    }

    fn finish_join(&mut self, cx: &mut Cx<'_, Pending>) {
        if !self
            .account
            .join
            .as_ref()
            .is_some_and(|j| j.positions.is_some() && j.equity.is_some())
        {
            return;
        }
        let join = self.account.join.take().expect("join ready");
        let mut positions = Vec::new();
        let builder = join.positions.expect("positions ready");
        let rejected = builder.rejected() != 0;
        let mapped: Vec<String> = builder
            .rows()
            .iter()
            .filter(|(p, _)| builder.allows_absence(&p.id))
            .map(|(p, _)| p.symbol.clone())
            .collect();
        self.rearm_skips(
            "position:",
            builder.rejected() == 0,
            mapped.iter().map(String::as_str),
        );
        // Rejected rows keep their stored copies, with the risk counted for them.
        let current: Vec<_> = cx
            .store
            .positions()
            .iter()
            .map(|p| {
                let risk = self.account.risk.get(&p.id).cloned().unwrap_or_default();
                (p.clone(), risk)
            })
            .collect();
        let unreadable: HashSet<_> = self
            .account
            .second
            .keys()
            .filter(|id| !builder.allows_absence(id))
            .cloned()
            .collect();
        // Another mode's row must not stand in for a stored position whose own row was rejected.
        let rows = builder.commit(current, |(p, _)| {
            if other_mode(cx.store, p).is_some() {
                String::new()
            } else {
                p.id.clone()
            }
        });
        let live: HashSet<_> = rows
            .iter()
            .filter(|(p, _)| !flat(p))
            .map(|(p, _)| p.id.clone())
            .collect();
        let changed: HashSet<_> = self
            .account
            .position_versions
            .iter()
            .filter(|(_, v)| **v > join.position_version)
            .map(|(id, _)| id.clone())
            .collect();
        // A pushed row is newer than this list: both positions on its ID stay as they are.
        let rows = (rows.into_iter())
            .filter(|(p, _)| !changed.contains(&p.id))
            .collect();
        let rows = self.set_second_apart(cx, rows, |id| {
            changed.contains(id) || unreadable.contains(id)
        });
        self.account.risk.retain(|id, _| changed.contains(id));
        for (position, risk) in rows {
            if flat(&position) && live.contains(&position.id) {
                continue;
            }
            Self::setting(cx, &position);
            self.account.risk.insert(position.id.clone(), risk);
            if !flat(&position) {
                positions.push(position);
            }
        }
        positions.extend(
            cx.store
                .positions()
                .iter()
                .filter(|p| changed.contains(&p.id))
                .cloned(),
        );
        // Clean pushes that overtook this read are merged above, so a proven list stays proven.
        let kept = !self.positions_prove_nothing(cx);
        let proven = kept || self.account.positions_heard == join.positions_heard;
        cx.store.set_positions(positions);
        cx.store
            .reconcile_positions_except(!rejected && proven, &join.unlisted);
        if !proven || cx.store.positions_outlisted() {
            self.reread_positions(cx);
        }
        if self.account.balance_version <= join.balance_version {
            let equity = join.equity.expect("equity ready");
            let mapped: Vec<String> = equity
                .rows()
                .iter()
                .filter(|(ccy, _)| equity.allows_absence(ccy))
                .map(|(ccy, _)| ccy.clone())
                .collect();
            self.rearm_skips(
                "coin:",
                equity.rejected() == 0,
                mapped.iter().map(String::as_str),
            );
            self.account.aggregate_held = equity.rejected() > 0;
            let current = std::mem::take(&mut self.account.equity);
            self.account.equity = equity.commit(current, |(ccy, _)| ccy.clone());
            self.account.total_equity = None;
        }
        self.account.equity_loaded = true;
        self.recalculate(cx);
        self.account.ready = cx.store.loaded().orders && cx.store.loaded().balance;
        // Nothing else lists positions after a stream gap.
        if cx.store.loaded().positions_stale && self.account.retry.is_none() {
            self.account.retry = Some(cx.set_timer(5_000.0));
        }
        let read = join.generation as u32;
        if rejected {
            let error = VenueError::new("OKX positions: a row could not be mapped");
            self.account.fresh_positions.failed(cx, 0, read, &error);
        } else if changed.is_empty() {
            self.account
                .fresh_positions
                .committed(cx, 0, read, &join.unlisted);
        }
    }

    /// `readPositions`: wait on the next read. One already out may predate the
    /// close, so it is followed by a new read and never answers.
    pub(crate) fn read_positions(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.credentials.is_none() || !self.account.configured || self.account.startup_rejected {
            let error = VenueError::new("OKX account is not loaded").kind(ErrorKind::InvalidInput);
            safe_cex_engine::fresh_positions::refuse(cx, error);
            return;
        }
        let need = self.account.generation as u32 + 1;
        if self.account.fresh_positions.admit(cx, vec![(0, need)]) {
            self.reconcile(cx, false);
        }
    }

    /// The list says nothing of absence, not even for the listed markets.
    fn positions_prove_nothing(&self, cx: &Cx<'_, Pending>) -> bool {
        !cx.store.positions_complete() && cx.store.positions_complete_except().is_empty()
    }

    /// Until a list lands with no position frame meanwhile, a missing row proves nothing (TEAL-1258).
    pub(crate) fn reread_positions(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.account.positions_reread.is_none() && !cx.frame_fed() {
            self.account.positions_reread = Some(cx.set_timer(POSITIONS_REREAD_MS));
        }
    }

    /// At once for a waiter the last read predates, else once a stream frame that
    /// held the read can have passed. Called with the read's page already retired.
    fn read_fresh_positions_again(&mut self, cx: &mut Cx<'_, Pending>) {
        let fresh = &self.account.fresh_positions;
        if self.account.join.is_some() || !fresh.owed(0) {
            return;
        }
        if fresh.predates(0, self.account.generation as u32) {
            self.reconcile(cx, false);
        } else if self.account.fresh_positions_timer.is_none() {
            self.account.fresh_positions_timer = Some(cx.set_timer(FRESH_POSITIONS_RETRY_MS));
        }
    }

    /// The list may be missing or misstating a position: a full read must prove it again.
    pub(crate) fn positions_unproven(&mut self, cx: &mut Cx<'_, Pending>) {
        cx.store.invalidate_positions();
        self.reread_positions(cx);
    }

    /// What changed while the private stream was down was never pushed.
    pub(crate) fn positions_stream_lost(&mut self, cx: &mut Cx<'_, Pending>) {
        if std::mem::take(&mut self.account.positions_live) {
            self.positions_gap(cx);
        }
    }

    fn positions_gap(&mut self, cx: &mut Cx<'_, Pending>) {
        // Spot proves its empty table once and streams no positions: nothing would prove it again.
        if self.is_spot() {
            return;
        }
        cx.store.invalidate_positions();
        self.account.positions_heard += 1;
        self.account.positions_pages = None;
    }

    /// Whether a push that lists every position, now read to its last page, leaves out one the
    /// store holds. Any other push names only what changed.
    fn position_left_out(
        &mut self,
        cx: &Cx<'_, Pending>,
        message: &Message<'_>,
        named: HashSet<String>,
    ) -> bool {
        let Some((page, last)) = message.snapshot_page() else {
            return false;
        };
        let mut pages = match self.account.positions_pages.take() {
            _ if page == 1 => PositionPages {
                inst_type: message.arg.inst_type.to_owned(),
                next: 1,
                named: HashSet::new(),
            },
            Some(pages) if pages.next == page && pages.inst_type == message.arg.inst_type => pages,
            _ => return false,
        };
        pages.next += 1;
        pages.named.extend(named);
        if !last {
            self.account.positions_pages = Some(pages);
            return false;
        }
        cx.store.positions().iter().any(|held| {
            !pages.named.contains(&held.id)
                && cx
                    .store
                    .market(&held.symbol)
                    .is_some_and(|market| self.instrument_type(&market.id) == pages.inst_type)
        })
    }

    pub(crate) fn account_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        error: VenueError,
    ) {
        retire(cx, request.page_context());
        if !self.account_request_current(&request) {
            return;
        }
        // A key the config read passed can still be refused the risk or position read.
        if matches!(
            request,
            Request::SpotBalance { .. } | Request::Balance { .. } | Request::Positions { .. }
        ) && !cx.store.loaded().balance
            && let Some(code) = error.venue_code.clone()
            && code != "50113"
            && let Some(kind) = rest_key_rejection(&code)
        {
            let read_key = self.options.read_credentials.is_some();
            let which = if read_key {
                "read-only API key"
            } else {
                "API key"
            };
            let refused = rejection(which, &code, &error.message, kind);
            self.reject_startup(cx, refused, kind == ErrorKind::AuthInvalid && !read_key);
            return;
        }
        match request {
            Request::SpotBalance { .. } => {
                // The retry below reads again for any refresh this one held.
                if let Some(spot) = &mut self.spot {
                    spot.in_flight = false;
                    spot.reread = false;
                }
            }
            Request::Balance { generation, .. } | Request::Positions { generation, .. } => {
                if self
                    .account
                    .join
                    .as_ref()
                    .is_some_and(|j| j.generation == generation)
                {
                    self.account.join = None;
                    let read = generation as u32;
                    self.account.fresh_positions.failed(cx, 0, read, &error);
                }
            }
            Request::Orders { .. } => self.account.orders_in_flight = false,
            Request::Config { context, .. } => {
                let _ = cx.finish_http_context(&context);
                self.config_failed(cx, &error);
                return;
            }
            Request::Leverage { context, .. } => {
                let _ = cx.fail_context(&context, error);
                return;
            }
            // The hold expires with a warning if the source never confirms.
            Request::LeverageRefresh { .. } => {
                cx.notice_error(Level::Warn, code::REQUEST_FAILED, &error);
                return;
            }
        }
        cx.retried_failure_error("okx.account:852", &error);
        if self.account.retry.is_none() {
            self.account.retry = Some(cx.set_timer(5_000.0));
        }
        if !self.is_spot() {
            self.read_fresh_positions_again(cx);
        }
    }

    /// A config answer no retry will fix: before the account is configured the start
    /// fails visibly (it used to retry forever with private reads never sent).
    fn config_unusable(&mut self, cx: &mut Cx<'_, Pending>, message: String) {
        if self.account.configured {
            self.config_failed(cx, &VenueError::new(message));
            return;
        }
        self.account.config_in_flight = false;
        cx.notice(Level::Error, code::CONFIG_INVALID, &message);
        cx.startup_failed(VenueError::new(message).kind(ErrorKind::Unsupported));
    }

    /// Clearing the in-flight flag lets the backoff timer re-enter account_start.
    fn config_failed(&mut self, cx: &mut Cx<'_, Pending>, error: &VenueError) {
        self.account.config_in_flight = false;
        if self.account.configured {
            self.account.config_read_at = cx.now;
            cx.notice_error(Level::Warn, code::REQUEST_FAILED, error);
        } else {
            if self.eea_authenticating(cx)
                && error.venue_code.as_deref() == Some("50113")
                && self.account.signature_rejections.refusals == 1
            {
                // This read still owns its one re-signed retry. A classified
                // auth event would terminate the shared probe before that retry.
                cx.retried_failure("okx.account:841", error.message.clone());
            } else {
                cx.retried_failure_error("okx.account:841", error);
            }
            let pause = std::mem::take(&mut self.account.config_pause_ms);
            self.account.startup.failed_after(cx, (), pause);
        }
    }

    /// A refused key can never pass the config read, so startup fails instead
    /// of polling. Only documented key codes count; 50113 only twice in a row,
    /// i.e. after one re-signed resend. Any other answer ends the run.
    pub(crate) fn config_rejected(&mut self, cx: &mut Cx<'_, Pending>, body: &str) -> bool {
        if self.account.configured {
            return false;
        }
        let credential = self.read_credential();
        let read_key = self.options.read_credentials.is_some();
        let which = if read_key {
            "read-only API key"
        } else {
            "API key"
        };
        let Some(error) = startup_key_refusal(
            body,
            credential,
            &mut self.account.signature_rejections,
            which,
        ) else {
            return false;
        };
        self.account.config_in_flight = false;
        let trading_key = error.kind == Some(ErrorKind::AuthInvalid) && !read_key;
        self.reject_startup(cx, error, trading_key);
        true
    }

    pub(crate) fn config_unanswered(&mut self) {
        self.account.signature_rejections = SignatureStreak::default();
    }

    pub(crate) fn eea_authenticating(&self, cx: &Cx<'_, Pending>) -> bool {
        self.options.eea
            && self.credentials.is_some()
            && !cx.frame_fed()
            && !self.account.configured
    }

    pub(crate) fn eea_config_required(&self, cx: &Cx<'_, Pending>) -> bool {
        self.eea_authenticating(cx) && self.account.early_config.is_none()
    }

    pub(crate) fn finish_eea_config(&mut self, cx: &mut Cx<'_, Pending>) -> Option<Result<(), ()>> {
        let staged = self.account.early_config.take()?;
        let valid = cx.validate_http_context(&staged.context);
        let _ = cx.finish_http_context(&staged.context);
        if let Err(error) = valid {
            self.config_unanswered();
            self.config_failed(cx, &error.read_venue_error());
            return Some(Err(()));
        }
        self.apply_config(cx, staged.mode_version, staged.hedged, staged.level);
        Some(Ok(()))
    }

    fn apply_config(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        mode_version: u64,
        hedged: bool,
        level: Option<u8>,
    ) {
        if self.account.configured {
            // A read sent before our own mode write cannot overrule it.
            if mode_version != self.account.mode_version {
                return;
            }
            let level = level.unwrap_or(self.account.account_level);
            if hedged != cx.store.hedged() || level != self.account.account_level {
                cx.store.set_hedged(hedged);
                self.account.account_level = level;
                self.account_after_settings(cx);
            }
            return;
        }
        cx.store.set_hedged(hedged);
        self.account.account_level = level.unwrap_or(0);
        self.account.configured = true;
        self.ensure_feed(cx, PRIVATE);
        self.account_refresh(cx);
        if self.account.tick.is_none() {
            self.account.tick = Some(cx.set_timer(2_000.0));
        }
    }

    pub(crate) fn catalogue_rejected(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        kind: crate::InstrumentType,
        body: &str,
    ) -> bool {
        if !self.eea_authenticating(cx) {
            return false;
        }
        let credential = self.read_credential();
        let read_key = self.options.read_credentials.is_some();
        let which = if read_key {
            "read-only API key"
        } else {
            "API key"
        };
        let index = usize::from(kind == crate::InstrumentType::Futures);
        let Some(error) = startup_key_refusal(
            body,
            credential,
            &mut self.account.catalogue_rejections[index],
            which,
        ) else {
            return false;
        };
        let trading_key = error.kind == Some(ErrorKind::AuthInvalid) && !read_key;
        self.reject_startup(cx, error, trading_key);
        true
    }

    pub(crate) fn catalogue_unanswered(&mut self, kind: crate::InstrumentType) {
        self.account.catalogue_rejections[usize::from(kind == crate::InstrumentType::Futures)] =
            SignatureStreak::default();
    }

    pub(crate) fn socket_account_is_ready(&self) -> bool {
        self.account.ready
    }
    pub(crate) fn account_read_again(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.account.read_again && self.account.join.is_none() && !self.account.orders_in_flight
        {
            self.account.read_again = false;
            self.account_refresh(cx);
        }
        if self.account.source_orders_owed
            && !self.account.orders_in_flight
            && self.account.retry.is_none()
        {
            self.census(cx);
        }
        self.read_fresh_positions_again(cx);
    }

    pub(crate) fn socket_account_ready(&mut self, cx: &mut Cx<'_, Pending>, reopened: bool) {
        if self.account.configured {
            self.positions_gap(cx);
            self.account.positions_live = true;
            if reopened {
                self.account.join = None;
                self.account.generation += 1;
                self.account.orders_generation += 1;
                self.account.orders_in_flight = false;
                self.account.revision += 1;
            } else {
                // A startup read still running may predate the stream: read again after it.
                self.account.read_again =
                    self.account.join.is_some() || self.account.orders_in_flight;
            }
            self.account_refresh(cx);
        }
    }

    /// Fails startup once and retires every private retry, read or socket.
    pub(crate) fn reject_startup(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        error: VenueError,
        trading_key_refused: bool,
    ) {
        if std::mem::replace(&mut self.account.startup_rejected, true) {
            return;
        }
        self.account.startup.succeeded(cx, &());
        if let Some(staged) = self.account.early_config.take() {
            let _ = cx.finish_http_context(&staged.context);
        }
        self.startup.succeeded(cx, crate::DiscoveryRead::Markets);
        self.startup.succeeded(cx, crate::DiscoveryRead::Tickers);
        self.account.fresh_positions.failed(cx, 0, u32::MAX, &error);
        for timer in [
            self.account.retry.take(),
            self.account.positions_reread.take(),
            self.account.amend_census.take(),
            self.account.amend_confirm.take(),
        ]
        .into_iter()
        .flatten()
        {
            cx.clear_timer(timer);
        }
        for channel in [PRIVATE, crate::BUSINESS] {
            if let Some(feed) = self.connections[channel].feed {
                cx.stop_socket_feed(feed);
            }
        }
        cx.notice_error(Level::Error, code::for_startup_error(&error), &error);
        cx.startup_failed(error);
        // As Bybit: a refused trading key also stops the host's login loop.
        if trading_key_refused {
            cx.deactivate();
        }
    }

    pub(crate) fn account_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) -> bool {
        if self.account.positions_reread == Some(timer) {
            self.account.positions_reread = None;
            if cx.store.loaded().positions && self.positions_prove_nothing(cx) {
                self.reconcile(cx, false);
            }
            return true;
        }
        if self.account.fresh_positions_timer == Some(timer) {
            self.account.fresh_positions_timer = None;
            if self.account.fresh_positions.owed(0) {
                self.reconcile(cx, false);
            }
            return true;
        }
        if self.account.tick == Some(timer) {
            self.account.tick = Some(cx.set_timer(2_000.0));
            if self.account.configured && cx.now - self.account.config_read_at >= CONFIG_POLL_MS {
                self.account_start(cx);
            }
            self.recalculate(cx);
            self.account.fills.retain(|_, at| cx.now - *at < 120_000.0);
            self.account
                .order_versions
                .retain(|_, (_, at, terminal)| !*terminal || cx.now - *at < 600_000.0);
            return true;
        }
        if self.account.startup.on_timer(timer).is_some() {
            self.account_start(cx);
            return true;
        }
        if self.account.amend_census == Some(timer) || self.account.amend_confirm == Some(timer) {
            if self.account.amend_census == Some(timer) {
                self.account.amend_census = None;
            } else {
                self.account.amend_confirm = None;
            }
            // A census already running may predate the ack: owe one after it.
            if self.account.orders_in_flight {
                self.account.source_orders_owed = true;
            } else if self.account.configured {
                self.census(cx);
            }
            return true;
        }
        if self.account.census_follow_up == Some(timer) {
            self.account.census_follow_up = None;
            // A census already running may predate what asked for this one: owe one after it.
            if self.account.orders_in_flight {
                self.account.source_orders_owed = true;
            } else if self.account.configured {
                self.census(cx);
            }
            return true;
        }
        if self.account.retry == Some(timer) {
            self.account.retry = None;
            if self.account.configured {
                self.account_refresh(cx);
            } else {
                self.account_start(cx);
            }
            return true;
        }
        false
    }

    fn leverage_result(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        data: &str,
        symbol: &str,
        inst_id: &str,
        version: u64,
    ) -> Result<String, String> {
        let rows = serde_json::from_str::<Vec<LeverageRow<'_>>>(data)
            .map_err(|_| "malformed OKX leverage-info".to_owned())?;
        // Cross leverage is per instrument on OKX; hedge mode repeats it per side.
        let leverage = rows
            .iter()
            .filter(|r| r.inst_id == inst_id && r.mgn_mode == "cross")
            .filter_map(|r| r.lever.parse::<f64>().ok())
            .find(|v| v.is_finite() && *v > 0.0)
            .ok_or_else(|| format!("OKX returned no cross leverage for {symbol}"))?;
        // A leverage write since this read was sent owns the setting; report it.
        let leverage = if self
            .account
            .leverage_versions
            .get(symbol)
            .copied()
            .unwrap_or(0)
            == version
        {
            cx.store.update_setting(symbol, |s| {
                s.leverage = leverage;
                s.margin_type = Some(MarginType::Cross);
            });
            leverage
        } else {
            cx.store.setting(symbol).map_or(leverage, |s| s.leverage)
        };
        #[derive(serde::Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Fetched {
            buy_leverage: f64,
            sell_leverage: f64,
            margin_type: MarginType,
            position_mode: PositionMode,
        }
        serde_json::to_string(&Fetched {
            buy_leverage: leverage,
            sell_leverage: leverage,
            margin_type: MarginType::Cross,
            position_mode: if cx.store.hedged() {
                PositionMode::Hedged
            } else {
                PositionMode::Oneway
            },
        })
        .map_err(|e| e.to_string())
    }

    /// Exposure on an instrument whose catalog row was malformed holds the snapshot;
    /// any other unlisted instrument was filtered or delisted and is skipped.
    fn unlisted_exposure(&mut self, cx: &mut Cx<'_, Pending>, inst_id: &str) -> bool {
        if !self.skipped_instruments.contains(inst_id) {
            return false;
        }
        if self
            .account
            .skipped_instruments_logged
            .insert(inst_id.into())
        {
            cx.notice(Level::Error, code::ROW_SKIPPED,
                format!("OKX {inst_id} has open exposure but its instrument row was malformed; it is not shown"),
            );
        }
        true
    }

    /// A working order on a catalogue-malformed market holds the snapshot; others are skipped.
    fn unlisted_order(&mut self, cx: &mut Cx<'_, Pending>, inst_id: &str, invalid: &mut bool) {
        if self.unlisted_exposure(cx, inst_id) {
            *invalid = true;
            cx.hold_order_coverage();
            cx.notice(
                Level::Warn,
                code::SNAPSHOT_DISCARDED,
                "OKX working order market unavailable; preserving order snapshot",
            );
        } else {
            self.unlisted_skipped(cx, inst_id);
        }
    }

    fn unlisted_skipped(&mut self, cx: &mut Cx<'_, Pending>, inst_id: &str) {
        if self.account.unlisted_logged.insert(inst_id.into()) {
            cx.notice(
                Level::Warn,
                code::ROW_SKIPPED,
                format!(
                    "OKX {inst_id} is not a listed market; its positions and orders are skipped"
                ),
            );
        }
    }

    fn setting(cx: &mut Cx<'_, Pending>, position: &Position) {
        cx.store.update_setting(&position.symbol, |s| {
            s.leverage = position.leverage;
            s.margin_type = position.margin_type;
        });
    }

    pub(crate) fn account_prices(&mut self, cx: &mut Cx<'_, Pending>) {
        if let Some(spot) = &mut self.spot {
            let loaded = cx.store.loaded();
            if spot.unvalued && loaded.positions {
                spot.publish_aggregate(cx.store);
                self.account.ready = loaded.orders && cx.store.loaded().balance;
            }
            return;
        }
        if self.account.valuation_pending {
            let mut positions = cx.store.positions().to_vec();
            let mut risk_updates = Vec::new();
            for position in &mut positions {
                let Some(market) = cx.store.market(&position.symbol) else {
                    continue;
                };
                let Some(risk) = self.account.risk.get(&position.id) else {
                    continue;
                };
                if market.is_inverse == Some(true)
                    && risk.currency.eq_ignore_ascii_case(&market.base)
                    && let Some(rate) = Self::public_currency_rate(cx.store, &risk.currency)
                {
                    let contracts = position.notional / rate;
                    let imr = risk.native_imr * rate;
                    let upl = risk.native_upl * rate;
                    if !contracts.is_finite() || !imr.is_finite() || !upl.is_finite() {
                        cx.notice(
                            Level::Warn,
                            code::VALUATION_UNAVAILABLE,
                            "OKX collateral FX overflow; retaining previous account valuation",
                        );
                        return;
                    }
                    position.contracts = contracts;
                    position.unrealized_pnl = num::adjust(upl, market.precision.price);
                    risk_updates.push((position.id.clone(), imr, upl));
                }
            }
            if !risk_updates.is_empty() {
                for (id, imr, upl) in risk_updates {
                    if let Some(risk) = self.account.risk.get_mut(&id) {
                        risk.imr = imr;
                        risk.upl = upl;
                    }
                }
                // In place: a price says nothing about which positions are open.
                cx.store.update_positions(|held| {
                    if let Some(valued) = positions.iter().find(|p| p.id == held.id) {
                        held.clone_from(valued);
                    }
                });
            }
            self.recalculate(cx);
            self.account.ready = cx.store.loaded().positions
                && cx.store.loaded().orders
                && cx.store.loaded().balance;
        }
    }

    /// Whether a listed market could still give this currency a public USD rate.
    pub(super) fn has_usd_market(store: &safe_cex_engine::Store, currency: &str) -> bool {
        store
            .markets()
            .iter()
            .any(|market| market.base.eq_ignore_ascii_case(currency) && stable(&market.quote))
    }

    pub(super) fn public_currency_rate(
        store: &safe_cex_engine::Store,
        currency: &str,
    ) -> Option<f64> {
        if stable(currency) {
            return Some(1.0);
        }
        for preference in 0..3 {
            for market in store.markets().iter().filter(|market| {
                let priority = if market.id.ends_with("-SWAP") {
                    if market.quote.eq_ignore_ascii_case("USDT") {
                        0
                    } else {
                        1
                    }
                } else {
                    2
                };
                market.base.eq_ignore_ascii_case(currency)
                    && stable(&market.quote)
                    && preference == priority
            }) {
                if let Some(rate) = store.ticker(&market.symbol).and_then(|ticker| {
                    [ticker.mark, ticker.last]
                        .into_iter()
                        .find(|price| price.is_finite() && *price > 0.0)
                }) {
                    return Some(rate);
                }
            }
        }
        None
    }

    fn currency_rate(&self, cx: &Cx<'_, Pending>, currency: &str) -> Option<f64> {
        Self::public_currency_rate(cx.store, currency).or_else(|| {
            // Position notional below uses only a validated native/public mark.
            cx.store.positions().iter().find_map(|position| {
                let market = cx.store.market(&position.symbol)?;
                if !market.base.eq_ignore_ascii_case(currency)
                    || !["USD", "USDT", "USDC"]
                        .iter()
                        .any(|coin| market.quote.eq_ignore_ascii_case(coin))
                    || position.contracts <= 0.0
                {
                    return None;
                }
                let price = position.notional / position.contracts;
                (price.is_finite() && price > 0.0).then_some(price)
            })
        })
    }

    fn publish_currencies(&self, cx: &mut Cx<'_, Pending>) {
        // A level OKX did not say is shown as the common one.
        let currencies = if matches!(self.account.account_level, 0 | 2) {
            self.account
                .equity
                .iter()
                .map(|(currency, equity)| {
                    let risks = || {
                        cx.store
                            .positions()
                            .iter()
                            .filter_map(|p| self.account.risk.get(&p.id))
                            .chain(self.account.second.values().map(|(_, risk)| risk))
                            .filter(|p| &p.currency == currency)
                    };
                    let native_used = risks().map(|p| p.native_imr).fold(0.0, add);
                    let native_upnl = risks().map(|p| p.native_upl).fold(0.0, add);
                    let native_used = cx
                        .store
                        .orders()
                        .iter()
                        .filter(|o| {
                            o.status == OrderStatus::Open
                                && o.kind == OrderType::Limit
                                && !o.reduce_only
                        })
                        .filter_map(|o| {
                            let m = cx.store.market(&o.symbol)?;
                            let (leverage, margin_currency, _) =
                                self.account.order_leverage.get(&o.id)?;
                            if margin_currency != currency {
                                return None;
                            }
                            let mut used = o.remaining * o.price / leverage * 1.1;
                            if m.is_inverse == Some(true) {
                                let px = self.reference_price(cx, m, o.price);
                                used = if px > 0.0 { used / px } else { 0.0 };
                            }
                            Some(used)
                        })
                        .fold(native_used, add);
                    CurrencyBalance {
                        currency: currency.clone(),
                        balance: Balance {
                            used: native_used,
                            free: subtract(*equity, native_used),
                            total: subtract(*equity, native_upnl),
                            upnl: native_upnl,
                        },
                    }
                })
                .collect()
        } else {
            Vec::new()
        };
        cx.store.set_currency_balances(currencies);
    }

    fn recalculate(&mut self, cx: &mut Cx<'_, Pending>) {
        if !self.account.equity_loaded {
            return;
        }
        self.publish_currencies(cx);
        // The USD balance keeps its previous value until every currency row reads again.
        if self.account.aggregate_held {
            return;
        }
        let collateral = self
            .account
            .total_equity
            .or_else(|| {
                self.account
                    .equity
                    .iter()
                    .try_fold(0.0, |total, (currency, equity)| {
                        let rate = if *equity == 0.0 {
                            1.0
                        } else {
                            self.currency_rate(cx, currency)?
                        };
                        let total = total + equity * rate;
                        total.is_finite().then_some(total)
                    })
            })
            .filter(|total| total.is_finite());
        let Some(collateral) = collateral else {
            if !self.account.valuation_pending {
                cx.notice(Level::Warn, code::VALUATION_UNAVAILABLE, "OKX collateral price unavailable; retaining native currencies and previous USD balance");
            }
            self.account.valuation_pending = true;
            return;
        };
        // Native position marks prove startup FX, but the first public price
        // must supersede them without waiting for another account poll.
        self.account.valuation_pending = self.account.total_equity.is_none()
            && self.account.equity.iter().any(|(currency, equity)| {
                *equity != 0.0 && Self::public_currency_rate(cx.store, currency).is_none()
            });
        let collateral = usd(collateral);
        let risks = || {
            let second = self.account.second.values().map(|(_, risk)| risk);
            self.account.risk.values().chain(second)
        };
        let used = usd(risks().map(|risk| risk.imr).sum());
        let upnl = usd(risks().map(|risk| risk.upl).sum());
        if !used.is_finite() || !upnl.is_finite() {
            cx.notice(
                Level::Warn,
                code::VALUATION_UNAVAILABLE,
                "OKX collateral risk invalid; retaining previous USD balance",
            );
            return;
        }
        let orders = usd(cx
            .store
            .orders()
            .iter()
            .filter(|o| {
                o.status == OrderStatus::Open && o.kind == OrderType::Limit && !o.reduce_only
            })
            .map(|o| {
                o.remaining * o.price
                    / self
                        .account
                        .order_leverage
                        .get(&o.id)
                        .map(|(leverage, ..)| *leverage)
                        .unwrap_or(1.0)
            })
            .sum::<f64>()
            * 1.1);
        cx.store.set_balance(Balance {
            used,
            free: usd(collateral - used - orders),
            total: usd(collateral - upnl),
            upnl,
        });
    }

    fn execution(&mut self, cx: &mut Cx<'_, Pending>, row: &OrderRow<'_>) {
        if !matches!(row.state, "filled" | "partially_filled") {
            return;
        }
        let (Ok(size), Ok(price)) = (row.fill_sz.parse::<f64>(), row.fill_px.parse::<f64>()) else {
            return;
        };
        if !size.is_finite() || size <= 0.0 || !price.is_finite() || price <= 0.0 {
            return;
        }
        let Some(m) = cx.store.market_by_id(row.inst_id) else {
            return;
        };
        let amount = self.contracts_to_base(cx, m, size, price);
        if !amount.is_finite() || amount <= 0.0 {
            return;
        }
        let key = if !row.trade_id.is_empty() && row.trade_id != "0" {
            format!("{}:{}:{}", row.inst_id, row.ord_id, row.trade_id)
        } else {
            format!(
                "{}:{}:{}:{}:{}",
                row.inst_id,
                row.ord_id,
                if row.fill_time.is_empty() {
                    row.u_time
                } else {
                    row.fill_time
                },
                row.fill_px,
                row.fill_sz
            )
        };
        if let std::collections::hash_map::Entry::Vacant(entry) = self.account.fills.entry(key) {
            entry.insert(cx.now);
            #[cfg(not(target_arch = "wasm32"))]
            let symbol = m.symbol.clone();
            cx.fill(Fill {
                id: (!row.trade_id.is_empty() && row.trade_id != "0")
                    .then(|| row.trade_id.to_owned()),
                order_id: row.ord_id.into(),
                symbol: m.symbol.clone(),
                side: side(row.side),
                price,
                amount,
            });
            // A triggered child may fill in its first frame, before any row is
            // stored: its fill names the algo itself (AGT-196). Native only.
            #[cfg(not(target_arch = "wasm32"))]
            cx.order_triggered(&symbol, row.ord_id, [row.algo_id, row.algo_cl_ord_id]);
        }
    }

    /// A working order on a market the catalogue lacks, held as a census holds it: one this
    /// account may hold exposure on leaves the list stale until a census covers it.
    fn unlisted_stream_order(&mut self, cx: &mut Cx<'_, Pending>, inst_id: &str, state: &str) {
        if terminal_state(state) || !self.unlisted_exposure(cx, inst_id) {
            return;
        }
        cx.hold_order_coverage();
        self.census_follow_up(cx, cx.now + CENSUS_FOLLOW_UP_MS);
    }

    /// A working order the stream reported but the SDK cannot read may still rest: the list
    /// no longer covers it, so a census must, and the user is told once (TEAL-935).
    fn unreadable_stream_order(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        inst_id: &str,
        ord_id: &str,
        algo_id: &str,
        state: &str,
    ) {
        if terminal_state(state) {
            return;
        }
        let id = if algo_id.is_empty() { ord_id } else { algo_id };
        let symbol = cx
            .store
            .market_by_id(inst_id)
            .map(|m| m.symbol.clone())
            .unwrap_or_default();
        if id.is_empty() {
            cx.hold_order_coverage();
        } else {
            cx.hold_order_coverage_on(&symbol);
            cx.order_unreadable(id, &symbol);
            self.account.unreadable_observations += 1;
            let seen = (self.account.unreadable_observations, symbol);
            self.account.stream_unreadable.insert(id.to_owned(), seen);
        }
        self.census_follow_up(cx, cx.now + CENSUS_FOLLOW_UP_MS);
    }

    pub(crate) fn private_message(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        channel: usize,
        message: Message<'_>,
    ) {
        if !self.connections[channel]
            .feed
            .is_some_and(|f| cx.socket_authenticated(f))
        {
            return;
        }
        let Some(data) = message.data else {
            return;
        };
        match message.arg.channel {
            "orders" | "orders-algo" | "algo-advance" => {
                let readable = serde_json::from_str::<Vec<OrderRow<'_>>>(data.get())
                    .is_err()
                    .then(|| readable_rows(data.get()))
                    .flatten();
                let rows = readable.as_deref().unwrap_or(data.get());
                let mut applied = false;
                // Row by row: one the SDK cannot decode must not hide the rows after it.
                let _ = json::each::<&serde_json::value::RawValue>(rows, |item| {
                    let Ok(row) = serde_json::from_str::<OrderRow<'_>>(item.get()) else {
                        let row =
                            serde_json::from_str::<RowIdentity>(item.get()).unwrap_or_default();
                        if unmodelled_algo(&row.ord_type)
                            || !self.streamed_order_in_scope(
                                &row.td_mode,
                                &row.inst_id,
                                &row.inst_type,
                            )
                        {
                            return;
                        }
                        // No readable instrument is unreadable, as the census rejects it.
                        if row.inst_id.is_empty() || cx.store.market_by_id(&row.inst_id).is_some() {
                            self.unreadable_stream_order(
                                cx,
                                &row.inst_id,
                                &row.ord_id,
                                &row.algo_id,
                                &row.state,
                            );
                        } else {
                            self.unlisted_stream_order(cx, &row.inst_id, &row.state);
                        }
                        return;
                    };
                    if unmodelled_algo(row.ord_type)
                        || !self.streamed_order_in_scope(row.td_mode, row.inst_id, row.inst_type)
                    {
                        return;
                    }
                    if row.inst_id.is_empty() {
                        self.unreadable_stream_order(cx, "", row.ord_id, row.algo_id, row.state);
                        return;
                    }
                    if cx.store.market_by_id(row.inst_id).is_none() {
                        cx.notice(
                            Level::Warn,
                            code::SNAPSHOT_DISCARDED,
                            "OKX order update market unavailable; preserving previous orders",
                        );
                        self.unlisted_stream_order(cx, row.inst_id, row.state);
                        return;
                    }
                    // A working row that decodes but maps to no order (an OCO with no trigger)
                    // proves nothing, as in a census: no version or leg moves for it.
                    if !valid_order(&row)
                        || (!terminal_state(row.state) && self.orders(cx, &row).is_empty())
                    {
                        self.unreadable_stream_order(
                            cx,
                            row.inst_id,
                            row.ord_id,
                            row.algo_id,
                            row.state,
                        );
                        return;
                    }
                    let id = if row.algo_id.is_empty() {
                        row.ord_id
                    } else {
                        row.algo_id
                    };
                    self.account.stream_unreadable.remove(id);
                    cx.order_readable(id);
                    // Finality protects order state, not execution delivery order.
                    self.execution(cx, &row);
                    let failed = matches!(row.state, "order_failed" | "partially_failed");
                    let terminal =
                        failed || matches!(row.state, "filled" | "canceled" | "mmp_canceled");
                    let triggered = row.state == "effective";
                    // A triggered order's row carries its parent's algoId but is its own
                    // order: filed under the parent, the parent's final state would drop it.
                    let algo_row = matches!(
                        row.ord_type,
                        "trigger" | "conditional" | "oco" | "move_order_stop"
                    );
                    let native_id = if algo_row { row.algo_id } else { row.ord_id };
                    self.trading.acknowledged.remove(native_id);
                    if terminal {
                        self.trading.forget_link(native_id);
                    }
                    if matches!(row.state, "filled" | "canceled" | "mmp_canceled") {
                        cx.order_ended(native_id);
                    }
                    // cancelSource 31: the post-only order would take liquidity.
                    // https://www.okx.com/docs-v5/en/#order-book-trading-trade-ws-order-channel
                    if row.state == "canceled"
                        && row.cancel_source == "31"
                        && !self.account.order_final(native_id)
                    {
                        let error = safe_cex_engine::VenueError::post_only_refused(
                            "OKX post-only order cancelled",
                            "The post-only order will take liquidity in taker orders",
                        )
                        .venue_code("31");
                        let orders = self.orders(cx, &row);
                        cx.exchange_cancelled_row(orders.first(), &error);
                    }
                    if failed && !self.account.order_final(native_id) {
                        let error = safe_cex_engine::VenueError::new(format!(
                            "OKX {} order {native_id} on {} failed (state {}, code {})",
                            row.ord_type, row.inst_id, row.state, row.fail_code
                        ))
                        .venue_message(format!("{}, code {}", row.state, row.fail_code));
                        let orders = self.orders(cx, &row);
                        let stops = orders.iter().all(|order| {
                            matches!(
                                order.kind,
                                OrderType::StopLoss
                                    | OrderType::TakeProfit
                                    | OrderType::TrailingStopLoss
                            )
                        });
                        // In hedge mode the position side says it too, for an order placed elsewhere.
                        let closes = stops
                            && (orders.iter().any(|order| order.reduce_only)
                                || matches!(
                                    (row.pos_side, row.side),
                                    ("long", "sell") | ("short", "buy")
                                ));
                        // 51169 (no position to close) stays `Other`: OKX also answered it beside an
                        // open position, to a stop that named another margin mode (README).
                        let refusal = match row.fail_code {
                            "51008" | "51119" | "51127" | "51131" => {
                                TriggerRefusal::InsufficientMargin
                            }
                            "51020" => TriggerRefusal::BelowMinimum(None),
                            _ => TriggerRefusal::Other,
                        };
                        // https://www.okx.com/docs-v5/en/#order-book-trading-algo-trading-ws-algo-orders-channel
                        let fired = match row.actual_side {
                            "sl" => Some(OrderType::StopLoss),
                            "tp" => Some(OrderType::TakeProfit),
                            _ => None,
                        };
                        cx.trigger_refused(&orders, fired, closes, refusal, &error);
                    }
                    if !terminal
                        && !triggered
                        && self
                            .account
                            .order_versions
                            .get(native_id)
                            .is_some_and(|(_, _, final_state)| *final_state)
                    {
                        return;
                    }
                    applied = true;
                    self.account.revision += 1;
                    self.account.order_versions.insert(
                        native_id.into(),
                        (self.account.revision, cx.now, terminal || triggered),
                    );
                    let orders = self.orders(cx, &row);
                    if matches!(row.ord_type, "oco" | "conditional" | "trigger")
                        && row.state == "live"
                    {
                        self.drop_deleted_legs(cx, row.algo_id, &orders);
                    }
                    for mut order in orders {
                        keep_client_order_id(cx.store, &mut order);
                        if terminal || triggered {
                            self.trading.algo_orders.remove(&order.id);
                        } else if matches!(
                            row.state,
                            "live" | "partially_filled" | "partially_effective" | "pause"
                        ) && let Some(observed) =
                            crate::trading::ObservedAlgo::new(&row, &order)
                        {
                            self.trading.algo_orders.insert(order.id.clone(), observed);
                        }
                        if terminal || triggered {
                            self.account.order_leverage.remove(&order.id);
                        }
                        self.account.order_versions.insert(
                            order.id.clone(),
                            (self.account.revision, cx.now, terminal || triggered),
                        );
                        if terminal {
                            cx.store.set_order_status(
                                &order.id,
                                if row.state == "filled" {
                                    OrderStatus::Closed
                                } else {
                                    OrderStatus::Canceled
                                },
                            );
                        } else if triggered {
                            cx.store.remove_orders(&[&order.id]);
                        } else if matches!(
                            row.state,
                            "live" | "partially_filled" | "partially_effective" | "pause"
                        ) {
                            self.account
                                .order_leverage
                                .insert(order.id.clone(), self.order_margin(&row));
                            cx.store.upsert_order(order);
                        }
                    }
                });
                // A fill or cancel frees reserved margin now, not at the next read or tick (TEAL-271).
                if applied {
                    self.recalculate(cx);
                }
            }
            "positions" if !self.is_spot() => {
                let mut valid = false;
                let mut unread = false;
                let mut named = HashSet::new();
                let missing = cx.store.positions_complete_except().to_vec();
                let readable = serde_json::from_str::<Vec<PositionRow<'_>>>(data.get())
                    .is_err()
                    .then(|| readable_rows(data.get()))
                    .flatten();
                let rows = readable.as_deref().unwrap_or(data.get());
                let decoded =
                    json::each::<PositionRow<'_>>(rows, |row| {
                        if let Some(row) = self.position(cx, &row) {
                            let Some((p, risk)) = self.listed_row(cx, row) else {
                                valid = true;
                                return;
                            };
                            valid = true;
                            named.insert(p.id.clone());
                            self.account.revision += 1;
                            self.account
                                .position_versions
                                .insert(p.id.clone(), self.account.revision);
                            Self::setting(cx, &p);
                            if p.contracts == 0.0 {
                                self.account.risk.remove(&p.id);
                            } else {
                                self.account.risk.insert(p.id.clone(), risk);
                            }
                            cx.store.upsert_position(p);
                        } else if cx.store.market_by_id(row.inst_id).is_some() {
                            unread = true;
                        } else if missing.iter().any(|name| **name == *row.inst_id) {
                            // The list already misses it: only its end needs a new one.
                            let size = row.pos.parse::<f64>();
                            unread |= !size.is_ok_and(|size| size.is_finite() && size != 0.0);
                        } else if row.pos.parse::<f64>().ok() != Some(0.0) {
                            unread = true;
                            cx.notice(Level::Warn, code::SNAPSHOT_DISCARDED,
                            "OKX owned position market unavailable; preserving previous positions",
                        );
                        }
                    });
                if self.position_left_out(cx, &message, named) || unread || decoded.is_err() {
                    self.positions_unproven(cx);
                }
                if !valid {
                    return;
                }
                self.recalculate(cx);
            }
            "account" if self.is_spot() => {
                let Some(spot) = &mut self.spot else { return };
                let Ok(items) =
                    serde_json::from_str::<Vec<&serde_json::value::RawValue>>(data.get())
                else {
                    return;
                };
                if let [item] = items.as_slice()
                    && let Some(rows) = crate::spot::balance_rows(item.get())
                {
                    spot.update(rows);
                    // OKX may split its first push, so only a full read can start the total.
                    if !spot.seeded {
                        return;
                    }
                    spot.publish(cx.store);
                    let loaded = cx.store.loaded();
                    self.account.ready = loaded.orders && loaded.balance && loaded.positions;
                }
            }
            "account" => {
                let mut equity = 0.0;
                let mut count = 0;
                let mut details: Vec<(String, f64)> = Vec::new();
                let mut invalid = false;
                let decoded = json::each::<AccountPush<'_>>(data.get(), |row| {
                    let Ok(total) = row.total_eq.parse::<f64>() else {
                        invalid = true;
                        return;
                    };
                    if !total.is_finite() {
                        invalid = true;
                        return;
                    }
                    equity += total;
                    count += 1;
                    for detail in row.details {
                        let Ok(value) = detail.eq.parse::<f64>() else {
                            invalid = true;
                            continue;
                        };
                        if !value.is_finite()
                            || detail.ccy.is_empty()
                            || details.iter().any(|(ccy, _)| ccy == detail.ccy)
                        {
                            invalid = true;
                            continue;
                        }
                        details.push((detail.ccy.into(), value));
                    }
                });
                if decoded.is_err() || invalid || count == 0 || !equity.is_finite() {
                    return;
                }
                for (ccy, equity) in details {
                    if let Some((_, current)) = self
                        .account
                        .equity
                        .iter_mut()
                        .find(|(currency, _)| currency == &ccy)
                    {
                        *current = equity;
                    } else {
                        self.account.equity.push((ccy, equity));
                    }
                }
                self.account.revision += 1;
                self.account.balance_version = self.account.revision;
                self.account.total_equity = Some(equity);
                self.account.aggregate_held = false;
                self.account.equity_loaded = true;
                self.recalculate(cx);
            }
            _ => {}
        }
    }

    /// The row to list for this one: itself, the second position when the listed one closed, or none
    /// when the listed position in the other mode stays.
    fn listed_row(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        row: (Position, RiskValues),
    ) -> Option<(Position, RiskValues)> {
        let id = row.0.id.clone();
        let Some(listed) = other_mode(cx.store, &row.0).cloned() else {
            if !flat(&row.0) {
                return Some(row);
            }
            let second = self.account.second.remove(&id);
            self.publish_second(cx);
            return Some(second.unwrap_or(row));
        };
        if flat(&row.0) {
            if self.account.second.remove(&id).is_some() {
                self.account.second_changed(&id);
                self.publish_second(cx);
            }
            return None;
        }
        // Two known positions never trade places while both are open.
        let takes_over = !self.account.second.contains_key(&id)
            && row.0.margin_type == Some(self.mode_to_list(cx.store, &row.0, &listed));
        let (second, lists) = if takes_over {
            let risk = self.account.risk.get(&id).cloned().unwrap_or_default();
            ((listed, risk), Some(row))
        } else {
            (row, None)
        };
        self.account.second_changed(&id);
        self.account.second.insert(id, second);
        self.publish_second(cx);
        lists
    }

    /// Of a full list's rows, keeps those to list and files each second position. `kept` names the IDs
    /// whose known second position this list does not settle.
    fn set_second_apart(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        rows: Vec<(Position, RiskValues)>,
        kept: impl Fn(&str) -> bool,
    ) -> Vec<(Position, RiskValues)> {
        let before = std::mem::take(&mut self.account.second);
        let known: HashSet<_> = before.keys().cloned().collect();
        let mut second: HashMap<_, _> = before.into_iter().filter(|(id, _)| kept(id)).collect();
        let mut listed: Vec<(Position, RiskValues)> = Vec::with_capacity(rows.len());
        for mut row in rows {
            let twin = listed.iter_mut().find(|(p, _)| {
                p.id == row.0.id && !flat(p) && !flat(&row.0) && p.margin_type != row.0.margin_type
            });
            let Some(twin) = twin else {
                listed.push(row);
                continue;
            };
            let id = row.0.id.clone();
            let held = cx.store.positions().iter().find(|p| p.id == id && !flat(p));
            let mode = held
                .filter(|_| known.contains(&id))
                .and_then(|held| held.margin_type)
                .unwrap_or_else(|| self.mode_to_list(cx.store, &row.0, &twin.0));
            if row.0.margin_type == Some(mode) {
                std::mem::swap(twin, &mut row);
            }
            second.insert(id, row);
        }
        self.account.second = second;
        self.publish_second(cx);
        listed
    }

    /// Which of two positions with one ID to list: the one a resting order of ours closes, else cross,
    /// the only mode this engine opens. It comes from OKX's own rows, so a reload agrees.
    fn mode_to_list(
        &self,
        store: &safe_cex_engine::Store,
        one: &Position,
        other: &Position,
    ) -> MarginType {
        // In one-way mode the two can be on opposite sides.
        let ours = |position: &Position| {
            let closes = match position.side {
                PositionSide::Long => OrderSide::Sell,
                PositionSide::Short => OrderSide::Buy,
            };
            store.orders().iter().any(|order| {
                let leg = order.extra.as_ref().and_then(|extra| extra.position_side);
                order.symbol == position.symbol
                    && order.side == closes
                    && order.status == OrderStatus::Open
                    && leg.is_none_or(|leg| leg == position.side)
                    && (self.account.order_leverage.get(&order.id))
                        .is_some_and(|(.., mode)| mode.is_some() && *mode == position.margin_type)
            })
        };
        let (isolated, cross) = if one.margin_type == Some(MarginType::Isolated) {
            (one, other)
        } else {
            (other, one)
        };
        if ours(isolated) && !ours(cross) {
            MarginType::Isolated
        } else {
            MarginType::Cross
        }
    }

    /// The first order list may show that the other position is the one to list.
    fn relist_by_orders(&mut self, cx: &mut Cx<'_, Pending>) {
        let ids: Vec<_> = self.account.second.keys().cloned().collect();
        for id in ids {
            let Some((second, _)) = self.account.second.get(&id) else {
                continue;
            };
            let Some(listed) = other_mode(cx.store, second).cloned() else {
                continue;
            };
            if second.margin_type != Some(self.mode_to_list(cx.store, second, &listed)) {
                continue;
            }
            let risk = self.account.risk.remove(&id).unwrap_or_default();
            let Some((position, next)) = self.account.second.insert(id.clone(), (listed, risk))
            else {
                continue;
            };
            self.account.risk.insert(id, next);
            Self::setting(cx, &position);
            cx.store.upsert_position(position);
        }
        self.publish_second(cx);
    }

    fn publish_second(&self, cx: &mut Cx<'_, Pending>) {
        let rows = self.account.second_rows();
        if rows != cx.store.second_positions() {
            cx.store.set_second_positions(rows);
        }
    }

    fn position(
        &self,
        cx: &Cx<'_, Pending>,
        p: &PositionRow<'_>,
    ) -> Option<(Position, RiskValues)> {
        let m = cx.store.market_by_id(p.inst_id)?;
        let pos = p.pos.parse::<f64>().ok().filter(|v| v.is_finite())?;
        let finite = |value: &str| value.parse::<f64>().ok().filter(|value| value.is_finite());
        if (!p.imr.is_empty() && finite(p.imr).is_none_or(|value| value < 0.0))
            || (!p.upl.is_empty() && finite(p.upl).is_none())
        {
            return None;
        }
        let (initial_margin, unrealized) = if pos == 0.0 {
            (0.0, 0.0)
        } else {
            // Isolated positions omit IMR and report their locked margin instead.
            // An open row with unavailable risk cannot replace proven account data.
            let initial = if p.imr.is_empty() && p.mgn_mode == "isolated" {
                finite(p.margin).filter(|value| *value >= 0.0)?
            } else {
                finite(p.imr)?
            };
            (initial, finite(p.upl)?)
        };
        let side = if p.pos_side == "short" || (p.pos_side == "net" && pos < 0.0) {
            PositionSide::Short
        } else {
            PositionSide::Long
        };
        let id = if cx.store.hedged() {
            format!(
                "{}:{}",
                m.symbol,
                if side == PositionSide::Long {
                    "long"
                } else {
                    "short"
                }
            )
        } else {
            m.symbol.clone()
        };
        let mark = finite(p.mark_px)
            .filter(|price| *price > 0.0)
            .or_else(|| {
                cx.store.ticker(&m.symbol).and_then(|ticker| {
                    [ticker.mark, ticker.last]
                        .into_iter()
                        .find(|price| price.is_finite() && *price > 0.0)
                })
            })
            .unwrap_or(0.0);
        if pos != 0.0 && mark == 0.0 {
            return None;
        }
        let reference = mark;
        let contracts = self.contracts_to_base(cx, m, pos.abs(), reference);
        if pos != 0.0 && contracts <= 0.0 {
            return None;
        }
        let margin_currency = if p.ccy.is_empty() {
            self.products
                .get(&m.id)
                .map_or("", |i| i.settle_ccy.as_str())
        } else {
            p.ccy
        };
        let margin_factor =
            if m.is_inverse == Some(true) && margin_currency.eq_ignore_ascii_case(&m.base) {
                reference
            } else {
                1.0
            };
        let native_imr = initial_margin;
        let native_upl = unrealized;
        let initial_margin = if pos == 0.0 {
            0.0
        } else {
            initial_margin * margin_factor
        };
        let unrealized = if pos == 0.0 {
            0.0
        } else {
            unrealized * margin_factor
        };
        if !initial_margin.is_finite() || !unrealized.is_finite() {
            return None;
        }
        let leverage = if p.lever.is_empty() {
            cx.store.setting(&m.symbol).map_or(0.0, |s| s.leverage)
        } else {
            num::parse(p.lever)
        };
        Some((
            Position {
                id,
                symbol: m.symbol.clone(),
                side,
                entry_price: if pos == 0.0 {
                    0.0
                } else {
                    num::parse(p.avg_px)
                },
                notional: if m.is_inverse == Some(true) {
                    scaled(pos.abs(), m.contract_size.unwrap_or(1.0))
                } else {
                    pos.abs() * mark * m.contract_size.unwrap_or(1.0)
                },
                leverage,
                // It decides a closing order's `tdMode`, so a row that names no mode stays cross.
                margin_type: Some(if p.mgn_mode == "isolated" {
                    MarginType::Isolated
                } else {
                    MarginType::Cross
                }),
                position_mode: Some(if cx.store.hedged() {
                    PositionMode::Hedged
                } else {
                    PositionMode::Oneway
                }),
                unrealized_pnl: if pos == 0.0 {
                    0.0
                } else {
                    num::adjust(unrealized, m.precision.price)
                },
                realized_pnl: None,
                contracts,
                liquidation_price: num::parse(p.liq_px),
                margin_size: None,
                last_update: None,
            },
            RiskValues {
                imr: initial_margin,
                upl: unrealized,
                currency: margin_currency.into(),
                native_imr,
                native_upl,
            },
        ))
    }

    /// An amend-algos leg deletion leaves an `oco` a one-leg `conditional`; its
    /// update no longer lists the deleted leg, so that row goes (AGT-98). A
    /// reduce-only `trigger` amended across the reference price changes its
    /// leg suffix the same way. The version keeps an older census from restoring it.
    fn drop_deleted_legs(&mut self, cx: &mut Cx<'_, Pending>, algo_id: &str, listed: &[Order]) {
        for suffix in ["_sl", "_tp"] {
            let id = format!("{algo_id}{suffix}");
            if listed.iter().any(|o| o.id == id) || cx.store.order(&id).is_none() {
                continue;
            }
            cx.store.remove_orders(&[&id]);
            self.trading.algo_orders.remove(&id);
            self.account.order_leverage.remove(&id);
            self.account
                .order_versions
                .insert(id, (self.account.revision, cx.now, false));
        }
    }

    fn orders(&self, cx: &Cx<'_, Pending>, o: &OrderRow<'_>) -> Vec<Order> {
        let Some(m) = cx.store.market_by_id(o.inst_id) else {
            return Vec::new();
        };
        let filled = num::parse(o.acc_fill_sz);
        let reference = if matches!(
            o.ord_type,
            "trigger" | "oco" | "conditional" | "move_order_stop"
        ) {
            [
                o.last,
                o.px,
                o.ord_px,
                o.order_px,
                o.trigger_px,
                o.sl_trigger_px,
                o.tp_trigger_px,
            ]
        } else {
            [o.px, o.avg_px, o.fill_px, o.last, "", "", ""]
        }
        .into_iter()
        .map(num::parse)
        .find(|p| *p > 0.0)
        .unwrap_or_else(|| {
            cx.store
                .ticker(&m.symbol)
                .map_or(0.0, |t| if t.mark > 0.0 { t.mark } else { t.last })
        });
        let native = num::parse(o.sz).abs();
        let native = if self.is_spot() {
            crate::spot::order_size(native, filled, o.tgt_ccy, reference)
        } else {
            native
        };
        let mut legs = Vec::new();
        match o.ord_type {
            "trigger" => {
                let trigger = trigger(o.trigger_px_type);
                let reference = cx.store.ticker(&m.symbol).map_or(0.0, |t| match trigger {
                    _ if !self.price_delivered(&m.id, trigger) => 0.0,
                    StopTriggerType::MarkPrice => t.mark,
                    StopTriggerType::IndexPrice => t.index,
                    StopTriggerType::LastPrice => t.last,
                });
                let price = num::parse(o.trigger_px);
                let kind = if o.reduce_only && reference > 0.0 && price > 0.0 {
                    if (o.side == "sell" && price > reference)
                        || (o.side == "buy" && price < reference)
                    {
                        OrderType::TakeProfit
                    } else {
                        OrderType::StopLoss
                    }
                } else {
                    OrderType::Conditional
                };
                let suffix = match kind {
                    OrderType::StopLoss => "_sl",
                    OrderType::TakeProfit => "_tp",
                    _ => "",
                };
                legs.push((kind, suffix, price, Some(trigger)));
            }
            "oco" | "conditional" => {
                if num::parse(o.sl_trigger_px) > 0.0 {
                    legs.push((
                        OrderType::StopLoss,
                        "_sl",
                        num::parse(o.sl_trigger_px),
                        Some(trigger(o.sl_trigger_px_type)),
                    ));
                }
                if num::parse(o.tp_trigger_px) > 0.0 {
                    legs.push((
                        OrderType::TakeProfit,
                        "_tp",
                        num::parse(o.tp_trigger_px),
                        Some(trigger(o.tp_trigger_px_type)),
                    ));
                }
            }
            "move_order_stop" => {
                // moveTriggerPx is OKX's live trigger level, where the line is drawn and
                // dragged. Unpublished, the stop sits a callback behind where it trails from:
                // its activePx while activation is pending, else the current last (the
                // row's own `last` is its placement-time fill price, not today's).
                let trigger = num::parse(o.move_trigger_px);
                let base = pending_activation(o.active_px)
                    .unwrap_or_else(|| cx.store.ticker(&m.symbol).map_or(0.0, |t| t.last));
                let price = if trigger > 0.0 {
                    trigger
                } else if base > 0.0 {
                    let spread = num::parse(o.callback_spread);
                    let distance = if spread > 0.0 {
                        spread
                    } else {
                        base * num::parse(o.callback_ratio)
                    };
                    num::adjust(
                        if o.side == "buy" {
                            base + distance
                        } else {
                            base - distance
                        },
                        m.precision.price,
                    )
                } else {
                    0.0
                };
                legs.push((OrderType::TrailingStopLoss, "_tsl", price, None));
            }
            _ => legs.push((
                if matches!(o.ord_type, "market" | "optimal_limit_ioc") {
                    OrderType::Market
                } else {
                    OrderType::Limit
                },
                "",
                num::parse(o.px),
                None,
            )),
        }
        // Same allow-list as valid_order: mmp/elp and other regular types carry an ordId.
        let algo = matches!(
            o.ord_type,
            "trigger" | "conditional" | "oco" | "move_order_stop"
        );
        legs.into_iter()
            .map(|(kind, suffix, price, trigger_type)| {
                let trailing = kind == OrderType::TrailingStopLoss;
                let remaining_native = if trailing {
                    0.0
                } else {
                    native - if algo { 0.0 } else { filled }
                };
                Order {
                    id: format!("{}{suffix}", if algo { o.algo_id } else { o.ord_id }),
                    parent_id: None,
                    status: OrderStatus::Open,
                    symbol: m.symbol.clone(),
                    kind,
                    side: side(o.side),
                    price,
                    amount: if trailing { 0.0 } else { native },
                    filled: if algo {
                        0.0
                    } else {
                        self.contracts_to_base(cx, m, filled, reference)
                    },
                    remaining: self.contracts_to_base(cx, m, remaining_native, reference),
                    reduce_only: !self.is_spot() && (trailing || o.reduce_only),
                    close: None,
                    client_order_id: if algo {
                        (!o.algo_cl_ord_id.is_empty()).then(|| o.algo_cl_ord_id.into())
                    } else {
                        (!o.cl_ord_id.is_empty()).then(|| o.cl_ord_id.into())
                    },
                    time_in_force: Some(if o.ord_type == "post_only" {
                        TimeInForce::PostOnly
                    } else {
                        TimeInForce::GoodTillCancel
                    }),
                    last_update: cx.now,
                    trigger_type,
                    take_profit: None,
                    stop_loss: None,
                    extra: Some(OrderExtra {
                        remaining_native: Some(remaining_native),
                        filled_in_placement_units: (!algo).then_some(filled),
                        conditional_order_price: if o.ord_type == "trigger" {
                            let p = num::parse(if o.ord_px.is_empty() {
                                o.order_px
                            } else {
                                o.ord_px
                            });
                            (p > 0.0).then_some(p)
                        } else if matches!(o.ord_type, "oco" | "conditional") {
                            let p = num::parse(if kind == OrderType::StopLoss {
                                o.sl_ord_px
                            } else {
                                o.tp_ord_px
                            });
                            (p != 0.0).then_some(p)
                        } else {
                            None
                        },
                        // Hedge mode ignores `reduceOnly`, so only the row's own leg says what
                        // it closes (TEAL-487). Net-mode rows name `net`.
                        position_side: match o.pos_side {
                            "long" => Some(PositionSide::Long),
                            "short" => Some(PositionSide::Short),
                            _ => None,
                        },
                        ..OrderExtra::default()
                    }),
                }
            })
            .collect()
    }
}

pub(crate) fn side(side: &str) -> OrderSide {
    if side == "sell" {
        OrderSide::Sell
    } else {
        OrderSide::Buy
    }
}
pub(crate) fn trigger(value: &str) -> StopTriggerType {
    match value {
        "mark" => StopTriggerType::MarkPrice,
        "index" => StopTriggerType::IndexPrice,
        _ => StopTriggerType::LastPrice,
    }
}

fn flat(position: &Position) -> bool {
    position.contracts == 0.0 && position.notional == 0.0
}

/// The listed position this row is not about: cross and isolated share our position id. OKX also
/// sends a size-0 cross row when an entry is placed or cancelled beside an isolated one (TEAL-1313).
fn other_mode<'a>(store: &'a safe_cex_engine::Store, row: &Position) -> Option<&'a Position> {
    store
        .positions()
        .iter()
        .find(|held| held.id == row.id && !flat(held) && held.margin_type != row.margin_type)
}

/// An open position row on a listed market whose only missing input is a price.
fn mark_pending(cx: &Cx<'_, Pending>, p: &PositionRow<'_>) -> bool {
    let Some(m) = cx.store.market_by_id(p.inst_id) else {
        return false;
    };
    let priced = |price: f64| price.is_finite() && price > 0.0;
    p.pos
        .parse::<f64>()
        .is_ok_and(|pos| pos.is_finite() && pos != 0.0)
        && !p.mark_px.parse::<f64>().is_ok_and(priced)
        && !cx
            .store
            .ticker(&m.symbol)
            .is_some_and(|t| priced(t.mark) || priced(t.last))
}

/// An OKX order's client ID never changes, so a row that omits it keeps the one
/// already known; a bracket entry's link lives there (TEAL-19).
fn keep_client_order_id(store: &safe_cex_engine::Store, order: &mut Order) {
    if order.client_order_id.as_deref().is_none_or(str::is_empty) {
        order.client_order_id = store
            .order(&order.id)
            .and_then(|known| known.client_order_id.clone())
            .filter(|id| !id.is_empty());
    }
}

/// OKX algo types the SDK deliberately does not model (iceberg, TWAP and chase algos, pushed
/// on `algo-advance` and `orders-algo`): their rows are skipped, never unreadable, and no census
/// lists them (`ORDER_KINDS`), so they leave the list current (TEAL-935 review B). An algo
/// type not named here or in `valid_order` is still unreadable.
pub(crate) fn unmodelled_algo(ord_type: &str) -> bool {
    matches!(ord_type, "iceberg" | "twap" | "chase")
}

fn valid_order(o: &OrderRow<'_>) -> bool {
    let algo = matches!(
        o.ord_type,
        "trigger" | "conditional" | "oco" | "move_order_stop"
    );
    if !matches!(o.side, "buy" | "sell") || (if algo { o.algo_id } else { o.ord_id }).is_empty() {
        return false;
    }
    if algo && o.sz.is_empty() {
        return true;
    }
    o.sz.parse::<f64>().is_ok_and(|n| n.is_finite() && n >= 0.0)
        && (algo
            || o.acc_fill_sz
                .parse::<f64>()
                .is_ok_and(|n| n.is_finite() && n >= 0.0))
}

/// A failed account read, classified by the OKX table: the native code from
/// the envelope when there is one, else the HTTP status. The text is unchanged.
pub(crate) fn read_error(response: &Response<'_>, message: String) -> VenueError {
    use safe_cex_engine::classify::{self, Released};
    let envelope = serde_json::from_str::<Envelope<'_>>(response.body).ok();
    let native = envelope
        .as_ref()
        .filter(|envelope| !envelope.code.is_empty() && envelope.code != "0")
        .map(|envelope| crate::trading::native(envelope.code, envelope.msg));
    classify::read(
        &crate::trading::CODES,
        Released::Response(response),
        native.as_ref(),
        message,
    )
    .error
}

/// OKX REST authentication codes that no retry can fix (docs-v5 "Error Code",
/// 501xx). Timestamp codes 50102/50112 and every other code stay transient.
pub(crate) fn rest_key_rejection(code: &str) -> Option<ErrorKind> {
    match code {
        "50100" | "50110" | "50120" => Some(ErrorKind::AuthPermission),
        "50101" | "50103" | "50104" | "50105" | "50111" | "50113" | "50114" | "50119" => {
            Some(ErrorKind::AuthInvalid)
        }
        _ => None,
    }
}

/// OKX WebSocket login codes for a missing or refused key or passphrase (60xxx).
fn socket_key_rejection(code: &str) -> Option<ErrorKind> {
    matches!(code, "60005" | "60024" | "60032").then_some(ErrorKind::AuthInvalid)
}

pub(crate) fn rejection(which: &str, code: &str, msg: &str, kind: ErrorKind) -> VenueError {
    let mut error = VenueError::new(format!("OKX rejected the {which} ({code}): {msg}"))
        .kind(kind)
        .venue_code(code);
    if !msg.is_empty() {
        error = error.venue_message(msg);
    }
    error
}

pub(crate) fn socket_login_error(code: &str, msg: &str) -> VenueError {
    rejection(
        "API key login",
        code,
        msg,
        socket_key_rejection(code).unwrap_or(ErrorKind::Internal),
    )
}

/// Private reads keep one physical attempt inside the shared 20 s deadline.
fn read_policy(credential: Option<Credential>) -> Policy {
    Policy {
        operation: Operation::Read,
        credential,
        timeout_ms: 20_000,
        pacing: None,
        retry: RetryPolicy::Never,
    }
}

impl Request {
    pub(crate) fn startup_sections(&self) -> safe_cex_engine::startup::Sections {
        use safe_cex_engine::startup::Sections as S;
        match self {
            Self::Config { .. } => S::ACCOUNT,
            Self::Balance { .. } => S::BALANCE,
            Self::SpotBalance { .. } => S::BALANCE.union(S::POSITIONS),
            Self::Positions { .. } => S::POSITIONS,
            Self::Orders { .. } => S::ORDERS,
            _ => S::NONE,
        }
    }
}

#[cfg(test)]
mod key_refusal_tests {
    use super::*;
    use safe_cex_engine::classify::{Intent, Native, NativeCode, Verdict};

    /// A write and a read refused with the same key code carry the same kind.
    #[test]
    fn write_and_read_key_refusals_agree() {
        for code in 50000..50200 {
            let text = code.to_string();
            let Some(kind) = rest_key_rejection(&text) else {
                continue;
            };
            let native = Native {
                code: NativeCode::Int(code),
                message: "native",
            };
            let verdict = crate::trading::CODES.verdict(&native, Intent::Place);
            // 50113 (a rejected signature) is the one key refusal re-signed once.
            let expected = if code == 50113 {
                Verdict::RefusedResend(kind)
            } else {
                Verdict::Refused(kind)
            };
            assert_eq!(verdict, expected, "{code}");
        }
    }
}
