//! Account reconciliation is split by state domain; failed or stale reads never clear it.
use crate::request::nonce_refusal;
use crate::sign::Query;
use crate::{AsterDex, Pending};
use safe_cex_engine::ControlFrame;
use safe_cex_engine::Level;
use safe_cex_engine::backoff::Backoff;
use safe_cex_engine::coverage::{RowReports, SnapshotBuilder};
use safe_cex_engine::credential_selection::CredentialRole;
use safe_cex_engine::execution::ObservedProgress;
use safe_cex_engine::fresh_positions::{self, FreshPositions};
use safe_cex_engine::log::code;
use safe_cex_engine::model::*;
use safe_cex_engine::num::parse_decimal;
use safe_cex_engine::socket_lifecycle::{FeedId, LifecycleEvent, RetireReason, SocketError};
use safe_cex_engine::store::MarketSetting;
use safe_cex_engine::{
    Cx, ErrorKind, Fill, Method, Response, SocketChannel, SocketId, TimerId, VenueError, num,
};
use safe_cex_venue_binance::wire::{self, ListenKey, OpenOrder, OrderUpdateEvent};
use serde::Deserialize;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};

#[derive(Default)]
pub struct AccountState {
    started: bool,
    /// listenKey upkeep session. Aster returns the active key on create and
    /// extends it on keepalive, so an extra write is harmless (repeat-safe).
    listen_key_session: Option<safe_cex_engine::request_context::Session>,
    feed: Option<FeedId>,
    /// The current epoch's socket, from connect until retirement.
    pub socket: Option<SocketId>,
    key_epoch: u64,
    key_pending: bool,
    keepalive: Option<TimerId>,
    /// Until Phase C, the venue owns listen-key acquisition: a 10 s deadline per
    /// create and a backoff after a failed one, counted with socket retirements.
    key_deadline: Option<TimerId>,
    key_retry: Option<TimerId>,
    key_failures: u32,
    /// The engine stopped the private feed for good; no further create may run.
    feed_stopped: bool,
    tick: Option<TimerId>,
    positions_timer: Option<TimerId>,
    orders_timer: Option<TimerId>,
    balance_timer: Option<TimerId>,
    last_positions: f64,
    last_orders: f64,
    last_balance: f64,
    positions_in_flight: bool,
    /// Numbers every positions read, so `readPositions` can name one it may trust.
    positions_read: u32,
    pub(crate) fresh_positions: FreshPositions,
    /// The typed cause of the read failure being delivered, for its waiters.
    pub(crate) read_error: Option<VenueError>,
    orders_in_flight: bool,
    /// An uncertain write wants a read that starts after it; the in-flight
    /// one predates it, so its completion starts the fresh read at once.
    orders_requery: bool,
    /// As `orders_requery`, for a position read that predates the private stream.
    positions_requery: bool,
    balance_in_flight: bool,
    position_version: u64,
    mode_version: u64,
    balance_version: u64,
    pub order_revision: u64,
    last_event: f64,
    executions: HashSet<(String, u64)>,
    execution_order: VecDeque<(String, u64)>,
    execution_fills: HashMap<String, f64>,
    execution_fill_order: VecDeque<String>,
    orders_seeded: bool,
    pub terminal: HashMap<String, (f64, Order)>,
    canceled_ids: HashMap<String, f64>,
    native_order_times: HashMap<String, f64>,
    known_assets: HashSet<String>,
    /// Each currency's PnL in the last full `/account` read.
    read_pnl: HashMap<String, f64>,
    /// The last position list had no row skipped, so the stored positions are all of them.
    positions_clean: bool,
    currencies: HashMap<String, Balance>,
    mode: ModeLoad,
    mode_timer: Option<TimerId>,
    mode_failures: u32,
    order_position_sides: HashMap<String, PositionSide>,
    /// Position ids, symbols or empty (unidentified) whose skipped row was already logged.
    skip_logged: RowReports<String>,
}

/// Hedge routing depends on the account mode; placements wait for its first read.
#[derive(Default, PartialEq)]
enum ModeLoad {
    #[default]
    Unrequested,
    Loading,
    Known,
    SignatureRejected,
}

const SIGNATURE_REJECTED: &str = "Aster API key signature rejected: re-create the key (V3)";
pub(crate) const V1_ROUTE_RETIRED: &str = "Aster no longer serves V1 API key order routes: create an Aster V3 API wallet key and update this account";

fn signature_rejected(code: i64, message: &str) -> bool {
    code == -1022
        || code == -1000
            && message
                .trim()
                .eq_ignore_ascii_case("Signature check failed")
}

impl AccountState {
    fn commit_execution_progress(&mut self, id: &str, progress: ObservedProgress) {
        if !self.execution_fills.contains_key(id) {
            self.execution_fill_order.push_back(id.to_owned());
        }
        self.execution_fills
            .insert(id.to_owned(), progress.quantity());
        while self.execution_fill_order.len() > 10_000 {
            if let Some(old) = self.execution_fill_order.pop_front() {
                self.execution_fills.remove(&old);
            }
        }
    }
}

