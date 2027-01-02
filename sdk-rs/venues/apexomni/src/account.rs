//! Atomic private snapshots, socket healing and execution identity.
use crate::{ApexOmni, Pending, private_wire as wire, read, sign};
use safe_cex_engine::ControlFrame;
use safe_cex_engine::Level;
use safe_cex_engine::coverage::SnapshotBuilder;
use safe_cex_engine::credential_selection::CredentialUnavailable;
use safe_cex_engine::error::{ErrorKind, Outcome};
use safe_cex_engine::fresh_positions::FreshPositions;
use safe_cex_engine::json::ArrayAt;
use safe_cex_engine::log::code;
use safe_cex_engine::model::{
    Balance, MarginType, Order, OrderExtra, OrderSide, OrderStatus, OrderType, Position,
    PositionMode, PositionSide, StopTriggerType, TimeInForce,
};
use safe_cex_engine::order_read_cover::{OrderReadMark, OrderReadScope};
use safe_cex_engine::request_context::{CommandEntryError, Context, Operation, RetryPolicy};
use safe_cex_engine::selected_read::{
    BackgroundReadError, CommandReadError, LocalRefusal, ReadPolicy, ReadRole, SelectedRead,
};
use safe_cex_engine::socket_lifecycle::{FeedId, SocketError};
use safe_cex_engine::store::Store;
use safe_cex_engine::text::JoinWith;
use safe_cex_engine::{Command, Cx, Fill, Response, SocketId, TimerId, VenueError};
use serde::Serialize;
use std::collections::{HashMap, HashSet, VecDeque};

// Preserve native operand precision without snapping public sizes to lot steps.
pub(crate) fn subtract(a: f64, b: f64) -> f64 {
    let difference = a - b;
    let factor =
        10f64.powi(safe_cex_engine::num::decimals(a).max(safe_cex_engine::num::decimals(b)) as i32);
    let scaled = difference * factor;
    if !scaled.is_finite() {
        return difference;
    }
    let floor = scaled.floor();
    // Adding 0.5 can alter an already-integral float above 2^52.
    let rounded = if scaled - floor < 0.5 {
        floor
    } else {
        floor + 1.0
    };
    rounded / factor
}

pub enum Request {
    /// FetchAccount: its terminal publishes through the admitted command context.
    Identity,
    Positions {
        generation: Option<u64>,
        revision: u64,
        rows: SnapshotBuilder<String, Position>,
        read: u32,
    },
    Orders {
        read_epoch: u64,
        generation: Option<u64>,
        revision: u64,
        rows: SnapshotBuilder<String, Order>,
    },
    Balance,
}

fn order_row_symbol(store: &safe_cex_engine::Store, item: &str) -> String {
    #[derive(serde::Deserialize)]
    struct Row<'a> {
        #[serde(borrow)]
        symbol: &'a str,
    }
    let row = serde_json::from_str::<Row<'_>>(item).ok();
    safe_cex_engine::coverage::fence_symbol(store, row.as_ref().map(|row| row.symbol))
}

/// Rejects a row the snapshot could not map; its stored copies keep their last known state.
fn reject<T>(
    cx: &mut Cx<'_, Pending>,
    rows: &mut SnapshotBuilder<String, T>,
    kind: &str,
    key: &str,
    ids: Vec<String>,
    symbol: &str,
) {
    if key.trim().is_empty() {
        cx.notice(Level::Warn, code::ROW_SKIPPED,
            format!("ApeX skipped malformed {kind} row without an identity; keeping the last known state"),
        );
        rows.reject_in(None, symbol);
        return;
    }
    cx.notice(
        Level::Warn,
        code::ROW_SKIPPED,
        format!("ApeX skipped malformed {kind} row {key}; keeping its last known state"),
    );
    for id in ids {
        rows.reject_in(Some(id), symbol);
    }
}

impl Request {
    pub(crate) fn startup_sections(&self) -> safe_cex_engine::startup::Sections {
        use safe_cex_engine::startup::Sections as S;
        match self {
            Self::Positions { .. } => S::POSITIONS,
            Self::Orders { .. } => S::ORDERS,
            Self::Balance => S::BALANCE,
            _ => S::NONE,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Account, subtract};
    use safe_cex_engine::model::OrderStatus;

    #[test]
    fn subtraction_keeps_large_integral_values_and_finite_scaling_overflow() {
        let integral = 4_503_599_627_370_497.0;
        assert_eq!(subtract(integral, 0.0), integral);
        assert_eq!(subtract(1e308, 1e-10), 1e308);
        assert_eq!(subtract(5e-324, 0.0), 5e-324);
    }

    #[test]
    fn retiring_order_guards_bounds_memory_and_invalidates_preexisting_reads() {
        let mut account = Account::default();
        account.record_order("first-terminal", Some(OrderStatus::Canceled));
        let read_revision = account.revision;
        for index in 0..8192 {
            account.record_order(&format!("terminal-{index}"), Some(OrderStatus::Canceled));
        }
        assert_eq!(account.order_queue.len(), 8192);
        assert_eq!(account.order_versions.len(), 8192);
        assert_eq!(account.terminal.len(), 8192);
        assert!(!account.terminal.contains_key("first-terminal"));
        assert!(read_revision < account.snapshot_floor);
        assert_eq!(account.snapshot_floor, account.revision);
    }
}
impl Request {
    pub(crate) fn reset(&mut self) {
        match self {
            Self::Positions { rows, .. } => *rows = SnapshotBuilder::default(),
            Self::Orders { rows, .. } => *rows = SnapshotBuilder::default(),
            Self::Balance | Self::Identity => {}
        }
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Execution {
    #[serde(skip)]
    pub(crate) identity: String,
    pub timestamp: f64,
    #[serde(skip)]
    pub(crate) timestamp_ms: f64,
    pub symbol: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_id: Option<String>,
    pub price: f64,
    pub qty: f64,
    pub side: OrderSide,
    pub commission: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commission_asset: Option<String>,
    #[serde(skip)]
    synthetic: bool,
}

/// `/v3/open-orders` lists the whole account in one answer, `UNTRIGGERED` stops included.
const ORDERS_READ: OrderReadScope<'static> = OrderReadScope::Account {
    key: "open-orders",
    account: &["open-orders"],
};

/// When an orders reply was released, and the markets it could not list in full.
struct OrdersRead {
    mark: OrderReadMark,
    unproven: Vec<String>,
}

struct Snapshot {
    generation: u64,
    revision: u64,
    /// The number of this snapshot's positions read, and whether it rejected a row.
    read: u32,
    rejected: bool,
    /// What the positions read could not show, by `RowAdmission::unproven`.
    missing: Vec<String>,
    positions: Option<Vec<Position>>,
    orders: Option<(Vec<Order>, OrdersRead)>,
    metadata: Option<(String, String, String)>,
}

#[derive(Default)]
struct Progress {
    topic: f64,
    reported: f64,
    synthetic: f64,
    fee: f64,
    at: f64,
}

#[derive(Default)]
pub struct Account {
    pub(super) feed: Option<FeedId>,
    pub(super) authenticated: bool,
    pub(crate) account_id: String,
    pub(crate) maker_fee: String,
    pub(crate) taker_fee: String,
    pub(crate) initialized: bool,
    pub(crate) recent_executions: Vec<Execution>,
    started: bool,
    /// An edge-blocked private read already ended this start.
    start_blocked: bool,
    pub(super) socket: Option<SocketId>,
    pub(super) opened_at: f64,
    pub(super) ping_at: f64,
    tick: Option<TimerId>,
    orders_heal: Option<TimerId>,
    positions_heal: Option<TimerId>,
    balance_pending: bool,
    positions_pending: bool,
    /// Numbers every positions read, so `readPositions` can name one it may trust.
    positions_read: u32,
    pub(crate) fresh_positions: FreshPositions,
    orders_pending: bool,
    /// An uncertain placement asked for an orders read dispatched after its mark.
    reconcile_owed: bool,
    /// The orders read in flight started after every such ask, so it may release the fence.
    order_read_fresh: bool,
    /// An order was accepted, or may have been, while the orders read in flight was out, so it may lack it.
    placed_during_read: bool,
    snapshot: Option<Snapshot>,
    pub(super) generation: u64,
    revision: u64,
    position_versions: HashMap<String, (u64, f64, Position)>,
    leverage_versions: HashMap<String, (u64, f64, f64)>,
    order_versions: HashMap<String, u64>,
    order_queue: VecDeque<(String, u64)>,
    snapshot_floor: u64,
    terminal: HashMap<String, (u64, OrderStatus)>,
    cancelling: HashMap<String, f64>,
    /// Resting STOP_MARKET and TAKE_PROFIT_MARKET orders: an edit or put-back
    /// keeps the market type, which fills through a gap where a limit may not.
    market_triggers: HashSet<String>,
    /// Live stops and take profits marked `isPositionTpsl`, as those of a filled order are. The
    /// stream owns these rows: an `/v3/open-orders` read never removes one (live 2026-12-30).
    position_legs: HashSet<String>,
    /// The client ids a live entry's own legs carry once ApeX makes orders of them, stop first.
    leg_clients: HashMap<String, [Option<String>; 2]>,
    seen: HashSet<String>,
    seen_queue: VecDeque<String>,
    progress: HashMap<String, Progress>,
}

impl Account {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn note_leverage(&mut self, symbol: &str, leverage: f64, now: f64) {
        self.revision += 1;
        self.leverage_versions
            .insert(symbol.to_owned(), (self.revision, now, leverage));
    }
    /// An accepted or uncertain order's row comes later, so no orders list released before now covers it.
    pub(crate) fn note_placed(&mut self) {
        self.placed_during_read = self.orders_pending;
        if let Some((_, read)) = self.snapshot.as_mut().and_then(|s| s.orders.as_mut()) {
            read.unproven.push(String::new());
        }
    }

