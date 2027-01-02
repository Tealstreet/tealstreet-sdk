//! Preflighted write plans; a lost response never resends a mutation.
pub(crate) mod entry_stops;
pub(crate) mod fit_stops;
pub(crate) mod protective;
pub(crate) mod side_stop;
use crate::wire::{
    Envelope, FUTURES_RATE_CODES, Number, UNCONFIRMED_WRITE, dispatched_write_failure, not_sent,
    write_failure,
};
use crate::{Kucoin, Pending, api_symbol, encode};
use safe_cex_engine::json::ArrayAt;
use safe_cex_engine::model::*;
use safe_cex_engine::{
    Command, CommandId, Cx, ErrorKind, Method, Outcome, RequestId, TimerId, VenueError, num,
    whole_stop,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};

#[derive(Clone)]
enum Call {
    Place,
    PlaceAfterCancel {
        id: String,
        filled: f64,
        symbol: String,
        amended: (OrderSide, OrderType),
    },
    Cancel {
        id: String,
        fallback: bool,
    },
    ConfirmCancel(Box<Replacement>),
    /// The live band read just before an amend's cancel.
    BandRead(Band),
    Write,
    Leverage {
        symbol: String,
        leverage: f64,
    },
    Margin {
        symbol: String,
        isolated: bool,
    },
    CheckMode {
        hedged: bool,
    },
    Mode {
        hedged: bool,
    },
    /// Part of a market entry whose stop and take profit are orders of their own.
    EntryStops {
        entry: String,
        symbol: String,
        part: entry_stops::Part,
    },
}
impl Call {
    fn confirms_cancel(&self) -> bool {
        matches!(self, Call::ConfirmCancel(_))
    }
    fn of_entry(&self) -> bool {
        matches!(self, Call::EntryStops { .. })
    }
    fn is_entry_leg(&self) -> bool {
        matches!(
            self,
            Call::EntryStops {
                part: entry_stops::Part::Leg { .. },
                ..
            }
        )
    }
}
/// An order as KuCoin's own endpoint answers for it, once it has ended.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FinalOrder<'a> {
    #[serde(default, alias = "orderId")]
    id: &'a str,
    #[serde(default)]
    is_active: Option<bool>,
    #[serde(default)]
    cancel_exist: Option<bool>,
    #[serde(default)]
    status: &'a str,
    #[serde(default)]
    size: Option<Number>,
    #[serde(default)]
    filled_size: Option<Number>,
    #[serde(default)]
    deal_size: Option<Number>,
}
impl FinalOrder<'_> {
    fn filled(&self) -> Option<f64> {
        self.filled_size.or(self.deal_size).map(Number::get)
    }
}
#[derive(Clone)]
struct Replacement {
    /// The amended order's side and kind: a virtual leg's own, not its parent's.
    amended: (OrderSide, OrderType),
    id: String,
    options: PlaceOrderOpts,
    stop_limit: Option<f64>,
    filled: f64,
    polls: u8,
    read_retries: u8,
}
/// An amended stop's final pre-cancel check, and what puts it back.
#[derive(Clone)]
struct StopProtect {
    guard: StopGuard,
    /// The original venue trigger, unchanged by the amendment.
    original_trigger: f64,
    /// The original placed again, unchanged, once its replacement is refused.
    restore: Step,
    /// False when the original cannot be proven again (its entry has fills):
    /// a refused replacement then says the stop was removed.
    restorable: bool,
}
/// The amended order (and its entry, for a leg) as planned, and the
/// replacement trigger's reference.
#[derive(Clone)]
struct StopGuard {
    order: Order,
    parent: Option<Order>,
    trigger: f64,
    reference: StopTriggerType,
    /// The side a live trigger must stay on; None while nothing can fire at
    /// once (a leg of an unfilled entry).
    below: Option<bool>,
    /// A reduce-only or closing stop needs a position on the side it closes.
    closes: Option<PositionSide>,
    /// Our smaller stop keeps the trigger and goes out first, so only a price known to be
    /// past it refuses; an old price, as on a quiet coin, does not.
    fitted: bool,
}
impl StopGuard {
    /// A refusal is typed NotSent and leaves the order untouched.
    fn validate(&self, store: &safe_cex_engine::Store, now: f64) -> Result<(), VenueError> {
        use safe_cex_engine::protective_amend::refused;
        let unchanged = || format!("Your {} order was not changed", self.order.symbol);
        let same = |planned: &Order| store.order(&planned.id) == Some(planned);
        if !same(&self.order) || self.parent.as_ref().is_some_and(|parent| !same(parent)) {
            return Err(refused(Some(format!(
                "{}: it changed or filled before cancellation",
                unchanged()
            ))));
        }
        if let Some(side) = self.closes
            && !store
                .positions()
                .iter()
                .any(|p| p.symbol == self.order.symbol && p.side == side && p.contracts > 0.0)
        {
            return Err(refused(Some(format!(
                "{}: no position for it to protect",
                unchanged()
            ))));
        }
        self.validate_trigger(store, now, self.trigger)
            .map_err(|mut error| {
                error.message = format!("{}: {}", unchanged(), error.message);
                error
            })
    }
    fn validate_trigger(
        &self,
        store: &safe_cex_engine::Store,
        now: f64,
        trigger: f64,
    ) -> Result<(), VenueError> {
        use safe_cex_engine::protective_amend::{fresh_reference, refused};
        let label = match self.reference {
            StopTriggerType::MarkPrice => "mark",
            StopTriggerType::IndexPrice => "index",
            StopTriggerType::LastPrice => "last",
        };
        let Some(price) = fresh_reference(store, &self.order.symbol, self.reference, now) else {
            if self.fitted {
                return Ok(());
            }
            return Err(refused(Some(format!(
                "the {label} price reference is stale"
            ))));
        };
        if let Some(below) = self.below
            && ((below && trigger >= price) || (!below && trigger <= price))
        {
            return Err(refused(Some(format!(
                "the trigger has already crossed the {label} price"
            ))));
        }
        Ok(())
    }
}
#[derive(Clone)]
struct Step {
    receipt: Option<OrderIdentityReceipt>,
    side_stop: Option<side_stop::SideStop>,
    method: Method,
    path: String,
    body: Option<String>,
    call: Call,
}
pub struct Request {
    pub(super) command: CommandId,
    step: Step,
    retried: bool,
    /// The released write and reply status a 400005 resend follows.
    resends: Option<(Option<RequestId>, u16)>,
    position_open: bool,
    position_invalid: bool,
}
struct Job {
    input: Option<Command>,
    steps: VecDeque<Step>,
    ids: Vec<String>,
    deadline: f64,
    error: Option<VenueError>,
    keep_going: bool,
    metadata_started: HashSet<String>,
    /// A write took effect, so a later failure cannot mean nothing happened.
    effective: bool,
    request_id: Option<safe_cex_engine::RequestId>,
    /// The first Unknown source; `drive_trading` reports it once at the terminal.
    unknown_source: Option<crate::unknown_outcome::JobSource>,
    /// The latest signed write this job issued.
    sent: Option<RequestId>,
}
impl Job {
    /// Keeps the first failure unless an Unknown leg supplies its own text and
    /// details. Legs that disagree otherwise leave the outcome unset.
    fn record(&mut self, error: VenueError) {
        match &mut self.error {
            None => self.error = Some(error),
            Some(first) if first.outcome == Some(Outcome::Unknown) => {}
            Some(first) if error.outcome == Some(Outcome::Unknown) => {
                first.message = error.message;
                first.outcome = error.outcome;
                first.kind = error.kind;
                first.venue_code = error.venue_code;
                first.venue_message = error.venue_message;
            }
            Some(first) if first.outcome != error.outcome => first.outcome = None,
            Some(_) => {}
        }
    }
}
#[derive(Default)]
pub struct Trading {
    #[cfg(not(target_arch = "wasm32"))]
    metadata_refusals: bool,
    pub(crate) protective: protective::State,
    side_stops: side_stop::State,
    entry_stops: entry_stops::State,
    fit_stops: fit_stops::State,
    jobs: HashMap<CommandId, Job>,
    queue: VecDeque<CommandId>,
    active: bool,
    timer: Option<TimerId>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Placement {
    symbol: String,
    #[serde(rename = "type")]
    kind: &'static str,
    side: &'static str,
    client_oid: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    size: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    leverage: Option<f64>,
    reduce_only: bool,
    margin_mode: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    position_side: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    time_in_force: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    post_only: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    close_order: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stop: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stop_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stop_price_type: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trigger_stop_up_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trigger_stop_down_price: Option<String>,
}

/// "No open positions to close.": KuCoin Futures' answer to a reduce-only order on a
/// flat symbol, captured from a team test account (tests/fixtures/reduce-only-refusal.json).
const REDUCE_ONLY_CODE: &str = "300009";
const REDUCE_ONLY_MESSAGE: &str = "No open positions to close.";

/// Only the exact captured pair: HTTP 200 with string `code` 300009 and exactly this
/// `msg`. Anything else, including another message under 300009, keeps its classification.
/// The TS reference shows KuCoin's own `msg`; here it stays in `venue_message`, as for WOO (#3920).
// 300009: current position size is zero; exact captured wording retained.
// https://www.kucoin.com/docs-new/error-code/futures
fn reduce_only_refusal(status: u16, body: &str) -> Option<VenueError> {
    #[derive(Deserialize)]
    struct Refusal {
        code: String,
        msg: String,
    }
    let refusal = serde_json::from_str::<Refusal>(body).ok()?;
    (status == 200 && refusal.code == REDUCE_ONLY_CODE && refusal.msg == REDUCE_ONLY_MESSAGE).then(
        || {
            VenueError::reduce_only_refused(refusal.msg)
                .cause_code(safe_cex_engine::ErrorCause::ReduceOnlyNoPosition)
                .venue_code(REDUCE_ONLY_CODE)
        },
    )
}

fn advanced(kind: OrderType) -> bool {
    matches!(kind, OrderType::StopLoss | OrderType::TakeProfit)
}
fn positive(value: f64) -> bool {
    value.is_finite() && value > 0.0
}
fn native_stop_limit(order: &Order) -> Option<f64> {
    advanced(order.kind)
        .then(|| order.extra.as_ref().and_then(|e| e.conditional_order_price))
        .flatten()
}
fn preflight(orders: &[PlaceOrderOpts]) -> Result<(), String> {
    let mut ids = orders.iter().filter_map(|o| o.client_order_id.as_ref());
    if ids.any(|id| id.starts_with(fit_stops::MARK)) {
        return Err("KuCoin clientOrderId can’t start with ts-, which this SDK uses itself".into());
    }
    preflight_native(orders, None)
}
fn preflight_native(orders: &[PlaceOrderOpts], stop_limit: Option<f64>) -> Result<(), String> {
    let mut seen = HashSet::new();
    for order in orders {
        if order.bybit_bbo.is_some() || order.bybit_slippage_tolerance_ticks.is_some() {
            return Err("Bybit BBO and TickSize controls are not supported by KuCoin".into());
        }
        if order.max_slippage_pct.is_some() {
            return Err("KuCoin protected market-order slippage is not supported".into());
        }
        if let Some(id) = &order.client_order_id {
            if id.is_empty()
                || id.len() > 40
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            {
                return Err("KuCoin clientOrderId must match /^[A-Za-z0-9_-]{1,40}$/".into());
            }
            if !matches!(order.kind, OrderType::Limit | OrderType::Market)
                || order.trigger_price.is_some()
                || order.stop_loss.is_some()
                || order.take_profit.is_some()
            {
                return Err("KuCoin clientOrderId requires a plain Limit/Market order".into());
            }
            if !seen.insert(id) {
                return Err("KuCoin duplicate clientOrderId in batch".into());
            }
        }
        if !matches!(
            order.kind,
            OrderType::Limit | OrderType::Market | OrderType::StopLoss | OrderType::TakeProfit
        ) {
            return Err("Unsupported KuCoin order type".into());
        }
        if order.trigger_price.is_some() && !advanced(order.kind) {
            return Err("KuCoin opening trigger orders are not supported".into());
        }
        if !order.amount.is_finite()
            || order.amount < 0.0
            || (order.amount == 0.0 && !advanced(order.kind))
        {
            return Err(
                "KuCoin requires positive native lots (zero only for full-position stops)".into(),
            );
        }
        if (order.kind == OrderType::Limit || stop_limit.is_some())
            && !stop_limit.or(order.price).is_some_and(positive)
        {
            return Err("KuCoin limit price must be positive".into());
        }
        if advanced(order.kind) && !order.trigger_price.or(order.price).is_some_and(positive) {
            return Err("KuCoin stop price must be positive".into());
        }
        if advanced(order.kind) && (order.stop_loss.is_some() || order.take_profit.is_some()) {
            return Err("KuCoin standalone stops cannot carry attached brackets".into());
        }
        if order.stop_loss.is_some_and(|n| !positive(n))
            || order.take_profit.is_some_and(|n| !positive(n))
        {
            return Err("KuCoin attached stop prices must be positive".into());
        }
        if order.kind != OrderType::Limit
            && stop_limit.is_none()
            && order.time_in_force == Some(TimeInForce::PostOnly)
        {
            return Err("KuCoin post-only requires a limit order".into());
        }
        if order.take_profit.is_some()
            && order.stop_loss.is_some()
            && order.tp_trigger_type.unwrap_or(StopTriggerType::LastPrice)
                != order.sl_trigger_type.unwrap_or(StopTriggerType::LastPrice)
        {
            return Err("KuCoin attached TP/SL must use the same trigger source".into());
        }
    }
    Ok(())
}
/// KuCoin cancels a fired stop larger than what is left of the position, whole, and the position stays
/// open (TEAL-1543). One sent as `closeOrder` has no size and closes what is open when it fires.
fn mark_whole(store: &safe_cex_engine::Store, orders: &mut [PlaceOrderOpts]) {
    for order in orders.iter_mut().filter(|order| advanced(order.kind)) {
        // A stop is sent reduce-only unless it was told otherwise.
        order.reduce_only.get_or_insert(true);
    }
    // A position that may be gone makes no stop a whole one: without a size it could close another.
    if store.loaded().positions_stale {
        return;
    }
    whole_stop::mark_whole(store, orders, &|_| false);
}
fn trigger(value: Option<StopTriggerType>) -> &'static str {
    match value {
        Some(StopTriggerType::MarkPrice) => "MP",
        Some(StopTriggerType::IndexPrice) => "IP",
        _ => "TP",
    }
}
fn post(path: &str, body: String, call: Call) -> Step {
    Step {
        receipt: None,
        side_stop: None,
        method: Method::Post,
        path: path.into(),
        body: Some(body),
        call,
    }
}
fn created_order<'a>(data: Option<&'a serde_json::value::RawValue>) -> Result<&'a str, String> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Created<'a> {
        order_id: &'a str,
    }
    let created: Created<'a> =
        serde_json::from_str(data.ok_or("Missing KuCoin order result")?.get())
            .map_err(|_| "Missing KuCoin order id")?;
    if created.order_id.is_empty() {
        return Err("Missing KuCoin order id".into());
    }
    Ok(created.order_id)
}
fn cancel(id: &str, symbol: &str) -> Step {
    Step {
        receipt: None,
        side_stop: None,
        method: Method::Delete,
        path: if symbol.is_empty() {
            format!("/api/v1/orders/{}", encode(id))
        } else {
            format!("/api/v1/orders/{}?symbol={}", encode(id), encode(symbol))
        },
        body: None,
        call: Call::Cancel {
            id: id.into(),
            fallback: false,
        },
    }
}
fn order_path(id: &str, symbol: &str) -> String {
    format!("/api/v1/orders/{}?symbol={}", encode(id), encode(symbol))
}
fn confirm_cancel(replacement: Replacement, symbol: &str) -> Step {
    Step {
        receipt: None,
        side_stop: None,
        method: Method::Get,
        path: order_path(&replacement.id, symbol),
        body: None,
        call: Call::ConfirmCancel(Box::new(replacement)),
    }
}
/// The contract's open stops, read once an edit finds its old stop cancelled by somebody else.
fn open_stops(replacement: Replacement, symbol: &str) -> Step {
    Step {
        path: format!(
            "/api/v1/stopOrders?status=active&symbol={}&currentPage=1&pageSize=100",
            encode(symbol)
        ),
        ..confirm_cancel(replacement, symbol)
    }
}
/// KuCoin Futures' live limit-price band for one amend's limit replacement (TEAL-242).
/// The contract row's `buyLimit`/`sellLimit` are the exact edges KuCoin enforces: live, a
/// buy past `buyLimit` drew 300011 "Order price cannot be higher than 3.6." at `buyLimit` 3.6.
#[derive(Clone)]
pub(crate) struct Band {
    symbol: String,
    market: String,
    side: OrderSide,
    price: f64,
    tick: f64,
}
impl Band {
    /// The band for a limit replacement; other kinds are not checked.
    pub(crate) fn of(cx: &Cx<'_, Pending>, opts: &PlaceOrderOpts) -> Option<Self> {
        if opts.kind != OrderType::Limit {
            return None;
        }
        let market = cx.store.market(&opts.symbol)?;
        Some(Self {
            symbol: opts.symbol.clone(),
            market: market.id.clone(),
            side: opts.side,
            price: num::adjust(opts.price?, market.precision.price),
            tick: market.precision.price,
        })
    }
    pub(crate) fn path(&self) -> String {
        format!("/api/v1/contracts/{}", encode(&self.market))
    }
    /// Past the edge, or unreadable, the amend is refused before its cancel.
    pub(crate) fn check(&self, status: u16, body: &str) -> Result<(), String> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Limits<'a> {
            #[serde(default)]
            symbol: &'a str,
            buy_limit: Option<Number>,
            sell_limit: Option<Number>,
        }
        let limits = serde_json::from_str::<Envelope<'_>>(body)
            .ok()
            .filter(|row| (200..300).contains(&status) && row.code == "200000")
            .and_then(|row| serde_json::from_str::<Limits<'_>>(row.data?.get()).ok())
            .filter(|limits| limits.symbol == self.market);
        let edge = limits.and_then(|limits| match self.side {
            OrderSide::Buy => limits.buy_limit,
            OrderSide::Sell => limits.sell_limit,
        });
        let Some(edge) = edge.map(Number::get).filter(|edge| positive(*edge)) else {
            return Err(self.unreadable());
        };
        // Both are tick prices: half a tick absorbs f64 error and nothing else.
        let (breached, kind, name) = match self.side {
            OrderSide::Buy => (
                self.price - edge > self.tick / 2.0,
                "buy",
                "maximum buying price",
            ),
            OrderSide::Sell => (
                edge - self.price > self.tick / 2.0,
                "sell",
                "minimum selling price",
            ),
        };
        if breached {
            return Err(format!(
                "Your {} order was not changed: a {kind} limit at {} is past KuCoin's {name} of {}",
                self.symbol,
                num::format(self.price),
                num::format(edge),
            ));
        }
        Ok(())
    }
    pub(crate) fn unreadable(&self) -> String {
        format!(
            "Your {} order was not changed: KuCoin's price limits couldn't be read. Try again.",
            self.symbol
        )
    }
}
fn band_read(band: Band) -> Step {
    Step {
        receipt: None,
        side_stop: None,
        method: Method::Get,
        path: band.path(),
        body: None,
        call: Call::BandRead(band),
    }
}
fn json<T: Serialize>(value: &T) -> String {
    serde_json::to_string(value).expect("typed KuCoin request")
}