pub enum Request {
    Info {
        root: safe_cex_engine::request_context::Context,
    },
    ListenKey {
        epoch: u64,
    },
    Keepalive {
        epoch: u64,
    },
    Mode {
        version: u64,
    },
    Balance {
        version: u64,
    },
    Positions {
        version: u64,
        rows: SnapshotBuilder<String, Position>,
        settings: Vec<(String, MarketSetting)>,
        read: u32,
    },
    Orders {
        version: u64,
        rows: SnapshotBuilder<String, Order>,
    },
}
impl Request {
    fn is_orders(&self) -> bool {
        matches!(self, Self::Orders { .. })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OrderRow<'a> {
    #[serde(flatten, borrow)]
    pub row: OpenOrder<'a>,
    /// Absent from some rows; the store reads it as `NEW`, the cascade as no state.
    /// An explicit `null` is malformed.
    #[serde(default, deserialize_with = "present_status")]
    pub status: Option<Cow<'a, str>>,
    #[serde(default)]
    pub time: f64,
    #[serde(default, borrow)]
    pub position_side: Option<Cow<'a, str>>,
}
fn present_status<'de, 'a, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Cow<'a, str>>, D::Error> {
    String::deserialize(deserializer).map(|status| Some(Cow::Owned(status)))
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProtectionFlags {
    #[serde(alias = "pP")]
    price_protect: Option<bool>,
    #[serde(alias = "R")]
    reduce_only: Option<bool>,
    #[serde(alias = "cp")]
    close_position: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RestPosition<'a> {
    #[serde(flatten, borrow)]
    row: wire::PositionRisk<'a>,
    #[serde(default, borrow)]
    margin_type: Cow<'a, str>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AccountResponse<'a> {
    #[serde(default, borrow)]
    assets: Vec<RestAsset<'a>>,
    #[serde(borrow)]
    total_wallet_balance: Cow<'a, str>,
    #[serde(borrow)]
    available_balance: Cow<'a, str>,
    #[serde(borrow)]
    total_initial_margin: Cow<'a, str>,
    #[serde(borrow)]
    total_open_order_initial_margin: Cow<'a, str>,
    #[serde(borrow)]
    total_unrealized_profit: Cow<'a, str>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RestAsset<'a> {
    #[serde(borrow)]
    asset: Cow<'a, str>,
    #[serde(default, borrow)]
    wallet_balance: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    available_balance: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    initial_margin: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    unrealized_profit: Option<Cow<'a, str>>,
}
impl RestAsset<'_> {
    fn balance(&self) -> Option<Balance> {
        let number = |text: &Option<Cow<'_, str>>| parse_decimal(text.as_deref()?);
        Some(Balance {
            total: number(&self.wallet_balance)?,
            free: number(&self.available_balance)?,
            used: number(&self.initial_margin)?,
            upnl: number(&self.unrealized_profit)?,
        })
    }
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Mode {
    dual_side_position: BoolValue,
}
#[derive(Deserialize)]
#[serde(untagged)]
enum BoolValue {
    Bool(bool),
    Text(String),
}
impl BoolValue {
    fn value(self) -> Option<bool> {
        match self {
            Self::Bool(x) => Some(x),
            Self::Text(x) if x == "true" => Some(true),
            Self::Text(x) if x == "false" => Some(false),
            _ => None,
        }
    }
}

pub fn order_type(text: &str) -> Option<OrderType> {
    Some(match text {
        "LIMIT" => OrderType::Limit,
        "MARKET" => OrderType::Market,
        "STOP" | "STOP_MARKET" => OrderType::StopLoss,
        "TAKE_PROFIT" | "TAKE_PROFIT_MARKET" => OrderType::TakeProfit,
        "TRAILING_STOP" | "TRAILING_STOP_MARKET" => OrderType::TrailingStopLoss,
        _ => return None,
    })
}
pub fn order_side(text: &str) -> OrderSide {
    if text == "SELL" {
        OrderSide::Sell
    } else {
        OrderSide::Buy
    }
}
pub fn time_in_force(text: &str) -> Option<TimeInForce> {
    Some(match text {
        "GTC" => TimeInForce::GoodTillCancel,
        "IOC" => TimeInForce::ImmediateOrCancel,
        "FOK" => TimeInForce::FillOrKill,
        "GTX" => TimeInForce::PostOnly,
        _ => return None,
    })
}
pub fn position_id(symbol: &str, side: PositionSide, mode: PositionMode) -> String {
    if mode == PositionMode::Oneway {
        symbol.into()
    } else {
        format!(
            "{symbol}:{}",
            if side == PositionSide::Long {
                "long"
            } else {
                "short"
            }
        )
    }
}
fn side(ps: &str, amount: f64) -> PositionSide {
    if ps == "SHORT" || (ps != "LONG" && amount < 0.0) {
        PositionSide::Short
    } else {
        PositionSide::Long
    }
}
/// Rejects a malformed position row: its leg when the side is readable, else every leg.
/// Every caller's row is owned or of unreadable size, so one with no stored copy is an error.
fn reject_position(
    cx: &mut Cx<'_, Pending>,
    logged: &mut RowReports<String>,
    rows: &mut SnapshotBuilder<String, Position>,
    symbol: &str,
    position_side: Option<&str>,
) {
    let ids = match hedge_side(position_side) {
        Some(side) => vec![position_id(symbol, side, PositionMode::Hedged)],
        None => [PositionSide::Long, PositionSide::Short]
            .map(|side| position_id(symbol, side, PositionMode::Hedged))
            .into_iter()
            .chain([symbol.to_owned()])
            .collect(),
    };
    let label = if ids.len() == 1 { &ids[0] } else { symbol };
    let stored = ids.iter().any(|id| cx.store.position(id).is_some());
    log_skip(
        cx,
        logged,
        label,
        if stored { Level::Warn } else { Level::Error },
        format!("Aster skipped malformed position row {label}"),
    );
    let missing = match cx.store.market(symbol) {
        Some(_) => "",
        None => symbol,
    };
    for id in ids {
        rows.reject_in(Some(id), missing);
    }
}
/// Logs a skipped position once per `key` until it maps again; polls would otherwise repeat it.
fn log_skip(
    cx: &mut Cx<'_, Pending>,
    logged: &mut RowReports<String>,
    key: &str,
    level: Level,
    message: impl Into<String>,
) {
    logged.report(cx, key.to_owned(), level, message);
}
fn hedge_side(text: Option<&str>) -> Option<PositionSide> {
    match text {
        Some("LONG") => Some(PositionSide::Long),
        Some("SHORT") => Some(PositionSide::Short),
        _ => None,
    }
}
/// The hedge leg a row names (TEAL-487): Aster never marks a hedge closer reduce-only.
fn leg_extra(position_side: Option<PositionSide>) -> Option<OrderExtra> {
    position_side.map(|side| OrderExtra {
        position_side: Some(side),
        ..OrderExtra::default()
    })
}
fn status(text: &str) -> Option<OrderStatus> {
    Some(match text {
        "NEW" | "PARTIALLY_FILLED" => OrderStatus::Open,
        "FILLED" => OrderStatus::Closed,
        "CANCELED" | "EXPIRED" | "REJECTED" | "EXPIRED_IN_MATCH" => OrderStatus::Canceled,
        _ => return None,
    })
}
fn trigger(kind: OrderType, text: Option<&str>) -> Option<StopTriggerType> {
    if !matches!(kind, OrderType::StopLoss | OrderType::TakeProfit) {
        return None;
    }
    match text {
        Some("MARK_PRICE") => Some(StopTriggerType::MarkPrice),
        Some("CONTRACT_PRICE") => Some(StopTriggerType::LastPrice),
        _ => None,
    }
}
/// `openOrders` without a symbol lists the whole account in one answer, stops included.
const ORDERS_READ: safe_cex_engine::order_read_cover::OrderReadScope<'static> =
    safe_cex_engine::order_read_cover::OrderReadScope::Account {
        key: "openOrders",
        account: &["openOrders"],
    };
pub(crate) fn order_from_wire(row: &OrderRow<'_>) -> Option<Order> {
    let o = &row.row;
    let kind = order_type(&o.kind)?;
    let amount = parse_decimal(&o.orig_qty)?;
    let filled = parse_decimal(&o.executed_qty)?;
    let stop = o
        .stop_price
        .as_deref()
        .and_then(parse_decimal)
        .filter(|x| *x > 0.0);
    Some(Order {
        id: o.order_id.to_string(),
        parent_id: None,
        status: status(row.status.as_deref().unwrap_or("NEW"))?,
        symbol: o.symbol.to_string(),
        kind,
        side: order_side(&o.side),
        price: stop.unwrap_or(parse_decimal(&o.price)?),
        amount,
        filled,
        remaining: (amount - filled).max(0.0),
        reduce_only: o.close_position || o.reduce_only,
        close: None,
        client_order_id: o
            .client_order_id
            .as_deref()
            .filter(|x| !x.is_empty())
            .map(str::to_owned),
        time_in_force: o.time_in_force.as_deref().and_then(time_in_force),
        last_update: row.time,
        trigger_type: trigger(kind, o.working_type.as_deref()),
        take_profit: None,
        stop_loss: None,
        extra: leg_extra(hedge_side(row.position_side.as_deref())),
    })
}
pub(crate) fn venue_error(response: &Response<'_>) -> Option<(i64, String)> {
    if let Ok(error) = serde_json::from_str::<wire::ErrorBody>(response.body)
        && error.code < 0
    {
        let msg = if error.code == -5025
            || error
                .msg
                .to_lowercase()
                .contains("cannot found builder config")
        {
            "Aster builder attribution is not synced for this API key. Open your Aster API key settings, sync or enable the Tealstreet builder authorization, then reconnect the account and try again.".into()
        } else {
            error.msg.into_owned()
        };
        return Some((error.code, msg));
    }
    if (200..300).contains(&response.status) {
        None
    } else {
        Some((0, format!("HTTP {}", response.status)))
    }
}

impl AsterDex {
    pub(crate) fn fetch_account_info(&mut self, cx: &mut Cx<'_, Pending>) {
        let Some(root) = crate::command_read_root(cx) else {
            return;
        };
        let path = if self.version == crate::sign::Version::V1 {
            "/fapi/v4/account".into()
        } else {
            self.path("account")
        };
        self.signed(
            cx,
            CredentialRole::Read { scope: None },
            Method::Get,
            &path,
            Query::new(),
            Pending::Account(Request::Info { root }),
        );
    }
    pub(crate) fn start_account(&mut self, cx: &mut Cx<'_, Pending>) {
        self.account.started = true;
        if cx.private_feed_policy().streaming() && self.account.feed.is_none() {
            match cx.register_socket_feed(crate::feed_policy(SocketChannel::Private, 1_000.0)) {
                Ok(feed) => self.account.feed = Some(feed),
                Err(error) => crate::socket_failed(cx, error),
            }
        }
        self.refresh_balance(cx);
        self.refresh_positions(cx);
        self.request_refresh_orders(cx);
        self.account.mode = ModeLoad::Loading;
        self.request_mode(cx);
        self.request_listen_key(cx);
        self.account.tick = Some(cx.set_poll_timer(3_000.0));
    }
    fn request_mode(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.account.mode == ModeLoad::SignatureRejected {
            return;
        }
        let path = self.path("positionSide/dual");
        self.signed(
            cx,
            CredentialRole::Read { scope: None },
            Method::Get,
            &path,
            Query::new(),
            Pending::Account(Request::Mode {
                version: self.account.mode_version,
            }),
        );
    }
    /// Placements are refused until the startup position-mode read lands.
    pub(crate) fn position_mode_pending(&self) -> bool {
        matches!(
            self.account.mode,
            ModeLoad::Loading | ModeLoad::SignatureRejected
        )
    }
    fn remember_protection(
        &mut self,
        order: &Order,
        row: &OpenOrder<'_>,
        flags: Option<ProtectionFlags>,
    ) {
        if order.status != OrderStatus::Open
            || !matches!(order.kind, OrderType::StopLoss | OrderType::TakeProfit)
        {
            self.trading.protections.remove(&order.id);
            return;
        }
        let reference = match row.working_type.as_deref() {
            Some("MARK_PRICE") => StopTriggerType::MarkPrice,
            Some("CONTRACT_PRICE") => StopTriggerType::LastPrice,
            _ => {
                self.trading.protections.remove(&order.id);
                return;
            }
        };
        let Some(flags) = flags.filter(|f| f.reduce_only.is_some() && f.close_position.is_some())
        else {
            self.trading.protections.remove(&order.id);
            return;
        };
        // The documented WS delta omits priceProtect; retain only this same
        // native order's previously observed flag, never infer a default.
        let price_protect = flags.price_protect.or_else(|| {
            self.trading
                .protections
                .get(&order.id)
                .filter(|prior| {
                    let mut prior_order = prior.order.clone();
                    prior_order.last_update = order.last_update;
                    prior_order == *order
                })
                .map(|prior| prior.price_protect)
        });
        let Some(price_protect) = price_protect else {
            self.trading.protections.remove(&order.id);
            return;
        };
        let Some(stop) = row
            .stop_price
            .as_deref()
            .filter(|p| parse_decimal(p).is_some_and(|p| p > 0.0))
        else {
            return;
        };
        let mut query = Query::new()
            .str("symbol", &row.symbol)
            .str("side", &row.side)
            .str("type", &row.kind)
            .opt_str("positionSide", row.position_side.as_deref())
            .str("stopPrice", stop)
            .str("workingType", row.working_type.as_deref().unwrap())
            .str("priceProtect", if price_protect { "TRUE" } else { "FALSE" })
            .opt_str("newClientOrderId", row.client_order_id.as_deref());
        if row.close_position {
            query = query.str("closePosition", "true");
        } else {
            query = query.str("quantity", &row.orig_qty);
            if row.position_side.as_deref().is_none_or(|s| s == "BOTH") {
                query = query.str("reduceOnly", if row.reduce_only { "true" } else { "false" });
            }
        }
        if matches!(&*row.kind, "STOP" | "TAKE_PROFIT") {
            query = query
                .str("price", &row.price)
                .opt_str("timeInForce", row.time_in_force.as_deref());
        }
        if self.trading.protections.len() < 10_000
            || self.trading.protections.contains_key(&order.id)
        {
            self.trading.protections.insert(
                order.id.clone(),
                crate::trading::NativeProtection {
                    order: order.clone(),
                    query,
                    reference,
                    price_protect,
                },
            );
        }
    }

    pub(crate) fn order_position_side(&self, id: &str) -> Option<PositionSide> {
        self.account.order_position_sides.get(id).copied()
    }
    pub(crate) fn record_order_position_side(&mut self, id: &str, side: PositionSide) {
        self.account
            .order_position_sides
            .insert(id.to_owned(), side);
    }
    pub(crate) fn account_feed(&self) -> Option<FeedId> {
        self.account.feed
    }
    fn private_epoch(&self, cx: &Cx<'_, Pending>) -> bool {
        self.account
            .feed
            .is_some_and(|feed| cx.socket_epoch(feed).is_some())
    }
    fn request_listen_key(&mut self, cx: &mut Cx<'_, Pending>) {
        if !cx.private_feed_policy().streaming()
            || self.account.key_pending
            || self.account.key_retry.is_some()
            || self.account.feed_stopped
            || self.private_epoch(cx)
        {
            return;
        }
        self.account.key_pending = true;
        self.account.key_deadline = Some(cx.set_timer(10_000.0));
        let path = self.path("listenKey");
        self.signed(
            cx,
            CredentialRole::SessionAuth,
            Method::Post,
            &path,
            Query::new(),
            Pending::Account(Request::ListenKey {
                epoch: self.account.key_epoch,
            }),
        );
    }
    /// A completed settings write invalidates older position/settings snapshots.
    pub(crate) fn invalidate_position_settings(&mut self) {
        self.account.position_version = self.account.position_version.wrapping_add(1);
    }

    pub(crate) fn on_mode_changed(&mut self, cx: &mut Cx<'_, Pending>, hedged: bool) {
        cx.store.set_hedged(hedged);
        self.mode_known(cx);
        self.account.mode_version = self.account.mode_version.wrapping_add(1);
        self.account.position_version += 1;
        self.refresh_positions(cx);
    }
    fn refresh_balance(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.account.balance_in_flight {
            return;
        }
        self.account.balance_in_flight = true;
        let path = if self.version == crate::sign::Version::V1 {
            "/fapi/v4/account".into()
        } else {
            self.path("account")
        };
        self.signed(
            cx,
            CredentialRole::Read { scope: None },
            Method::Get,
            &path,
            Query::new(),
            Pending::Account(Request::Balance {
                version: self.account.balance_version,
            }),
        );
    }
    fn refresh_positions(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.account.positions_in_flight {
            return;
        }
        self.account.positions_in_flight = true;
        self.account.positions_read += 1;
        let path = self.path("positionRisk");
        self.signed_streamed(
            cx,
            &path,
            Query::new(),
            Pending::Account(Request::Positions {
                version: self.account.position_version,
                rows: SnapshotBuilder::default(),
                settings: Vec::new(),
                read: self.account.positions_read,
            }),
        );
    }
    /// `readPositions`: wait on the next read. One already out may predate the
    /// close, so it is followed by a new read and never answers.
    pub(crate) fn read_positions(&mut self, cx: &mut Cx<'_, Pending>) {
        if !self.account.started {
            let error = VenueError::new("Aster account is not loaded")
                .kind(safe_cex_engine::ErrorKind::InvalidInput);
            fresh_positions::refuse(cx, error);
            return;
        }
        let need = self.account.positions_read + 1;
        if self.account.fresh_positions.admit(cx, vec![(0, need)]) {
            self.refresh_positions(cx);
        }
    }
    /// The venue's error for a positions read that could not answer.
    fn positions_read_error(response: &Result<Response<'_>, &str>) -> VenueError {
        let Ok(response) = response else {
            return VenueError::new(response.err().unwrap_or_default());
        };
        let (code, message) = venue_error(response)
            .unwrap_or_else(|| (0, "Aster positions: malformed reply".to_owned()));
        let kind = match (code, response.status) {
            (-2014 | -2015, _) => safe_cex_engine::ErrorKind::AuthInvalid,
            (_, 429) | (-1003, _) => safe_cex_engine::ErrorKind::RateLimited,
            _ => return VenueError::new(message).venue_code(code.to_string()),
        };
        VenueError::new(message.clone())
            .kind(kind)
            .venue_code(code.to_string())
            .venue_message(message)
    }
    /// A fresh authoritative order read for an uncertain write: now, or as
    /// soon as the read already in flight (which predates it) completes.
    pub(crate) fn reconcile_orders(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.account.orders_in_flight {
            self.account.orders_requery = true;
        } else {
            self.request_refresh_orders(cx);
        }
    }
    pub(crate) fn request_refresh_orders(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.account.orders_in_flight {
            return;
        }
        self.account.orders_in_flight = true;
        let path = self.path("openOrders");
        self.signed_streamed(
            cx,
            &path,
            Query::new(),
            Pending::Account(Request::Orders {
                version: self.account.order_revision,
                rows: SnapshotBuilder::default(),
            }),
        );
    }
    pub(crate) fn mark_order_canceled(&mut self, cx: &mut Cx<'_, Pending>, id: &str) {
        // Aster already reported it ended: nothing provisional for a revive to undo.
        if self.account.terminal.contains_key(id) && !self.account.canceled_ids.contains_key(id) {
            return;
        }
        self.account.order_revision += 1;
        self.account.canceled_ids.insert(id.into(), cx.now);
        if cx
            .store
            .order(id)
            .is_some_and(|o| o.status == OrderStatus::Closed)
        {
            return;
        }
        if let Some(mut order) = cx.store.order(id).cloned() {
            order.status = OrderStatus::Canceled;
            order.last_update = cx.now;
            self.account
                .terminal
                .insert(id.into(), (cx.now, order.clone()));
            cx.store.upsert_order(order);
        }
    }
    /// An order this client marked cancelled that Aster later reports live: stream
    /// frames and snapshots reach it again, and it shows open until they do. Returns
    /// whether this client had marked it cancelled.
    pub(crate) fn revive_order(&mut self, cx: &mut Cx<'_, Pending>, id: &str) -> bool {
        if self.account.canceled_ids.remove(id).is_none() {
            return false;
        }
        self.account.order_revision += 1;
        self.account.terminal.remove(id);
        if let Some(mut order) = cx
            .store
            .order(id)
            .filter(|o| o.status == OrderStatus::Canceled)
            .cloned()
        {
            order.status = OrderStatus::Open;
            order.last_update = cx.now;
            cx.store.upsert_order(order);
        }
        true
    }
    pub(crate) fn on_account_item(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: &mut Request,
        item: &str,
    ) {
        match request {
            Request::Orders { rows, .. } => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Identity {
                    order_id: wire::Id,
                    #[serde(default)]
                    symbol: String,
                }
                let row = serde_json::from_str::<OrderRow>(item).ok();
                match row.as_ref().and_then(|o| Some((o, order_from_wire(o)?))) {
                    Some((row, order)) => {
                        if let Some(side) = hedge_side(row.position_side.as_deref()) {
                            self.account
                                .order_position_sides
                                .insert(order.id.clone(), side);
                        }
                        self.remember_protection(
                            &order,
                            &row.row,
                            serde_json::from_str::<ProtectionFlags>(item).ok(),
                        );
                        rows.push(order);
                    }
                    None => match serde_json::from_str::<Identity>(item) {
                        Ok(row) => {
                            let id = row.order_id.to_string();
                            cx.notice(
                                Level::Warn,
                                code::ROW_SKIPPED,
                                format!("Aster skipped malformed open order row {id}"),
                            );
                            rows.reject_in(Some(id), &row.symbol);
                        }
                        Err(_) => {
                            cx.notice(
                                Level::Warn,
                                code::ROW_SKIPPED,
                                "Aster skipped malformed open order row without an id",
                            );
                            rows.reject(None);
                        }
                    },
                }
            }
            Request::Positions { rows, settings, .. } => {
                cx.store.invalidate_positions();
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Identity<'a> {
                    #[serde(borrow)]
                    symbol: Cow<'a, str>,
                    #[serde(default, borrow)]
                    position_side: Option<Cow<'a, str>>,
                }
                let Ok(p) = serde_json::from_str::<RestPosition>(item) else {
                    match serde_json::from_str::<Identity>(item) {
                        Ok(row) if !row.symbol.is_empty() => reject_position(
                            cx,
                            &mut self.account.skip_logged,
                            rows,
                            &row.symbol,
                            row.position_side.as_deref(),
                        ),
                        _ => {
                            let level = if cx.store.positions().is_empty() {
                                Level::Error
                            } else {
                                Level::Warn
                            };
                            log_skip(
                                cx,
                                &mut self.account.skip_logged,
                                "",
                                level,
                                "Aster skipped malformed position row without a symbol",
                            );
                            rows.reject(None);
                        }
                    }
                    return;
                };
                let r = p.row;
                let Some(amount) = parse_decimal(&r.position_amt) else {
                    reject_position(
                        cx,
                        &mut self.account.skip_logged,
                        rows,
                        &r.symbol,
                        Some(&r.position_side),
                    );
                    return;
                };
                let leverage = r
                    .leverage
                    .filter(|x| x.is_finite() && *x > 0.0)
                    .unwrap_or(0.0);
                let margin = if p.margin_type.eq_ignore_ascii_case("isolated") {
                    MarginType::Isolated
                } else {
                    MarginType::Cross
                };
                settings.push((
                    r.symbol.to_string(),
                    MarketSetting {
                        leverage,
                        margin_type: Some(margin),
                        ..Default::default()
                    },
                ));
                if amount == 0.0 {
                    if parse_decimal(&r.notional) != Some(0.0) {
                        rows.reject(None);
                    }
                    return;
                }
                let values = [
                    &*r.entry_price,
                    &*r.un_realized_profit,
                    &*r.notional,
                    &*r.liquidation_price,
                ]
                .map(parse_decimal);
                let [Some(entry), Some(upnl), Some(notional), Some(liquidation)] = values else {
                    reject_position(
                        cx,
                        &mut self.account.skip_logged,
                        rows,
                        &r.symbol,
                        Some(&r.position_side),
                    );
                    return;
                };
                let mode = if r.position_side == "BOTH" || r.position_side.is_empty() {
                    PositionMode::Oneway
                } else {
                    PositionMode::Hedged
                };
                let side = side(&r.position_side, amount);
                let id = position_id(&r.symbol, side, mode);
                self.account.skip_logged.forget(&id);
                rows.push(Position {
                    id: id.clone(),
                    symbol: r.symbol.to_string(),
                    side,
                    entry_price: entry,
                    notional,
                    leverage: leverage.max(1.0),
                    margin_type: Some(margin),
                    position_mode: Some(mode),
                    unrealized_pnl: upnl,
                    realized_pnl: Some(
                        cx.store
                            .position(&id)
                            .and_then(|p| p.realized_pnl)
                            .unwrap_or(0.0),
                    ),
                    contracts: amount.abs(),
                    liquidation_price: liquidation,
                    margin_size: None,
                    last_update: None,
                });
            }

            _ => {}
        }
    }
    pub(crate) fn on_account_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        response: Result<Response<'_>, &str>,
    ) {
        let nonce_error = self.account.read_error.clone().filter(|error| {
            error.kind == Some(ErrorKind::Rejected)
                && error.venue_code.as_deref() == Some("-1000")
                && error.venue_message.as_deref().is_some_and(nonce_refusal)
        });
        let mut terminal_signature = nonce_error.is_some();
        let mut signature_reported = false;
        let error = match &response {
            Ok(r) => match venue_error(r) {
                Some((code, m)) => {
                    if signature_rejected(code, &m) {
                        terminal_signature = true;
                        match &request {
                            Request::ListenKey { .. } | Request::Keepalive { .. } => {}
                            _ => {
                                signature_reported = cx.startup_read_refused(
                                    &VenueError::new(SIGNATURE_REJECTED)
                                        .kind(ErrorKind::AuthInvalid)
                                        .venue_code(code.to_string())
                                        .venue_message(m),
                                );
                            }
                        }
                        Some(SIGNATURE_REJECTED.into())
                    } else {
                        // Aster removed only its V1 order routes (HTML 404, no envelope): the
                        // orders read can never load, so end startup with the cause. V1 balance,
                        // position and settings routes still serve, so their 404s keep retrying.
                        let retired = code == 0
                            && r.status == 404
                            && self.version == crate::sign::Version::V1
                            && request.is_orders();
                        // Aster's whitelist refusal does not always carry a key code; its words do.
                        if retired
                            || matches!(code, -2014 | -2015)
                            || safe_cex_engine::error::ip_whitelist_text(&m, None)
                                .is_some_and(|(_, named)| named)
                        {
                            cx.startup_read_refused(&if retired {
                                safe_cex_engine::VenueError::new(V1_ROUTE_RETIRED)
                                    .kind(safe_cex_engine::ErrorKind::AuthInvalid)
                            } else {
                                safe_cex_engine::VenueError::new(m.clone())
                                    .kind(safe_cex_engine::ErrorKind::AuthInvalid)
                                    .venue_code(code.to_string())
                                    .venue_message(m.clone())
                            });
                        }
                        Some(m)
                    }
                }
                None => None,
            },
            Err(e) => Some((*e).into()),
        };
        let body = response.as_ref().map_or("", |r| r.body);
        let valid = error.is_none();
        match request {
            Request::Info { root } => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Info {
                    account_alias: Option<String>,
                }
                #[derive(serde::Serialize)]
                #[serde(rename_all = "camelCase")]
                struct Output {
                    user_id: String,
                }
                // Without an alias: V3's public signer address, else the trusted
                // primary stableId; never the API key (WEEX precedent).
                let fallback = match self.version {
                    crate::sign::Version::V3 => self.options.signer_address.clone(),
                    crate::sign::Version::V1 => None,
                }
                .or_else(|| {
                    self.options
                        .credentials
                        .as_ref()
                        .and_then(|id| id.stable_id.clone())
                });
                let result = if let Some(error) = &error {
                    Err(VenueError::new(error.clone()))
                } else {
                    serde_json::from_str::<Info>(body)
                        .map_err(|e| VenueError::new(e.to_string()))
                        .and_then(|info| {
                            let user_id = info
                                .account_alias
                                .filter(|x| !x.is_empty())
                                .or(fallback)
                                .ok_or_else(|| {
                                    VenueError::new(
                                        "Aster account identity requires an account alias or a trusted primary stableId",
                                    )
                                    .kind(ErrorKind::Unsupported)
                                })?;
                            serde_json::to_string(&Output { user_id })
                                .map_err(|e| VenueError::new(e.to_string()))
                        })
                };
                let _ = match result {
                    Ok(data) => cx.done_context(&root, data),
                    Err(error) => cx.fail_context(&root, error),
                };
            }
            Request::ListenKey { epoch } => {
                if epoch != self.account.key_epoch {
                    return;
                }
                self.account.key_pending = false;
                if let Some(timer) = self.account.key_deadline.take() {
                    cx.clear_timer(timer);
                }
                let key = serde_json::from_str::<ListenKey>(body)
                    .ok()
                    .filter(|key| valid && !key.listen_key.is_empty());
                let (Some(key), Some(feed)) = (key, self.account.feed) else {
                    return self.listen_key_failed(cx);
                };
                if cx.socket_epoch(feed).is_some() {
                    return;
                }
                let base = if self.options.testnet {
                    "wss://fstream5.asterdex-testnet.com"
                } else {
                    "wss://fstream.asterdex.com"
                };
                match cx.connect_socket(feed, format!("{base}/ws/{}", key.listen_key)) {
                    Ok(epoch) => {
                        self.account.socket = Some(epoch.socket());
                        if let Some(t) = self.account.keepalive.take() {
                            cx.clear_timer(t);
                        }
                        self.account.keepalive = Some(cx.set_timer(30.0 * 60_000.0));
                    }
                    Err(error) => {
                        crate::socket_failed(cx, error);
                        if error == SocketError::NotPermitted {
                            // A stopped or refused feed never connects again.
                            self.stop_private(cx);
                        } else {
                            self.listen_key_failed(cx);
                        }
                    }
                }
            }
            Request::Keepalive { epoch } => {
                if epoch != self.account.key_epoch {
                    return;
                }
                if valid {
                    self.account.keepalive = Some(cx.set_timer(30.0 * 60_000.0));
                } else {
                    self.restart_private(cx);
                }
            }
            Request::Mode { version } => {
                if version != self.account.mode_version
                    || self.account.mode == ModeLoad::SignatureRejected
                {
                    return;
                }
                if valid
                    && let Ok(mode) = serde_json::from_str::<Mode>(body)
                    && let Some(value) = mode.dual_side_position.value()
                {
                    cx.store.set_hedged(value);
                    self.mode_known(cx);
                } else if terminal_signature {
                    self.account.mode = ModeLoad::SignatureRejected;
                    if let Some(timer) = self.account.mode_timer.take() {
                        cx.clear_timer(timer);
                    }
                    if !signature_reported {
                        cx.notice_error(
                            Level::Error,
                            code::REQUEST_FAILED,
                            &nonce_error.unwrap_or_else(|| {
                                VenueError::new(SIGNATURE_REJECTED).kind(ErrorKind::AuthInvalid)
                            }),
                        );
                    }
                } else {
                    let delay = cx.jittered(
                        Backoff::new(1_000.0, 5, f64::INFINITY).delay(self.account.mode_failures),
                    );
                    self.account.mode_failures = self.account.mode_failures.saturating_add(1);
                    let reason = error.as_deref().unwrap_or("unrecognized dualSidePosition");
                    cx.retried_failure("asterdex.account:778",
                        format!(
                            "Aster’s position mode couldn’t be loaded ({reason}); trying again in {:.1}s. Orders will be available once it loads.",
                            delay / 1_000.0
                        ));
                    if self.account.mode_timer.is_none() {
                        self.account.mode_timer = Some(cx.set_timer(delay));
                    }
                }
                return;
            }
            Request::Balance { version } => {
                self.account.balance_in_flight = false;
                self.account.last_balance = cx.now;
                if valid
                    && version == self.account.balance_version
                    && let Ok(r) = serde_json::from_str::<AccountResponse>(body)
                {
                    let values = [
                        &*r.total_wallet_balance,
                        &*r.available_balance,
                        &*r.total_initial_margin,
                        &*r.total_open_order_initial_margin,
                        &*r.total_unrealized_profit,
                    ]
                    .map(parse_decimal);
                    if let [
                        Some(total),
                        Some(free),
                        Some(initial),
                        Some(open),
                        Some(upnl),
                    ] = values
                    {
                        self.account.known_assets.extend(
                            r.assets
                                .iter()
                                .filter(|a| {
                                    a.wallet_balance
                                        .as_deref()
                                        .and_then(parse_decimal)
                                        .is_some_and(|x| x != 0.0)
                                })
                                .map(|a| a.asset.to_string()),
                        );
                        let root = Balance {
                            total,
                            free,
                            used: initial + open,
                            upnl,
                        };
                        cx.store.set_balance(root.clone());
                        self.on_full_balance(cx, root, &r.assets);
                    }
                }
                if version != self.account.balance_version && self.account.balance_timer.is_none() {
                    self.account.balance_timer = Some(cx.set_timer(1_000.0));
                }
            }
            Request::Positions {
                version,
                rows,
                settings,
                read,
            } => {
                self.account.positions_in_flight = false;
                self.account.last_positions = cx.now;
                if valid && version == self.account.position_version {
                    let rejected = rows.rejected() != 0;
                    let missing = rows.unproven().to_vec();
                    self.account.positions_clean = !rejected;
                    if !rejected {
                        self.account.skip_logged.clear();
                    }
                    // A skipped row cannot prove its leg flat; keep what the store knows.
                    let rows = rows.commit(cx.store.positions().iter().cloned(), |p| p.id.clone());
                    cx.store.set_positions(rows);
                    cx.store.reconcile_positions_except(true, &missing);
                    for (symbol, setting) in settings {
                        cx.store.update_setting(&symbol, |s| *s = setting);
                    }
                    if rejected {
                        let error = VenueError::new("Aster positions: a row could not be mapped");
                        self.account.fresh_positions.unmapped(cx, 0, read, &error);
                    } else {
                        self.account.fresh_positions.committed(cx, 0, read, &[]);
                    }
                } else if version != self.account.position_version
                    && self.account.positions_timer.is_none()
                {
                    self.account.positions_timer = Some(cx.set_timer(1_000.0));
                }
                if !valid {
                    let error = self
                        .account
                        .read_error
                        .take()
                        .unwrap_or_else(|| Self::positions_read_error(&response));
                    self.account.fresh_positions.failed(cx, 0, read, &error);
                }
                if std::mem::take(&mut self.account.positions_requery)
                    || self.account.fresh_positions.predates(0, read)
                {
                    self.refresh_positions(cx);
                } else if self.account.fresh_positions.owed(0)
                    && self.account.positions_timer.is_none()
                {
                    self.account.positions_timer = Some(cx.set_timer(1_000.0));
                }
            }
            Request::Orders { version, rows } => {
                self.account.orders_in_flight = false;
                self.account.last_orders = cx.now;
                if valid {
                    if version != self.account.order_revision {
                        // A snapshot predating a stream event cannot overwrite any order domain.
                        if self.account.orders_timer.is_none() {
                            self.account.orders_timer = Some(cx.set_timer(1_000.0));
                        }
                    } else if !cx
                        .orders_read_refusals(ORDERS_READ, |_| true, rows.rows())
                        .is_some_and(|refused| refused.is_empty())
                    {
                        // A row changed after this read went out: read again rather than
                        // apply native order state for half a list.
                        if self.account.orders_timer.is_none() {
                            self.account.orders_timer = Some(cx.set_timer(1_000.0));
                        }
                    } else {
                        // Only a clean snapshot can prove an uncertain placement absent.
                        let unproven = rows.unproven().to_vec();
                        // Aster still lists an order this client holds as ended, so the list and
                        // the store disagree about that market and neither proves its absences.
                        let mut cover_unproven = unproven.clone();
                        // The cover never speaks for a market this client does not carry.
                        cover_unproven.retain(|symbol| {
                            symbol.is_empty() || cx.store.market(symbol).is_some()
                        });
                        cover_unproven.extend(
                            rows.rows()
                                .iter()
                                .filter(|order| {
                                    order.status == OrderStatus::Open
                                        && (self.account.canceled_ids.contains_key(&order.id)
                                            || self.account.terminal.contains_key(&order.id))
                                })
                                .map(|order| order.symbol.clone()),
                        );
                        let mut rows =
                            rows.commit(cx.store.orders().iter().cloned(), |o| o.id.clone());
                        self.account
                            .terminal
                            .retain(|_, (at, _)| cx.now - *at < 60_000.0);
                        self.account
                            .canceled_ids
                            .retain(|_, at| cx.now - *at < 60_000.0);
                        rows.retain(|order| {
                            order.status != OrderStatus::Open
                                || !self.account.canceled_ids.contains_key(&order.id)
                        });
                        for (_, terminal) in self.account.terminal.values() {
                            rows.retain(|o| o.id != terminal.id);
                            rows.push(terminal.clone());
                        }
                        self.account
                            .native_order_times
                            .retain(|id, _| rows.iter().any(|o| &o.id == id));
                        self.account
                            .order_position_sides
                            .retain(|id, _| rows.iter().any(|o| &o.id == id));
                        if !self.account.orders_seeded {
                            for order in &rows {
                                let previous = self
                                    .account
                                    .execution_fills
                                    .get(&order.id)
                                    .copied()
                                    .unwrap_or(0.0);
                                if let Ok(progress) =
                                    ObservedProgress::new(previous, Some(order.filled))
                                {
                                    self.account.commit_execution_progress(&order.id, progress);
                                }
                            }
                            self.account.orders_seeded = true;
                        }
                        self.trading.protections.retain(|id, _| {
                            rows.iter()
                                .any(|o| &o.id == id && o.status == OrderStatus::Open)
                        });
                        let _ = cx.commit_orders_read(ORDERS_READ, |_| true, rows, &cover_unproven);
                        cx.store.set_orders_loaded();
                        cx.orders_reconciled_except(&unproven, u64::MAX);
                    }
                }
                if std::mem::take(&mut self.account.orders_requery) {
                    self.request_refresh_orders(cx);
                }
            }
        }
        if let Some(error) = error {
            if let Some(mut typed) = self.account.read_error.clone() {
                typed.message = format!("Aster account read: {error}");
                cx.notice_error(Level::Warn, code::REQUEST_FAILED, &typed);
            } else {
                cx.notice(
                    Level::Warn,
                    code::REQUEST_FAILED,
                    format!("Aster account read: {error}"),
                );
            }
        }
    }
    fn mode_known(&mut self, cx: &mut Cx<'_, Pending>) {
        self.account.mode = ModeLoad::Known;
        self.account.mode_failures = 0;
        if let Some(timer) = self.account.mode_timer.take() {
            cx.clear_timer(timer);
        }
    }
    pub(crate) fn account_socket_event(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        event: LifecycleEvent,
    ) -> Result<(), SocketError> {
        match event {
            LifecycleEvent::Opened(epoch) => {
                self.account.socket = Some(epoch.socket());
                self.account.key_failures = 0;
                cx.send(
                    epoch.socket(),
                    ControlFrame::subscription(r#"{"id":42,"method":"LIST_SUBSCRIPTIONS"}"#),
                );
                // Events before this open were never delivered, the first open included;
                // a read still in flight may predate it, so it is followed by another.
                self.reconcile_orders(cx);
                if self.account.positions_in_flight {
                    self.account.positions_requery = true;
                } else {
                    self.refresh_positions(cx);
                }
            }
            LifecycleEvent::Ping(epoch) => cx.send(
                epoch.socket(),
                ControlFrame::subscription(r#"{"id":42,"method":"LIST_SUBSCRIPTIONS"}"#),
            ),
            // A reconnect needs a fresh listen key; its answer connects the feed.
            LifecycleEvent::Reconnect(_) => self.request_listen_key(cx),
            LifecycleEvent::Retired {
                reason: RetireReason::Stopped,
                ..
            } => {
                self.account.socket = None;
                self.stop_private(cx);
            }
            LifecycleEvent::Retired { .. } => {
                self.account.socket = None;
                self.invalidate_listen_key(cx);
                self.account.key_failures = self.account.key_failures.saturating_add(1);
            }
            // Listen-key trouble is never a feed error: an Err would stop the feed.
            _ => {}
        }
        Ok(())
    }
    /// Retires the live epoch, whose Retired event fences the key and lets the
    /// engine back off; with no epoch, the venue backs off the next create.
    fn restart_private(&mut self, cx: &mut Cx<'_, Pending>) {
        match self.account.feed {
            Some(feed) if cx.socket_epoch(feed).is_some() => {
                cx.retire_socket(feed, RetireReason::Closed)
            }
            _ => self.listen_key_failed(cx),
        }
    }
    fn stop_private(&mut self, cx: &mut Cx<'_, Pending>) {
        self.invalidate_listen_key(cx);
        self.account.feed_stopped = true;
        if let Some(timer) = self.account.key_retry.take() {
            cx.clear_timer(timer);
        }
    }
    fn listen_key_failed(&mut self, cx: &mut Cx<'_, Pending>) {
        self.invalidate_listen_key(cx);
        let delay =
            cx.jittered(Backoff::new(1_000.0, 31, 30_000.0).delay(self.account.key_failures));
        self.account.key_failures = self.account.key_failures.saturating_add(1);
        self.account.key_retry = Some(cx.set_timer(delay));
    }
    /// Fences every in-flight listen-key answer and ends the upkeep session.
    fn invalidate_listen_key(&mut self, cx: &mut Cx<'_, Pending>) {
        self.retire_listen_key_session(cx);
        self.account.key_epoch = self.account.key_epoch.wrapping_add(1);
        self.account.key_pending = false;
        for timer in [
            self.account.keepalive.take(),
            self.account.key_deadline.take(),
        ]
        .into_iter()
        .flatten()
        {
            cx.clear_timer(timer);
        }
    }
    pub(crate) fn listen_key_current(&self, pending: &Pending) -> bool {
        matches!(
            pending,
            Pending::Account(Request::ListenKey { epoch } | Request::Keepalive { epoch })
                if *epoch == self.account.key_epoch
        )
    }
    /// Each create opens a new generation; keepalives reuse the live one.
    pub(crate) fn listen_key_session(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        create: bool,
        credential: &safe_cex_engine::request_context::Credential,
    ) -> Option<safe_cex_engine::request_context::Session> {
        let live = self
            .account
            .listen_key_session
            .as_ref()
            .is_some_and(|session| cx.session_live(session));
        if create || !live {
            self.retire_listen_key_session(cx);
            self.account.listen_key_session = cx
                .open_session(safe_cex_engine::request_context::SessionPolicy {
                    credential: Some(credential.clone()),
                    repeat_safe: true,
                    // Signed: routed by its credential, never a session egress.
                    private_egress: None,
                })
                .ok();
        }
        self.account.listen_key_session.clone()
    }
    fn retire_listen_key_session(&mut self, cx: &mut Cx<'_, Pending>) {
        if let Some(session) = self.account.listen_key_session.take() {
            let _ = cx.retire_session(&session);
        }
    }
    pub(crate) fn on_account_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) -> bool {
        if self.account.key_retry == Some(timer) {
            self.account.key_retry = None;
            self.request_listen_key(cx);
        } else if self.account.key_deadline == Some(timer) {
            self.account.key_deadline = None;
            if self.account.key_pending {
                self.listen_key_failed(cx);
            }
        } else if self.account.keepalive == Some(timer) {
            self.account.keepalive = None;
            if !cx.private_feed_policy().streaming() {
                return true;
            }
            let path = self.path("listenKey");
            self.signed(
                cx,
                CredentialRole::SessionAuth,
                Method::Put,
                &path,
                Query::new(),
                Pending::Account(Request::Keepalive {
                    epoch: self.account.key_epoch,
                }),
            );
        } else if self.account.tick == Some(timer) {
            self.account.tick = None;
            if cx.now - self.account.last_balance >= 25_000.0 {
                self.refresh_balance(cx);
            }
            if cx.now - self.account.last_positions >= 25_000.0 {
                self.refresh_positions(cx);
            }
            if cx.now - self.account.last_orders >= 75_000.0 {
                self.request_refresh_orders(cx);
            }
            self.account.tick = Some(cx.set_poll_timer(3_000.0));
        } else if self.account.positions_timer == Some(timer) {
            self.account.positions_timer = None;
            self.refresh_positions(cx);
        } else if self.account.orders_timer == Some(timer) {
            self.account.orders_timer = None;
            self.request_refresh_orders(cx);
        } else if self.account.balance_timer == Some(timer) {
            self.account.balance_timer = None;
            self.refresh_balance(cx);
        } else if self.account.mode_timer == Some(timer) {
            self.account.mode_timer = None;
            if self.account.mode == ModeLoad::Loading {
                self.request_mode(cx);
            }
        } else {
            return false;
        }
        true
    }
    pub(crate) fn on_account_message(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        socket: SocketId,
        text: &str,
    ) -> bool {
        if self.account.socket != Some(socket) {
            return false;
        }
        #[derive(Deserialize)]
        struct Head<'a> {
            #[serde(borrow, default)]
            e: Cow<'a, str>,
        }
        match serde_json::from_str::<Head>(text)
            .ok()
            .as_ref()
            .map(|h| &*h.e)
        {
            Some("listenKeyExpired") => self.restart_private(cx),
            Some("ORDER_TRADE_UPDATE" | "executionReport") => {
                cx.record_socket_topic(&["private"]);
                self.on_order_event(cx, text);
            }
            Some("outboundAccountPosition") => {
                cx.record_socket_topic(&["private"]);
                self.on_legacy_balance(cx, text);
            }
            Some("ACCOUNT_UPDATE") => {
                cx.store.invalidate_positions();
                self.account.position_version += 1;
                cx.record_socket_topic(&["private"]);
                self.on_account_event(cx, text);
            }
            _ => {}
        }
        true
    }
    fn on_order_event(&mut self, cx: &mut Cx<'_, Pending>, text: &str) {
        let o = if let Ok(event) = serde_json::from_str::<OrderUpdateEvent>(text) {
            event.o
        } else {
            let Ok(event) = serde_json::from_str::<LegacyExecution>(text) else {
                return;
            };
            wire::OrderUpdate {
                i: event.i,
                ps: None,
                s: event.s,
                side: event.side,
                ot: None,
                o: Some(event.kind),
                status: event.status,
                x: None,
                t: None,
                p: event.p,
                sp: event.sp,
                ap: None,
                q: event.q,
                z: event.z,
                l: event.l,
                last_price: event.last_price,
                reduce_only: false,
                close_position: false,
                wt: None,
                f: event.f,
                c: event.c,
                r: None,
            }
        };
        let id = o.i.to_string();
        #[derive(Deserialize)]
        struct TradeHead<'a> {
            #[serde(borrow)]
            o: TradeIdentity<'a>,
        }
        #[derive(Deserialize)]
        struct TradeIdentity<'a> {
            #[serde(default)]
            t: Option<u64>,
            #[serde(default, borrow)]
            ps: Option<Cow<'a, str>>,
        }
        let head = serde_json::from_str::<TradeHead>(text).ok();
        let position_side = head.as_ref().and_then(|h| hedge_side(h.o.ps.as_deref()));
        // A non-trade update carries `t = 0`; it is no execution identity.
        let execution = head
            .and_then(|h| h.o.t)
            .or_else(|| serde_json::from_str::<TradeIdentity>(text).ok()?.t)
            .filter(|t| *t > 0);
        let fill = matches!(o.status.as_ref(), "PARTIALLY_FILLED" | "FILLED")
            .then(|| {
                let qty =
                    o.l.as_deref()
                        .and_then(parse_decimal)
                        .filter(|x| *x > 0.0)?;
                let price = o
                    .last_price
                    .as_deref()
                    .and_then(parse_decimal)
                    .filter(|x| *x > 0.0)
                    .or_else(|| o.ap.as_deref().and_then(parse_decimal).filter(|x| *x > 0.0))?;
                Some((price, qty))
            })
            .flatten();
        // Execution identity is independent of acceptance of its order-state update.
        if let (Some(execution), Some((price, qty))) = (execution, fill) {
            let key = (id.clone(), execution);
            if self.account.executions.insert(key.clone()) {
                self.account.execution_order.push_back(key);
                while self.account.execution_order.len() > 10_000 {
                    if let Some(old) = self.account.execution_order.pop_front() {
                        self.account.executions.remove(&old);
                    }
                }
                cx.fill(Fill {
                    id: Some(execution.to_string()),
                    order_id: id.clone(),
                    symbol: o.s.to_string(),
                    side: order_side(&o.side),
                    price,
                    amount: qty,
                });
            }
        }
        // REST progress describes order state, not executions already delivered to the caller.
        if let (Some((price, qty)), Some(filled)) = (fill, parse_decimal(&o.z)) {
            let previous = self
                .account
                .execution_fills
                .get(&id)
                .copied()
                .unwrap_or(0.0);
            if let Ok(progress) = ObservedProgress::new(previous, Some(filled)) {
                let delivery = if execution.is_none() {
                    progress.prepare_capped(Some(qty), price)
                } else {
                    Ok(None)
                };
                if let Ok(delivery) = delivery {
                    self.account.commit_execution_progress(&id, progress);
                    if let Some(prepared) = delivery {
                        let prepared = prepared.delivery();
                        cx.fill(Fill {
                            id: None,
                            order_id: id.clone(),
                            symbol: o.s.to_string(),
                            side: order_side(&o.side),
                            price: prepared.price(),
                            amount: prepared.amount(),
                        });
                    }
                }
            }
        }
        // Liquidation/ADL rows have no order model; their executions are delivered above.
        let Some(kind) = o.ot.as_deref().or(o.o.as_deref()).and_then(order_type) else {
            return;
        };
        let Some(status) = status(&o.status) else {
            return;
        };
        let [Some(amount), Some(filled), Some(price)] = [&*o.q, &*o.z, &*o.p].map(parse_decimal)
        else {
            return;
        };
        if status == OrderStatus::Open
            && (self.account.terminal.contains_key(&id)
                || self.account.canceled_ids.contains_key(&id))
        {
            return;
        }
        #[derive(Deserialize)]
        struct EventTime {
            #[serde(rename = "E", default)]
            time: Option<f64>,
        }
        let time = serde_json::from_str::<EventTime>(text)
            .ok()
            .and_then(|e| e.time)
            .filter(|t| t.is_finite() && *t > 0.0)
            .unwrap_or(cx.now);
        if self
            .account
            .native_order_times
            .get(&id)
            .is_some_and(|old| *old > time)
        {
            return;
        }
        let previous_filled = cx.store.order(&id).map_or(0.0, |prev| prev.filled);
        if filled < previous_filled
            || cx.store.order(&id).is_some_and(|prev| {
                prev.status == OrderStatus::Closed && status != OrderStatus::Closed
            })
        {
            return;
        }
        self.account.native_order_times.insert(id.clone(), time);
        if let Some(side) = position_side {
            self.account.order_position_sides.insert(id.clone(), side);
        }
        self.account.order_revision += 1;
        let stop = o.sp.as_deref().and_then(parse_decimal).filter(|x| *x > 0.0);
        let order = Order {
            id: id.clone(),
            parent_id: None,
            status,
            symbol: o.s.to_string(),
            kind,
            side: order_side(&o.side),
            price: stop.unwrap_or(price),
            amount,
            filled,
            remaining: (amount - filled).max(0.0),
            reduce_only: o.reduce_only || o.close_position,
            close: None,
            client_order_id: o.c.as_deref().filter(|x| !x.is_empty()).map(str::to_owned),
            time_in_force: o.f.as_deref().and_then(time_in_force),
            last_update: time,
            trigger_type: trigger(kind, o.wt.as_deref()),
            take_profit: None,
            stop_loss: None,
            extra: leg_extra(position_side),
        };
        #[derive(Deserialize)]
        struct ProtectionEvent {
            o: ProtectionFlags,
        }
        let flags = serde_json::from_str::<ProtectionEvent>(text)
            .ok()
            .map(|e| e.o);
        self.remember_protection(
            &order,
            &OpenOrder {
                order_id: o.i,
                symbol: o.s.clone(),
                kind: o.ot.clone().or(o.o.clone()).unwrap(),
                side: o.side.clone(),
                price: o.p.clone(),
                stop_price: o.sp.clone(),
                orig_qty: o.q.clone(),
                executed_qty: o.z.clone(),
                status: None,
                reduce_only: o.reduce_only,
                close_position: o.close_position,
                working_type: o.wt.clone(),
                time_in_force: o.f.clone(),
                client_order_id: o.c.clone(),
                order_list_id: None,
                position_side: o.ps.clone(),
                price_rate: None,
                activate_price: None,
            },
            flags,
        );
        if !self.account.terminal.contains_key(&id) || status != OrderStatus::Open {
            cx.store.upsert_order(order.clone());
        }
        if status != OrderStatus::Open {
            // Aster's own terminal frame supersedes this client's provisional cancel.
            self.account.canceled_ids.remove(&id);
            self.account.terminal.insert(id.clone(), (cx.now, order));
        }
        if let Some(t) = self.account.orders_timer.take() {
            cx.clear_timer(t);
        }
        self.account.orders_timer = Some(cx.set_timer(10_000.0));
    }
    fn on_account_event(&mut self, cx: &mut Cx<'_, Pending>, text: &str) {
        let Ok(event) = serde_json::from_str::<AccountEvent>(text) else {
            return;
        };
        if !event.time.is_finite()
            || event.time.fract() != 0.0
            || event.time <= self.account.last_event
            || event.time <= 0.0
            || event.time > 9_007_199_254_740_991.0
        {
            return;
        }
        if event.a.positions.iter().any(|p| {
            p.s.is_empty()
                || [&*p.pa, &*p.up, &*p.cr]
                    .into_iter()
                    .any(|x| parse_decimal(x).is_none())
                || match p.ep.as_deref() {
                    Some(entry) => parse_decimal(entry).is_none(),
                    None => parse_decimal(&p.pa) != Some(0.0),
                }
        }) || event.a.balances.iter().any(|b| {
            b.a.is_empty()
                || parse_decimal(&b.wb).is_none()
                || parse_decimal(&b.cw).is_none()
                || parse_decimal(&b.wb)
                    .zip(parse_decimal(&b.cw))
                    .is_some_and(|(total, free)| total < free)
        }) {
            return;
        }
        self.account.last_event = event.time;
        self.account.balance_version += 1;
        let mut positions = cx.store.positions().to_vec();
        if !event.a.positions.is_empty() {
            self.account.position_version += 1;
        }
        for p in event.a.positions {
            let amount = num::parse(&p.pa);
            let side = side(&p.ps, amount);
            let mode = if p.ps == "BOTH" {
                PositionMode::Oneway
            } else {
                PositionMode::Hedged
            };
            let id = position_id(&p.s, side, mode);
            let previous = positions.iter().find(|old| old.id == id).cloned();
            positions.retain(|old| {
                if mode == PositionMode::Oneway {
                    old.symbol != p.s
                } else {
                    old.id != id
                }
            });
            if amount != 0.0 {
                let setting = cx.store.setting(&p.s).unwrap_or_default();
                let entry = p.ep.as_deref().map(num::parse).unwrap_or(0.0);
                let mut next = previous.unwrap_or(Position {
                    id,
                    symbol: p.s.to_string(),
                    side,
                    entry_price: entry,
                    notional: 0.0,
                    leverage: setting.leverage,
                    margin_type: setting.margin_type,
                    position_mode: Some(mode),
                    unrealized_pnl: 0.0,
                    realized_pnl: Some(0.0),
                    contracts: 0.0,
                    liquidation_price: 0.0,
                    margin_size: None,
                    last_update: None,
                });
                next.side = side;
                next.position_mode = Some(mode);
                next.contracts = amount.abs();
                next.entry_price = entry;
                next.notional = amount.abs() * entry;
                next.unrealized_pnl = num::parse(&p.up);
                next.realized_pnl = Some(num::parse(&p.cr));
                positions.push(next);
            }
        }
        cx.store.set_positions(positions);
        let wallets = event.a.balances.iter().map(|b| {
            let (total, free) = (num::parse(&b.wb), num::parse(&b.cw));
            (&*b.a, total, free, total - free)
        });
        let (multi, unread) = self.on_pushed_wallets(cx, wallets);
        if (multi || unread) && self.account.balance_timer.is_none() {
            self.account.balance_timer = Some(cx.set_timer(1_000.0));
        }
        if self.account.positions_timer.is_none() {
            self.account.positions_timer = Some(cx.set_timer(1_000.0));
        }
    }
    /// Any collateral besides USDT: the account's total is then no one currency's.
    fn multi_asset(&self) -> bool {
        let pushed = self.account.currencies.keys();
        pushed
            .chain(&self.account.known_assets)
            .any(|a| a != "USDT")
    }
    /// The whole PnL of the positions settled in `asset`: the stored ones when they are all of
    /// them, else the last full read's.
    fn asset_pnl(&self, cx: &Cx<'_, Pending>, asset: &str) -> f64 {
        if !self.account.positions_clean {
            return self.account.read_pnl.get(asset).copied().unwrap_or(0.0);
        }
        let settled = |symbol: &str| match cx.store.market(symbol) {
            Some(market) => market.quote == asset,
            None => symbol.ends_with(asset),
        };
        let positions = cx.store.positions().iter();
        positions
            .filter(|p| settled(&p.symbol))
            .map(|p| p.unrealized_pnl)
            .sum()
    }
    /// Applies pushed `(asset, total, free, used)` wallets, then every listed currency's PnL: a
    /// push may move a position whose wallet it leaves out. Says whether the account holds other
    /// collateral, and whether its balance is still unread; both need the full read.
    fn on_pushed_wallets<'a>(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        wallets: impl Iterator<Item = (&'a str, f64, f64, f64)>,
    ) -> (bool, bool) {
        let mut usdt = None;
        for (asset, total, free, used) in wallets {
            let row = self.account.currencies.entry(asset.to_owned()).or_default();
            (row.total, row.free, row.used) = (total, free, used);
            if asset == "USDT" {
                usdt = Some((total, free, used));
            }
        }
        let assets: Vec<_> = self.account.currencies.keys().cloned().collect();
        for asset in assets {
            let upnl = self.asset_pnl(cx, &asset);
            self.account.currencies.entry(asset).or_default().upnl = upnl;
        }
        let (multi, unread) = (self.multi_asset(), !cx.store.loaded().balance);
        // Only what changed: the first balance is the full read's (TEAL-1133).
        if !multi && !unread {
            let mut root = cx.store.balance().clone();
            if let Some((total, free, used)) = usdt {
                (root.total, root.free, root.used) = (total, free, used);
            }
            root.upnl = self.asset_pnl(cx, "USDT");
            cx.store.set_balance(root);
        }
        self.commit_currencies(cx);
        (multi, unread)
    }
    /// A full read refreshes the currencies pushes have listed; it lists none itself.
    fn on_full_balance(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        root: Balance,
        assets: &[RestAsset<'_>],
    ) {
        self.account.read_pnl.clear();
        for asset in assets {
            let Some(balance) = asset.balance() else {
                continue;
            };
            let name = asset.asset.to_string();
            self.account.read_pnl.insert(name.clone(), balance.upnl);
            if let Some(row) = self.account.currencies.get_mut(&name) {
                *row = balance;
            }
        }
        // A USDT-only account's row is the account's own balance.
        if !self.multi_asset() {
            self.account.read_pnl.insert("USDT".into(), root.upnl);
            if let Some(row) = self.account.currencies.get_mut("USDT") {
                *row = root;
            }
        }
        if !self.account.currencies.is_empty() {
            self.commit_currencies(cx);
        }
    }
    fn commit_currencies(&self, cx: &mut Cx<'_, Pending>) {
        let mut currencies = self
            .account
            .currencies
            .iter()
            .map(|(currency, balance)| CurrencyBalance {
                currency: currency.clone(),
                balance: balance.clone(),
            })
            .collect::<Vec<_>>();
        currencies.sort_by(|a, b| a.currency.cmp(&b.currency));
        cx.store.set_currency_balances(currencies);
    }
    fn on_legacy_balance(&mut self, cx: &mut Cx<'_, Pending>, text: &str) {
        let Ok(event) = serde_json::from_str::<LegacyBalances>(text) else {
            return;
        };
        if event.balances.iter().any(|b| {
            b.a.is_empty()
                || parse_decimal(&b.f).is_none()
                || parse_decimal(&b.l).is_none()
                || parse_decimal(&b.l).is_some_and(|used| used < 0.0)
        }) {
            return;
        }
        self.account.balance_version += 1;
        let wallets = event.balances.iter().map(|b| {
            let (free, used) = (num::parse(&b.f), num::parse(&b.l));
            (&*b.a, free + used, free, used)
        });
        let (multi, unread) = self.on_pushed_wallets(cx, wallets);
        if (multi || unread) && self.account.balance_timer.is_none() {
            self.account.balance_timer = Some(cx.set_timer(1000.0));
        }
    }
}
#[derive(Deserialize)]
struct AccountEvent<'a> {
    #[serde(rename = "E")]
    time: f64,
    #[serde(borrow)]
    a: AccountDelta<'a>,
}
#[derive(Deserialize)]
struct AccountDelta<'a> {
    #[serde(rename = "B", borrow, default)]
    balances: Vec<AssetDelta<'a>>,
    #[serde(rename = "P", borrow, default)]
    positions: Vec<PositionDelta<'a>>,
}
#[derive(Deserialize)]
struct AssetDelta<'a> {
    #[serde(borrow)]
    a: Cow<'a, str>,
    #[serde(borrow)]
    wb: Cow<'a, str>,
    #[serde(borrow)]
    cw: Cow<'a, str>,
}
#[derive(Deserialize)]
struct PositionDelta<'a> {
    #[serde(borrow)]
    s: Cow<'a, str>,
    #[serde(borrow)]
    pa: Cow<'a, str>,
    #[serde(borrow, default, deserialize_with = "present_entry")]
    ep: Option<Cow<'a, str>>,
    #[serde(borrow)]
    up: Cow<'a, str>,
    #[serde(borrow)]
    ps: Cow<'a, str>,
    #[serde(borrow, default = "zero")]
    cr: Cow<'a, str>,
}
// Missing is permitted for a proven flat close; present null or a non-string
// remains malformed, matching the prior strict wire contract.
fn present_entry<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<Cow<'de, str>>, D::Error> {
    Cow::<'de, str>::deserialize(d).map(Some)
}
fn zero<'a>() -> Cow<'a, str> {
    Cow::Borrowed("0")
}