    /// An accepted cancel fences older reads and hides the order briefly; only
    /// a venue terminal event tombstones it, so an order the venue kept reappears.
    pub(crate) fn note_trigger_type(&mut self, raw: &wire::OrderRow<'_>) {
        let resting = matches!(raw.status.as_ref(), "PENDING" | "OPEN" | "UNTRIGGERED");
        if resting && matches!(raw.kind.as_ref(), "STOP_MARKET" | "TAKE_PROFIT_MARKET") {
            self.market_triggers.insert(raw.id.clone());
        } else {
            self.market_triggers.remove(&raw.id);
        }
    }
    pub(crate) fn market_trigger(&self, id: &str) -> bool {
        self.market_triggers.contains(id)
    }
    /// Whether ApeX sent this order's row within the time a position row can lag a fill.
    pub(crate) fn changed_lately(&self, id: &str, now: f64) -> bool {
        self.progress
            .get(id)
            .is_some_and(|progress| now - progress.at < crate::trading::POSITION_LAG_MS)
    }
    /// An orders read asked for from now on shows what was sent before.
    pub(crate) fn mark_orders(&mut self) -> u64 {
        self.revision += 1;
        self.revision
    }
    pub(crate) fn leg_clients(&self, entry: &str) -> [Option<String>; 2] {
        self.leg_clients.get(entry).cloned().unwrap_or_default()
    }
    fn note_leg_clients(&mut self, raw: &wire::OrderRow<'_>) {
        if matches!(raw.status.as_ref(), "FILLED" | "EXPIRED" | "CANCELED") {
            self.leg_clients.remove(&raw.id);
            return;
        }
        let clients = row_leg_clients(raw);
        if clients.iter().any(Option::is_some) {
            self.leg_clients.insert(raw.id.clone(), clients);
        }
    }
    /// Whether ApeX made this stop or take profit itself, for an order that filled whole.
    pub(crate) fn is_position_leg(&self, id: &str) -> bool {
        self.position_legs.contains(id)
    }
    fn note_position_leg(&mut self, raw: &wire::OrderRow<'_>) {
        if raw.is_position_tpsl && matches!(raw.status.as_ref(), "PENDING" | "OPEN" | "UNTRIGGERED")
        {
            self.position_legs.insert(raw.id.clone());
        } else if raw.status != "CANCELING" {
            self.position_legs.remove(&raw.id);
        }
    }
    pub(crate) fn note_cancel(&mut self, id: &str, now: f64) {
        self.record_order(id, None);
        self.cancelling.retain(|_, at| now - *at < CANCEL_GRACE_MS);
        self.cancelling.insert(id.to_owned(), now);
    }

    fn cancelling(&self, id: &str, now: f64) -> bool {
        self.cancelling
            .get(id)
            .is_some_and(|at| now - at < CANCEL_GRACE_MS)
    }

    fn record_order(&mut self, id: &str, terminal: Option<OrderStatus>) {
        self.revision += 1;
        self.order_versions.insert(id.to_owned(), self.revision);
        if let Some(status) = terminal {
            self.terminal.insert(id.to_owned(), (self.revision, status));
        }
        self.order_queue.push_back((id.to_owned(), self.revision));
        if self.order_queue.len() > 8192
            && let Some((old, revision)) = self.order_queue.pop_front()
            && self.order_versions.get(&old) == Some(&revision)
        {
            self.order_versions.remove(&old);
            self.terminal.remove(&old);
            // Reads predating retired guards cannot become authoritative.
            self.snapshot_floor = self.revision;
        }
    }

    fn prune_progress(&mut self) {
        if self.progress.len() > 4096
            && let Some(old) = self
                .progress
                .iter()
                .min_by(|a, b| a.1.at.total_cmp(&b.1.at))
                .map(|(id, _)| id.clone())
        {
            self.progress.remove(&old);
        }
    }

    fn remember(&mut self, key: String) -> bool {
        if !self.seen.insert(key.clone()) {
            return false;
        }
        self.seen_queue.push_back(key);
        if self.seen_queue.len() > 8192
            && let Some(old) = self.seen_queue.pop_front()
        {
            self.seen.remove(&old);
        }
        true
    }