impl Kucoin {
    fn format_placement(
        &mut self,
        cx: &Cx<'_, Pending>,
        order: &PlaceOrderOpts,
        stop_limit: Option<f64>,
    ) -> Result<Step, String> {
        let market = cx
            .store
            .market(&order.symbol)
            .ok_or_else(|| format!("Market not found: {}", order.symbol))?;
        let setting = cx
            .store
            .setting(&order.symbol)
            .ok_or("KuCoin account settings unavailable")?;
        for price in [
            (order.kind == OrderType::Limit || stop_limit.is_some())
                .then_some(stop_limit.or(order.price))
                .flatten(),
            advanced(order.kind)
                .then_some(order.trigger_price.or(order.price))
                .flatten(),
            order.stop_loss,
            order.take_profit,
        ]
        .into_iter()
        .flatten()
        {
            if !positive(num::adjust(price, market.precision.price)) {
                return Err("KuCoin price rounds below the market tick".into());
            }
        }
        // TS: packages/safe-cex/src/__tests__/reference/kucoin/kucoin.exchange.ts:881-925.
        // Send one normalized payload; the venue enforces its maximum size.
        let amount = num::adjust(order.amount, market.precision.amount);
        if order.amount > 0.0 && (!positive(amount) || amount < market.limits.amount.min) {
            return Err("KuCoin native lots are outside market limits".into());
        }
        let is_stop = advanced(order.kind);
        // Only native edit metadata selects stop-limit: app placements commonly
        // repeat their trigger in both public price fields.
        let limit = order.kind == OrderType::Limit || stop_limit.is_some();
        let close = is_stop && order.amount == 0.0;
        let reduce = order.reduce_only.unwrap_or(is_stop);
        let closing = reduce || is_stop;
        let long = (order.side == OrderSide::Buy) != closing;
        let margin = setting
            .margin_type
            .ok_or("KuCoin margin mode unavailable")?;
        let leverage = if margin == MarginType::Isolated {
            cx.store
                .positions()
                .iter()
                .find(|p| {
                    p.symbol == order.symbol
                        && p.side
                            == if long {
                                PositionSide::Long
                            } else {
                                PositionSide::Short
                            }
                        && p.margin_type == Some(MarginType::Isolated)
                })
                .map(|p| p.leverage)
                .filter(|n| positive(*n))
                .unwrap_or(setting.leverage)
        } else {
            setting.leverage
        };
        let price = |n: f64| num::format(num::adjust(n, market.precision.price));
        let (up, down) = if order.side == OrderSide::Buy {
            (order.take_profit, order.stop_loss)
        } else {
            (order.stop_loss, order.take_profit)
        };
        let has_attached = up.is_some() || down.is_some();
        let oid = match &order.client_order_id {
            Some(id) => id.clone(),
            None => {
                let id = safe_cex_crypto::uuid::uuid_with_entropy(|bytes| cx.fill_entropy(bytes))?;
                match has_attached || is_stop && reduce && !close {
                    true => format!("{}{id}", fit_stops::MARK),
                    false => id,
                }
            }
        };
        let payload = Placement {
            symbol: market.id.clone(),
            kind: if limit { "limit" } else { "market" },
            side: if order.side == OrderSide::Buy {
                "buy"
            } else {
                "sell"
            },
            client_oid: oid,
            price: limit.then(|| price(stop_limit.or(order.price).unwrap())),
            size: (!close && order.amount > 0.0).then(|| num::format(amount)),
            leverage: (!is_stop).then_some(leverage.max(1.0)),
            reduce_only: reduce,
            margin_mode: match margin {
                MarginType::Cross => "CROSS",
                MarginType::Isolated => "ISOLATED",
            },
            position_side: cx
                .store
                .hedged()
                .then_some(if long { "LONG" } else { "SHORT" }),
            time_in_force: limit.then_some(match order.time_in_force {
                Some(TimeInForce::ImmediateOrCancel) => "IOC",
                Some(TimeInForce::FillOrKill) => "FOK",
                _ => "GTC",
            }),
            post_only: (order.time_in_force == Some(TimeInForce::PostOnly)).then_some(true),
            close_order: close.then_some(true),
            stop: is_stop.then_some(match (order.kind, order.side) {
                (OrderType::StopLoss, OrderSide::Buy)
                | (OrderType::TakeProfit, OrderSide::Sell) => "up",
                _ => "down",
            }),
            stop_price: is_stop.then(|| price(order.trigger_price.or(order.price).unwrap())),
            stop_price_type: if is_stop {
                Some(trigger(if order.kind == OrderType::StopLoss {
                    order.sl_trigger_type.or(order.trigger_type)
                } else {
                    order.tp_trigger_type.or(order.trigger_type)
                }))
            } else if has_attached {
                Some(trigger(order.tp_trigger_type.or(order.sl_trigger_type)))
            } else {
                None
            },
            trigger_stop_up_price: up.map(price),
            trigger_stop_down_price: down.map(price),
        };
        let receipt = OrderIdentityReceipt {
            symbol: order.symbol.clone(),
            kind: OrderIdentityKind::ClientOrderId,
            identity: payload.client_oid.clone(),
        };
        if !is_stop {
            self.account_placement_sent(crate::account::Undecided {
                client_order_id: payload.client_oid.clone(),
                market: !limit,
                reduce_only: reduce,
                post_only: payload.post_only == Some(true),
            });
        }
        let side_stop = close
            .then(|| Self::side_stop(cx.store, order, &payload.client_oid))
            .flatten();
        let mut step = post(
            if has_attached {
                "/api/v1/st-orders"
            } else {
                "/api/v1/orders"
            },
            json(&payload),
            Call::Place,
        );
        step.receipt = Some(receipt);
        step.side_stop = side_stop;
        Ok(step)
    }

