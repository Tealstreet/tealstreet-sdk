//! Account snapshots are committed only if their domain has not changed since
//! the request began. Executions are independent from order-state updates.
use crate::sign::{Credentials, Params};
use crate::wire::*;
use crate::{Backpack, Connection, Pending, REST};
use safe_cex_engine::ControlFrame;
use safe_cex_engine::Level;
use safe_cex_engine::coverage::SnapshotBuilder;
use safe_cex_engine::credential_selection::{SlotPolicy, Slots};
use safe_cex_engine::fence::StaleGuard;
use safe_cex_engine::fresh_positions::{self, FreshPositions};
use safe_cex_engine::json::ArrayAt;
use safe_cex_engine::log::code;
use safe_cex_engine::model::*;
use safe_cex_engine::request_context::{Error, RetryPolicy};
use safe_cex_engine::selected_read::{
    AdmittedRead, BackgroundReadError, ReadPolicy, ReadRequest, ReadRole, SelectedRead,
};
use safe_cex_engine::{
    Cx, Fill, Method, OrderSnapshotToken, Response, SocketId, TimerId, VenueError,
};
use std::collections::{HashMap, HashSet, VecDeque};

fn expiry_refusal(reason: &str) -> Option<safe_cex_engine::VenueError> {
    use safe_cex_engine::{ErrorCause, VenueError};
    Some(
        match reason {
            // StopWithoutPosition: a trigger cannot close an absent position.
            // https://docs.backpack.exchange/#tag/Streams/Order-update
            "StopWithoutPosition" => {
                VenueError::reduce_only_refused(reason).cause_code(ErrorCause::ReduceOnlyNoPosition)
            }
            // PostOnlyTaker: the post-only order would remove liquidity.
            // https://docs.backpack.exchange/#tag/Streams/Order-update
            "PostOnlyTaker" => {
                VenueError::post_only_refused("Backpack post-only order cancelled", reason)
            }
            _ => return None,
        }
        .venue_code(reason),
    )
}

const STALE_SNAPSHOT_LIMIT: u8 = 2;
const SKIP_LOG_LIMIT: usize = 4_096;
/// How soon `readPositions` tries again after a newer stream row overtook a read.
const FRESH_POSITIONS_RETRY_MS: f64 = 500.0;

#[derive(Clone, Copy)]
pub enum Next {
    Positions,
    Balance,
    Orders,
    Finish,
    None,
}
pub struct Request {
    read: AdmittedRead,
    data: ReadData,
}
enum ReadData {
    Info {
        revision: u64,
    },
    Positions {
        rows: SnapshotBuilder<String, Position>,
        /// An owned row on a catalogue-malformed market keeps the last snapshot.
        hold: bool,
        /// Markets outside the catalogue whose rows this read could not keep.
        unlisted: Vec<String>,
        /// A row that did not parse: the list proves nothing for whoever asked.
        malformed: bool,
        read: u32,
        revision: u64,
        next: Next,
    },
    Balance {
        revision: u64,
        recalculate: bool,
        next: Next,
    },
    Orders {
        rows: SnapshotBuilder<String, Order>,
        repairs: Vec<crate::trading::Repair>,
        observations: Vec<crate::repair::Observation>,
        /// Native mapping-time decisions, applied only after whole-read admission.
        unpriced: Vec<(String, bool)>,
        /// A working order on a catalogue-malformed market keeps the last snapshot.
        hold: bool,
        token: OrderSnapshotToken,
        next: Next,
    },
}

impl ReadData {
    fn next(&self) -> Next {
        match self {
            Self::Info { .. } => Next::Positions,
            Self::Positions { next, .. }
            | Self::Balance { next, .. }
            | Self::Orders { next, .. } => *next,
        }
    }
    fn positions_number(&self) -> Option<u32> {
        match self {
            Self::Positions { read, .. } => Some(*read),
            _ => None,
        }
    }
}

/// `/api/v1/orders` without a symbol lists every open order in one answer, triggers included.
const ORDERS_READ: safe_cex_engine::order_read_cover::OrderReadScope<'static> =
    safe_cex_engine::order_read_cover::OrderReadScope::Account {
        key: "orders",
        account: &["orders"],
    };

pub struct Account {
    pub credentials: Option<Credentials>,
    pub active: bool,
    pub socket: Connection,
    pub leverage: f64,
    pub leverage_revision: u64,
    pub positions_revision: u64,
    /// Numbers every positions read, so `readPositions` can name one it may trust.
    positions_issued: u32,
    /// The newest positions read has not ended yet.
    positions_in_flight: bool,
    pub(crate) fresh_positions: FreshPositions,
    fresh_positions_timer: Option<TimerId>,
    pub balance_revision: u64,
    balance_guard: StaleGuard,
    tick: Option<TimerId>,
    orders_timer: Option<TimerId>,
    /// A refresh ask no accepted orders read has answered yet.
    orders_owed: bool,
    fill_timer: Option<TimerId>,
    last_fill_read: f64,
    order_times: HashMap<String, f64>,
    pub native_attachments: HashSet<String>,
    position_times: HashMap<String, f64>,
    executions: HashSet<String>,
    execution_order: VecDeque<String>,
    /// Trigger orders labelled before any price existed; relabelled at the seed.
    pub unpriced_triggers: HashSet<String>,
    /// Symbols (empty when unidentified) whose skipped position row was already logged.
    position_skips: HashSet<String>,
    /// Order ids (empty when unidentified) whose skipped row was already logged.
    order_skips: HashSet<String>,
}
impl Default for Account {
    fn default() -> Self {
        Self {
            credentials: None,
            active: false,
            socket: Connection::default(),
            leverage: 1.0,
            leverage_revision: 0,
            positions_revision: 0,
            positions_issued: 0,
            positions_in_flight: false,
            fresh_positions: FreshPositions::default(),
            fresh_positions_timer: None,
            balance_revision: 0,
            balance_guard: StaleGuard::default(),
            tick: None,
            orders_timer: None,
            orders_owed: false,
            fill_timer: None,
            last_fill_read: f64::NEG_INFINITY,
            order_times: HashMap::new(),
            native_attachments: HashSet::new(),
            position_times: HashMap::new(),
            executions: HashSet::new(),
            execution_order: VecDeque::new(),
            unpriced_triggers: HashSet::new(),
            position_skips: HashSet::new(),
            order_skips: HashSet::new(),
        }
    }
}