    fn cache(&mut self, execution: Execution) {
        self.recent_executions.insert(0, execution);
        self.recent_executions
            .sort_by(|a, b| b.timestamp_ms.total_cmp(&a.timestamp_ms));
        self.recent_executions.truncate(500);
    }
}

const CANCEL_GRACE_MS: f64 = 5000.0;

pub(crate) fn execution_milliseconds(time: f64) -> f64 {
    if time > 1e12 { time } else { time * 1000.0 }
}

pub(crate) fn side(value: &str) -> Option<OrderSide> {
    match value.to_ascii_uppercase().as_str() {
        "BUY" | "B" | "LONG" => Some(OrderSide::Buy),
        "SELL" | "S" | "SHORT" => Some(OrderSide::Sell),
        _ => None,
    }
}
fn trigger(value: &str) -> Option<StopTriggerType> {
    match value {
        "INDEX" => Some(StopTriggerType::IndexPrice),
        "MARKET" => Some(StopTriggerType::LastPrice),
        _ => None,
    }
}
fn position_id(symbol: &str, side: PositionSide) -> String {
    format!(
        "{symbol}:{}",
        if side == PositionSide::Long {
            "long"
        } else {
            "short"
        }
    )
}
fn base_id(id: &str) -> &str {
    id.strip_suffix("__stop_loss")
        .or_else(|| id.strip_suffix("__take_profit"))
        .unwrap_or(id)
}

fn unknown_order_status(status: &str) -> String {
    if status.len() <= 32 && status.bytes().all(|byte| (b' '..=b'~').contains(&byte)) {
        let message = format!("unknown order status: {status:?}");
        // #3649: status data must not acquire authentication advice in Cx::notice.
        if safe_cex_engine::error::ip_whitelist_text(&message, None).is_none() {
            return message;
        }
    }
    format!(
        "unknown order status: <bytes={} sha256={}>",
        status.len(),
        safe_cex_crypto::hex(&safe_cex_crypto::sha256(status.as_bytes())),
    )
}

/// The client ids this order's own legs carry once ApeX makes orders of them, stop first.
pub(crate) fn row_leg_clients(raw: &wire::OrderRow<'_>) -> [Option<String>; 2] {
    let client = |leg: Option<&wire::Leg>| {
        leg.map(|leg| leg.client_order_id.clone())
            .filter(|id| !id.is_empty())
    };
    [
        client(raw.open_sl_params.as_ref().or(raw.open_sl_param.as_ref())),
        client(raw.open_tp_params.as_ref().or(raw.open_tp_param.as_ref())),
    ]
}

pub(crate) fn map_order(
    store: &Store,
    raw: &wire::OrderRow<'_>,
    now: f64,
) -> Result<Vec<Order>, String> {
    if raw.symbol.trim().is_empty() || raw.id.trim().is_empty() {
        return Err("missing order symbol or ID".into());
    }
    let Some(market) = store
        .market_by_id(&raw.symbol)
        .or_else(|| store.market(&raw.symbol))
    else {
        return Ok(vec![]);
    };
    let status = match raw.status.as_ref() {
        "PENDING" | "OPEN" | "UNTRIGGERED" => OrderStatus::Open,
        "FILLED" | "EXPIRED" => OrderStatus::Closed,
        "CANCELED" => OrderStatus::Canceled,
        // Seen live 2026-11-19 on a cancel in flight: not terminal until CANCELED arrives.
        "CANCELING" => OrderStatus::Canceling,
        _ => return Err(unknown_order_status(&raw.status)),
    };
    let kind = match raw.kind.as_ref() {
        "LIMIT" => OrderType::Limit,
        "MARKET" => OrderType::Market,
        "STOP_LIMIT" | "STOP_MARKET" => OrderType::StopLoss,
        "TAKE_PROFIT_LIMIT" | "TAKE_PROFIT_MARKET" => OrderType::TakeProfit,
        _ => return Err("unknown order type".into()),
    };
    let side = side(&raw.side).ok_or("unknown order side")?;
    let amount = raw.size.ok_or("missing order size")?;
    let filled = raw.cum_success_fill_size.unwrap_or(0.0);
    let price = raw
        .trigger_price
        .filter(|n| *n > 0.0)
        .or(raw.price)
        .ok_or("missing order price")?;
    if raw.id.is_empty() || amount < 0.0 || filled < 0.0 || filled > amount || price < 0.0 {
        return Err("invalid order quantities".into());
    }
    let time_in_force = if raw.post_only {
        Some(TimeInForce::PostOnly)
    } else {
        match raw.time_in_force.as_ref() {
            "GOOD_TIL_CANCEL" => Some(TimeInForce::GoodTillCancel),
            "IMMEDIATE_OR_CANCEL" => Some(TimeInForce::ImmediateOrCancel),
            "FILL_OR_KILL" => Some(TimeInForce::FillOrKill),
            "POST_ONLY" => Some(TimeInForce::PostOnly),
            _ => None,
        }
    };
    let client_order_id = if !raw.client_order_id.is_empty() {
        Some(raw.client_order_id.to_string())
    } else if !raw.client_id.is_empty() {
        Some(raw.client_id.to_string())
    } else {
        None
    };
    let order = Order {
        id: raw.id.clone(),
        parent_id: None,
        status,
        symbol: market.symbol.clone(),
        kind,
        side,
        price,
        amount,
        filled,
        remaining: subtract(amount, filled),
        reduce_only: raw.reduce_only,
        close: None,
        client_order_id,
        time_in_force,
        last_update: now,
        trigger_type: if matches!(kind, OrderType::StopLoss | OrderType::TakeProfit) {
            trigger(&raw.trigger_price_type)
        } else {
            None
        },
        take_profit: None,
        stop_loss: None,
        extra: Some(OrderExtra {
            sl_trigger_type: if kind == OrderType::StopLoss {
                trigger(&raw.trigger_price_type)
            } else {
                None
            },
            tp_trigger_type: if kind == OrderType::TakeProfit {
                trigger(&raw.trigger_price_type)
            } else {
                None
            },
            ..Default::default()
        }),
    };
    let mut rows = vec![order];
    for (leg, kind, suffix) in [
        (
            raw.open_sl_params.as_ref().or(raw.open_sl_param.as_ref()),
            OrderType::StopLoss,
            "__stop_loss",
        ),
        (
            raw.open_tp_params.as_ref().or(raw.open_tp_param.as_ref()),
            OrderType::TakeProfit,
            "__take_profit",
        ),
    ] {
        if let Some(leg) = leg
            && let Some(price) = leg.trigger_price.filter(|n| *n > 0.0)
        {
            let mut child = rows[0].clone();
            child.id = format!("{}{suffix}", raw.id);
            child.parent_id = Some(raw.id.clone());
            child.kind = kind;
            child.side = side.opposite();
            child.price = price;
            child.filled = 0.0;
            child.remaining = amount;
            child.trigger_type = trigger(&leg.trigger_price_type);
            child.extra = Some(OrderExtra {
                sl_trigger_type: if kind == OrderType::StopLoss {
                    child.trigger_type
                } else {
                    None
                },
                tp_trigger_type: if kind == OrderType::TakeProfit {
                    child.trigger_type
                } else {
                    None
                },
                ..Default::default()
            });
            rows.push(child);
        }
    }
    Ok(rows)
}

impl ApexOmni {
    fn map_position(
        &self,
        store: &Store,
        raw: &wire::PositionRow<'_>,
        now: f64,
    ) -> Result<Option<Position>, String> {
        if raw.symbol.trim().is_empty() {
            return Err("missing position symbol".into());
        }
        let Some(market) = store
            .market_by_id(&raw.symbol)
            .or_else(|| store.market(&raw.symbol))
        else {
            return if raw.size == Some(0.0) {
                Ok(None)
            } else {
                Err("ApeX owned position has unavailable market metadata".into())
            };
        };
        let side = match raw.side.as_ref() {
            "LONG" => PositionSide::Long,
            "SHORT" => PositionSide::Short,
            _ => return Err("unknown position side".into()),
        };
        let id = position_id(&market.symbol, side);
        let contracts = raw.size.ok_or("missing position size")?;
        let entry_price = raw
            .avg_price
            .filter(|n| *n != 0.0)
            .or(raw.entry_price)
            .unwrap_or(0.0);
        if contracts < 0.0 || entry_price < 0.0 || !(contracts * entry_price).is_finite() {
            return Err("invalid position quantities".into());
        }
        let rate = raw
            .custom_imr
            .filter(|n| *n > 0.0)
            .or(raw.custom_initial_margin_rate.filter(|n| *n > 0.0));
        let leverage = rate
            .map(|r| 1.0 / r)
            .or_else(|| store.position(&id).map(|p| p.leverage))
            .or_else(|| {
                store
                    .setting(&market.symbol)
                    .and_then(|setting| match side {
                        PositionSide::Long => setting.buy_leverage,
                        PositionSide::Short => setting.sell_leverage,
                    })
            })
            .unwrap_or_else(|| {
                self.contracts
                    .get(&market.symbol)
                    .map(|c| 1.0 / c.default_initial_margin_rate)
                    .unwrap_or(0.0)
            })
            .round();
        if !leverage.is_finite() {
            return Err("invalid position leverage".into());
        }
        let unrealized_pnl = raw
            .unrealised_pnl
            .or_else(|| store.position(&id).map(|p| p.unrealized_pnl))
            .filter(|value| value.is_finite())
            .unwrap_or(0.0);
        Ok(Some(Position {
            id,
            symbol: market.symbol.clone(),
            side,
            entry_price,
            notional: contracts * entry_price,
            leverage,
            margin_type: Some(MarginType::Cross),
            position_mode: Some(PositionMode::Hedged),
            unrealized_pnl,
            realized_pnl: Some(raw.cur_realised_pnl.or(raw.realized_pnl).unwrap_or(0.0)),
            contracts,
            liquidation_price: raw.liq_price.unwrap_or(0.0),
            margin_size: None,
            last_update: Some(now),
        }))
    }

    fn placeholders(&self, store: &Store, positions: &mut Vec<Position>) {
        for market in store.markets() {
            let default_leverage = self
                .contracts
                .get(&market.symbol)
                .map(|c| 1.0 / c.initial_margin_rate)
                .filter(|n| n.is_finite() && *n > 0.0)
                .unwrap_or(10.0);
            for side in [PositionSide::Long, PositionSide::Short] {
                let leverage = store
                    .setting(&market.symbol)
                    .and_then(|setting| match side {
                        PositionSide::Long => setting.buy_leverage,
                        PositionSide::Short => setting.sell_leverage,
                    })
                    .filter(|leverage| leverage.is_finite() && *leverage > 0.0)
                    .unwrap_or(default_leverage);
                let id = position_id(&market.symbol, side);
                if !positions.iter().any(|p| p.id == id) {
                    positions.push(Position {
                        id,
                        symbol: market.symbol.clone(),
                        side,
                        entry_price: 0.0,
                        notional: 0.0,
                        leverage,
                        margin_type: Some(MarginType::Cross),
                        position_mode: Some(PositionMode::Hedged),
                        unrealized_pnl: 0.0,
                        realized_pnl: None,
                        contracts: 0.0,
                        liquidation_price: 0.0,
                        margin_size: None,
                        last_update: None,
                    });
                }
            }
        }
    }

    pub(crate) fn start_private(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.account.started {
            return;
        }
        self.account.started = true;
        if self.options.public_data_only || self.options.identity.is_none() {
            cx.store.set_positions(vec![]);
            cx.store.set_orders(vec![]);
            cx.store.set_balance(Balance::default());
            return;
        }
        // A missing or unusable zkLink role only blocks order signing (each
        // order's capability check refuses); monitoring and cancels still work.
        // Trusted setup already enforced the exact 65-byte seed.
        if let Err(error) = cx
            .can_sign(
                safe_cex_engine::CredentialSlot::Primary,
                &sign::CONTRACT_NEEDS[1..],
            )
            .map_err(|_| "Invalid OmniKey seed: expected 65-byte Ethereum signature")
        {
            cx.notice(
                Level::Error,
                code::CONFIG_INVALID,
                format!(
                    "{error}; ApeX order placement is disabled until the OmniKey seed is fixed"
                ),
            );
        }
        if self
            .options
            .identity
            .as_ref()
            .is_none_or(|identity| identity.passphrase.is_none())
        {
            cx.notice(
                Level::Error,
                code::CONFIG_INVALID,
                "ApeX private account requires an API passphrase",
            );
            return;
        }
        cx.store.set_hedged(true);
        if let Err(error) = self.connect_private(cx) {
            Self::socket_notice(cx, error);
        }
        self.refresh_account(cx);
        self.account.tick = Some(cx.set_poll_timer(self.tick_interval()));
    }

    fn tick_interval(&self) -> f64 {
        self.options
            .tick_interval_ms
            .filter(|n| n.is_finite() && *n > 0.0)
            .unwrap_or(2000.0)
    }