#[derive(Deserialize)]
struct LegacyExecution<'a> {
    i: u64,
    #[serde(borrow)]
    s: Cow<'a, str>,
    #[serde(rename = "S", borrow)]
    side: Cow<'a, str>,
    #[serde(rename = "o", borrow)]
    kind: Cow<'a, str>,
    #[serde(rename = "X", borrow)]
    status: Cow<'a, str>,
    #[serde(borrow)]
    p: Cow<'a, str>,
    #[serde(rename = "P", borrow, default)]
    sp: Option<Cow<'a, str>>,
    #[serde(borrow)]
    q: Cow<'a, str>,
    #[serde(borrow)]
    z: Cow<'a, str>,
    #[serde(borrow, default)]
    l: Option<Cow<'a, str>>,
    #[serde(rename = "L", borrow, default)]
    last_price: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    f: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    c: Option<Cow<'a, str>>,
}
#[derive(Deserialize)]
struct LegacyBalances<'a> {
    #[serde(rename = "B", borrow)]
    balances: Vec<LegacyAsset<'a>>,
}
#[derive(Deserialize)]
struct LegacyAsset<'a> {
    #[serde(borrow)]
    a: Cow<'a, str>,
    #[serde(borrow)]
    f: Cow<'a, str>,
    #[serde(borrow)]
    l: Cow<'a, str>,
}

impl Request {
    pub(crate) fn startup_sections(&self) -> safe_cex_engine::startup::Sections {
        use safe_cex_engine::startup::Sections as S;
        match self {
            Self::Balance { .. } => S::BALANCE,
            Self::Positions { .. } => S::POSITIONS,
            Self::Orders { .. } => S::ORDERS,
            _ => S::NONE,
        }
    }
}