/// A skipped row is an error only when the store has no copy for it to keep.
/// What a row that failed to decode still says about its identity.
#[derive(serde::Deserialize, Default)]
#[serde(default)]
struct RowIdentity {
    #[serde(deserialize_with = "lenient")]
    id: String,
    #[serde(deserialize_with = "lenient")]
    symbol: String,
    #[serde(deserialize_with = "lenient")]
    status: String,
}
/// A string field, or empty when it holds anything else; one bad field keeps the rest.
fn lenient<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    use serde::Deserialize;
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Field<'a> {
        Text(#[serde(borrow)] Str<'a>),
        Other(serde::de::IgnoredAny),
    }
    Ok(match Field::deserialize(d)? {
        Field::Text(text) => text.into_owned(),
        Field::Other(_) => String::new(),
    })
}
fn skip_level(stored: bool) -> Level {
    if stored { Level::Warn } else { Level::Error }
}
/// Logs a skipped row once per `key` until it maps again; polls would otherwise repeat it.
fn log_skip(
    cx: &mut Cx<'_, Pending>,
    logged: &mut HashSet<String>,
    key: &str,
    level: Level,
    message: impl Into<String>,
) {
    if logged.len() >= SKIP_LOG_LIMIT {
        logged.clear();
    }
    if logged.insert(key.to_owned()) {
        cx.notice(level, code::ROW_SKIPPED, message);
    }
}
pub fn side(text: &str) -> OrderSide {
    if text == "Bid" {
        OrderSide::Buy
    } else {
        OrderSide::Sell
    }
}
pub fn status(text: &str) -> OrderStatus {
    match text {
        "Filled" => OrderStatus::Closed,
        "Cancelled" | "Expired" | "TriggerFailed" => OrderStatus::Canceled,
        _ => OrderStatus::Open,
    }
}
pub fn tif(text: &str) -> TimeInForce {
    match text {
        "IOC" => TimeInForce::ImmediateOrCancel,
        "FOK" => TimeInForce::FillOrKill,
        "PO" => TimeInForce::PostOnly,
        _ => TimeInForce::GoodTillCancel,
    }
}

pub fn trigger_type(text: &str) -> Option<StopTriggerType> {
    match text {
        "MarkPrice" => Some(StopTriggerType::MarkPrice),
        "LastPrice" => Some(StopTriggerType::LastPrice),
        "IndexPrice" => Some(StopTriggerType::IndexPrice),
        _ => None,
    }
}

pub fn kind(
    store: &safe_cex_engine::Store,
    symbol: &str,
    side: OrderSide,
    native: &str,
    trigger: Option<f64>,
) -> OrderType {
    if !native.eq_ignore_ascii_case("Market") {
        return OrderType::Limit;
    }
    let Some(price) = trigger else {
        return OrderType::Market;
    };
    // A placeholder ticker has no last price yet; mark is the next best reference.
    let last = store
        .ticker(symbol)
        .map(|t| if t.last > 0.0 { t.last } else { t.mark })
        .unwrap_or(0.0);
    if last == 0.0
        || (side == OrderSide::Sell && price < last)
        || (side == OrderSide::Buy && price > last)
    {
        OrderType::StopLoss
    } else {
        OrderType::TakeProfit
    }
}

fn unpriced(store: &safe_cex_engine::Store, symbol: &str) -> bool {
    store
        .ticker(symbol)
        .is_none_or(|t| t.last <= 0.0 && t.mark <= 0.0)
}