    pub(super) fn connect_private(&mut self, cx: &mut Cx<'_, Pending>) -> Result<(), SocketError> {
        if !cx.now.is_finite() {
            return Err(SocketError::InvalidTime);
        }
        self.account.generation += 1;
        self.account.authenticated = false;
        self.proof.borrow_mut().take();
        self.connect_feed(cx, true)
    }

    pub(crate) fn account_open(&mut self, cx: &mut Cx<'_, Pending>, socket: SocketId) -> bool {
        if self.account.socket != Some(socket) {
            return false;
        }
        let Some(identity) = self.options.identity.clone() else {
            cx.notice(
                Level::Error,
                code::CONFIG_INVALID,
                "ApeX API key, signing key and passphrase are required",
            );
            if let Some(feed) = self.account.feed {
                cx.stop_socket_feed(feed);
            }
            return true;
        };
        self.account.opened_at = cx.now;
        // The provider signs the login at dispatch; it precedes the sends below.
        let host = if self.options.testnet {
            "qa-quote.omni.apex.exchange"
        } else {
            "quote.omni.apex.exchange"
        };
        cx.send_signed(
            socket,
            ControlFrame::authentication(String::new()),
            Box::new(sign::WsLogin::new(
                identity,
                format!("wss://{host}/realtime_private"),
            )),
        );
        // The production proxy expects all three subscriptions before a login ACK.
        cx.send(
            socket,
            ControlFrame::subscription(
                r#"{"op":"subscribe","args":["ws_zk_accounts_v3","ws_user_v1","ws_notify_v1"]}"#,
            ),
        );
        cx.send(socket, ControlFrame::heartbeat(r#"{"op":"ping"}"#));
        self.account.ping_at = cx.now;
        self.refresh_account(cx);
        true
    }

    pub(crate) fn account_close(&mut self, _cx: &mut Cx<'_, Pending>, socket: SocketId) -> bool {
        if self.account.socket != Some(socket) {
            return false;
        }
        self.account.socket = None;
        self.account.authenticated = false;
        self.proof.borrow_mut().take();
        true
    }

    pub(crate) fn account_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) -> bool {
        if self.account.tick == Some(timer) {
            self.account.tick = None;
            self.refresh_account(cx);
            self.account.tick = Some(cx.set_poll_timer(self.tick_interval()));
            return true;
        }
        if self.account.orders_heal == Some(timer) {
            self.account.orders_heal = None;
            self.heal_orders(cx);
            return true;
        }
        if self.account.positions_heal == Some(timer) {
            self.account.positions_heal = None;
            self.refresh_positions(cx);
            return true;
        }
        self.part_fill_timer(cx, timer)
    }

    pub(crate) fn refresh_account(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.account.snapshot.is_some()
            || self.account.positions_pending
            || self.account.orders_pending
        {
            return;
        }
        self.account.generation += 1;
        let generation = self.account.generation;
        self.account.snapshot = Some(Snapshot {
            generation,
            revision: self.account.revision,
            read: self.account.positions_read + 1,
            rejected: false,
            missing: Vec::new(),
            positions: None,
            orders: None,
            metadata: None,
        });
        self.request_positions(cx, Some(generation));
        self.request_orders(cx, Some(generation));
    }

    pub(crate) fn refresh_positions(&mut self, cx: &mut Cx<'_, Pending>) {
        if !self.account.positions_pending {
            self.request_positions(cx, None);
        }
    }
    /// A new seal: a read already in flight may predate its mark, so it can no longer
    /// release and a fresh read is owed. An engine re-ask (`Cx::reconcile_reask`, no
    /// write turned uncertain since) joins the read in flight, or starts one when none is.
    pub(crate) fn reconcile_uncertain_placement(&mut self, cx: &mut Cx<'_, Pending>) {
        if !cx.reconcile_reask() {
            self.account.note_placed();
            self.account.order_read_fresh = false;
            self.account.reconcile_owed = true;
        } else if !self.account.orders_pending {
            self.account.reconcile_owed = true;
        }
        self.heal_orders(cx);
    }
    pub(crate) fn heal_orders(&mut self, cx: &mut Cx<'_, Pending>) {
        if !self.account.orders_pending {
            self.request_orders(cx, None);
        }
    }

    fn request_positions(&mut self, cx: &mut Cx<'_, Pending>, generation: Option<u64>) {
        self.account.positions_pending = true;
        self.account.positions_read += 1;
        let pending = Request::Positions {
            generation,
            revision: self.account.revision,
            rows: SnapshotBuilder::default(),
            read: self.account.positions_read,
        };
        self.snapshot_read(
            cx,
            "/v3/account",
            Some(ArrayAt::Path(&["data", "positions"])),
            pending,
        );
    }

    fn request_orders(&mut self, cx: &mut Cx<'_, Pending>, generation: Option<u64>) {
        self.account.orders_pending = true;
        self.account.placed_during_read = false;
        self.account.order_read_fresh = std::mem::take(&mut self.account.reconcile_owed);
        let pending = Request::Orders {
            read_epoch: cx.order_read_epoch(),
            generation,
            revision: self.account.revision,
            rows: SnapshotBuilder::default(),
        };
        self.snapshot_read(cx, "/v3/open-orders", Some(ArrayAt::Field("data")), pending);
    }

    pub(crate) fn request_balance(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.account.balance_pending {
            return;
        }
        self.account.balance_pending = true;
        self.snapshot_read(cx, "/v3/account-balance", None, Request::Balance);
    }

    /// One Background Read per snapshot leg; the native generation stays the join.
    /// A refused selection, admission or queue settles the leg before any send.
    fn snapshot_read(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        path: &str,
        at: Option<ArrayAt>,
        request: Request,
    ) {
        let selected = SelectedRead::select(&self.slots, ReadRole::Read { scope: None });
        let policy = ReadPolicy {
            timeout_ms: read::TIMEOUT_MS,
            pacing: None,
            retry: RetryPolicy::ReadFailure,
        };
        let read = match SelectedRead::background(cx, selected, policy) {
            Ok(read) => read,
            Err(error) => {
                let error = match error {
                    BackgroundReadError::Selection(_) => read::MISSING.to_owned(),
                    BackgroundReadError::Admission(error) => error.read_venue_error().message,
                };
                self.snapshot_refused(cx, request, error);
                return;
            }
        };
        self.send_read(
            cx,
            read::Custody::Admitted(read),
            sign::Request::get(path, vec![]),
            at,
            read::Native::Account(request),
        );
    }

    fn snapshot_refused(&mut self, cx: &mut Cx<'_, Pending>, leg: Request, error: String) {
        let fresh = VenueError::new(error.clone());
        let snapshot = match leg {
            Request::Positions { read, .. } => {
                self.account.positions_pending = false;
                self.account.fresh_positions.failed(cx, 0, read, &fresh);
                true
            }
            Request::Orders { .. } => {
                self.account.orders_pending = false;
                true
            }
            Request::Balance => {
                self.account.balance_pending = false;
                false
            }
            Request::Identity => return,
        };
        if snapshot && let Some(dropped) = self.account.snapshot.take() {
            let read = dropped.read;
            self.account.fresh_positions.failed(cx, 0, read, &fresh);
        }
        cx.notice(Level::Error, code::CONFIG_INVALID, error);
    }

    pub(crate) fn account_item(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: &mut Request,
        item: &str,
    ) {
        if self.public.has_unlisted() {
            let kind = match request {
                Request::Positions { .. } => "position",
                _ => "order",
            };
            self.note_unlisted(cx, &wire::row_key(item).symbol, kind);
        }
        match request {
            Request::Positions { rows, .. } => {
                cx.store.invalidate_positions();
                match serde_json::from_str::<wire::PositionRow<'_>>(item)
                    .map_err(|e| e.to_string())
                    .and_then(|raw| {
                        if raw.size.is_some_and(|size| size > 0.0) && raw.unrealised_pnl.is_none() {
                            cx.notice(Level::Warn, code::VALUATION_UNAVAILABLE,
                                "ApeX position PnL unavailable; retaining prior valuation",
                            );
                        }
                        self.map_position(cx.store, &raw, cx.now)
                    }) {
                    Ok(Some(row)) => rows.push(row),
                    Ok(None) => {}
                    Err(_) => {
                        let key = wire::row_key(item);
                        let listed = cx
                            .store
                            .market_by_id(&key.symbol)
                            .or_else(|| cx.store.market(&key.symbol))
                            .map(|market| market.symbol.clone());
                        let missing = match &listed {
                            Some(_) => "",
                            None => key.symbol.as_str(),
                        };
                        let symbol = listed.as_deref().unwrap_or(&key.symbol).to_owned();
                        let legs = [PositionSide::Long, PositionSide::Short]
                            .map(|side| position_id(&symbol, side))
                            .into();
                        // Of an unlisted one the list itself says that it is missing.
                        if missing.is_empty() {
                            cx.position_unreadable(symbol.trim());
                        }
                        reject(cx, rows, "position", &symbol, legs, missing);
                    }
                }
            }
            Request::Orders { rows, .. } => {
                match serde_json::from_str::<wire::OrderRow<'_>>(item)
                    .map_err(|e| e.to_string())
                    .and_then(|raw| {
                        if cx.store.market_by_id(&raw.symbol)
                            .or_else(|| cx.store.market(&raw.symbol)).is_none() {
                            cx.notice(Level::Warn, code::SNAPSHOT_DISCARDED, "ApeX owned order has unavailable market metadata; preserving previous orders");
                            return Err("unknown owned order market".into());
                        }
                        self.account.note_trigger_type(&raw);
                        self.account.note_leg_clients(&raw);
                        map_order(cx.store, &raw, cx.now)
                    })
                {
                    Ok(mapped) => mapped.into_iter().for_each(|order| rows.push(order)),
                    Err(_) => {
                        let id = wire::row_key(item).id;
                        let symbol = order_row_symbol(cx.store, item);
                        let ids = vec![id.clone()];
                        reject(cx, rows, "order", &id, ids, &symbol);
                    }
                }
            }
            Request::Balance | Request::Identity => {}
        }
    }

    pub(crate) fn account_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        context: &Context,
        response: Response<'_>,
    ) {
        let data = serde_json::from_str::<wire::Envelope<'_>>(response.body)
            .ok()
            .map(|e| e.data);
        match request {
            Request::Identity => {
                let id = data
                    .and_then(|data| serde_json::from_str::<wire::Identity>(data.get()).ok())
                    .map(|identity| identity.id)
                    .filter(|id| !id.is_empty());
                match id {
                    Some(id) => {
                        #[derive(Serialize)]
                        #[serde(rename_all = "camelCase")]
                        struct Identity {
                            user_id: String,
                            affiliate_id: Option<String>,
                        }
                        {
                            let result: Result<String, String> = serde_json::to_string(&Identity {
                                user_id: id,
                                affiliate_id: None,
                            })
                            .map_err(|e| e.to_string());
                            let _ = match result {
                                Ok(data) => cx.done_context(context, data),
                                Err(error) => cx.fail_context(context, error),
                            };
                        };
                    }
                    None => {
                        let _ = cx.fail_context(
                            context,
                            "ApeX account identity payload missing or invalid",
                        );
                    }
                }
            }
            Request::Positions {
                generation,
                revision,
                rows,
                read,
            } => {
                self.account.positions_pending = false;
                let metadata = data
                    .and_then(|data| serde_json::from_str::<wire::Metadata<'_>>(data.get()).ok());
                let Some(metadata) =
                    metadata.filter(|m| m.positions.get().starts_with('[') && !m.id.is_empty())
                else {
                    let error = VenueError::new("ApeX positions: invalid account snapshot");
                    self.account.fresh_positions.failed(cx, 0, read, &error);
                    self.snapshot_failed(cx, generation, "invalid account snapshot");
                    return;
                };
                let rejected = rows.rejected() != 0;
                let missing = rows.unproven().to_vec();
                let rows = rows.commit(cx.store.positions().iter().cloned(), |p| p.id.clone());
                let fees = metadata
                    .contract_account
                    .map(|f| (f.maker_fee_rate, f.taker_fee_rate))
                    .unwrap_or_else(|| {
                        (
                            self.account.maker_fee.clone(),
                            self.account.taker_fee.clone(),
                        )
                    });
                if let Some(generation) = generation {
                    if let Some(snapshot) = self
                        .account
                        .snapshot
                        .as_mut()
                        .filter(|s| s.generation == generation)
                    {
                        snapshot.positions = Some(rows);
                        snapshot.rejected = rejected;
                        snapshot.missing = missing;
                        snapshot.metadata = Some((metadata.id, fees.0, fees.1));
                    }
                    self.commit_snapshot(cx);
                } else {
                    let held = self.commit_positions(cx, rows, revision);
                    cx.store.reconcile_positions_except(
                        !held && revision == self.account.revision,
                        &missing,
                    );
                    self.settle_fresh_positions(cx, read, rejected, held);
                    self.account.account_id = metadata.id;
                    self.account.maker_fee = fees.0;
                    self.account.taker_fee = fees.1;
                }
            }
            Request::Orders {
                read_epoch,
                generation,
                revision,
                rows,
            } => {
                self.account.orders_pending = false;
                if revision < self.account.snapshot_floor {
                    self.snapshot_failed(
                        cx,
                        generation,
                        "order snapshot predates retired terminal guards",
                    );
                    return;
                }
                if !data.is_some_and(|data| data.get().starts_with('[')) {
                    self.snapshot_failed(cx, generation, "invalid orders snapshot");
                    return;
                }
                let Some(mark) = cx.order_read_mark() else {
                    self.snapshot_failed(cx, generation, "orders snapshot has no release");
                    return;
                };
                // A clean read started after the mark releases the fence once published.
                let release = std::mem::take(&mut self.account.order_read_fresh);
                let unproven = rows.unproven().to_vec();
                let mut read = OrdersRead {
                    mark,
                    unproven: unproven.clone(),
                };
                // The cover never speaks for a market this client does not carry.
                read.unproven
                    .retain(|symbol| symbol.is_empty() || cx.store.market(symbol).is_some());
                if std::mem::take(&mut self.account.placed_during_read) {
                    read.unproven.push(String::new());
                }
                // Bracket children share their parent's identity.
                let rows = rows.commit(cx.store.orders().iter().cloned(), |o| {
                    base_id(&o.id).to_owned()
                });
                let refused = if let Some(generation) = generation {
                    if let Some(snapshot) = self
                        .account
                        .snapshot
                        .as_mut()
                        .filter(|s| s.generation == generation)
                    {
                        snapshot.orders = Some((rows, read));
                    }
                    // Released here only: this response's token certifies the orders read.
                    self.commit_snapshot(cx)
                } else {
                    self.commit_orders(cx, rows, revision, read)
                };
                // A refused market kept its old rows, so its fence waits for the next read.
                if release && let Some(refused) = refused {
                    let mut unproven = unproven;
                    unproven.extend(refused);
                    cx.orders_reconciled_except(&unproven, read_epoch);
                }
                if self.account.reconcile_owed || self.trading.outruns(revision) {
                    self.heal_orders(cx);
                }
            }
            Request::Balance => {
                self.account.balance_pending = false;
                let Some(balance) =
                    data.and_then(|data| serde_json::from_str::<wire::BalanceRow>(data.get()).ok())
                else {
                    cx.notice(
                        Level::Warn,
                        code::STREAM_MALFORMED,
                        "ApeX balance payload missing or invalid; keeping last balance",
                    );
                    return;
                };
                // Live last price values positions as in TS (native PnL lags); only a
                // missing, zero or non-finite quote falls back to reported position PnL.
                let upnl = cx.store.positions().iter().try_fold(0.0, |sum, p| {
                    let pnl = cx
                        .store
                        .ticker(&p.symbol)
                        .map(|t| t.last)
                        .filter(|last| last.is_finite() && *last > 0.0)
                        .map_or(p.unrealized_pnl, |last| {
                            let direction = if p.side == PositionSide::Long {
                                1.0
                            } else {
                                -1.0
                            };
                            (last - p.entry_price) * p.contracts * direction
                        });
                    let value = sum + pnl;
                    value.is_finite().then_some(value)
                });
                let Some(upnl) = upnl else {
                    cx.notice(
                        Level::Warn,
                        code::VALUATION_UNAVAILABLE,
                        "ApeX position PnL invalid; retaining previous balance",
                    );
                    return;
                };
                cx.store.set_balance(Balance {
                    total: balance.total_equity_value - upnl,
                    used: balance.maintenance_margin,
                    free: balance.total_equity_value - balance.initial_margin,
                    upnl,
                });
            }
        }
    }

    fn snapshot_failed(&mut self, cx: &mut Cx<'_, Pending>, generation: Option<u64>, error: &str) {
        if generation.is_some_and(|generation| {
            self.account
                .snapshot
                .as_ref()
                .is_some_and(|s| s.generation == generation)
        }) && let Some(dropped) = self.account.snapshot.take()
        {
            let fresh = VenueError::new(format!("ApeX positions: {error}"));
            self.account
                .fresh_positions
                .failed(cx, 0, dropped.read, &fresh);
        }
        cx.notice(
            Level::Warn,
            code::REQUEST_FAILED,
            format!("ApeX private reconciliation: {error}; retaining last state"),
        );
    }

    pub(crate) fn account_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        context: &Context,
        error: VenueError,
    ) {
        // An IP-bound key is refused here too, but it works again from an allowed IP.
        // Only a refused start ends the account; later reads retry, as legacy's did.
        let refused_at_start = cx.startup_read_refused(&error);
        if refused_at_start && error.venue_code.as_deref() == Some("10002") {
            cx.deactivate();
        }
        let loaded = cx.store.loaded();
        if crate::is_edge_blocked(&error)
            && !(loaded.balance && loaded.orders && loaded.positions)
            && !std::mem::replace(&mut self.account.start_blocked, true)
        {
            cx.startup_failed(error.clone());
        }
        let generation = match request {
            Request::Identity => {
                let _ = cx.fail_context(context, error);
                return;
            }
            Request::Positions {
                generation, read, ..
            } => {
                self.account.positions_pending = false;
                self.account.fresh_positions.failed(cx, 0, read, &error);
                generation
            }
            Request::Orders { generation, .. } => {
                self.account.orders_pending = false;
                // The positions half of this snapshot commits only with its orders.
                if let Some(snapshot) = self
                    .account
                    .snapshot
                    .as_ref()
                    .filter(|s| Some(s.generation) == generation)
                {
                    let read = snapshot.read;
                    self.account.fresh_positions.failed(cx, 0, read, &error);
                }
                generation
            }
            Request::Balance => {
                self.account.balance_pending = false;
                None
            }
        };
        self.snapshot_failed(cx, generation, &error.message);
    }

