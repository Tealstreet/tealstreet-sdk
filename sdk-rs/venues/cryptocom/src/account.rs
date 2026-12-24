use crate::sign::Params;
use crate::wire::{Envelope, Message};
use crate::{Cryptocom, Pending, Skipped, quoted};
use safe_cex_engine::ControlFrame;
use safe_cex_engine::Level;
use safe_cex_engine::coverage::{RowReports, SnapshotBuilder};
use safe_cex_engine::fresh_positions::FreshPositions;
use safe_cex_engine::json::{self, ArrayAt};
use safe_cex_engine::log::code;
use safe_cex_engine::model::*;
use safe_cex_engine::order_read_cover::{OrderReadMark, OrderReadScope};
use safe_cex_engine::request_context::RetryPolicy;
use safe_cex_engine::selected_read::{AdmittedRead, ReadPolicy, ReadRequest, SelectedRead};
use safe_cex_engine::{Cx, Fill, Method, OrderSnapshotToken, TimerId, VenueError, num};
use serde::Deserialize;
use serde_json::value::RawValue;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

/// How soon `readPositions` tries again after a read a newer stream row held.
const FRESH_POSITIONS_RETRY_MS: f64 = 500.0;
const AMEND_CENSUS_MS: f64 = 250.0;
const AMEND_CONFIRM_MS: f64 = 2_000.0;
/// A skipped row is an error only when the store has no copy for it to keep.
fn skip_level(stored: bool) -> Level {
    if stored { Level::Warn } else { Level::Error }
}
/// Commits a builder and splits off the stored copies its rejections kept.
fn commit_split(
    rows: SnapshotBuilder<String, Order>,
    current: &[Order],
) -> (Vec<Order>, Vec<Order>) {
    let accepted = rows.rows().len();
    let mut rows = rows.commit(current.iter().cloned(), |o| o.id.clone());
    let kept = rows.split_off(accepted);
    (rows, kept)
}

/// The advanced list and then the regular one are the whole account. Whether a waiting trigger is
/// in both is undocumented, so the order matters: one that fires in between moves to the regular.
const ORDERS_READ: OrderReadScope<'static> = OrderReadScope::Account {
    key: "orders",
    account: &["orders"],
};

#[derive(Clone, Copy)]
pub enum Read {
    Positions,
    Balance,
    Orders,
    AdvancedOrders,
}
impl Read {
    pub fn path(self) -> &'static str {
        match self {
            Self::Positions => "private/get-positions",
            Self::Balance => "private/user-balance",
            Self::Orders => "private/get-open-orders",
            Self::AdvancedOrders => "private/advanced/get-open-orders",
        }
    }
}

pub enum Rows {
    Positions(SnapshotBuilder<String, Position>),
    Balance(Option<(Balance, Option<Vec<CurrencyBalance>>)>),
    Orders(SnapshotBuilder<String, Order>),
}
pub struct Request {
    pub(crate) context: Option<AdmittedRead>,
    pub read: Read,
    pub revision: u64,
    pub rows: Rows,
    /// An unreadable balance summary, or owned exposure on a catalogue-malformed market.
    pub invalid: bool,
    /// Unreadable balance rows after the summary.
    pub skipped: Skipped,
    /// Owned rows on a market the catalogue does not list.
    pub unlisted: Vec<String>,
    pub retries: u8,
}

#[derive(Default)]
pub struct Account {
    /// Numbers each positions read, so `readPositions` can name one it may trust.
    positions_read: u32,
    pub(crate) fresh_positions: FreshPositions,
    /// The typed cause of the read failure being delivered, for its waiters.
    pub(crate) read_error: Option<VenueError>,
    active_read: Option<safe_cex_engine::request_context::Context>,
    pub timer: Option<TimerId>,
    pub busy: bool,
    pub revision: u64,
    pub count: u32,
    /// The advanced list, waiting for the regular one.
    pub order_rows: Option<SnapshotBuilder<String, Order>>,
    pub order_revision: u64,
    order_token: Option<OrderSnapshotToken>,
    /// An uncertain placement asked for an order read dispatched after its mark.
    reconcile_owed: bool,
    /// The order read in flight started after every such ask, so it may release the fence.
    order_read_fresh: bool,
    /// Bumped at every write dispatch and end. A census whose count moved between its
    /// Orders leg and its last leg may have read a page before a lost write: re-census.
    pub(crate) writes: u64,
    census_writes: u64,
    /// The advanced list's release: the census is as old as its first leg.
    order_mark: Option<OrderReadMark>,
    order_versions: HashMap<String, u64>,
    position_versions: HashMap<String, u64>,
    symbol_closures: HashMap<String, (u64, f64)>,
    position_times: HashMap<String, f64>,
    position_closures: HashMap<String, f64>,
    terminal: HashSet<String>,
    balance_revision: u64,
    executions: HashSet<String>,
    execution_queue: VecDeque<String>,
    /// Instruments (empty when unidentified) whose skipped position row was already logged.
    position_skips: RowReports<String>,
    /// Order ids (empty when unidentified) whose skipped row was already logged.
    order_skips: RowReports<String>,
    /// Stored order ids last seen in the advanced list or channel; the rest are regular.
    advanced_orders: HashSet<String>,
    /// The census an amend burst asks for 250 ms after its last ack (TEAL-226).
    pub(crate) amend_census: Option<TimerId>,
    /// One confirming census 2 s after the burst's last ack, past a lagging replica.
    pub(crate) amend_confirm: Option<TimerId>,
}