pub fn order(row: OrderRow<'_>, store: &safe_cex_engine::Store) -> Result<Order, &'static str> {
    let quantity = row.base_quantity()?;
    let side = side(&row.side);
    let trigger = row.trigger_price.map(|n| n.0);
    let amount = if trigger.is_some() {
        row.trigger_quantity.map_or(quantity, |n| n.0)
    } else {
        quantity
    };
    Ok(Order {
        id: row.id.into_owned(),
        parent_id: None,
        status: status(&row.status),
        kind: kind(store, &row.symbol, side, &row.order_type, trigger),
        symbol: row.symbol.into_owned(),
        side,
        price: trigger.unwrap_or(row.price),
        amount,
        filled: row.executed_quantity,
        remaining: amount - row.executed_quantity,
        reduce_only: row.reduce_only.unwrap_or(trigger.is_some()),
        close: None,
        client_order_id: row.client_id.map(|id| id.to_string()),
        time_in_force: Some(if row.post_only {
            TimeInForce::PostOnly
        } else {
            tif(&row.time_in_force)
        }),
        last_update: row.created_at,
        trigger_type: row.trigger_by.as_deref().and_then(trigger_type),
        take_profit: row
            .attachments
            .take_profit_trigger_price
            .as_ref()
            .map(|n| n.0),
        stop_loss: row
            .attachments
            .stop_loss_trigger_price
            .as_ref()
            .map(|n| n.0),
        extra: (trigger.is_some() && row.order_type.eq_ignore_ascii_case("Limit")
            || row.attachments.linked())
        .then_some(OrderExtra {
            tp_trigger_type: row
                .attachments
                .take_profit_trigger_by
                .as_deref()
                .and_then(trigger_type),
            sl_trigger_type: row
                .attachments
                .stop_loss_trigger_by
                .as_deref()
                .and_then(trigger_type),
            conditional_order_price: (trigger.is_some()
                && row.order_type.eq_ignore_ascii_case("Limit"))
            .then_some(row.price),
            ..Default::default()
        }),
    })
}

#[allow(clippy::too_many_arguments)]
fn position(
    symbol: String,
    quantity: f64,
    entry: f64,
    notional: f64,
    upnl: f64,
    liquidation: f64,
    leverage: f64,
    now: f64,
) -> Position {
    let side = if quantity >= 0.0 {
        PositionSide::Long
    } else {
        PositionSide::Short
    };
    Position {
        id: format!(
            "{symbol}-{}",
            if quantity >= 0.0 { "long" } else { "short" }
        ),
        symbol,
        side,
        entry_price: entry,
        notional: if notional == 0.0 {
            (quantity * entry).abs()
        } else {
            notional
        },
        leverage,
        margin_type: Some(MarginType::Cross),
        position_mode: Some(PositionMode::Hedged),
        unrealized_pnl: upnl,
        realized_pnl: None,
        contracts: quantity.abs(),
        liquidation_price: liquidation,
        margin_size: None,
        last_update: Some(now),
    }
}

impl Backpack {
    pub(crate) fn order_stream_time(&self, id: &str) -> f64 {
        self.account.order_times.get(id).copied().unwrap_or(0.0)
    }
    pub(crate) fn account_start(&mut self, cx: &mut Cx<'_, Pending>) {
        let provider_only = self.options.identity.is_some() && self.options.key.is_none();
        if self.options.public_data_only
            || (!provider_only && self.options.key.as_ref().is_none_or(String::is_empty))
        {
            return;
        }
        self.account.credentials = match (&self.options.key, &self.options.secret) {
            (Some(key), Some(secret)) => match Credentials::new(key.clone(), secret) {
                Ok(mut c) => {
                    if let Some(window) = self
                        .options
                        .recv_window
                        .filter(|n| n.is_finite() && *n > 0.0)
                    {
                        c.window = window.min(60000.0) as u32;
                    }
                    Some(c)
                }
                Err(e) => {
                    cx.notice(Level::Error, code::CONFIG_INVALID, e);
                    None
                }
            },
            _ => None,
        };
        self.account.active = provider_only || self.account.credentials.is_some();
        if self.account.active {
            cx.store.set_hedged(true);
            self.leverage_settings(cx);
            self.account_info(cx);
        }
    }
    pub(crate) fn repair_refresh(&mut self, cx: &mut Cx<'_, Pending>) {
        self.orders_read(cx, Next::None);
        self.positions_read(cx, Next::None);
        self.balance_read(cx, false, Next::None);
    }
    /// A refresh ask: read now, or once the startup read has loaded the account.
    pub(crate) fn refresh_orders(&mut self, cx: &mut Cx<'_, Pending>) {
        self.account.orders_owed = true;
        if cx.store.loaded().orders {
            self.orders_read(cx, Next::None);
        }
    }
    /// An overtaken read leaves its ask owed: read again soon, not at the next poll.
    fn retry_owed_orders(&mut self, cx: &mut Cx<'_, Pending>) {
        if !self.account.orders_owed {
            return;
        }
        if let Some(timer) = self.account.orders_timer.take() {
            cx.clear_timer(timer);
        }
        self.account.orders_timer = Some(cx.set_timer(1000.0));
    }
    fn account_recover(&mut self, cx: &mut Cx<'_, Pending>) {
        if cx.now.is_finite() && self.account.tick.is_none() {
            self.account.tick = Some(cx.set_poll_timer(10000.0));
        }
    }
    fn account_read(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        path: &'static str,
        data: ReadData,
        stream: bool,
    ) {
        let positions = data.positions_number();
        if self
            .options
            .read_credentials_status
            .is_some_and(|status| status.is_err())
            || (self.options.read_credentials_status.is_some()
                && self.options.read_identity.is_none())
        {
            self.positions_unsent(cx, positions);
            return;
        }
        let primary = self
            .account
            .active
            .then(|| self.options.identity.clone())
            .flatten();
        let slots = Slots::new(
            primary,
            self.options.read_identity.clone(),
            SlotPolicy::default(),
        );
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
            Err(BackgroundReadError::Admission(Error::Capacity | Error::TimedOut)) => {
                self.account_recover(cx);
                self.positions_unsent(cx, positions);
                return;
            }
            Err(_) => {
                self.positions_unsent(cx, positions);
                return;
            }
        };
        let declaration = crate::sign::Request {
            method: Method::Get,
            path: path.into(),
            rows: vec![Params::new()],
            body: None,
            window: self.signing_window(),
        };
        if let Err((pending, reason)) = read.queue(
            cx,
            ReadRequest {
                method: Method::Get,
                url: format!("{REST}{path}"),
                body: None,
                stream: stream.then_some(ArrayAt::Root),
            },
            |identity| Box::new(crate::sign::Http::new(identity.clone(), declaration)),
            |read| Pending::Account(Box::new(Request { read, data })),
        ) {
            let Pending::Account(request) = pending else {
                unreachable!("account queue retains its exact request")
            };
            self.account_precommit_failed(cx, request, reason, reason.read_venue_error());
        }
    }
    fn account_info(&mut self, cx: &mut Cx<'_, Pending>) {
        self.account_read(
            cx,
            "/api/v1/account",
            ReadData::Info {
                revision: self.account.leverage_revision,
            },
            false,
        );
    }
    pub(crate) fn positions_read(&mut self, cx: &mut Cx<'_, Pending>, next: Next) {
        self.account.positions_revision += 1;
        self.account.positions_issued += 1;
        self.account.positions_in_flight = true;
        self.account_read(
            cx,
            "/api/v1/position",
            ReadData::Positions {
                rows: SnapshotBuilder::default(),
                hold: false,
                unlisted: vec![],
                malformed: false,
                read: self.account.positions_issued,
                revision: self.account.positions_revision,
                next,
            },
            true,
        );
    }
    /// `readPositions`: wait on the next positions read. One already out may predate the
    /// close, so it is followed by a new read and never answers.
    pub(crate) fn read_positions(&mut self, cx: &mut Cx<'_, Pending>) {
        if !self.account.active || !cx.store.loaded().positions {
            let error = VenueError::new("Backpack account is not loaded")
                .kind(safe_cex_engine::ErrorKind::InvalidInput);
            fresh_positions::refuse(cx, error);
            return;
        }
        let need = self.account.positions_issued + 1;
        if self.account.fresh_positions.admit(cx, vec![(0, need)]) {
            self.read_owed_positions(cx);
        }
    }
    fn read_owed_positions(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.account.fresh_positions.owed(0) && !self.account.positions_in_flight {
            self.positions_read(cx, Next::None);
        }
    }
    fn positions_unsent(&mut self, cx: &mut Cx<'_, Pending>, read: Option<u32>) {
        let error = VenueError::new("Backpack positions could not be read");
        self.positions_ended(cx, read, Err(error));
    }
    /// The newest read ended and answers who waited on it: `Some` names the unlisted markets
    /// of a committed list, `None` is a list a newer update overtook. Older reads settle nothing.
    fn positions_ended(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        read: Option<u32>,
        result: Result<Option<Vec<String>>, VenueError>,
    ) {
        let Some(read) = read.filter(|read| *read == self.account.positions_issued) else {
            return;
        };
        self.account.positions_in_flight = false;
        match result {
            Ok(Some(unlisted)) => self
                .account
                .fresh_positions
                .committed(cx, 0, read, &unlisted),
            Ok(None) => {}
            Err(error) => {
                // A refused rate must not be answered by another request at once.
                let limited = error.kind == Some(safe_cex_engine::ErrorKind::RateLimited);
                let through = if limited { u32::MAX } else { read };
                self.account.fresh_positions.failed(cx, 0, through, &error);
            }
        }
        if self.account.fresh_positions.predates(0, read) {
            self.read_owed_positions(cx);
        } else if self.account.fresh_positions.owed(0)
            && self.account.fresh_positions_timer.is_none()
        {
            self.account.fresh_positions_timer = Some(cx.set_timer(FRESH_POSITIONS_RETRY_MS));
        }
    }
    fn balance_read(&mut self, cx: &mut Cx<'_, Pending>, recalculate: bool, next: Next) {
        self.account.balance_revision += 1;
        self.account_read(
            cx,
            "/api/v1/capital/collateral",
            ReadData::Balance {
                revision: self.account.balance_revision,
                recalculate,
                next,
            },
            false,
        );
    }
    fn orders_read(&mut self, cx: &mut Cx<'_, Pending>, next: Next) {
        // Starting a newer native read supersedes every older read.
        cx.store.invalidate_order_snapshots();
        let Some(token) = cx.store.begin_orders_snapshot() else {
            cx.notice(
                Level::Error,
                code::SNAPSHOT_DISCARDED,
                "Backpack order snapshot authority exhausted",
            );
            self.next_account(cx, next);
            return;
        };
        self.account_read(
            cx,
            "/api/v1/orders",
            ReadData::Orders {
                rows: SnapshotBuilder::default(),
                repairs: vec![],
                observations: vec![],
                unpriced: vec![],
                hold: false,
                token,
                next,
            },
            true,
        );
    }
    fn next_account(&mut self, cx: &mut Cx<'_, Pending>, next: Next) {
        match next {
            Next::Positions => self.positions_read(cx, Next::Balance),
            Next::Balance => self.balance_read(cx, true, Next::Orders),
            Next::Orders => self.orders_read(cx, Next::Finish),
            Next::Finish => {
                if !self.account.socket.started {
                    self.private_connect(cx);
                }
                if let Some(t) = self.account.tick.take() {
                    cx.clear_timer(t);
                }
                self.account.tick = Some(cx.set_poll_timer(10000.0));
            }
            Next::None => {}
        }
    }
    pub(crate) fn leverage_settings(&self, cx: &mut Cx<'_, Pending>) {
        let symbols: Vec<_> = cx
            .store
            .markets()
            .iter()
            .map(|m| m.symbol.clone())
            .collect();
        for symbol in symbols {
            cx.store.update_setting(&symbol, |s| {
                s.leverage = self.account.leverage;
                s.margin_type = Some(MarginType::Cross);
            });
        }
    }
    pub(crate) fn account_item(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        pending: &mut Request,
        item: &str,
    ) {
        if cx
            .validate_background_read_http_delivery(pending.read.context())
            .is_err()
        {
            return;
        }
        match &mut pending.data {
            ReadData::Positions {
                rows,
                hold,
                unlisted,
                malformed,
                ..
            } => {
                cx.store.invalidate_positions();
                let Ok(r) = serde_json::from_str::<PositionRow<'_>>(item) else {
                    *malformed = true;
                    self.reject_position(cx, rows, hold, item);
                    return;
                };
                self.account.position_skips.remove(r.symbol.as_ref());
                if (r.net_quantity != 0.0 || r.net_exposure_notional != 0.0)
                    && cx.store.market(&r.symbol).is_none()
                {
                    // A malformed catalogue row holds the snapshot; a filtered market is skipped.
                    if self.report_skipped_market(cx, &r.symbol) {
                        *hold = true;
                    } else {
                        self.report_unlisted_market(cx, &r.symbol);
                        for side in ["long", "short"] {
                            rows.reject(Some(format!("{}-{side}", r.symbol)));
                        }
                        unlisted.push(r.symbol.into_owned());
                    }
                } else if r.net_quantity != 0.0 || r.net_exposure_notional != 0.0 {
                    rows.push(position(
                        r.symbol.into_owned(),
                        r.net_quantity,
                        r.entry_price,
                        r.net_exposure_notional,
                        r.pnl_unrealized,
                        r.est_liquidation_price,
                        self.account.leverage,
                        cx.now,
                    ));
                }
            }
            ReadData::Orders {
                rows,
                repairs,
                observations,
                unpriced: pending_unpriced,
                hold,
                ..
            } => {
                observations.push(crate::repair::Observation::capture(item));
                let observation = observations.last_mut().expect("captured order evidence");
                // A row naming no market might belong to a carried one, so it proves nothing.
                let Some(r) = serde_json::from_str::<OrderRow<'_>>(item)
                    .ok()
                    .filter(|r| !r.symbol.is_empty())
                else {
                    observation.rejected();
                    self.reject_order(cx, rows, hold, item);
                    return;
                };
                if cx.store.market(&r.symbol).is_none() {
                    observation.rejected();
                    // Only a working order on a malformed market holds the snapshot.
                    if self.report_skipped_market(cx, &r.symbol) {
                        *hold |= status(&r.status) == OrderStatus::Open;
                    } else {
                        self.report_unlisted_market(cx, &r.symbol);
                    }
                } else {
                    if r.attachments.linked() {
                        self.account.native_attachments.insert(r.id.to_string());
                    }
                    // Prepare a candidate without queuing any side effect. The native
                    // amount still has to pass the shared strict order mapper below.
                    let repair = if r.trigger_price.is_some() && r.trigger_by.is_none() {
                        self.trigger_repair(cx, &r, crate::repair::fill_proof(item))
                            .ok()
                    } else {
                        None
                    };
                    let Ok(mapped) = order(r, cx.store) else {
                        observation.rejected();
                        self.reject_order(cx, rows, hold, item);
                        return;
                    };
                    // A row counts as mapped only after quantity admission succeeds.
                    self.account.order_skips.remove(mapped.id.as_str());
                    if let Some(repair) = repair {
                        repairs.push(repair);
                    }
                    let pending =
                        matches!(mapped.kind, OrderType::StopLoss | OrderType::TakeProfit)
                            && unpriced(cx.store, &mapped.symbol);
                    pending_unpriced.push((mapped.id.clone(), pending));
                    rows.push(mapped);
                }
            }
            _ => {}
        }
    }
    /// A malformed position row keeps its symbol's stored legs, or every leg when unnamed.
    /// Its quantity is unknown, so a catalogue-malformed market holds the snapshot.
    fn reject_position(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        rows: &mut SnapshotBuilder<String, Position>,
        hold: &mut bool,
        item: &str,
    ) {
        let symbol = serde_json::from_str::<RowIdentity>(item)
            .unwrap_or_default()
            .symbol;
        if !symbol.is_empty() && cx.store.market(&symbol).is_none() {
            if self.report_skipped_market(cx, &symbol) {
                *hold = true;
            } else {
                self.report_unlisted_market(cx, &symbol);
                for side in ["long", "short"] {
                    rows.reject(Some(format!("{symbol}-{side}")));
                }
            }
            return;
        }
        if symbol.is_empty() {
            let level = skip_level(!cx.store.positions().is_empty());
            let message = "Backpack skipped malformed position row without a symbol";
            log_skip(cx, &mut self.account.position_skips, "", level, message);
            rows.reject(None);
            return;
        }
        let ids = ["long", "short"].map(|side| format!("{symbol}-{side}"));
        let level = skip_level(ids.iter().any(|id| cx.store.position(id).is_some()));
        let message = format!("Backpack skipped malformed position row {symbol}");
        log_skip(
            cx,
            &mut self.account.position_skips,
            &symbol,
            level,
            message,
        );
        for id in ids {
            rows.reject(Some(id));
        }
    }
    /// A malformed order row keeps its stored copy, or every stored order when it has no id.
    /// One on a catalogue-malformed market holds the snapshot unless its status reads terminal.
    fn reject_order(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        rows: &mut SnapshotBuilder<String, Order>,
        hold: &mut bool,
        item: &str,
    ) {
        let row = serde_json::from_str::<RowIdentity>(item).unwrap_or_default();
        if !row.symbol.is_empty() && cx.store.market(&row.symbol).is_none() {
            if self.report_skipped_market(cx, &row.symbol) {
                *hold |= row.status.is_empty() || status(&row.status) == OrderStatus::Open;
            } else {
                self.report_unlisted_market(cx, &row.symbol);
            }
            return;
        }
        let id = row.id;
        if id.is_empty() {
            let level = skip_level(!cx.store.orders().is_empty());
            let message = "Backpack skipped malformed order row without an id";
            log_skip(cx, &mut self.account.order_skips, "", level, message);
            rows.reject(None);
            return;
        }
        let level = skip_level(cx.store.order(&id).is_some());
        let message = format!("Backpack skipped malformed order row {id}");
        log_skip(cx, &mut self.account.order_skips, &id, level, message);
        rows.reject(Some(id));
    }
    pub(crate) fn account_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        pending: Box<Request>,
        response: Response<'_>,
    ) {
        if cx
            .validate_background_read_http_delivery(pending.read.context())
            .is_err()
        {
            let _ = cx.finish_http_context(pending.read.context());
            self.positions_unsent(cx, pending.data.positions_number());
            return;
        }
        let Request { read, data } = *pending;
        let next = data.next();
        let positions = data.positions_number();
        if !(200..300).contains(&response.status) {
            cx.startup_read_refused(&crate::trading::http_failure(
                response.status,
                format!("Backpack refused the API key: {}", response.body),
            ));
            let refused = crate::trading::http_failure(
                response.status,
                format!("Backpack positions HTTP {}", response.status),
            );
            cx.retried_failure(
                "backpack.account:613",
                format!("Backpack HTTP {}: {}", response.status, response.body),
            );
            if cx.finish_http_context(read.context()).is_ok() && cx.now.is_finite() {
                self.next_account(cx, next);
            }
            self.positions_ended(cx, positions, Err(refused));
            return;
        }
        let mut fresh = Ok(None);
        let mut corrective_balance = None;
        let mut repairs = false;
        let result = (|| {
            match data {
                ReadData::Info { revision } => {
                    let r: AccountRow =
                        serde_json::from_str(response.body).map_err(|e| e.to_string())?;
                    if revision == self.account.leverage_revision {
                        self.account.leverage = if r.leverage_limit > 0.0 {
                            r.leverage_limit
                        } else {
                            1.0
                        };
                        self.leverage_settings(cx);
                    }
                }
                ReadData::Positions {
                    rows,
                    hold,
                    unlisted,
                    malformed,
                    read: _,
                    revision,
                    next: _,
                } => {
                    if hold || malformed {
                        fresh = Err(VenueError::new(
                            "Backpack positions: a row could not be read",
                        ));
                    }
                    if hold {
                        return Err("Backpack invalid positions".into());
                    }
                    if revision == self.account.positions_revision {
                        if rows.rejected() == 0 {
                            self.account.position_skips.clear();
                        }
                        // A rejected row cannot prove its position flat; keep the stored copy.
                        let complete = rows.rejected() == 0;
                        let rows =
                            rows.commit(cx.store.positions().iter().cloned(), |p| p.id.clone());
                        cx.store.set_positions(rows);
                        cx.store.reconcile_positions(complete);
                        if !malformed {
                            fresh = Ok(Some(unlisted));
                        }
                    }
                }
                ReadData::Balance {
                    revision,
                    recalculate,
                    next: _,
                } => {
                    let r: Collateral =
                        serde_json::from_str(response.body).map_err(|e| e.to_string())?;
                    let current = revision == self.account.balance_revision;
                    if self.account.balance_guard.admit_issued(
                        current,
                        revision,
                        STALE_SNAPSHOT_LIMIT,
                    ) {
                        cx.store.set_balance(Balance {
                            used: r.net_equity_locked,
                            free: r.net_equity_available,
                            total: r.net_equity,
                            upnl: if recalculate {
                                cx.store.positions().iter().map(|p| p.unrealized_pnl).sum()
                            } else {
                                r.pnl_unrealized
                            },
                        });
                        if !current {
                            corrective_balance = Some(recalculate);
                        }
                    }
                }
                ReadData::Orders {
                    rows,
                    repairs: native_repairs,
                    observations,
                    unpriced,
                    hold,
                    token,
                    next: _,
                } => {
                    if hold {
                        return Err("Backpack invalid orders".into());
                    }
                    let complete = rows.rejected() == 0;
                    let first = !cx.store.loaded().orders;
                    // The cover commits first: a repair may wait as long as its order rests, and
                    // uncertain-order holds must still lift meanwhile.
                    let committed = self.commit_orders(cx, rows, unpriced, &token);
                    let owed = std::mem::take(&mut self.account.orders_owed);
                    if owed && (first || !committed) {
                        self.account.orders_owed = true;
                        self.retry_owed_orders(cx);
                    }
                    if !committed || (native_repairs.is_empty() && self.repairs_is_empty()) {
                        return Ok(());
                    }
                    // The rows are published; this commit only issues the repair receipt.
                    let receipt = if self.repairs_need_receipt(cx, &native_repairs, complete) {
                        let issued = cx.commit_repair_snapshot(
                            read.context(),
                            [token],
                            None,
                            <[Order]>::to_vec,
                        );
                        if issued.is_none() {
                            return Ok(());
                        }
                        issued
                    } else {
                        None
                    };
                    self.repair_snapshot(
                        cx,
                        receipt.as_ref(),
                        read.context().leg(),
                        native_repairs,
                        observations,
                        complete,
                    );
                    repairs = true;
                }
            }
            Ok::<(), String>(())
        })();
        if let Err(message) = &result {
            cx.notice(Level::Error, code::STREAM_MALFORMED, message);
        }
        if cx.finish_http_context(read.context()).is_err() || !cx.now.is_finite() {
            self.positions_unsent(cx, positions);
            return;
        }
        if result.is_ok() {
            if let Some(recalculate) = corrective_balance {
                self.balance_read(cx, recalculate, Next::None);
            }
            if repairs {
                self.start_repairs(cx);
            }
        }
        self.next_account(cx, next);
        if result.is_err() {
            self.account_recover(cx);
        }
        self.positions_ended(cx, positions, fresh);
    }
    /// Publishes a whole orders list with the cover it proves; false when an order changed
    /// after the read went out, which leaves the stored rows as they are.
    fn commit_orders(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        rows: SnapshotBuilder<String, Order>,
        unpriced: Vec<(String, bool)>,
        token: &OrderSnapshotToken,
    ) -> bool {
        if !cx.store.orders_snapshot_current(token)
            || !cx
                .orders_read_refusals(ORDERS_READ, |_| true, rows.rows())
                .is_some_and(|refused| refused.is_empty())
        {
            return false;
        }
        if rows.rejected() == 0 {
            self.account.order_skips.clear();
        }
        for (id, pending) in unpriced {
            if pending {
                self.account.unpriced_triggers.insert(id);
            } else {
                self.account.unpriced_triggers.remove(&id);
            }
        }
        let unproven = rows.unproven().to_vec();
        let rows = rows.commit(cx.store.orders().iter().cloned(), |o| o.id.clone());
        let _ = cx.commit_orders_read(ORDERS_READ, |_| true, rows, &unproven);
        cx.store.set_orders_loaded();
        true
    }
    pub(crate) fn account_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        pending: Box<Request>,
        error: &str,
    ) {
        let positions = pending.data.positions_number();
        if cx.finish_http_context(pending.read.context()).is_err() || !cx.now.is_finite() {
            self.positions_unsent(cx, positions);
            return;
        }
        cx.retried_failure("backpack.account:613", error);
        self.next_account(cx, pending.data.next());
        let error = VenueError::new(format!("Backpack positions: {error}"));
        self.positions_ended(cx, positions, Err(error));
    }
    pub(crate) fn account_http_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        pending: Box<Request>,
        error: safe_cex_engine::VenueError,
    ) {
        if error.kind == Some(safe_cex_engine::ErrorKind::Timeout) {
            if cx.finish_http_context(pending.read.context()).is_ok() {
                self.account_recover(cx);
            }
            self.positions_ended(cx, pending.data.positions_number(), Err(error));
        } else {
            self.account_failed(cx, pending, &error.message);
        }
    }
    pub(crate) fn account_precommit_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        pending: Box<Request>,
        reason: Error,
        error: safe_cex_engine::VenueError,
    ) {
        let positions = pending.data.positions_number();
        if cx.finish_http_context(pending.read.context()).is_err() {
            self.positions_unsent(cx, positions);
            return;
        }
        let transient = matches!(reason, Error::Capacity | Error::TimedOut)
            || (reason == Error::Invalid
                && matches!(
                    error.kind,
                    Some(
                        safe_cex_engine::ErrorKind::Network
                            | safe_cex_engine::ErrorKind::Timeout
                            | safe_cex_engine::ErrorKind::Internal
                    )
                ));
        if transient {
            self.account_recover(cx);
        }
        self.positions_ended(cx, positions, Err(error));
    }
    pub(crate) fn private_open(&mut self, cx: &mut Cx<'_, Pending>, socket: SocketId) {
        if self.account.credentials.is_none()
            && let Some(identity) = self.options.identity.clone()
        {
            let recipe = crate::sign::WsAuth::new(identity, socket);
            cx.send_signed(
                socket,
                ControlFrame::authentication(recipe.unsigned()),
                Box::new(recipe),
            );
        } else {
            let Some(c) = &self.account.credentials else {
                return;
            };
            #[derive(serde::Serialize)]
            struct Subscribe {
                method: &'static str,
                params: [&'static str; 2],
                signature: [String; 4],
            }
            let signature = c.ws_auth(cx.protocol_now());
            cx.send(
                socket,
                ControlFrame::subscription(
                    serde_json::to_string(&Subscribe {
                        method: "SUBSCRIBE",
                        params: ["account.orderUpdate", "account.positionUpdate"],
                        signature,
                    })
                    .unwrap(),
                ),
            );
        }
        self.account.socket.open = true;
        self.account.socket.ping_at = cx.now;
        cx.send(socket, ControlFrame::heartbeat("{\"method\":\"PING\"}"));
        if cx.store.loaded().orders {
            self.orders_read(cx, Next::None);
            self.positions_read(cx, Next::None);
            self.balance_read(cx, false, Next::None);
        }
    }
    pub(crate) fn private_message(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        text: &str,
    ) -> Result<(), String> {
        #[derive(serde::Deserialize)]
        struct Topic<'a> {
            stream: &'a str,
        }
        if serde_json::from_str::<Topic<'_>>(text)
            .is_ok_and(|event| event.stream.starts_with("account.positionUpdate"))
        {
            cx.store.invalidate_positions();
            self.account.positions_revision += 1;
        }
        let envelope: Envelope<'_> = serde_json::from_str(text).map_err(|e| e.to_string())?;
        if let Some(error) = envelope.error {
            if error.code == 4002 {
                return Ok(());
            }
            if let Some(socket) = self.account.socket.socket {
                self.private_close(cx, socket);
            }
            return Err(format!(
                "Backpack private socket {}: {}",
                error.code, error.message
            ));
        }
        let Some(raw) = envelope.data else {
            return Ok(());
        };
        cx.record_socket_topic(&[&envelope.stream]);
        if envelope.stream.starts_with("account.orderUpdate") {
            let d: OrderEvent<'_> = match serde_json::from_str(raw.get()) {
                Ok(d) => d,
                Err(error) => {
                    self.repair_stream_unknown(cx);
                    return Err(error.to_string());
                }
            };
            self.repair_stream(&d.i, &d.s, d.z, d.status == "Filled");
            self.retire_unsafe_replacements(cx);

            if cx.store.market(&d.s).is_none() {
                self.report_skipped_market(cx, &d.s);
                return Ok(());
            }
            // Older rows cannot update balances, but still prove unsafe native linkage.
            if d.attachments.linked() {
                self.account.native_attachments.insert(d.i.to_string());
            }
            let amount = d.trigger_quantity.map_or(d.q, |n| n.0);
            let trigger = d.trigger_price.map(|n| n.0);
            let side = side(&d.side);
            let price = trigger
                .or(d.p.as_ref().map(|n| n.0))
                .or(d.execution_price.as_ref().map(|n| n.0))
                .unwrap_or(0.0);
            cx.store.invalidate_order_snapshots();
            if self
                .account
                .order_times
                .get(d.i.as_ref())
                .is_none_or(|t| *t <= d.event_time)
            {
                let new_event = self
                    .account
                    .order_times
                    .get(d.i.as_ref())
                    .is_none_or(|time| *time < d.event_time);
                self.account
                    .order_times
                    .insert(d.i.to_string(), d.event_time);
                if new_event
                    && matches!(d.e.as_ref(), "orderExpired" | "triggerFailed")
                    && matches!(d.status.as_ref(), "Expired" | "TriggerFailed")
                    && let Some(error) = expiry_refusal(&d.expiry_reason)
                {
                    cx.notice_error(Level::Error, code::ORDER_REJECTED, &error);
                }
                let order_kind = kind(cx.store, &d.s, side, &d.o, trigger);
                if matches!(order_kind, OrderType::StopLoss | OrderType::TakeProfit)
                    && unpriced(cx.store, &d.s)
                {
                    self.account.unpriced_triggers.insert(d.i.to_string());
                }
                cx.store.upsert_order(Order {
                    id: d.i.to_string(),
                    parent_id: None,
                    status: status(&d.status),
                    symbol: d.s.to_string(),
                    kind: order_kind,
                    side,
                    price,
                    amount,
                    filled: d.z,
                    remaining: amount - d.z,
                    reduce_only: d.r || trigger.is_some(),
                    close: None,
                    client_order_id: d.c.as_ref().map(ClientId::text),
                    time_in_force: Some(if d.y {
                        TimeInForce::PostOnly
                    } else {
                        tif(&d.f)
                    }),
                    last_update: (d.event_time / 1000.0).floor(),
                    trigger_type: d.trigger_by.as_deref().and_then(trigger_type),
                    take_profit: d
                        .attachments
                        .take_profit_trigger_price
                        .as_ref()
                        .map(|n| n.0),
                    stop_loss: d.attachments.stop_loss_trigger_price.as_ref().map(|n| n.0),
                    extra: (trigger.is_some() && d.o.eq_ignore_ascii_case("Limit")
                        || d.attachments.linked())
                    .then_some(OrderExtra {
                        tp_trigger_type: d
                            .attachments
                            .take_profit_trigger_by
                            .as_deref()
                            .and_then(trigger_type),
                        sl_trigger_type: d
                            .attachments
                            .stop_loss_trigger_by
                            .as_deref()
                            .and_then(trigger_type),
                        conditional_order_price: (trigger.is_some()
                            && d.o.eq_ignore_ascii_case("Limit"))
                        .then(|| d.p.as_ref().map(|n| n.0))
                        .flatten(),
                        ..Default::default()
                    }),
                });
            }
            self.retire_unsafe_replacements(cx);
            if d.e == "orderFill"
                && let Some(executed) = d.l.filter(|n| n.0 > 0.0)
            {
                let key = match d.t {
                    Some(t) => format!("{}:{t}", d.i),
                    None => format!("{}:{}:{}", d.i, d.event_time, d.z),
                };
                if self.account.executions.insert(key.clone()) {
                    self.account.execution_order.push_back(key);
                    if self.account.execution_order.len() > 4096
                        && let Some(old) = self.account.execution_order.pop_front()
                    {
                        self.account.executions.remove(&old);
                    }
                    cx.fill(Fill {
                        id: d.t.map(|t| t.to_string()),
                        order_id: d.i.to_string(),
                        symbol: d.s.to_string(),
                        side,
                        price: d.execution_price.map_or(price, |n| n.0),
                        amount: executed.0,
                    });
                    self.account.balance_revision += 1;
                    self.account.positions_revision += 1;
                    self.fill_refresh(cx);
                }
            }
            if self.account.orders_timer.is_none() {
                self.account.orders_timer = Some(cx.set_timer(10000.0));
            }
        } else if envelope.stream.starts_with("account.positionUpdate") {
            let d: PositionEvent<'_> =
                serde_json::from_str(raw.get()).map_err(|e| e.to_string())?;
            if cx.store.market(&d.s).is_none() {
                self.report_skipped_market(cx, &d.s);
                return Ok(());
            }
            let now = (d.event_time / 1000.0).floor();
            if self
                .account
                .position_times
                .get(d.s.as_ref())
                .is_some_and(|t| *t > d.event_time)
            {
                return Ok(());
            }
            self.account
                .position_times
                .insert(d.s.to_string(), d.event_time);

            self.account.balance_revision += 1;
            cx.store.update_positions(|p| {
                if p.symbol == d.s {
                    p.contracts = 0.0;
                    p.notional = 0.0;
                }
            });
            if d.q != 0.0 || d.n != 0.0 {
                // Leverage can be fractional; two decimals drop the fraction's own rounding.
                let leverage = if d.f > 0.0 {
                    (100.0 / d.f).round() / 100.0
                } else {
                    1.0
                };
                cx.store.update_setting(&d.s, |s| {
                    s.leverage = leverage;
                    s.margin_type = Some(MarginType::Cross);
                });
                cx.store.upsert_position(position(
                    d.s.into_owned(),
                    d.q,
                    d.entry.or(d.b).map_or(0.0, |n| n.0),
                    d.n,
                    d.upnl,
                    d.l,
                    leverage,
                    now,
                ));
            }
        }
        Ok(())
    }
    fn fill_refresh(&mut self, cx: &mut Cx<'_, Pending>) {
        if cx.now - self.account.last_fill_read >= 500.0 {
            self.account.last_fill_read = cx.now;
            self.positions_read(cx, Next::None);
            self.balance_read(cx, false, Next::None);
        } else if self.account.fill_timer.is_none() {
            self.account.fill_timer =
                Some(cx.set_timer(500.0 - (cx.now - self.account.last_fill_read)));
        }
    }
    pub(crate) fn account_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) -> bool {
        if self.account.tick == Some(timer) {
            self.account.tick = None;
            self.account_info(cx);
        } else if self.account.orders_timer == Some(timer) {
            self.account.orders_timer = None;
            self.orders_read(cx, Next::None);
        } else if self.account.fill_timer == Some(timer) {
            self.account.fill_timer = None;
            self.fill_refresh(cx);
        } else if self.account.fresh_positions_timer == Some(timer) {
            self.account.fresh_positions_timer = None;
            self.read_owed_positions(cx);
        } else {
            return false;
        }
        true
    }
    fn private_connect(&mut self, cx: &mut Cx<'_, Pending>) {
        if let Err(error) = self.connect_feed(cx, true) {
            Self::socket_notice(cx, error);
        }
    }
    pub(crate) fn private_close(&mut self, cx: &mut Cx<'_, Pending>, socket: SocketId) {
        if self.account.socket.socket == Some(socket)
            && let Some(feed) = self.account.socket.feed
        {
            cx.retire_socket(
                feed,
                safe_cex_engine::socket_lifecycle::RetireReason::Closed,
            );
        }
    }
}