    /// Publishes a complete snapshot, answering `commit_orders`' refused markets;
    /// `None` when this call published no orders.
    fn commit_snapshot(&mut self, cx: &mut Cx<'_, Pending>) -> Option<Vec<String>> {
        if !self
            .account
            .snapshot
            .as_ref()
            .is_some_and(|s| s.positions.is_some() && s.orders.is_some())
        {
            return None;
        }
        let snapshot = self.account.snapshot.take().expect("complete snapshot");
        if snapshot.revision < self.account.snapshot_floor {
            cx.notice(
                Level::Warn,
                code::SNAPSHOT_DISCARDED,
                "ApeX snapshot predates retired terminal guards; retaining last state",
            );
            return None;
        }
        let held = self.commit_positions(
            cx,
            snapshot.positions.expect("positions"),
            snapshot.revision,
        );
        cx.store.reconcile_positions_except(
            !held && snapshot.revision == self.account.revision,
            &snapshot.missing,
        );
        self.settle_fresh_positions(cx, snapshot.read, snapshot.rejected, held);
        let (orders, read) = snapshot.orders.expect("orders");
        let refused = self.commit_orders(cx, orders, snapshot.revision, read);
        if let Some((id, maker, taker)) = snapshot.metadata {
            self.account.account_id = id;
            self.account.maker_fee = maker;
            self.account.taker_fee = taker;
        }
        self.account.initialized = true;
        // Queued only after the completing snapshot leg retires.
        self.follow_ups.push(crate::read::FollowUp::Balance);
        refused
    }