#[derive(Deserialize)]
pub struct OrderRow<'a> {
    #[serde(borrow)]
    pub order_id: &'a RawValue,
    pub instrument_name: &'a str,
    pub order_type: &'a str,
    pub side: &'a str,
    pub quantity: &'a str,
    #[serde(default)]
    pub client_oid: Option<&'a str>,
    #[serde(default)]
    pub limit_price: Option<&'a str>,
    #[serde(default)]
    pub ref_price: Option<&'a str>,
    #[serde(default)]
    pub trigger_price: Option<&'a str>,
    #[serde(default)]
    pub cumulative_quantity: Option<&'a str>,
    #[serde(default)]
    pub status: Option<&'a str>,
    #[serde(default)]
    pub order_status: Option<&'a str>,
    #[serde(default)]
    pub time_in_force: Option<&'a str>,
    #[serde(default)]
    pub exec_inst: Option<Vec<&'a str>>,
    #[serde(default)]
    pub update_time: Option<f64>,
    #[serde(default)]
    pub time_updated: Option<f64>,
    #[serde(default)]
    pub create_time: Option<f64>,
    #[serde(default)]
    pub time_created: Option<f64>,
}

pub fn id(raw: &RawValue) -> String {
    serde_json::from_str::<String>(raw.get()).unwrap_or_else(|_| raw.get().to_owned())
}
pub fn side(value: &str) -> OrderSide {
    if value == "BUY" {
        OrderSide::Buy
    } else {
        OrderSide::Sell
    }
}
pub fn kind(value: &str) -> OrderType {
    match value {
        "MARKET" => OrderType::Market,
        "STOP_LOSS" | "STOP_LIMIT" => OrderType::StopLoss,
        "TAKE_PROFIT" | "TAKE_PROFIT_LIMIT" => OrderType::TakeProfit,
        _ => OrderType::Limit,
    }
}
pub fn status(value: &str) -> OrderStatus {
    match value {
        "FILLED" => OrderStatus::Closed,
        "CANCELED" | "EXPIRED" | "REJECTED" => OrderStatus::Canceled,
        _ => OrderStatus::Open,
    }
}
impl OrderRow<'_> {
    /// Null optional fields keep the `known` order's values rather than resetting them.
    pub fn order(&self, now: f64, known: Option<&Order>) -> Order {
        let amount = num::parse(self.quantity);
        let filled = self
            .cumulative_quantity
            .map_or_else(|| known.map_or(0.0, |o| o.filled), num::parse);
        let exec_inst = self.exec_inst.as_deref().unwrap_or_default();
        Order {
            id: id(self.order_id),
            parent_id: None,
            symbol: self.instrument_name.into(),
            status: status(self.status.or(self.order_status).unwrap_or("ACTIVE")),
            kind: kind(self.order_type),
            side: side(self.side),
            price: num::parse(
                self.ref_price
                    .or(self.trigger_price)
                    .or(self.limit_price)
                    .unwrap_or("0"),
            ),
            amount,
            filled,
            remaining: (amount - filled).max(0.0),
            reduce_only: exec_inst.contains(&"REDUCE_ONLY"),
            close: None,
            client_order_id: self.client_oid.map(str::to_owned),
            time_in_force: if exec_inst.contains(&"POST_ONLY") {
                Some(TimeInForce::PostOnly)
            } else {
                match self.time_in_force {
                    Some("IMMEDIATE_OR_CANCEL") => Some(TimeInForce::ImmediateOrCancel),
                    Some("FILL_OR_KILL") => Some(TimeInForce::FillOrKill),
                    Some("POST_ONLY") => Some(TimeInForce::PostOnly),
                    None if self.exec_inst.is_none() => known
                        .and_then(|o| o.time_in_force)
                        .or(Some(TimeInForce::GoodTillCancel)),
                    _ => Some(TimeInForce::GoodTillCancel),
                }
            },
            last_update: self
                .update_time
                .or(self.time_updated)
                .or(self.create_time)
                .or(self.time_created)
                .unwrap_or(now),
            trigger_type: None,
            take_profit: None,
            stop_loss: None,
            extra: None,
        }
    }
}

#[derive(Deserialize)]
struct PositionRow<'a> {
    instrument_name: &'a str,
    #[serde(borrow, deserialize_with = "position_number")]
    quantity: &'a str,
    #[serde(borrow, deserialize_with = "position_number")]
    cost: &'a str,
    #[serde(default)]
    open_position_pnl: Option<&'a str>,
    #[serde(default)]
    isolation_type: Option<&'a str>,
    #[serde(default)]
    leverage: Option<&'a str>,
    #[serde(default)]
    target_leverage: Option<&'a str>,
    #[serde(default)]
    liquidation_price: Option<&'a str>,
    #[serde(default)]
    update_timestamp_ms: Option<f64>,
}
fn position_number<'de, D: serde::Deserializer<'de>>(d: D) -> Result<&'de str, D::Error> {
    let value = <&str>::deserialize(d)?;
    num::parse_decimal(value)
        .ok_or_else(|| serde::de::Error::custom("unreadable position number"))?;
    Ok(value)
}
impl PositionRow<'_> {
    fn position(&self, now: f64) -> Position {
        let qty = num::parse(self.quantity);
        let contracts = qty.abs();
        let side = if qty < 0.0 {
            PositionSide::Short
        } else {
            PositionSide::Long
        };
        let cost = num::parse(self.cost);
        Position {
            id: format!(
                "{}:{}",
                self.instrument_name,
                if side == PositionSide::Long {
                    "long"
                } else {
                    "short"
                }
            ),
            symbol: self.instrument_name.into(),
            side,
            entry_price: if contracts > 0.0 {
                cost / contracts
            } else {
                0.0
            },
            notional: cost.abs(),
            leverage: num::parse(self.leverage.or(self.target_leverage).unwrap_or("1")),
            unrealized_pnl: self.open_position_pnl.map_or(0.0, num::parse),
            contracts,
            liquidation_price: self.liquidation_price.map_or(0.0, num::parse),
            margin_type: Some(if self.isolation_type == Some("ISOLATED_MARGIN") {
                MarginType::Isolated
            } else {
                MarginType::Cross
            }),
            position_mode: Some(PositionMode::Hedged),
            realized_pnl: None,
            margin_size: None,
            last_update: Some(self.update_timestamp_ms.unwrap_or(now)),
        }
    }
}