impl crate::Backpack {
    /// A trigger read before any price defaults to StopLoss; relabel it from
    /// the seeded price once that exists.
    pub(crate) fn relabel_unpriced_triggers(&mut self, cx: &mut Cx<'_, Pending>) {
        for id in std::mem::take(&mut self.account.unpriced_triggers) {
            let Some(order) = cx.store.order(&id) else {
                continue;
            };
            if unpriced(cx.store, &order.symbol) {
                continue;
            }
            let relabelled = kind(
                cx.store,
                &order.symbol,
                order.side,
                "Market",
                Some(order.price),
            );
            cx.store.update_order(&id, |order| order.kind = relabelled);
        }
    }
}

impl Request {
    pub(crate) fn startup_sections(&self) -> safe_cex_engine::startup::Sections {
        use safe_cex_engine::startup::Sections as S;
        match &self.data {
            ReadData::Info { .. } => S::ACCOUNT,
            ReadData::Balance { .. } => S::BALANCE,
            ReadData::Positions { .. } => S::POSITIONS,
            ReadData::Orders { .. } => S::ORDERS,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trigger_classification_uses_mark_while_the_ticker_has_no_last_price() {
        let mut store = safe_cex_engine::Store::default();
        let ticker = |last: f64, mark: f64| Ticker {
            id: "ETH_USDC_PERP".into(),
            symbol: "ETH_USDC_PERP".into(),
            last,
            mark,
            ..Default::default()
        };
        let classify = |store: &safe_cex_engine::Store| {
            kind(
                store,
                "ETH_USDC_PERP",
                OrderSide::Sell,
                "Market",
                Some(2100.0),
            )
        };
        store.set_tickers(vec![ticker(0.0, 2000.0)]);
        assert_eq!(classify(&store), OrderType::TakeProfit);
        store.set_tickers(vec![ticker(2200.0, 2000.0)]);
        assert_eq!(classify(&store), OrderType::StopLoss);
        store.set_tickers(vec![ticker(0.0, 0.0)]);
        assert_eq!(classify(&store), OrderType::StopLoss);
    }
}

#[cfg(test)]
#[path = "../tests/support/repair_readiness.rs"]
mod repair_readiness_tests;

#[cfg(test)]
mod typed_refusal_tests {
    use super::*;
    #[test]
    fn only_documented_expiry_reasons_are_typed() {
        for (reason, cause) in [
            ("StopWithoutPosition", "REDUCE_ONLY_NO_POSITION"),
            ("PostOnlyTaker", "POST_ONLY_WOULD_TAKE"),
        ] {
            let wire = serde_json::to_value(expiry_refusal(reason).unwrap()).unwrap();
            assert_eq!(wire["causeCode"], cause);
            assert_eq!(wire["venueCode"], reason);
        }
        for reason in [
            "ReduceOnlyNotReduced",
            "PostOnlyMode",
            "Unknown",
            "new-code",
        ] {
            assert!(expiry_refusal(reason).is_none());
        }
    }
}