    fn replacement(
        &self,
        cx: &Cx<'_, Pending>,
        id: &str,
        price: Option<f64>,
        amount: Option<f64>,
    ) -> Result<(Order, PlaceOrderOpts), String> {
        let order = cx
            .store
            .order(id)
            .ok_or_else(|| format!("Order not found: {id}"))?;
        let parent_id = id.split("__").next().unwrap();
        let parent = cx.store.order(parent_id).unwrap_or(order);
        if id.contains("__") && parent.id == order.id {
            return Err("KuCoin attached stop parent unavailable".into());
        }
        if !self.account_order_complete(&parent.id) {
            return Err("KuCoin order metadata unavailable; wait for reconciliation".into());
        }
        let market = cx
            .store
            .market(&parent.symbol)
            .ok_or("KuCoin order market unavailable")?;
        let placement = self.account_placement(parent_id);
        let mut sl = parent
            .stop_loss
            .or(placement.and_then(|order| order.stop_loss));
        let mut tp = parent
            .take_profit
            .or(placement.and_then(|order| order.take_profit));
        let mut sl_trigger = parent
            .trigger_type
            .or(placement.and_then(|order| order.trigger_type));
        let mut tp_trigger = sl_trigger;
        for related in cx
            .store
            .orders()
            .iter()
            .filter(|o| o.id.starts_with(&format!("{parent_id}__")))
        {
            if related.id.ends_with("__stop_loss") {
                sl = Some(related.price);
                sl_trigger = related.trigger_type;
            }
            if related.id.ends_with("__take_profit") {
                tp = Some(related.price);
                tp_trigger = related.trigger_type;
            }
        }
        // KuCoin marks a limit entry that carries a stop or take profit, but shows neither (TEAL-1560).
        if parent.kind == OrderType::Limit
            && parent.trigger_type.is_some()
            && sl.is_none()
            && tp.is_none()
        {
            return Err(
                "KuCoin does not show the stop loss or take profit of this order, and an edit would \
                 remove them. Cancel the order and place it again with them."
                    .into(),
            );
        }
        let virtual_stop = id.ends_with("__stop_loss") || id.ends_with("__take_profit");
        if id.ends_with("__stop_loss") {
            sl = price.or(sl);
        }
        if id.ends_with("__take_profit") {
            tp = price.or(tp);
        }
        if virtual_stop && amount.is_some() {
            return Err("KuCoin attached stop size is controlled by its parent".into());
        }
        let stop_limit = native_stop_limit(parent);
        if parent.close == Some(true) && amount.is_some() && stop_limit.is_some() {
            return Err("KuCoin full-position stop-limit size is controlled by closeOrder".into());
        }
        let native = parent
            .extra
            .as_ref()
            .and_then(|e| e.remaining_native)
            .unwrap_or(parent.remaining / market.contract_size.unwrap_or(1.0));
        if !positive(native) && parent.close != Some(true) {
            return Err("KuCoin replacement has no remaining native lots".into());
        }
        let mut opts = PlaceOrderOpts {
            symbol: parent.symbol.clone(),
            kind: parent.kind,
            side: parent.side,
            amount: if parent.close == Some(true) && amount.is_none() {
                0.0
            } else if virtual_stop {
                native
            } else {
                amount
                    .map(|total| {
                        safe_cex_engine::num::left_of_total(
                            total,
                            parent.filled / market.contract_size.unwrap_or(1.0),
                        )
                    })
                    .transpose()?
                    .unwrap_or(native)
            },
            price: if virtual_stop {
                Some(parent.price)
            } else {
                price.or(Some(parent.price))
            },
            trigger_price: None,
            max_slippage_pct: None,
            stp_mode: None,
            bybit_bbo: None,
            bybit_slippage_tolerance_ticks: None,
            implied_volatility: None,
            stop_loss: sl,
            take_profit: tp,
            reduce_only: Some(parent.reduce_only),
            time_in_force: parent.time_in_force,
            trigger_type: parent.trigger_type,
            tp_trigger_type: tp_trigger,
            sl_trigger_type: sl_trigger,
            client_order_id: None,
            // A size given to a stop that closes the whole position makes it an ordinary one.
            close: parent.close.filter(|_| amount.is_none()),
            attached_stop_scope: None,
            replaces_order_id: None,
        };
        preflight_native(std::slice::from_ref(&opts), stop_limit)?;
        if amount.is_some() && stop_limit.is_none() {
            mark_whole(cx.store, std::slice::from_mut(&mut opts));
        }
        Ok((parent.clone(), opts))
    }