#[derive(Deserialize)]
struct BalanceRow<'a> {
    total_margin_balance: &'a str,
    total_available_balance: &'a str,
    total_initial_margin: &'a str,
    total_session_unrealized_pnl: &'a str,
    #[serde(borrow, default)]
    position_balances: Option<&'a RawValue>,
}
#[derive(Deserialize)]
struct CoinRow<'a> {
    instrument_name: &'a str,
    quantity: &'a str,
    max_withdrawal_balance: &'a str,
}
#[derive(Deserialize)]
struct CoinKey<'a> {
    #[serde(default)]
    instrument_name: Option<&'a str>,
}
fn finite(text: &str) -> Option<f64> {
    text.parse::<f64>().ok().filter(|v| v.is_finite())
}
impl BalanceRow<'_> {
    fn balance(&self) -> Balance {
        Balance {
            total: num::parse(self.total_margin_balance),
            free: num::parse(self.total_available_balance),
            used: num::parse(self.total_initial_margin),
            upnl: num::parse(self.total_session_unrealized_pnl),
        }
    }
    /// Per-coin rows are parsed apart from the summary so a bad coin never costs the aggregate;
    /// `None` (unreadable list) keeps the previously published coins.
    fn currencies(&self, cx: &mut Cx<'_, Pending>) -> Option<Vec<CurrencyBalance>> {
        let mut coins = BTreeMap::new();
        let mut skipped = Skipped::default();
        if let Some(raw) = self.position_balances.filter(|raw| raw.get() != "null") {
            json::each::<&RawValue>(raw.get(), |item| {
                let coin = serde_json::from_str::<CoinRow>(item.get())
                    .ok()
                    .and_then(|row| {
                        let total = finite(row.quantity)?;
                        let free = finite(row.max_withdrawal_balance)?;
                        Some((row.instrument_name, total, free))
                    });
                match coin {
                    Some((currency, total, free)) => {
                        coins.insert(
                            currency.to_owned(),
                            Balance {
                                total,
                                free,
                                used: (total - free).max(0.0),
                                upnl: 0.0,
                            },
                        );
                    }
                    None => skipped.add(
                        serde_json::from_str::<CoinKey>(item.get())
                            .ok()
                            .and_then(|k| k.instrument_name),
                    ),
                }
            })
            .ok()?;
        }
        skipped.report(cx, "currency balance");
        Some(
            coins
                .into_iter()
                .map(|(currency, balance)| CurrencyBalance { currency, balance })
                .collect(),
        )
    }
}

#[derive(Deserialize)]
struct Execution<'a> {
    #[serde(borrow)]
    trade_id: &'a RawValue,
    #[serde(borrow)]
    order_id: &'a RawValue,
    instrument_name: &'a str,
    side: &'a str,
    traded_price: &'a str,
    traded_quantity: &'a str,
}

#[derive(Deserialize)]
struct RowKey<'a> {
    #[serde(borrow, default)]
    order_id: Option<&'a RawValue>,
    #[serde(borrow, default)]
    trade_id: Option<&'a RawValue>,
    #[serde(default)]
    instrument_name: Option<&'a str>,
}
fn row_key(raw: &str) -> Option<RowKey<'_>> {
    serde_json::from_str(raw).ok()
}
fn row_label(key: &RowKey<'_>) -> Option<String> {
    key.trade_id
        .or(key.order_id)
        .map(id)
        .or(key.instrument_name.map(str::to_owned))
}
// Rows for instruments outside the loaded markets are ignored whether or not they map.
fn foreign(cx: &Cx<'_, Pending>, key: Option<&RowKey<'_>>) -> bool {
    key.and_then(|k| k.instrument_name)
        .is_some_and(|symbol| !symbol.is_empty() && cx.store.market(symbol).is_none())
}