    /// `readPositions`: wait on the next read. One already out may predate the
    /// close, so it is followed by a new read and never answers.
    pub(crate) fn read_positions(&mut self, cx: &mut Cx<'_, Pending>) {
        if !self.account.started || self.options.public_data_only || self.options.identity.is_none()
        {
            let error = VenueError::new("ApeX account is not loaded")
                .kind(safe_cex_engine::ErrorKind::InvalidInput);
            safe_cex_engine::fresh_positions::refuse(cx, error);
            return;
        }
        let need = self.account.positions_read + 1;
        if self.account.fresh_positions.admit(cx, vec![(0, need)]) {
            self.refresh_positions(cx);
        }
    }

    fn settle_fresh_positions(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        read: u32,
        rejected: bool,
        held: bool,
    ) {
        if rejected {
            let error = VenueError::new("ApeX positions: a row could not be mapped");
            self.account.fresh_positions.unmapped(cx, 0, read, &error);
        } else if !held {
            self.account.fresh_positions.committed(cx, 0, read, &[]);
        }
    }

    /// With the delivered read's context retired: at once for a waiter it predates,
    /// else once the stream frame that held it is past its guard.
    pub(crate) fn read_fresh_positions_again(&mut self, cx: &mut Cx<'_, Pending>) {
        let fresh = &self.account.fresh_positions;
        if self.account.positions_pending || self.account.snapshot.is_some() || !fresh.owed(0) {
            return;
        }
        if fresh.predates(0, self.account.positions_read) {
            self.refresh_positions(cx);
        } else if self.account.positions_heal.is_none() {
            self.account.positions_heal = Some(cx.set_timer(1000.0));
        }
    }

    /// Whether a newer or too recent stream row overrode this read.
    fn commit_positions(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        mut rows: Vec<Position>,
        revision: u64,
    ) -> bool {
        let mut held = false;
        for row in &mut rows {
            if let Some((version, at, last)) = self.account.position_versions.get(&row.id)
                && (*version > revision || cx.now - at < 1000.0)
            {
                held = true;
                *row = cx.store.position(&row.id).unwrap_or(last).clone();
            }
        }
        for current in cx.store.positions() {
            if !rows.iter().any(|row| row.id == current.id)
                && self
                    .account
                    .position_versions
                    .get(&current.id)
                    .is_some_and(|(version, at, _)| *version > revision || cx.now - at < 1000.0)
            {
                held = true;
                rows.push(current.clone());
            }
        }
        self.placeholders(cx.store, &mut rows);
        for row in &mut rows {
            if let Some((version, at, leverage)) = self.account.leverage_versions.get(&row.symbol)
                && (*version > revision || cx.now - at < 5000.0)
            {
                row.leverage = *leverage;
            }
        }
        Self::apply_positions(cx, rows);
        held
    }

    fn apply_positions(cx: &mut Cx<'_, Pending>, rows: Vec<Position>) {
        let mut symbols = HashSet::new();
        for position in &rows {
            let first = symbols.insert(&position.symbol);
            cx.store.update_setting(&position.symbol, |setting| {
                if first {
                    setting.leverage = position.leverage;
                }
                setting.margin_type = Some(MarginType::Cross);
                match position.side {
                    PositionSide::Long => setting.buy_leverage = Some(position.leverage),
                    PositionSide::Short => setting.sell_leverage = Some(position.leverage),
                }
            });
        }
        cx.store.set_positions(
            rows.into_iter()
                .filter(|position| position.contracts > 0.0)
                .collect(),
        );
    }

    fn commit_orders(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        mut rows: Vec<Order>,
        revision: u64,
        mut read: OrdersRead,
    ) -> Option<Vec<String>> {
        if read.unproven.is_empty() {
            for text in self.trading.settle_removal(revision, &rows) {
                cx.notice(Level::Warn, code::ORDER_PARTIALLY_FILLED, text);
            }
        }
        let versions = &self.account.order_versions;
        let newer = |id: &str| versions.get(base_id(id)).is_some_and(|v| *v > revision);
        // ApeX still lists an order this client holds as ended or changed since, so the list
        // proves nothing about that market's absences.
        read.unproven.extend(
            rows.iter()
                .filter(|row| {
                    let id = base_id(&row.id);
                    newer(id)
                        || self.account.terminal.contains_key(id)
                        || self.account.cancelling.contains_key(id)
                })
                .map(|row| row.symbol.clone()),
        );
        // Rows read before a later local change never win, even if the store dropped the id.
        rows.retain(|row| !newer(&row.id));
        for current in cx.store.orders() {
            let unlisted = self.account.position_legs.contains(&current.id)
                && !rows.iter().any(|row| row.id == current.id);
            if (newer(&current.id) || unlisted) && current.status != OrderStatus::Canceled {
                rows.push(current.clone());
            }
        }
        let now = cx.now;
        let lapsed = self
            .account
            .cancelling
            .extract_if(|id, at| now - *at >= CANCEL_GRACE_MS && !newer(id))
            .map(|(id, _)| id)
            .collect::<HashSet<_>>();
        for id in lapsed
            .iter()
            .filter(|id| rows.iter().any(|row| row.id == **id))
        {
            cx.notice(
                Level::Warn,
                code::ORDER_REJECTED,
                format!("ApeX order {id} is still open after its cancel was accepted"),
            );
        }
        rows.retain(|row| {
            let id = base_id(&row.id);
            !self.account.terminal.contains_key(id) && !self.account.cancelling.contains_key(id)
        });
        // The snapshot can publish from its positions reply, so the orders reply's own release
        // decides what these rows may replace. A market changed since keeps its rows, and is
        // answered as refused, until the next account poll.
        let refused =
            cx.commit_orders_read_from(read.mark, ORDERS_READ, |_| true, rows, &read.unproven);
        cx.store.set_orders_loaded();
        self.watch_part_fills(cx);
        refused
    }

    pub(crate) fn note_cancel(&mut self, cx: &mut Cx<'_, Pending>, ids: &[String]) {
        let mut remove = vec![];
        for id in ids {
            let id = base_id(id);
            self.account.note_cancel(id, cx.now);
            remove.extend([
                id.to_owned(),
                format!("{id}__stop_loss"),
                format!("{id}__take_profit"),
            ]);
        }
        cx.store
            .remove_orders(&remove.iter().map(String::as_str).collect::<Vec<_>>());
    }