    /// For a stop, take-profit or trigger edit: the final pre-cancel check and
    /// the original's exact put-back (`opts` is the edited replacement).
    fn stop_protect(
        &mut self,
        cx: &Cx<'_, Pending>,
        id: &str,
        parent: &Order,
        opts: &PlaceOrderOpts,
    ) -> Result<Option<Box<StopProtect>>, String> {
        let order = cx
            .store
            .order(id)
            .ok_or_else(|| format!("Order not found: {id}"))?
            .clone();
        let leg = order.id != parent.id;
        if !leg
            && !matches!(
                order.kind,
                OrderType::StopLoss | OrderType::TakeProfit | OrderType::Conditional
            )
        {
            return Ok(None);
        }
        let market = cx
            .store
            .market(&parent.symbol)
            .ok_or("KuCoin order market unavailable")?;
        let trigger = if leg {
            if order.kind == OrderType::TakeProfit {
                opts.take_profit
            } else {
                opts.stop_loss
            }
        } else {
            opts.trigger_price.or(opts.price)
        }
        .map(|p| num::adjust(p, market.precision.price))
        .ok_or("KuCoin amendment has no trigger")?;
        let stops = matches!(order.kind, OrderType::StopLoss | OrderType::Conditional);
        // A leg acts only once its entry fills; a standalone stop acts at once.
        let live = !leg || parent.filled > 0.0;
        let below = live.then_some(stops == (order.side == OrderSide::Sell));
        let closes =
            (!leg && (opts.reduce_only == Some(true) || opts.close == Some(true))).then(|| {
                if order.side == OrderSide::Sell {
                    PositionSide::Long
                } else {
                    PositionSide::Short
                }
            });
        // The source the replacement is sent with (format_placement's
        // stopPriceType), so the veto checks the price KuCoin triggers on.
        let source = if leg {
            // st-orders has one shared stopPriceType for both attached legs.
            opts.tp_trigger_type.or(opts.sl_trigger_type)
        } else if order.kind == OrderType::StopLoss {
            opts.sl_trigger_type.or(opts.trigger_type)
        } else {
            opts.tp_trigger_type.or(opts.trigger_type)
        };
        let guard = StopGuard {
            order: order.clone(),
            parent: leg.then(|| parent.clone()),
            trigger,
            reference: source.unwrap_or(StopTriggerType::LastPrice),
            below,
            closes,
            fitted: opts
                .client_order_id
                .as_ref()
                .is_some_and(|client| client.starts_with(fit_stops::FITTED)),
        };
        guard
            .validate(cx.store, cx.now)
            .map_err(|error| error.message)?;
        let (_, original) = self.replacement(cx, id, None, None)?;
        let mut restore = self.format_placement(cx, &original, native_stop_limit(parent))?;
        restore.call = Call::Place;
        Ok(Some(Box::new(StopProtect {
            guard,
            original_trigger: num::adjust(order.price, market.precision.price),
            restore,
            restorable: parent.filled == 0.0,
        })))
    }