/// Applies each mappable row of a pushed frame; bad rows are skipped with one summary per frame.
fn each_row<'a, T: Deserialize<'a>>(
    cx: &mut Cx<'_, Pending>,
    kind: &str,
    data: &'a RawValue,
    mut apply: impl FnMut(&mut Cx<'_, Pending>, T),
) -> serde_json::Result<()> {
    let mut skipped = Skipped::default();
    json::each::<&RawValue>(data.get(), |raw| {
        match serde_json::from_str::<T>(raw.get()) {
            Ok(row) => apply(cx, row),
            Err(_) => {
                let key = row_key(raw.get());
                if !foreign(cx, key.as_ref()) {
                    skipped.add(key.as_ref().and_then(row_label).as_deref());
                }
            }
        }
    })?;
    skipped.report(cx, kind);
    Ok(())
}

impl Cryptocom {
    pub(crate) fn private_start(&mut self, cx: &mut Cx<'_, Pending>) {
        cx.store.set_hedged(true);
        for symbol in cx
            .store
            .markets()
            .iter()
            .map(|m| m.symbol.clone())
            .collect::<Vec<_>>()
        {
            cx.store.update_setting(&symbol, |s| {
                s.leverage = 1.0;
                s.margin_type = Some(MarginType::Cross);
            });
        }
        self.connect(cx, 1);
        self.reconcile(cx);
    }
    /// A new seal: a read already in flight may predate its mark, so it can no longer
    /// release and a fresh read is owed. An engine re-ask (`Cx::reconcile_reask`, no
    /// write turned uncertain since) joins the read in flight, or starts one when none is.
    pub(crate) fn reconcile_uncertain_placement(&mut self, cx: &mut Cx<'_, Pending>) {
        if !cx.reconcile_reask() {
            self.account.order_read_fresh = false;
            self.account.reconcile_owed = true;
        } else if !self.account.busy {
            self.account.reconcile_owed = true;
        }
        self.reconcile(cx);
    }
    /// An amend ack is "simply a confirmation of the request", so the burst it ends
    /// gets a census and a confirming one; neither waits for the 10 s poll.
    pub(crate) fn schedule_amend_census(&mut self, cx: &mut Cx<'_, Pending>) {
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
    /// An owed census reads orders in the next cycle, or right after the running one.
    pub(crate) fn amend_census_due(&mut self, cx: &mut Cx<'_, Pending>) {
        self.account.reconcile_owed = true;
        self.reconcile(cx);
    }
    pub(crate) fn reconcile(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.account.busy {
            return;
        }
        self.account.busy = true;
        self.read_account(cx, Read::Positions, 0);
    }
    /// `readPositions`: wait on the next read. One already out may predate the
    /// close, so it is followed by a new read and never answers.
    pub(crate) fn read_positions(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.selected_read().is_err() || !cx.store.loaded().positions {
            let error = VenueError::new("Crypto.com account is not loaded")
                .kind(safe_cex_engine::ErrorKind::InvalidInput);
            safe_cex_engine::fresh_positions::refuse(cx, error);
            return;
        }
        let need = self.account.positions_read + 1;
        if self.account.fresh_positions.admit(cx, vec![(0, need)]) {
            self.reconcile(cx);
        }
    }
    /// Once a cycle ends: at once for a waiter its read predates, else soon for
    /// one a newer stream row held. One read chain runs at a time.
    fn read_fresh_positions_again(&mut self, cx: &mut Cx<'_, Pending>) {
        let fresh = &self.account.fresh_positions;
        if self.account.busy || !fresh.owed(0) {
            return;
        }
        if fresh.predates(0, self.account.positions_read) {
            self.reconcile(cx);
        } else {
            if let Some(timer) = self.account.timer.take() {
                cx.clear_timer(timer);
            }
            self.account.timer = Some(cx.set_timer(FRESH_POSITIONS_RETRY_MS));
        }
    }
    fn read_account(&mut self, cx: &mut Cx<'_, Pending>, read: Read, retries: u8) {
        if matches!(read, Read::Positions) && retries == 0 {
            self.account.positions_read += 1;
        }
        let rows = match read {
            Read::Positions => Rows::Positions(SnapshotBuilder::default()),
            Read::Balance => Rows::Balance(None),
            _ => Rows::Orders(SnapshotBuilder::default()),
        };
        let request = Request {
            context: None,
            read,
            revision: self.account.revision,
            rows,
            invalid: false,
            skipped: Skipped::default(),
            unlisted: Vec::new(),
            retries,
        };
        let admitted = match SelectedRead::background(
            cx,
            self.selected_read(),
            ReadPolicy {
                timeout_ms: 20_000,
                pacing: None,
                retry: RetryPolicy::Never,
            },
        ) {
            Ok(admitted) => admitted,
            Err(_) => {
                self.account_failed(
                    cx,
                    request,
                    "Crypto.com account read admission failed",
                    crate::reads::FailureRecovery::Strict,
                );
                return;
            }
        };
        self.account.active_read = Some(admitted.context().clone());
        let url = format!("{}/{}", self.rest, read.path());
        let queued = admitted.queue(
            cx,
            ReadRequest {
                method: Method::Post,
                url: url.clone(),
                body: None,
                stream: Some(ArrayAt::Path(&["result", "data"])),
            },
            |identity| {
                Box::new(crate::sign::Envelope::http(
                    identity.clone(),
                    read.path(),
                    Params::default(),
                    &url,
                ))
            },
            |admitted| {
                Pending::Account(Request {
                    context: Some(admitted),
                    ..request
                })
            },
        );
        if let Err((Pending::Account(request), error)) = queued {
            self.account_failed(
                cx,
                request,
                &error.read_venue_error().message,
                crate::reads::FailureRecovery::Strict,
            );
        }
    }
    pub(crate) fn account_delivery(
        &self,
        cx: &Cx<'_, Pending>,
        request: &Request,
    ) -> Result<(), safe_cex_engine::request_context::Error> {
        let read = request
            .context
            .as_ref()
            .ok_or(safe_cex_engine::request_context::Error::Revoked)?;
        if self.account.active_read.as_ref() != Some(read.context()) {
            return Err(safe_cex_engine::request_context::Error::Revoked);
        }
        cx.validate_background_read_http_delivery(read.context())
    }
    fn retire_account_read(&mut self, cx: &mut Cx<'_, Pending>, request: &mut Request) -> bool {
        if request.context.as_ref().map(AdmittedRead::context) != self.account.active_read.as_ref()
        {
            return false;
        }
        if let Some(read) = request.context.take() {
            let _ = cx.finish_http_context(read.context());
        }
        self.account.active_read = None;
        true
    }
    fn schedule_reconcile(&mut self, cx: &mut Cx<'_, Pending>) {
        self.account.busy = false;
        if let Some(timer) = self.account.timer.take() {
            cx.clear_timer(timer);
        }
        self.account.timer = Some(cx.set_poll_timer(10_000.0));
        self.read_fresh_positions_again(cx);
    }
    pub(crate) fn account_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        mut request: Request,
        error: &str,
        recovery: crate::reads::FailureRecovery,
    ) {
        if !self.retire_account_read(cx, &mut request) {
            return;
        }
        if recovery.retry(error, request.retries) {
            self.read_account(cx, request.read, request.retries + 1);
            return;
        }
        self.account.order_rows = None;
        self.account.order_token = None;
        self.account.order_mark = None;
        cx.retried_failure("cryptocom.account:471", error);
        let leg = request.read;
        if matches!(leg, Read::Positions) {
            let fresh = self
                .account
                .read_error
                .take()
                .unwrap_or_else(|| VenueError::new(format!("Crypto.com positions: {error}")));
            let read = self.account.positions_read;
            self.account.fresh_positions.failed(cx, 0, read, &fresh);
        }
        self.owe_orders_while_stale(cx);
        self.schedule_reconcile(cx);
    }
    /// Until a list lands after a stream gap, every census reads orders, not each fourth.
    fn owe_orders_while_stale(&mut self, cx: &Cx<'_, Pending>) {
        self.account.reconcile_owed |= cx.store.loaded().orders_stale;
    }
    pub(crate) fn account_item(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: &mut Request,
        item: &str,
    ) {
        if matches!(request.rows, Rows::Positions(_)) {
            cx.store.invalidate_positions();
        }
        let mapped = match &mut request.rows {
            Rows::Positions(rows) => serde_json::from_str::<PositionRow>(item).map(|row| {
                self.account.position_skips.forget(row.instrument_name);
                if cx.store.market(row.instrument_name).is_some() {
                    rows.push(row.position(cx.now));
                } else if num::parse(row.quantity) != 0.0 || num::parse(row.cost) != 0.0 {
                    // Native cost beside a zero quantity is still unproven exposure.
                    if self.malformed_markets.contains(row.instrument_name) {
                        request.invalid = true;
                        cx.notice(Level::Warn, code::SNAPSHOT_DISCARDED, "Crypto.com owned position market unavailable; preserving previous snapshot");
                    } else {
                        cx.notice(Level::Warn, code::ROW_SKIPPED,
                            format!("Skipping Crypto.com position on uncatalogued market {}", row.instrument_name),
                        );
                        request.unlisted.push(row.instrument_name.to_owned());
                    }
                } else if row.quantity.parse::<f64>().is_err() {
                    request.unlisted.push(row.instrument_name.to_owned());
                }
            }).is_ok(),
            Rows::Orders(rows) => serde_json::from_str::<OrderRow>(item).ok().filter(|row| !row.instrument_name.is_empty()).map(|row| {
                self.account.order_skips.forget(&id(row.order_id));
                if cx.store.market(row.instrument_name).is_some() {
                    rows.push(row.order(cx.now, cx.store.order(&id(row.order_id))));
                } else if status(row.status.or(row.order_status).unwrap_or("ACTIVE")) == OrderStatus::Open {
                    if self.malformed_markets.contains(row.instrument_name) {
                        request.invalid = true;
                        cx.notice(Level::Warn, code::SNAPSHOT_DISCARDED, "Crypto.com working order market unavailable; preserving previous orders");
                    } else {
                        cx.notice(Level::Warn, code::ROW_SKIPPED,
                            format!("Skipping Crypto.com order on uncatalogued market {}", row.instrument_name),
                        );
                    }
                }
            }).is_some(),
            Rows::Balance(balance) => serde_json::from_str::<BalanceRow>(item).map(|row| {
                if balance.is_none() {
                    *balance = Some((row.balance(), row.currencies(cx)));
                }
            }).is_ok(),
        };
        if mapped {
            return;
        }
        let key = row_key(item);
        if foreign(cx, key.as_ref()) {
            if matches!(request.rows, Rows::Positions(_))
                && let Some(symbol) = key.as_ref().and_then(|k| k.instrument_name)
            {
                request.unlisted.push(symbol.to_owned());
            }
            return;
        }
        match &mut request.rows {
            Rows::Positions(rows) => {
                let symbol = key.and_then(|k| k.instrument_name);
                let skips = &mut self.account.position_skips;
                let Some(symbol) = symbol else {
                    let level = skip_level(!cx.store.positions().is_empty());
                    let message =
                        "Crypto.com skipped unmappable position row without an instrument";
                    skips.report(cx, String::new(), level, message);
                    rows.reject(None);
                    return;
                };
                let ids = ["long", "short"].map(|side| format!("{symbol}:{side}"));
                let level = skip_level(ids.iter().any(|id| cx.store.position(id).is_some()));
                let message = format!("Crypto.com skipped unmappable position row {symbol}");
                skips.report(cx, symbol.to_owned(), level, message);
                for id in ids {
                    rows.reject(Some(id));
                }
            }
            Rows::Orders(rows) => {
                let skips = &mut self.account.order_skips;
                let symbol = safe_cex_engine::coverage::fence_symbol(
                    cx.store,
                    key.as_ref().and_then(|k| k.instrument_name),
                );
                let Some(order_id) = key.and_then(|k| k.order_id.map(id)) else {
                    let level = skip_level(!cx.store.orders().is_empty());
                    let message = "Crypto.com skipped unmappable order row without an id";
                    skips.report(cx, String::new(), level, message);
                    rows.reject_in(None, &symbol);
                    return;
                };
                let level = skip_level(cx.store.order(&order_id).is_some());
                let message = format!("Crypto.com skipped unmappable order row {order_id}");
                skips.report(cx, order_id.clone(), level, message);
                rows.reject_in(Some(order_id), &symbol);
            }
            Rows::Balance(Some(_)) => request.skipped.add(None),
            // The summary row itself is unreadable.
            Rows::Balance(None) => request.invalid = true,
        }
    }
    pub(crate) fn account_response(&mut self, cx: &mut Cx<'_, Pending>, mut request: Request) {
        if !self.retire_account_read(cx, &mut request) {
            return;
        }
        if request.invalid {
            self.account_failed(
                cx,
                request,
                "invalid account row",
                crate::reads::FailureRecovery::Strict,
            );
            return;
        }
        let fresh_balance = request.revision >= self.account.balance_revision;
        request.skipped.report(cx, "balance");
        match request.rows {
            Rows::Positions(rows) => {
                let rejected = rows.rejected() != 0;
                if !rejected {
                    self.account.position_skips.clear();
                }
                // A rejected row cannot prove its position flat; keep the stored copy.
                let mut rows = rows.commit(cx.store.positions().iter().cloned(), |p| p.id.clone());
                // Set when a stream row or closure overrides this read's answer.
                let mut held = false;
                // Resolve cached rows before applying closure fences: a newer live
                // reopen must survive an old snapshot row from before the closure.
                for row in &mut rows {
                    if let Some(live) = cx.store.position(&row.id)
                        && live.last_update > row.last_update
                    {
                        held = true;
                        *row = live.clone();
                    }
                }
                rows.retain(|p| {
                    let kept = !self
                        .account
                        .position_closures
                        .get(&p.id)
                        .is_some_and(|time| p.last_update.unwrap_or(0.0) <= *time)
                        && !self
                            .account
                            .symbol_closures
                            .get(&p.symbol)
                            .is_some_and(|(_, time)| p.last_update.unwrap_or(0.0) <= *time)
                        && self
                            .account
                            .position_versions
                            .get(&p.id)
                            .is_none_or(|v| *v <= request.revision)
                        && self
                            .account
                            .symbol_closures
                            .get(&p.symbol)
                            .is_none_or(|(v, _)| *v <= request.revision);
                    held |= !kept;
                    kept
                });
                held |= cx.store.positions().iter().any(|p| {
                    self.account
                        .position_versions
                        .get(&p.id)
                        .is_some_and(|v| *v > request.revision)
                });
                rows.extend(
                    cx.store
                        .positions()
                        .iter()
                        .filter(|p| {
                            self.account
                                .position_versions
                                .get(&p.id)
                                .is_some_and(|v| *v > request.revision)
                        })
                        .cloned(),
                );
                for row in &mut rows {
                    // Recovery rows omit live leverage/liquidation fields.
                    if let Some(live) = cx.store.position(&row.id) {
                        if live.last_update > row.last_update {
                            *row = live.clone();
                        }
                        if row.leverage == 1.0 {
                            row.leverage = live.leverage;
                        }
                        if row.liquidation_price == 0.0 {
                            row.liquidation_price = live.liquidation_price;
                        }
                    }
                    self.account
                        .position_times
                        .entry(row.id.clone())
                        .and_modify(|t| *t = t.max(row.last_update.unwrap_or(0.0)))
                        .or_insert(row.last_update.unwrap_or(0.0));
                    cx.store.update_setting(&row.symbol, |s| {
                        s.leverage = row.leverage;
                        s.margin_type = row.margin_type;
                    });
                }
                for live in cx.store.positions() {
                    if !rows.iter().any(|p| p.id == live.id && p.contracts > 0.0) {
                        let time = self
                            .account
                            .position_times
                            .get(&live.id)
                            .copied()
                            .unwrap_or(live.last_update.unwrap_or(0.0));
                        self.account
                            .position_closures
                            .entry(live.id.clone())
                            .and_modify(|t| *t = t.max(time))
                            .or_insert(time);
                    }
                }
                cx.store.set_positions(
                    rows.into_iter()
                        .filter(|p| p.contracts != 0.0 || p.notional != 0.0)
                        .collect(),
                );
                cx.store.reconcile_positions(
                    !rejected
                        && !held
                        && request.unlisted.is_empty()
                        && request.revision == self.account.revision,
                );
                let read = self.account.positions_read;
                if rejected {
                    let error = VenueError::new("Crypto.com positions: a row could not be mapped");
                    self.account.fresh_positions.failed(cx, 0, read, &error);
                } else if !held {
                    self.account
                        .fresh_positions
                        .committed(cx, 0, read, &request.unlisted);
                }
                self.read_account(cx, Read::Balance, 0);
            }
            Rows::Balance(balance) => {
                if let Some((mut balance, currencies)) = balance {
                    if fresh_balance {
                        balance.upnl = cx.store.positions().iter().map(|p| p.unrealized_pnl).sum();
                        cx.store.set_balance(balance);
                        if let Some(currencies) = currencies {
                            cx.store.set_currency_balances(currencies);
                        }
                    }
                } else {
                    cx.notice(
                        Level::Error,
                        code::SNAPSHOT_DISCARDED,
                        "missing balance summary",
                    );
                }
                if self.account.count.is_multiple_of(4) || self.account.reconcile_owed {
                    let Some(token) = cx.store.begin_orders_snapshot() else {
                        cx.notice(
                            Level::Error,
                            code::SNAPSHOT_DISCARDED,
                            "Crypto.com order snapshot authority exhausted; preserving orders",
                        );
                        self.schedule_reconcile(cx);
                        return;
                    };
                    self.account.order_token = Some(token);
                    self.account.order_revision = self.account.revision;
                    self.account.order_read_fresh =
                        std::mem::take(&mut self.account.reconcile_owed);
                    self.account.census_writes = self.account.writes;
                    self.read_account(cx, Read::AdvancedOrders, 0);
                } else {
                    self.account.count += 1;
                    self.schedule_reconcile(cx);
                }
            }
            Rows::Orders(rows) => {
                if let Read::AdvancedOrders = request.read {
                    self.account.order_mark = cx.order_read_mark();
                    self.account.order_rows = Some(rows);
                    self.read_account(cx, Read::Orders, 0);
                } else {
                    let regular = rows;
                    if let (Some(advanced), Some(token), Some(mark)) = (
                        self.account.order_rows.take(),
                        self.account.order_token.take(),
                        self.account.order_mark.take(),
                    ) {
                        let clean = regular.rejected() == 0 && advanced.rejected() == 0;
                        let unproven: Vec<String> =
                            [regular.unproven(), advanced.unproven()].concat();
                        // A write dispatched or ended while either leg was out may have added an
                        // order neither lists, and a listed order this client holds as ended or
                        // changed leaves its market's absences unproven.
                        let mut cover_unproven = unproven.clone();
                        if self.account.writes != self.account.census_writes {
                            cover_unproven.push(String::new());
                        }
                        let committed = cx.store.orders_snapshot_current(&token);
                        if committed {
                            let current = cx.store.orders().to_vec();
                            let current = &current;
                            if clean {
                                self.account.order_skips.clear();
                            }
                            // Each list keeps only the stored copies of its own family that its
                            // rejections protect.
                            let (advanced_current, regular_current): (Vec<_>, Vec<_>) = current
                                .iter()
                                .cloned()
                                .partition(|o| self.account.advanced_orders.contains(&o.id));
                            let (mut regular, kept) = commit_split(regular, &regular_current);
                            let (advanced, advanced_kept) =
                                commit_split(advanced, &advanced_current);
                            self.account.advanced_orders.extend(
                                advanced.iter().chain(&advanced_kept).map(|o| o.id.clone()),
                            );
                            // An order in both lists keeps its regular row, the later read.
                            for order in advanced.into_iter().chain(kept).chain(advanced_kept) {
                                if !regular.iter().any(|row| row.id == order.id) {
                                    regular.push(order);
                                }
                            }
                            regular.retain(|o| {
                                let held = !self.account.terminal.contains(&o.id)
                                    && self
                                        .account
                                        .order_versions
                                        .get(&o.id)
                                        .is_none_or(|v| *v <= self.account.order_revision);
                                if !held {
                                    cover_unproven.push(o.symbol.clone());
                                }
                                held
                            });
                            regular.extend(
                                current
                                    .iter()
                                    .filter(|o| {
                                        self.account
                                            .order_versions
                                            .get(&o.id)
                                            .is_some_and(|v| *v > self.account.order_revision)
                                    })
                                    .cloned(),
                            );
                            for row in &mut regular {
                                if let Some(live) = current.iter().find(|live| live.id == row.id)
                                    && live.last_update > row.last_update
                                {
                                    *row = live.clone();
                                }
                            }
                            let clean = cx
                                .orders_read_refusals_from(mark, ORDERS_READ, |_| true, &regular)
                                .is_some_and(|refused| refused.is_empty());
                            // An order that moved while the lists were out is merged above, so
                            // the rows still publish; the commit then only reports the read as
                            // overtaken and proves nothing.
                            if !clean {
                                cx.store.set_orders(regular.clone());
                            }
                            let _ = cx.commit_orders_read_from(
                                mark,
                                ORDERS_READ,
                                |_| true,
                                regular,
                                &cover_unproven,
                            );
                            cx.store.set_orders_loaded();
                            self.account
                                .advanced_orders
                                .retain(|id| cx.store.order(id).is_some());
                        }
                        // Both lists published cleanly from a read started after the mark,
                        // with no write dispatched or ended while either leg was out.
                        if committed && std::mem::take(&mut self.account.order_read_fresh) {
                            if self.account.writes == self.account.census_writes {
                                cx.orders_reconciled_except(&unproven, u64::MAX);
                            } else {
                                self.account.reconcile_owed = true;
                            }
                        }
                    }
                    self.account.count += 1;
                    self.schedule_reconcile(cx);
                    if self.account.reconcile_owed {
                        self.reconcile(cx);
                    }
                    self.owe_orders_while_stale(cx);
                }
            }
        }
    }
    pub(crate) fn authenticate(&self, cx: &mut Cx<'_, Pending>) {
        use safe_cex_engine::credential_selection::CredentialRole;
        if let (Ok((_, identity)), Some(socket)) = (
            self.slots.select(CredentialRole::SessionAuth),
            self.sockets[1].socket,
        ) {
            let url = if self.options.testnet {
                "wss://uat-stream.3ona.co/exchange/v1/user"
            } else {
                "wss://stream.crypto.com/exchange/v1/user"
            };
            cx.send_signed(
                socket,
                ControlFrame::authentication(String::new()),
                Box::new(crate::sign::Envelope::ws_auth(identity.clone(), url)),
            );
        }
    }
    pub(crate) fn authenticated(&mut self, cx: &mut Cx<'_, Pending>, envelope: &Envelope<'_>) {
        if envelope.code != 0 {
            return;
        }
        if let Some(socket) = self.sockets[1].socket {
            self.message_id += 1;
            // user.trade supplies execution identity and price, independent of order totals.
            let channels = [
                "user.order",
                "user.advance.order",
                "user.positions",
                "user.balance",
                "user.trade",
            ];
            cx.send(
                socket,
                ControlFrame::subscription(format!(
                    "{{\"id\":{},\"method\":{},\"params\":{{\"channels\":{}}},\"nonce\":{}}}",
                    self.message_id,
                    quoted("subscribe"),
                    serde_json::to_string(&channels).unwrap(),
                    cx.protocol_now() as u64
                )),
            );
            // Orders are otherwise read every fourth census; the stream just missed some.
            self.account.reconcile_owed = true;
            self.reconcile(cx);
        }
    }
    pub(crate) fn private_message(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        message: Message<'_>,
    ) -> serde_json::Result<()> {
        match message.channel {
            channel
                if channel.starts_with("user.order")
                    || channel.starts_with("user.advance.order") =>
            {
                let advanced = channel.starts_with("user.advance.order");
                each_row(cx, "order", message.data, |cx, row: OrderRow| {
                    if cx.store.market(row.instrument_name).is_none() {
                        return;
                    }
                    if advanced {
                        self.account.advanced_orders.insert(id(row.order_id));
                    }
                    let order = row.order(cx.now, cx.store.order(&id(row.order_id)));
                    if cx
                        .store
                        .order(&order.id)
                        .is_some_and(|o| o.last_update > order.last_update)
                    {
                        return;
                    }
                    if self.account.terminal.contains(&order.id)
                        && order.status == OrderStatus::Open
                    {
                        return;
                    }
                    self.account.revision += 1;
                    self.account
                        .order_versions
                        .insert(order.id.clone(), self.account.revision);
                    if matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled) {
                        self.account.terminal.insert(order.id.clone());
                    }
                    cx.store.upsert_order(order);
                })?;
            }
            "user.positions" => {
                cx.store.invalidate_positions();
                self.account.revision += 1;
                each_row(cx, "position", message.data, |cx, row: PositionRow| {
                    if cx.store.market(row.instrument_name).is_none() {
                        return;
                    }
                    let position = row.position(cx.now);
                    let time = position.last_update.unwrap_or(cx.now);
                    let closed_at = self
                        .account
                        .symbol_closures
                        .get(&position.symbol)
                        .map_or(f64::NEG_INFINITY, |(_, t)| *t);
                    let last = if position.contracts == 0.0 && position.notional == 0.0 {
                        self.account
                            .position_times
                            .iter()
                            .filter(|(id, _)| id.starts_with(&format!("{}:", position.symbol)))
                            .map(|(_, t)| *t)
                            .fold(closed_at, f64::max)
                    } else {
                        self.account
                            .position_times
                            .get(&position.id)
                            .copied()
                            .unwrap_or(f64::NEG_INFINITY)
                            .max(closed_at)
                    };
                    let closed_position = self
                        .account
                        .position_closures
                        .get(&position.id)
                        .copied()
                        .unwrap_or(f64::NEG_INFINITY);
                    if time < last
                        || (position.contracts > 0.0 && time <= closed_at.max(closed_position))
                    {
                        return;
                    }
                    self.account.revision += 1;
                    if position.contracts == 0.0 && position.notional == 0.0 {
                        self.account
                            .symbol_closures
                            .insert(position.symbol.clone(), (self.account.revision, time));
                    } else {
                        self.account
                            .position_times
                            .insert(position.id.clone(), time);
                        self.account
                            .position_versions
                            .insert(position.id.clone(), self.account.revision);
                    }
                    if position.contracts > 0.0 {
                        cx.store.update_setting(&position.symbol, |s| {
                            s.leverage = position.leverage;
                            s.margin_type = position.margin_type;
                        });
                    }
                    if position.contracts == 0.0 && position.notional == 0.0 {
                        cx.store.update_positions(|p| {
                            if p.symbol == position.symbol {
                                p.contracts = 0.0;
                                p.notional = 0.0;
                            }
                        });
                    } else {
                        cx.store.upsert_position(position);
                    }
                })?;
            }
            "user.balance" => {
                let mut first = true;
                each_row(cx, "balance", message.data, |cx, row: BalanceRow| {
                    if first {
                        first = false;
                        self.account.revision += 1;
                        self.account.balance_revision = self.account.revision;
                        cx.store.set_balance(row.balance());
                        if let Some(currencies) = row.currencies(cx) {
                            cx.store.set_currency_balances(currencies);
                        }
                    }
                })?;
            }
            "user.trade" => {
                each_row(cx, "execution", message.data, |cx, row: Execution| {
                    if cx.store.market(row.instrument_name).is_none() {
                        return;
                    }
                    let trade = id(row.trade_id);
                    if !self.account.executions.insert(trade.clone()) {
                        return;
                    }
                    self.account.execution_queue.push_back(trade.clone());
                    if self.account.execution_queue.len() > 4096
                        && let Some(old) = self.account.execution_queue.pop_front()
                    {
                        self.account.executions.remove(&old);
                    }
                    cx.fill(Fill {
                        id: (!trade.is_empty()).then_some(trade),
                        order_id: id(row.order_id),
                        symbol: row.instrument_name.into(),
                        side: side(row.side),
                        price: num::parse(row.traded_price),
                        amount: num::parse(row.traded_quantity),
                    });
                })?;
            }
            _ => {}
        }
        Ok(())
    }
}

impl Request {
    pub(crate) fn startup_sections(&self) -> safe_cex_engine::startup::Sections {
        use safe_cex_engine::startup::Sections as S;
        match self.read {
            Read::Balance => S::BALANCE,
            Read::Positions => S::POSITIONS,
            Read::Orders | Read::AdvancedOrders => S::ORDERS,
        }
    }
}