    pub(crate) fn account_command(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: Command,
    ) -> Result<(), Command> {
        // The admitted context carries the command; its ID is not needed here.
        let Command::FetchAccount { .. } = command else {
            return Err(command);
        };
        let selected = if self.options.public_data_only {
            Err(CredentialUnavailable::Missing)
        } else {
            SelectedRead::select(&self.slots, ReadRole::Read { scope: None })
        };
        let policy = ReadPolicy {
            timeout_ms: read::TIMEOUT_MS,
            pacing: None,
            retry: RetryPolicy::ReadFailure,
        };
        let missing = LocalRefusal {
            diagnostic: None,
            error: VenueError::new("ApeX account identity requires API credentials"),
        };
        match SelectedRead::command(cx, selected, policy, missing) {
            Ok(read) => {
                self.send_read(
                    cx,
                    read::Custody::Admitted(read),
                    sign::Request::get("/v3/account", vec![]),
                    None,
                    read::Native::Account(Request::Identity),
                );
            }
            Err(CommandReadError::Entry(CommandEntryError::Revoked)) => {
                let _ = cx.reject_expired_command(Operation::Read);
            }
            Err(_) => {}
        }
        Ok(())
    }

    pub(crate) fn account_message(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        socket: SocketId,
        text: &str,
    ) -> bool {
        if self.account.socket != Some(socket) {
            return false;
        }
        #[derive(serde::Deserialize)]
        struct Topic<'a> {
            topic: &'a str,
        }
        if self.account.authenticated
            && serde_json::from_str::<Topic<'_>>(text)
                .is_ok_and(|event| event.topic == "ws_zk_accounts_v3")
        {
            cx.store.invalidate_positions();
            self.account.revision += 1;
        }
        let Ok(message) = serde_json::from_str::<wire::Message<'_>>(text) else {
            return true;
        };
        if message.op == "ping" || message.ping.is_some() {
            let args = message
                .args
                .map(|args| args.get())
                .filter(|args| args.starts_with('[') && *args != "[]")
                .map(str::to_owned)
                .unwrap_or_else(|| format!(r#"["{}"]"#, cx.protocol_now() as u64));
            cx.send(
                socket,
                ControlFrame::heartbeat(format!(r#"{{"op":"pong","args":{args}}}"#)),
            );
        }
        if message.op == "pong" || message.ret_msg == "pong" || message.pong.is_some() {
            cx.store
                .set_latency(((cx.now - self.account.ping_at).max(0.0) / 2.0).round());
        }
        if message.success == Some(false) {
            let rejected = if message.op == "login"
                || super::socket_codec::documented_login_refusal(&message.op, &message.ret_msg)
            {
                code::AUTH_REJECTED
            } else {
                code::SUBSCRIPTION_REJECTED
            };
            cx.notice(
                Level::Warn,
                rejected,
                format!("ApeX private socket rejected request: {}", message.ret_msg),
            );
            return true;
        }
        if message.topic != "ws_zk_accounts_v3" {
            return true;
        }
        cx.record_socket_topic(&["ws_zk_accounts_v3"]);
        let Some(contents) = message.contents else {
            return true;
        };
        if !self.account.authenticated {
            return true;
        }
        let snapshot = message.kind == "snapshot";
        if snapshot {
            cx.order_stream_live();
        }
        for (kind, skipped) in [
            ("fill", contents.fills.as_ref().map(|rows| &rows.skipped)),
            ("order", contents.orders.as_ref().map(|rows| &rows.skipped)),
            (
                "position",
                contents.positions.as_ref().map(|rows| &rows.skipped),
            ),
        ] {
            if let Some(skipped) = skipped.filter(|skipped| !skipped.is_empty()) {
                cx.notice(
                    Level::Warn,
                    code::ROW_SKIPPED,
                    format!(
                        "ApeX private stream skipped malformed {kind} rows ({})",
                        skipped.join_with(", ")
                    ),
                );
            }
        }
        if let Some(fills) = contents.fills {
            for fill in fills.rows {
                self.note_unlisted(cx, &fill.symbol, "fill");
                self.account_fill(cx, &fill, snapshot);
            }
        }
        if let Some(orders) = contents.orders {
            // A new socket's first frame lists every live order, so a leg it lacks has ended.
            if snapshot && orders.skipped.is_empty() {
                self.account.position_legs.clear();
            }
            let canceled = orders.iter().any(|o| o.status == "CANCELED");
            for raw in orders.rows {
                self.note_unlisted(cx, &raw.symbol, "order");
                self.account_order(cx, &raw, snapshot);
            }
            self.watch_part_fills(cx);
            if !canceled {
                if let Some(timer) = self.account.orders_heal.take() {
                    cx.clear_timer(timer);
                }
                self.account.orders_heal = Some(cx.set_timer(1000.0));
            }
        }
        if let Some(positions) = contents.positions {
            let mut rows = cx.store.positions().to_vec();
            for raw in positions.rows {
                self.note_unlisted(cx, &raw.symbol, "position");
                if raw.size.is_some_and(|size| size > 0.0) && raw.unrealised_pnl.is_none() {
                    cx.notice(
                        Level::Warn,
                        code::VALUATION_UNAVAILABLE,
                        "ApeX position PnL unavailable; retaining prior valuation",
                    );
                }
                let mapped = self.map_position(cx.store, &raw, cx.now);
                if let Err(error) = &mapped {
                    cx.notice(Level::Warn, code::ROW_SKIPPED, error);
                }
                if let Ok(Some(mut position)) = mapped {
                    if let Some((_, at, leverage)) =
                        self.account.leverage_versions.get(&position.symbol)
                        && cx.now - at < 5000.0
                    {
                        position.leverage = *leverage;
                    }
                    self.account.revision += 1;
                    self.account.position_versions.insert(
                        position.id.clone(),
                        (self.account.revision, cx.now, position.clone()),
                    );
                    if let Some(current) = rows.iter_mut().find(|row| row.id == position.id) {
                        *current = position;
                    } else {
                        rows.push(position);
                    }
                }
            }
            self.placeholders(cx.store, &mut rows);
            Self::apply_positions(cx, rows);
            if let Some(timer) = self.account.positions_heal.take() {
                cx.clear_timer(timer);
            }
            self.account.positions_heal = Some(cx.set_timer(1000.0));
        }
        true
    }

    fn fill_order_progress(&mut self, order_id: &str, qty: f64, now: f64) {
        let progress = self
            .account
            .progress
            .entry(order_id.to_owned())
            .or_default();
        let covered = progress.synthetic.min(qty);
        progress.synthetic -= covered;
        progress.topic += qty;
        progress.at = now;
        let mut remaining = covered;
        for execution in &mut self.account.recent_executions {
            if execution.synthetic
                && execution.order_id.as_deref() == Some(order_id)
                && remaining > 0.0
            {
                let reduction = execution.qty.min(remaining);
                execution.commission *= (execution.qty - reduction) / execution.qty;
                execution.qty -= reduction;
                remaining -= reduction;
            }
        }
        self.account
            .recent_executions
            .retain(|execution| execution.qty > 0.0);
    }

    pub(super) fn private_auth_payload(
        &self,
        store: &Store,
        contents: &wire::Contents<'_>,
        now: f64,
    ) -> bool {
        let has_rows = contents.fills.is_some()
            || contents.orders.is_some()
            || contents.positions.is_some()
            || contents.wallets.is_some();
        let skipped = [
            contents.fills.as_ref().map(|rows| rows.skipped.len()),
            contents.orders.as_ref().map(|rows| rows.skipped.len()),
            contents.positions.as_ref().map(|rows| rows.skipped.len()),
            contents.wallets.as_ref().map(|rows| rows.skipped.len()),
        ]
        .into_iter()
        .flatten()
        .any(|count| count > 0);
        has_rows
            && !skipped
            && contents
                .wallets
                .as_ref()
                .is_none_or(|rows| rows.iter().all(wire::WalletRow::valid))
            && contents.orders.as_ref().is_none_or(|rows| {
                rows.iter().all(|row| {
                    !row.id.trim().is_empty()
                        && !row.symbol.trim().is_empty()
                        && side(&row.side).is_some()
                        && row.size.is_some_and(|size| size >= 0.0)
                        && row
                            .price
                            .or(row.trigger_price)
                            .is_some_and(|price| price >= 0.0)
                        && matches!(
                            row.status.as_ref(),
                            "PENDING"
                                | "OPEN"
                                | "UNTRIGGERED"
                                | "CANCELING"
                                | "FILLED"
                                | "EXPIRED"
                                | "CANCELED"
                        )
                        && matches!(
                            row.kind.as_ref(),
                            "LIMIT"
                                | "MARKET"
                                | "STOP_LIMIT"
                                | "STOP_MARKET"
                                | "TAKE_PROFIT_LIMIT"
                                | "TAKE_PROFIT_MARKET"
                        )
                        && map_order(store, row, now).is_ok()
                })
            })
            && contents.positions.as_ref().is_none_or(|rows| {
                rows.iter().all(|row| {
                    !row.symbol.trim().is_empty()
                        && matches!(row.side.as_ref(), "LONG" | "SHORT")
                        && row.size.is_some_and(|size| size >= 0.0)
                        && self.map_position(store, row, now).is_ok()
                })
            })
            && contents.fills.as_ref().is_none_or(|rows| {
                rows.iter().all(|row| {
                    !row.symbol.trim().is_empty()
                        && !row.order_id.trim().is_empty()
                        && side(&row.side).is_some()
                        && row.price.is_some_and(|price| price > 0.0)
                        && row.size.is_some_and(|size| size > 0.0)
                        && row
                            .created_at
                            .or(row.updated_at)
                            .is_some_and(|time| time > 0.0)
                })
            })
    }

    fn account_fill(&mut self, cx: &mut Cx<'_, Pending>, raw: &wire::FillRow<'_>, snapshot: bool) {
        let Some(market) = cx
            .store
            .market_by_id(&raw.symbol)
            .or_else(|| cx.store.market(&raw.symbol))
        else {
            return;
        };
        let (Some(side), Some(price), Some(qty), Some(time)) = (
            side(&raw.side),
            raw.price,
            raw.size,
            raw.created_at.or(raw.updated_at),
        ) else {
            return;
        };
        if price <= 0.0 || qty <= 0.0 || time <= 0.0 {
            return;
        }
        let id = if !raw.id.is_empty() {
            Some(raw.id.clone())
        } else if !raw.match_fill_id.is_empty() {
            Some(raw.match_fill_id.clone())
        } else {
            None
        };
        let key = id
            .as_ref()
            .map(|id| format!("fill:{id}"))
            .unwrap_or_else(|| format!("fill:{}:{time}:{price}:{qty}:{side:?}", raw.order_id));
        if !self.account.remember(key.clone()) {
            return;
        }
        let symbol = market.symbol.clone();
        let asset = if !raw.token.is_empty() {
            raw.token.to_string()
        } else if !raw.fee_currency.is_empty() {
            raw.fee_currency.to_string()
        } else {
            market.quote.clone()
        };
        // A fill without an order ID cannot be attributed to order progress.
        if !raw.order_id.is_empty() {
            self.fill_order_progress(&raw.order_id, qty, cx.now);
            if !snapshot {
                self.trading_fill_progress(&raw.order_id, qty, execution_milliseconds(time));
            }
        }
        self.account.cache(Execution {
            identity: key,
            timestamp: if time > 1e12 {
                (time / 1000.0).floor()
            } else {
                time.floor()
            },
            timestamp_ms: execution_milliseconds(time),
            symbol: symbol.clone(),
            order_id: (!raw.order_id.is_empty()).then(|| raw.order_id.clone()),
            price,
            qty,
            side,
            commission: raw.fee.unwrap_or(0.0).abs(),
            commission_asset: Some(asset),
            synthetic: false,
        });
        if !snapshot {
            cx.fill(Fill {
                id,
                order_id: raw.order_id.clone(),
                symbol,
                side,
                price,
                amount: qty,
            });
        }
        self.account.prune_progress();
    }

    fn account_order(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        raw: &wire::OrderRow<'_>,
        snapshot: bool,
    ) {
        self.account.note_trigger_type(raw);
        self.account.note_position_leg(raw);
        self.account.note_leg_clients(raw);
        let rows = match map_order(cx.store, raw, cx.now) {
            Ok(rows) => rows,
            Err(error) => {
                cx.notice(Level::Warn, code::ROW_SKIPPED, error);
                return;
            }
        };
        let Some(order) = rows.first() else {
            cx.notice(
                Level::Warn,
                code::SNAPSHOT_DISCARDED,
                "ApeX owned order has unavailable market metadata; preserving previous orders",
            );
            return;
        };
        if raw.status == "FILLED"
            && raw.price.unwrap_or(0.0) <= 0.0
            && raw.size.unwrap_or(0.0) <= 0.0
        {
            return;
        }
        self.trading_order_progress(
            &raw.id,
            raw.cum_success_fill_size.unwrap_or(0.0),
            matches!(raw.status.as_ref(), "FILLED" | "EXPIRED"),
            matches!(raw.status.as_ref(), "FILLED" | "EXPIRED" | "CANCELED"),
            raw.updated_at
                .or(raw.updated_time)
                .map(execution_milliseconds)
                .unwrap_or(cx.now),
        );
        if self.account.terminal.contains_key(&raw.id) {
            return;
        }
        // `PENDING` is the answer again; the next status is the decision.
        if order.filled > 0.0 || order.status != OrderStatus::Canceled && raw.status != "PENDING" {
            cx.order_accepted(&raw.id);
        }
        // A socket that just opened may replay earlier orders.
        if !snapshot
            && raw.status == "CANCELED"
            && (raw.updated_at.or(raw.updated_time))
                .is_some_and(|at| cx.now - execution_milliseconds(at) <= 5000.0)
        {
            self.note_cut_order(cx, &rows);
        }
        if raw.status == "FILLED" {
            for text in self.trading.left_after_fill(&raw.id) {
                cx.notice(Level::Warn, code::ORDER_PARTIALLY_FILLED, text);
            }
        }
        self.account.record_order(
            &raw.id,
            matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled)
                .then_some(order.status),
        );
        let cumulative = raw.cum_success_fill_size.unwrap_or(0.0);
        let progress = self.account.progress.entry(raw.id.clone()).or_default();
        let delta = (cumulative - progress.reported.max(progress.topic)).max(0.0);
        let fee = raw.cum_success_fill_fee.unwrap_or(0.0);
        let fee_delta = (fee - progress.fee).max(0.0);
        progress.reported = progress.reported.max(cumulative);
        progress.fee = fee;
        progress.at = cx.now;
        if snapshot {
            progress.topic = progress.topic.max(cumulative);
        } else if delta > 0.0 {
            progress.synthetic += delta;
        }
        if !snapshot && delta > 0.0 {
            let price = raw
                .latest_match_fill_price
                .filter(|n| *n > 0.0)
                .or(raw.average_price.filter(|n| *n > 0.0))
                .or(raw.price)
                .unwrap_or(0.0);
            if price > 0.0 {
                let time = raw
                    .updated_at
                    .or(raw.updated_time)
                    .or(raw.created_at)
                    .unwrap_or(cx.now);
                self.account.cache(Execution {
                    identity: format!("order:{}:{cumulative}:{time}", raw.id),
                    timestamp: if time > 1e12 {
                        (time / 1000.0).floor()
                    } else {
                        time.floor()
                    },
                    timestamp_ms: execution_milliseconds(time),
                    symbol: order.symbol.clone(),
                    order_id: Some(raw.id.clone()),
                    price,
                    qty: delta,
                    side: order.side,
                    commission: fee_delta,
                    commission_asset: cx.store.market(&order.symbol).map(|m| m.quote.clone()),
                    synthetic: true,
                });
            }
        }
        if matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled) {
            cx.order_ended(&raw.id);
        }
        match order.status {
            OrderStatus::Canceled => {
                self.account.terminal.insert(
                    raw.id.clone(),
                    (self.account.revision, OrderStatus::Canceled),
                );
                let ids = [
                    raw.id.clone(),
                    format!("{}__stop_loss", raw.id),
                    format!("{}__take_profit", raw.id),
                ];
                cx.store
                    .remove_orders(&ids.iter().map(String::as_str).collect::<Vec<_>>());
                // A socket that just opened may replay earlier orders; one created since is new.
                let created = raw.created_at.map_or(0.0, execution_milliseconds);
                if !snapshot
                    && (cx.now - self.account.opened_at > 5000.0
                        || created + 1000.0 >= self.account.opened_at)
                    && raw.updated_at.is_some_and(|at| cx.now - at <= 5000.0)
                    && !matches!(
                        raw.cancel_reason.as_ref(),
                        "" | "UNKNOWN_ORDER_CANCEL_REASON" | "INTERNAL_FAILED" | "USER_CANCELED"
                    )
                {
                    let reason = raw.cancel_reason.as_ref();
                    // ApeX gives a post-only order that would trade the reason of any unfillable one.
                    let error = if reason == "COULD_NOT_FILL"
                        && order.time_in_force == Some(TimeInForce::PostOnly)
                    {
                        VenueError::post_only_refused(reason, reason)
                    } else {
                        VenueError::new(reason)
                            .kind(ErrorKind::Rejected)
                            .outcome(Outcome::Rejected)
                    };
                    cx.exchange_cancelled_row(Some(order), &error);
                }
            }
            OrderStatus::Closed => {
                self.account
                    .terminal
                    .insert(raw.id.clone(), (self.account.revision, OrderStatus::Closed));
                for id in [
                    raw.id.clone(),
                    format!("{}__stop_loss", raw.id),
                    format!("{}__take_profit", raw.id),
                ] {
                    cx.store.set_order_status(&id, OrderStatus::Closed);
                }
                for row in rows {
                    cx.store.upsert_order(row);
                }
            }
            // An open echo while a cancel is settling must not resurrect the order.
            _ if self.account.cancelling(&raw.id, cx.now) => {}
            _ => {
                for row in rows {
                    cx.store.upsert_order(row);
                }
            }
        }
        self.account.prune_progress();
    }
}