    fn plan_trading(
        &mut self,
        cx: &Cx<'_, Pending>,
        input: Command,
    ) -> Result<VecDeque<Step>, String> {
        let mut steps = VecDeque::new();
        match input {
            Command::PlaceOrders { mut orders, .. } => {
                preflight(&orders)?;
                mark_whole(cx.store, &mut orders);
                for order in &orders {
                    let alone = orders.iter().filter(|o| o.symbol == order.symbol).count() == 1;
                    if alone && let Some(parts) = self.entry_steps(cx, order)? {
                        steps.extend(parts);
                    } else {
                        steps.push_back(self.format_placement(cx, order, None)?);
                    }
                }
            }
            Command::AmendOrder {
                id, price, amount, ..
            } => {
                let (parent, opts) = self.replacement(cx, &id, price, amount)?;
                let stop_limit = native_stop_limit(&parent);
                self.format_placement(cx, &opts, stop_limit)?;
                if protective::guarded(cx.store, &id) {
                    return Err(
                        "KuCoin protection changed while preparing the edit; retry it".into(),
                    );
                }
                let amended = cx
                    .store
                    .order(&id)
                    .map(|o| (o.side, o.kind))
                    .ok_or_else(|| format!("Order not found: {id}"))?;
                // No native futures amend: a replacement refused after the cancel loses the order.
                if let Some(band) = Band::of(cx, &opts) {
                    steps.push_back(band_read(band));
                }
                steps.push_back(cancel(&parent.id, &api_symbol(cx.store, &parent.symbol)));
                let filled = parent
                    .extra
                    .as_ref()
                    .and_then(|extra| extra.filled_in_placement_units)
                    .unwrap_or(
                        parent.filled / crate::account::contract_size(cx.store, &parent.symbol),
                    );
                steps.push_back(confirm_cancel(
                    Replacement {
                        amended,
                        id: parent.id,
                        options: opts,
                        stop_limit,
                        filled,
                        polls: 0,
                        read_retries: 0,
                    },
                    &api_symbol(cx.store, &parent.symbol),
                ));
            }
            Command::CancelOrders { ids, .. } => {
                let mut seen = HashSet::new();
                for id in ids {
                    let parent = id.split("__").next().unwrap();
                    if !seen.insert(parent.to_owned()) {
                        continue;
                    }
                    if parent.is_empty() {
                        return Err(
                            "KuCoin cancellation requires a nonempty native order ID".into()
                        );
                    }
                    let symbol = cx
                        .store
                        .order(&id)
                        .or_else(|| cx.store.order(parent))
                        .map(|order| api_symbol(cx.store, &order.symbol))
                        .unwrap_or_default();
                    steps.push_back(cancel(parent, &symbol));
                }
            }
            Command::CancelSymbolOrders { symbol, .. } => {
                steps.push_back(Step {
                    receipt: None,
                    side_stop: None,
                    method: Method::Delete,
                    path: if symbol.is_empty() {
                        "/api/v3/orders".into()
                    } else {
                        format!(
                            "/api/v3/orders?symbol={}",
                            encode(&api_symbol(cx.store, &symbol))
                        )
                    },
                    body: None,
                    call: Call::Write,
                });
                // The order endpoint leaves untriggered stops, which can still fire.
                steps.push_back(Step {
                    receipt: None,
                    side_stop: None,
                    method: Method::Delete,
                    path: if symbol.is_empty() {
                        "/api/v1/stopOrders".into()
                    } else {
                        format!(
                            "/api/v1/stopOrders?symbol={}",
                            encode(&api_symbol(cx.store, &symbol))
                        )
                    },
                    body: None,
                    call: Call::Write,
                });
            }
            Command::SetLeverage {
                symbol, leverage, ..
            } => {
                let market = cx
                    .store
                    .market(&symbol)
                    .ok_or("KuCoin market unavailable")?;
                if !positive(leverage) {
                    return Err("KuCoin leverage must be positive".into());
                }
                if cx.store.setting(&symbol).and_then(|s| s.margin_type) != Some(MarginType::Cross)
                {
                    return Err("KuCoin only exposes cross-margin leverage changes".into());
                }
                let leverage = num::clamp_leverage(
                    leverage,
                    market.limits.leverage.min,
                    market.limits.leverage.max,
                )?;
                #[derive(Serialize)]
                struct Body<'a> {
                    symbol: &'a str,
                    leverage: String,
                }
                steps.push_back(post(
                    "/api/v2/changeCrossUserLeverage",
                    json(&Body {
                        symbol: &market.id,
                        leverage: num::format(leverage),
                    }),
                    Call::Leverage { symbol, leverage },
                ));
            }
            Command::SetMarginType {
                symbol, isolated, ..
            } => {
                if symbol.is_empty() {
                    return Err("Symbol is required".into());
                }
                let market = cx
                    .store
                    .market(&symbol)
                    .ok_or("KuCoin market unavailable")?;
                #[derive(Serialize)]
                #[serde(rename_all = "camelCase")]
                struct Body<'a> {
                    symbol: &'a str,
                    margin_mode: &'a str,
                }
                steps.push_back(post(
                    "/api/v2/position/changeMarginMode",
                    json(&Body {
                        symbol: &market.id,
                        margin_mode: if isolated { "ISOLATED" } else { "CROSS" },
                    }),
                    Call::Margin { symbol, isolated },
                ));
            }
            Command::SetPositionMode { hedged, .. } => steps.push_back(Step {
                receipt: None,
                side_stop: None,
                method: Method::Get,
                path: "/api/v1/positions".into(),
                body: None,
                call: Call::CheckMode { hedged },
            }),
            _ => return Err("Unsupported KuCoin trading command".into()),
        }
        Ok(steps)
    }

    pub(crate) fn trading_command(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        id: CommandId,
        input: Command,
    ) {
        let fits = match &input {
            Command::CoverFilledPart { id, .. } => Some(self.fit_asked(cx.store, cx.now, id)),
            _ => None,
        };
        if fits == Some(Ok(())) || protective::handles(cx.store, &input) {
            self.protective_command(cx, id, input);
            return;
        }
        let validation = match &input {
            Command::PlaceOrders { orders, .. } => preflight(orders),
            Command::AmendOrder {
                id, price, amount, ..
            } => self.replacement(cx, id, *price, *amount).map(|_| ()),
            _ => fits.unwrap_or(Ok(())),
        };
        if let Err(error) = validation {
            let Ok(context) = cx.admit_http_command(crate::local_mutation_command_policy()) else {
                return;
            };
            let _ = cx.fail_context(&context, not_sent(error));
            return;
        }
        if self.credentials.is_none() {
            let Ok(context) = cx.admit_http_command(crate::local_mutation_command_policy()) else {
                return;
            };
            let _ = cx.fail_context(
                &context,
                not_sent("KuCoin credentials are required").kind(ErrorKind::AuthInvalid),
            );
            return;
        }
        self.trading.jobs.insert(
            id,
            Job {
                keep_going: matches!(&input, Command::CancelOrders { .. }),
                input: Some(input),
                steps: VecDeque::new(),
                ids: vec![],
                deadline: cx.now + 10_000.0,
                error: None,
                metadata_started: HashSet::new(),
                effective: false,
                request_id: None,
                unknown_source: None,
                sent: None,
            },
        );
        self.trading.queue.push_back(id);
        self.drive_trading(cx);
    }

    fn metadata_symbols(&self, cx: &Cx<'_, Pending>, command: &Command) -> Vec<String> {
        match command {
            Command::PlaceOrders { orders, .. } => {
                orders.iter().map(|o| o.symbol.clone()).collect()
            }
            Command::AmendOrder { id, .. } => cx
                .store
                .order(id)
                .map(|o| vec![o.symbol.clone()])
                .unwrap_or_default(),
            Command::SetLeverage { symbol, .. } => vec![symbol.clone()],
            _ => vec![],
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn metadata_refused(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        symbol: Option<&str>,
        error: &VenueError,
    ) {
        for job in self.trading.jobs.values_mut().filter(|job| {
            job.input.is_some()
                && !job.metadata_started.is_empty()
                && symbol.is_none_or(|symbol| job.metadata_started.contains(symbol))
        }) {
            job.input = None;
            job.steps.clear();
            job.record(error.clone());
        }
        self.protective_metadata_refused(cx, symbol, error);
        self.trading.metadata_refusals = true;
    }
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn finish_metadata_refusals(&mut self, cx: &mut Cx<'_, Pending>) {
        if std::mem::take(&mut self.trading.metadata_refusals) {
            self.finish_protective_metadata_refusals(cx);
            self.drive_trading(cx);
        }
    }
    fn drive_trading(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.trading.active {
            return;
        }
        while let Some(command) = self.trading.queue.pop_front() {
            let Some(job) = self.trading.jobs.get(&command) else {
                continue;
            };
            if self.trading.timer.is_some() && (job.input.is_some() || !job.steps.is_empty()) {
                self.trading.queue.push_front(command);
                return;
            }
            if let Some(input) = &job.input {
                let symbols = self.metadata_symbols(cx, input);
                let waiting: HashSet<_> = symbols
                    .into_iter()
                    .filter(|s| !self.account_metadata_ready(cx, s))
                    .collect();
                if !waiting.is_empty() && cx.now < job.deadline {
                    for symbol in waiting {
                        if self
                            .trading
                            .jobs
                            .get_mut(&command)
                            .unwrap()
                            .metadata_started
                            .insert(symbol.clone())
                        {
                            self.account_metadata(cx, &symbol);
                        }
                    }
                    self.trading.queue.push_front(command);
                    self.trading.timer = Some(cx.set_timer(20.0));
                    return;
                }
                let input = self
                    .trading
                    .jobs
                    .get_mut(&command)
                    .unwrap()
                    .input
                    .take()
                    .unwrap();
                let plan = if waiting.is_empty() {
                    self.plan_trading(cx, input)
                } else {
                    Err("KuCoin account metadata unavailable".into())
                };
                let job = self.trading.jobs.get_mut(&command).unwrap();
                match plan {
                    Ok(steps) => job.steps = steps,
                    Err(error) => job.error = Some(not_sent(error)),
                }
            }
            let job = self.trading.jobs.get_mut(&command).unwrap();
            if let Some(step) = job.steps.pop_front() {
                self.trading.active = true;
                self.send_trade(
                    cx,
                    Request {
                        command,
                        step,
                        retried: false,
                        resends: None,
                        position_open: false,
                        position_invalid: false,
                    },
                );
                return;
            }
            let job = self.trading.jobs.remove(&command).unwrap();
            match job.error {
                None => cx.done(command, json(&job.ids)),
                Some(mut error) => {
                    if (job.effective || !job.ids.is_empty())
                        && matches!(error.outcome, Some(Outcome::Rejected | Outcome::NotSent))
                    {
                        error.outcome = None;
                    }
                    if error.outcome == Some(Outcome::Unknown)
                        && let Some(source) = job.unknown_source
                    {
                        source.emit(cx, command, &error, job.ids.iter().map(String::as_str));
                    }
                    cx.fail(command, error);
                }
            }
        }
    }

    pub(crate) fn trading_request_issued(
        &mut self,
        command: CommandId,
        request: safe_cex_engine::RequestId,
    ) {
        if let Some(job) = self.trading.jobs.get_mut(&command) {
            job.request_id = Some(request);
        }
    }

    pub(crate) fn trading_sign_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        error: VenueError,
    ) {
        let error = self.unsent_resend(&request, error);
        let Some(job) = self.trading.jobs.get_mut(&request.command) else {
            return;
        };
        if request.step.call.of_entry() {
            let delay = self.entry_step_failed(cx, &request, 0, error);
            self.step_over(cx, request.command, delay);
            return;
        }
        cx.command_error(request.command, &error.message);
        job.record(error);
        if !job.keep_going {
            job.steps.clear();
        }
        self.trading.active = false;
        self.trading.queue.push_front(request.command);
        self.trading.timer = Some(cx.set_timer(20.0));
    }
    pub(crate) fn trading_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) -> bool {
        if self.trading.timer != Some(timer) {
            return false;
        }
        self.trading.timer = None;
        self.drive_trading(cx);
        true
    }
    fn step_over(&mut self, cx: &mut Cx<'_, Pending>, command: CommandId, delay: f64) {
        self.trading.active = false;
        self.trading.queue.push_front(command);
        self.trading.timer = Some(cx.set_timer(delay));
    }
    fn fail_step(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        status: u16,
        error: VenueError,
    ) {
        cx.command_error(command, &error.message);
        let job = self.trading.jobs.get_mut(&command).unwrap();
        if error.outcome == Some(Outcome::Unknown) && job.unknown_source.is_none() {
            job.unknown_source = job.request_id.map(|request| {
                crate::unknown_outcome::JobSource::Native(crate::unknown_outcome::NativeSource {
                    request_id: request,
                    status: (100..=599).contains(&status).then_some(status),
                })
            });
        }
        job.record(error);
    }
    fn send_trade(&mut self, cx: &mut Cx<'_, Pending>, request: Request) {
        if let Call::PlaceAfterCancel { id, filled, .. } = &request.step.call
            && self.account_order_filled(id) > *filled
        {
            let error = "KuCoin newer fills invalidated cancellation proof";
            let error = self.unsent_resend(&request, not_sent(error));
            cx.command_error(request.command, &error.message);
            let job = self.trading.jobs.get_mut(&request.command).unwrap();
            job.error = Some(error);
            job.steps.clear();
            self.trading.active = false;
            self.trading.queue.push_front(request.command);
            self.trading.timer = Some(cx.set_timer(20.0));
            return;
        }
        if let Err(reason) = self.entry_step_ready(cx, &request) {
            self.trading_sign_failed(cx, request, not_sent(reason));
            return;
        }
        let method = request.step.method;
        let path = request.step.path.clone();
        let body = request.step.body.clone();
        if let Some(receipt) = &request.step.receipt {
            cx.command_progress(request.command, vec![receipt.clone()]);
        }
        self.side_stop_sent(request.step.side_stop.as_ref());
        let command = request.command;
        if matches!(request.step.call, Call::CheckMode { .. }) {
            self.signed_streamed(
                cx,
                method,
                &path,
                body,
                ArrayAt::EnvelopeField("data"),
                Pending::Trade(request),
            );
        } else if let Some(sent) = self.signed(cx, method, &path, body, Pending::Trade(request))
            && let Some(job) = self.trading.jobs.get_mut(&command)
        {
            job.sent = Some(sent);
        }
    }
    /// KuCoin's docs never say 400005 precedes order acceptance, so a resend that
    /// never leaves keeps the released write Unknown, as the engine journal rules.
    /// The job's terminal reports it unless an earlier Unknown owns that report.
    fn unsent_resend(&mut self, request: &Request, mut error: VenueError) -> VenueError {
        let Some((released, status)) = request.resends else {
            return error;
        };
        error.message = safe_cex_engine::error::with_detail(UNCONFIRMED_WRITE, &error.message);
        error.outcome = Some(Outcome::Unknown);
        if let Some(job) = self.trading.jobs.get_mut(&request.command) {
            job.unknown_source
                .get_or_insert(crate::unknown_outcome::JobSource::UnsentResend {
                    released,
                    status,
                });
        }
        error
    }
    pub(crate) fn trading_item(
        &mut self,
        _cx: &mut Cx<'_, Pending>,
        request: &mut Request,
        item: &str,
    ) {
        #[derive(Deserialize)]
        struct PositionRow<'a> {
            #[serde(rename = "currentQty", borrow)]
            quantity: &'a serde_json::value::RawValue,
        }
        let parsed = (|| {
            let position: PositionRow = serde_json::from_str(item).ok()?;
            let text = position.quantity.get();
            let raw = if text.starts_with('"') {
                serde_json::from_str::<&str>(text).ok()?
            } else {
                text
            };
            raw.parse::<f64>().ok().filter(|n| n.is_finite())
        })();
        match parsed {
            Some(quantity) => request.position_open |= quantity != 0.0,
            None => request.position_invalid = true,
        }
    }
    pub(crate) fn trading_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        mut request: Request,
        status: u16,
        body: &str,
    ) {
        let envelope = serde_json::from_str::<Envelope<'_>>(body);
        if let Ok(row) = &envelope
            && row.code == "400005"
            && !request.retried
            && (request.step.method == Method::Get || !matches!(status, 408 | 429 | 500..))
        {
            request.retried = true;
            // A write's resend that never leaves cannot prove the first was refused.
            if request.step.method != Method::Get {
                let released = self
                    .trading
                    .jobs
                    .get(&request.command)
                    .and_then(|job| job.sent);
                request.resends = Some((released, status));
            }
            request.position_open = false;
            request.position_invalid = false;
            self.send_trade(cx, request);
            return;
        }
        if status == 404
            && envelope
                .as_ref()
                .is_ok_and(|row| matches!(row.code, "404" | "404000"))
            && let Call::Cancel {
                id,
                fallback: false,
            } = &request.step.call
        {
            let step = Step {
                receipt: None,
                side_stop: None,
                method: Method::Delete,
                path: format!("/api/v1/stopOrders/{}", encode(id)),
                body: None,
                call: Call::Cancel {
                    id: id.clone(),
                    fallback: true,
                },
            };
            self.send_trade(
                cx,
                Request {
                    command: request.command,
                    step,
                    retried: false,
                    resends: None,
                    position_open: false,
                    position_invalid: false,
                },
            );
            return;
        }
        if let Some(receipt) = &request.step.receipt {
            self.entry_position_moved(&receipt.symbol, cx.now);
        }
        if let Call::BandRead(band) = &request.step.call
            && let Err(message) = band.check(status, body)
        {
            let error = not_sent(message);
            cx.command_error(request.command, &error.message);
            let job = self.trading.jobs.get_mut(&request.command).unwrap();
            job.record(error);
            job.steps.clear();
            self.trading.active = false;
            self.trading.queue.push_front(request.command);
            self.trading.timer = Some(cx.set_timer(20.0));
            return;
        }
        let mut delay = 20.0;
        let result = envelope
            .map_err(|_| format!("Invalid KuCoin response (HTTP {status})"))
            .and_then(|row| {
                if !(200..300).contains(&status) || row.code != "200000" {
                    return Err(format!(
                        "KuCoin API Error {}: {} (HTTP {status})",
                        row.code, row.msg
                    ));
                }
                match request.step.call.clone() {
                    Call::Place | Call::PlaceAfterCancel { .. } => {
                        let id = created_order(row.data)?;
                        if let Some(body) = request.step.body.as_deref() {
                            self.account_placed_order(cx, id, body);
                        }
                        let job = self.trading.jobs.get_mut(&request.command).unwrap();
                        job.ids.push(id.into());
                    }
                    Call::EntryStops {
                        part: entry_stops::Part::Filled { .. },
                        ..
                    } => {
                        let order: FinalOrder<'_> =
                            serde_json::from_str(row.data.ok_or("Missing KuCoin order")?.get())
                                .map_err(|_| "Invalid KuCoin order")?;
                        delay = self.entry_fill_read_back(
                            cx,
                            request.command,
                            &request.step.call,
                            &order,
                        )?;
                    }
                    Call::EntryStops { part, .. } => {
                        let id = created_order(row.data)?;
                        if let Some(body) = request.step.body.as_deref() {
                            self.account_placed_order(cx, id, body);
                        }
                        // The command answers with its entry; its legs are listed as orders of their own.
                        if matches!(part, entry_stops::Part::Entry) {
                            let job = self.trading.jobs.get_mut(&request.command).unwrap();
                            job.ids.push(id.into());
                        }
                        self.entry_step_placed(cx, request.command, &request.step.call, id);
                    }
                    Call::ConfirmCancel(mut replacement) => {
                        let final_order: FinalOrder = serde_json::from_str(
                            row.data.ok_or("Missing KuCoin cancellation proof")?.get(),
                        )
                        .map_err(|_| "Invalid KuCoin cancellation proof")?;
                        if final_order.id != replacement.id {
                            return Err("KuCoin cancellation proof has the wrong order id".into());
                        }
                        let canceled = final_order.is_active != Some(true)
                            && (matches!(final_order.status, "canceled" | "cancelled")
                                || final_order.is_active == Some(false)
                                    && final_order.cancel_exist == Some(true));
                        let filled = final_order
                            .filled()
                            .ok_or("KuCoin cancellation proof missing final fills")?;
                        if filled
                            < replacement
                                .filled
                                .max(self.account_order_filled(&replacement.id))
                        {
                            return Err("KuCoin cancellation proof has stale fills".into());
                        }
                        let fully_filled = final_order.is_active == Some(false)
                            && final_order
                                .size
                                .is_some_and(|n| n.get() > 0.0 && filled >= n.get());
                        if !canceled && !fully_filled {
                            if replacement.polls >= 30 {
                                return Err("KuCoin cancellation could not be confirmed".into());
                            }
                            replacement.polls += 1;
                            replacement.read_retries = 0;
                            let symbol = api_symbol(cx.store, &replacement.options.symbol);
                            self.trading
                                .jobs
                                .get_mut(&request.command)
                                .unwrap()
                                .steps
                                .push_front(confirm_cancel(*replacement, &symbol));
                            delay = 100.0;
                            return Ok(());
                        }
                        let full_position_stop =
                            advanced(replacement.options.kind) && replacement.options.amount == 0.0;
                        if !full_position_stop {
                            replacement.options.amount -= filled - replacement.filled;
                        }
                        self.account_order_terminal(cx, &replacement.id);
                        if full_position_stop && canceled && !fully_filled
                            || !full_position_stop && replacement.options.amount > 0.0
                        {
                            let mut step = self.format_placement(
                                cx,
                                &replacement.options,
                                replacement.stop_limit,
                            )?;
                            step.call = Call::PlaceAfterCancel {
                                id: replacement.id.clone(),
                                filled,
                                symbol: replacement.options.symbol.clone(),
                                amended: replacement.amended,
                            };
                            self.trading
                                .jobs
                                .get_mut(&request.command)
                                .unwrap()
                                .steps
                                .push_front(step);
                        }
                    }
                    Call::Leverage { symbol, leverage } => {
                        self.account_settings_changed();
                        cx.store.update_setting(&symbol, |s| s.leverage = leverage)
                    }
                    Call::Margin { symbol, isolated } => {
                        self.account_settings_changed();
                        cx.store.update_setting(&symbol, |s| {
                            s.margin_type = Some(if isolated {
                                MarginType::Isolated
                            } else {
                                MarginType::Cross
                            });
                            s.leverage = f64::NAN;
                        });
                    }
                    Call::Mode { hedged } => {
                        self.account_settings_changed();
                        self.account.mode_known = true;
                        cx.store.set_hedged(hedged);
                    }
                    Call::CheckMode { hedged } => {
                        if request.position_invalid {
                            return Err("Invalid KuCoin position quantity".into());
                        }
                        if request.position_open {
                            return Err("Cannot update position mode with open positions".into());
                        }
                        #[derive(Serialize)]
                        #[serde(rename_all = "camelCase")]
                        struct Mode {
                            position_mode: &'static str,
                        }
                        self.trading
                            .jobs
                            .get_mut(&request.command)
                            .unwrap()
                            .steps
                            .push_front(post(
                                "/api/v2/position/switchPositionMode",
                                json(&Mode {
                                    position_mode: if hedged { "1" } else { "0" },
                                }),
                                Call::Mode { hedged },
                            ));
                    }
                    _ => {}
                }
                Ok(())
            });
        let read = request.step.method == Method::Get;
        match &result {
            // A leg alone changes nothing that stays: without its entry it is cancelled again.
            Ok(()) if !read && !request.step.call.is_entry_leg() => {
                self.trading
                    .jobs
                    .get_mut(&request.command)
                    .unwrap()
                    .effective = true;
            }
            _ => {}
        }
        if let Err(error) = result {
            let (placing, replacing) = match &request.step.call {
                Call::PlaceAfterCancel {
                    symbol, amended, ..
                } => (true, Some((symbol.clone(), *amended))),
                Call::Place => (true, None),
                _ => (false, None),
            };
            let confirming = request.step.call.confirms_cancel();
            if let Call::ConfirmCancel(mut replacement) = request.step.call.clone()
                && replacement.read_retries < 2
            {
                replacement.read_retries += 1;
                let symbol = api_symbol(cx.store, &replacement.options.symbol);
                self.trading
                    .jobs
                    .get_mut(&request.command)
                    .unwrap()
                    .steps
                    .push_front(confirm_cancel(*replacement, &symbol));
                self.trading.active = false;
                self.trading.queue.push_front(request.command);
                self.trading.timer = Some(cx.set_timer(100.0));
                return;
            }
            let mut error = if read {
                write_failure(status, body, error)
            } else if placing && let Some(refusal) = reduce_only_refusal(status, body) {
                refusal
            } else {
                dispatched_write_failure(status, body, error, FUTURES_RATE_CODES)
            };
            if confirming {
                // The cancel was accepted; only its outcome is unproven. Whether
                // the order still stands is unknown, so nothing replaces it.
                error.outcome = Some(Outcome::Unknown);
                error.message = format!(
                    "{}: the cancel was sent but could not be confirmed, so whether the order still stands is unknown and no replacement was sent. Check Open Orders",
                    error.message
                );
            } else if read {
                // Reads (position check) precede a write that was never sent.
                error.outcome = Some(Outcome::NotSent);
            }
            if request.step.call.of_entry() {
                let delay = self.entry_step_failed(cx, &request, status, error);
                self.step_over(cx, request.command, delay);
                return;
            }
            let job = self.trading.jobs.get_mut(&request.command).unwrap();
            let guarded = replacing.is_some();
            // A 429 may have placed the order: for a guarded stop it is unknown, not refused.
            if guarded && error.kind == Some(ErrorKind::RateLimited) {
                error.outcome = Some(Outcome::Unknown);
            }
            let refused = error.outcome == Some(Outcome::Rejected);
            if let Some((symbol, (side, kind))) = replacing.filter(|_| job.ids.is_empty()) {
                let unknown = !refused;
                let gone = if matches!(kind, OrderType::StopLoss | OrderType::TakeProfit) {
                    safe_cex_engine::error::stop_gone_text(&symbol, side, kind, unknown)
                } else {
                    safe_cex_engine::error::order_gone_text(&symbol, unknown)
                };
                error.message = if refused {
                    format!(
                        "Your {symbol} stop was removed: its replacement was refused, please re-place it ({gone}: {})",
                        error.message
                    )
                } else {
                    safe_cex_engine::error::with_detail(&gone, &error.message)
                };
            }
            self.fail_step(cx, request.command, status, error);
            let job = self.trading.jobs.get_mut(&request.command).unwrap();
            if !job.keep_going {
                job.steps.clear();
            }
        }
        self.step_over(cx, request.command, delay);
    }
}

#[cfg(test)]
mod typed_refusal_tests {
    use super::*;
    #[test]
    fn captured_no_position_refusal_is_typed() {
        let response = safe_cex_engine::Response {
            status: 200,
            headers: "",
            body: r#"{"code":"300009","msg":"No open positions to close."}"#,
        };
        let error = reduce_only_refusal(response.status, response.body).unwrap();
        assert_eq!(
            serde_json::to_value(error).unwrap()["causeCode"],
            "REDUCE_ONLY_NO_POSITION"
        );
    }
}
