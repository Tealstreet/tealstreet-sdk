//! FIFO commands; all placement reads and validation precede the first write.
use crate::{
    Pending, Woo, native,
    wire::{Envelope, id, number, optional_number},
};
use safe_cex_engine::model::*;
use safe_cex_engine::text::JoinWith;
use safe_cex_engine::write_plan::LegRole;
use safe_cex_engine::{
    Command, CommandId, Cx, ErrorKind, Method, Outcome, Response, TimerId, VenueError, num,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};

mod cascade;
mod swap;

#[derive(Clone)]
enum Accepted {
    /// Reporting only: a bracketed order's entry lots carry `Entry` (AGT-214).
    /// A single-lot bracket's entry also carries its link stem (TEAL-182).
    Regular(Option<OrderIdentityReceipt>, Option<LegRole>, Option<u64>),
    /// Reporting only: an entry's positional TP/SL carries its part in the split (AGT-214).
    Algo(Option<LegRole>),
    Ids(Vec<String>),
    /// A trailing stop's in-place edit: only WOO's `EDIT_SENT` proves it (TEAL-249).
    TrailingEdit(String),
    CancelAll,
    Leverage {
        symbol: String,
        leverage: f64,
        revision: u64,
    },
    Mode {
        hedged: bool,
        revision: u64,
    },
}
#[derive(Clone)]
enum Step {
    Touch {
        symbol: String,
        side: OrderSide,
    },
    Build(Vec<PlaceOrderOpts>),
    Write {
        method: Method,
        path: String,
        params: Vec<(String, String)>,
        body: Option<String>,
        accepted: Accepted,
    },
    Leverage {
        symbol: String,
        expected: Option<f64>,
        revision: u64,
        attempt: u8,
    },
    Mode {
        hedged: bool,
        revision: u64,
        attempt: u8,
        unconfirmed_write: Option<Box<VenueError>>,
    },
    /// A read or leg cancel following an unfilled linked entry's cancel (TEAL-182).
    Cascade(cascade::Call),
    /// A trailing stop's fresh read before its price edit (TEAL-249).
    TrailingRead(Box<TrailingRead>),
    /// One leg joining or leaving a side's whole-position algo.
    Swap(Box<swap::Swap>),
}
#[derive(Clone)]
struct TrailingRead {
    id: String,
    root: String,
    symbol: String,
    side: OrderSide,
    price: f64,
    tick: f64,
}
pub struct Request {
    command: CommandId,
    step: Step,
}
impl Request {
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn budget_write_owned(&self) -> bool {
        !matches!(self.step, Step::Leverage { expected: None, .. })
    }
    pub(super) fn command(&self) -> CommandId {
        self.command
    }
}
struct Job {
    command: CommandId,
    root: Option<safe_cex_engine::request_context::Context>,
    steps: VecDeque<Step>,
    ids: Vec<String>,
    touches: HashMap<(String, OrderSide), f64>,
    errors: Vec<VenueError>,
    /// A write took effect, so a later failure cannot mean nothing happened.
    effective: bool,
    /// A write took effect and the account read it owes waits for the last one.
    unread: bool,
    split_report: Option<crate::split_report::SplitReport>,
    telemetry_write: Option<(safe_cex_engine::RequestId, Option<u16>)>,
    telemetry_unknown: Option<(safe_cex_engine::RequestId, Option<u16>)>,
    /// The cascade call in flight, which a lost answer names (TEAL-200).
    cascade_request: Option<safe_cex_engine::RequestId>,
    /// What the entry-cancel cascade left open, and whether a call was lost.
    notes: Vec<(String, bool)>,
    /// The only order this cancel names.
    cancels: Option<String>,
}

impl Job {
    /// The order itself was cancelled, so `error` is about what its cascade left open.
    fn beside_cancel(&self, mut error: VenueError) -> VenueError {
        use safe_cex_engine::write_plan::{
            AppliedEffect, Element, ElementOutcome, ElementOutcomes, ElementResult,
        };
        if let Some(id) =
            (self.cancels.as_ref()).filter(|_| self.effective && !self.notes.is_empty())
        {
            error.elements = Some(Box::new(ElementOutcomes(vec![ElementOutcome {
                element: Element {
                    index: 0,
                    client_order_id: None,
                    role: None,
                },
                result: ElementResult::Applied {
                    effect: AppliedEffect::Cancel,
                    target_order_id: Some(id.clone()),
                    position_key: None,
                },
            }])));
        }
        error
    }
    fn unknown_event(&self, now: f64, error: &VenueError) -> Option<safe_cex_engine::LogEvent> {
        let (request, status) = self.telemetry_unknown.or(self.telemetry_write)?;
        (error.outcome == Some(Outcome::Unknown)).then(|| {
            crate::unknown_outcome::event(&safe_cex_engine::EngineUnknownOutcome {
                now,
                command: self.command,
                request,
                status,
                error,
            })
        })
    }
}

fn emit_unknown(cx: &mut Cx<'_, Pending>, event: Option<safe_cex_engine::LogEvent>) {
    if let Some(event) = event {
        cx.event(event.level, event.code, event.message, event.fields);
    }
}
#[derive(Default)]
pub struct Trading {
    queue: VecDeque<Job>,
    active: Option<Job>,
    waiting: bool,
    timer: Option<TimerId>,
    next_write: f64,
    next_algo: f64,
    /// Bracket link stems this client placed, by native entry ID, so a row that
    /// arrives without its client ID still cascades. Dropped once terminal.
    links: HashMap<String, u64>,
    /// Ordinary orders seen in a row that carried `client_order_id`, null included,
    /// so their store row's ID (or its absence) is WOO's word on any link.
    identified: HashSet<String>,
}
impl Trading {
    pub(crate) fn forget_link(&mut self, id: &str) {
        self.links.remove(id);
        self.identified.remove(id);
    }
    /// A leg's row lacks its link; its pair's own row has it as client ID.
    pub(crate) fn link_leg(&mut self, id: &str, client: &str) {
        if let Some(stem) = cascade::stem(client) {
            self.links.insert(id.to_owned(), stem);
        }
    }
    pub(crate) fn identified(&mut self, id: &str) {
        self.identified.insert(id.to_owned());
    }
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Algo<'a> {
    symbol: &'a str,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    kind: Option<&'static str>,
    algo_type: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    side: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    quantity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trigger_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trigger_price_type: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    callback_value: Option<String>,
    reduce_only: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    position_side: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    child_orders: Option<Vec<AlgoChild>>,
    broker_id: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    client_order_id: Option<u64>,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AlgoChild {
    algo_type: &'static str,
    #[serde(rename = "type")]
    kind: &'static str,
    trigger_price_type: &'static str,
    side: &'static str,
    trigger_price: String,
    reduce_only: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    position_side: Option<&'static str>,
}
fn positive(n: f64) -> bool {
    n.is_finite() && n > 0.0
}
fn side(side: OrderSide) -> &'static str {
    if side == OrderSide::Buy {
        "BUY"
    } else {
        "SELL"
    }
}
fn algo(kind: OrderType) -> bool {
    matches!(
        kind,
        OrderType::StopLoss | OrderType::TakeProfit | OrderType::TrailingStopLoss
    )
}
fn trigger(value: Option<StopTriggerType>) -> Result<&'static str, String> {
    match value.unwrap_or(StopTriggerType::MarkPrice) {
        StopTriggerType::MarkPrice => Ok("MARK_PRICE"),
        StopTriggerType::LastPrice => Ok("MARKET_PRICE"),
        StopTriggerType::IndexPrice => Err("WOO does not support index-price triggers".into()),
    }
}
fn native_id(id: &str) -> bool {
    !id.is_empty() && !id.starts_with('0') && id.bytes().all(|c| c.is_ascii_digit())
}
fn canonical_id(id: &str) -> bool {
    native_id(id) && id.parse::<u64>().is_ok_and(|n| n <= 9_007_199_254_740_991)
}

fn position_side(hedged: bool, side: OrderSide, reduce: bool) -> Option<&'static str> {
    hedged.then_some(if (side == OrderSide::Buy) ^ reduce {
        "LONG"
    } else {
        "SHORT"
    })
}
fn write(
    method: Method,
    path: impl Into<String>,
    params: Vec<(String, String)>,
    body: Option<String>,
    accepted: Accepted,
) -> Step {
    Step::Write {
        method,
        path: path.into(),
        params,
        body,
        accepted,
    }
}
const TRAILING_UNREAD: &str =
    "WOO's current trailing stop couldn't be read, so nothing was changed. Try again";
fn json<T: Serialize>(value: &T) -> Result<String, String> {
    serde_json::to_string(value).map_err(|e| e.to_string())
}
fn quantities(amount: f64, market: &Market) -> Result<Vec<f64>, String> {
    let step = market.precision.amount;
    if !positive(amount) || !positive(step) || !positive(market.limits.amount.max) {
        return Err("Invalid WOO quantity or lot limits".into());
    }
    // TS woo.exchange.ts:2244/2390 adjusts the amount before splitWooQuantity.
    let amount = num::adjust(amount, step);
    let ticks = (amount / step).round();
    let max = (market.limits.amount.max / step).floor();
    let min = (market.limits.amount.min / step).ceil().max(1.0);
    if ticks > 9_007_199_254_740_991.0 || ticks < min || max < min {
        return Err("WOO quantity is outside lot limits".into());
    }
    let count = (ticks / max).ceil() as usize;
    if count == 0 || count > 1000 {
        return Err("WOO order requires too many native lots".into());
    }
    let base = (ticks / count as f64).floor();
    if base < min {
        return Err("WOO split leaves a below-minimum lot".into());
    }
    let remainder = (ticks - base * count as f64) as usize;
    Ok((0..count)
        .map(|i| num::adjust((base + if i < remainder { 1.0 } else { 0.0 }) * step, step))
        .collect())
}
fn fair(t: &Ticker) -> Option<f64> {
    [Some(t.mark), Some(t.index), t.mid_price, Some(t.last)]
        .into_iter()
        .flatten()
        .find(|v| positive(*v))
}
fn crosses(side: OrderSide, price: f64, touch: f64) -> bool {
    if side == OrderSide::Buy {
        price >= touch
    } else {
        price <= touch
    }
}
fn market_price(
    t: &Ticker,
    side: OrderSide,
    slippage: f64,
    range: f64,
    touch: Option<f64>,
) -> Option<f64> {
    let quote = touch.or_else(|| {
        [if side == OrderSide::Buy { t.ask } else { t.bid }]
            .into_iter()
            .find(|v| positive(*v))
    });
    let direction = if side == OrderSide::Buy { 1.0 } else { -1.0 };
    let factor = slippage.clamp(0.0, range.min(100.0)) / 100.0;
    if let Some(fair) = fair(t) {
        let price = fair * (1.0 + direction * factor);
        if let Some(quote) = quote {
            let within = if side == OrderSide::Buy {
                quote <= fair * (1.0 + range / 100.0)
            } else {
                quote >= fair * (1.0 - range / 100.0)
            };
            if within && !crosses(side, price, quote) {
                return Some(quote);
            }
        }
        return Some(price);
    }
    quote
        .or_else(|| {
            [if side == OrderSide::Buy { t.bid } else { t.ask }]
                .into_iter()
                .find(|v| positive(*v))
        })
        .map(|v| v * (1.0 + direction * factor))
}
impl Woo {
    /// A linked entry's cancel also takes its legs, and one leg's cancel moves the other of its pair, so
    /// each of these is cancelled together.
    pub(crate) fn bracket_stem(&self, order: &Order) -> Option<String> {
        let stem = self.trading.links.get(&order.id).copied();
        stem.or_else(|| cascade::stem(order.client_order_id.as_deref()?))
            .map(|stem| stem.to_string())
            .or_else(|| order.parent_id.clone())
    }

    fn broker(&self) -> &'static str {
        if self.options.testnet {
            "e708a644-9ce5-46c6-b50c-74b15f62d8ca"
        } else {
            "ab82cb09-cfec-4473-80a3-b740779d0644"
        }
    }
    fn validate_places(
        &self,
        cx: &Cx<'_, Pending>,
        orders: &[PlaceOrderOpts],
    ) -> Result<(), String> {
        let mut ids = HashSet::new();
        for o in orders {
            if o.bybit_bbo.is_some() || o.bybit_slippage_tolerance_ticks.is_some() {
                return Err("Bybit BBO and TickSize controls are not supported by WOO".into());
            }
            let m = cx
                .store
                .market(&o.symbol)
                .ok_or_else(|| format!("Market {} not found", o.symbol))?;
            if o.kind == OrderType::Conditional {
                return Err(
                    "WOO opening conditional orders are not implemented by the TS venue".into(),
                );
            }
            // AGT-115: legs are placed only after a limit/market entry; stop and trailing
            // algos would drop them, so the whole command is refused before any write.
            if o.stop_entry_with_attached_legs() {
                return Err(stop_entry_legs_refusal("WOO"));
            }
            if !o.amount.is_finite() || o.amount < 0.0 {
                return Err("Invalid WOO quantity".into());
            }
            if o.price.is_some_and(|price| {
                !positive(price) || !positive(num::adjust(price, m.precision.price))
            }) {
                return Err("Invalid WOO price".into());
            }
            if o.max_slippage_pct
                .is_some_and(|v| !v.is_finite() || v < 0.0)
            {
                return Err("Invalid WOO slippage".into());
            }
            for value in [o.stop_loss, o.take_profit].into_iter().flatten() {
                if !value.is_finite()
                    || value < 0.0
                    || value > 0.0 && !positive(num::adjust(value, m.precision.price))
                {
                    return Err("Invalid WOO bracket price".into());
                }
            }
            trigger(o.sl_trigger_type.or(o.trigger_type))?;
            trigger(o.tp_trigger_type.or(o.trigger_type))?;
            if o.kind != OrderType::Market && o.price.is_none() {
                return Err("Price is required for WOO orders".into());
            }
            let lots = if !algo(o.kind) || o.amount > 0.0 && o.kind != OrderType::TrailingStopLoss {
                quantities(o.amount, m)?.len()
            } else {
                1
            };
            if let Some(id) = &o.client_order_id {
                if !canonical_id(id) {
                    return Err(
                        "WOO clientOrderId must be a canonical positive decimal integer within the JavaScript safe-integer range".into(),
                    );
                }
                if cascade::reserved(id) {
                    return Err(cascade::RESERVED.into());
                }
                if algo(o.kind)
                    || lots != 1
                    || o.stop_loss.is_some_and(|v| v > 0.0)
                    || o.take_profit.is_some_and(|v| v > 0.0)
                {
                    return Err(
                        "WOO client order ID requires exactly one plain native order".into(),
                    );
                }
                if !ids.insert(id) {
                    return Err("Duplicate WOO client order ID in batch".into());
                }
            }
            if o.kind == OrderType::Market
                || o.kind == OrderType::TrailingStopLoss
                || o.time_in_force == Some(TimeInForce::PostOnly)
            {
                let t = cx
                    .store
                    .ticker(&o.symbol)
                    .ok_or_else(|| format!("Ticker {} not found", o.symbol))?;
                if o.kind == OrderType::TrailingStopLoss {
                    let pside = if o.side == OrderSide::Buy {
                        PositionSide::Short
                    } else {
                        PositionSide::Long
                    };
                    if !cx
                        .store
                        .positions()
                        .iter()
                        .any(|p| p.symbol == o.symbol && p.side == pside && positive(p.contracts))
                    {
                        return Err(
                            "WOO trailing stop requires an open closing-side position".into()
                        );
                    }
                    if !positive(t.last)
                        || !positive(num::adjust(
                            (t.last - o.price.unwrap()).abs(),
                            m.precision.price,
                        ))
                    {
                        return Err("WOO trailing callback distance must be positive".into());
                    }
                }
                if o.time_in_force == Some(TimeInForce::PostOnly)
                    && o.kind == OrderType::Limit
                    && fair(t).is_some_and(|v| {
                        crosses(o.side, num::adjust(o.price.unwrap(), m.precision.price), v)
                    })
                {
                    return Err("WOO post-only order would cross current fair price".into());
                }
            }
        }
        Ok(())
    }
    #[allow(clippy::too_many_arguments)]
    fn positional(
        &self,
        cx: &Cx<'_, Pending>,
        o: &PlaceOrderOpts,
        sl: Option<f64>,
        tp: Option<f64>,
        sl_trigger: Option<StopTriggerType>,
        tp_trigger: Option<StopTriggerType>,
        link: Option<u64>,
    ) -> Result<Step, String> {
        let m = cx.store.market(&o.symbol).unwrap();
        let symbol = native(m);
        let pside = position_side(cx.store.hedged(), o.side, true);
        let mut legs = Vec::new();
        for (kind, price, source) in [
            (OrderType::StopLoss, sl, sl_trigger),
            (OrderType::TakeProfit, tp, tp_trigger),
        ] {
            if let Some(price) = price.filter(|v| *v > 0.0) {
                legs.push(swap::Leg {
                    kind,
                    price: num::adjust(price, m.precision.price),
                    source: trigger(source)?,
                });
            }
        }
        if legs.is_empty() {
            return Err("WOO positional protection requires a trigger".into());
        }
        let body = swap::positional_body(
            &symbol,
            o.side,
            pside,
            self.broker(),
            link.map(cascade::leg_id),
            &legs,
        )?;
        Ok(write(
            Method::Post,
            "/v3/algo/order",
            vec![],
            Some(body),
            Accepted::Algo(None),
        ))
    }
    fn build_places(
        &self,
        cx: &Cx<'_, Pending>,
        orders: Vec<PlaceOrderOpts>,
        touches: &HashMap<(String, OrderSide), f64>,
    ) -> Result<VecDeque<Step>, String> {
        self.validate_places(cx, &orders)?;
        let mut steps = VecDeque::new();
        for o in orders {
            let m = cx.store.market(&o.symbol).unwrap();
            let symbol = native(m);
            let pside = position_side(cx.store.hedged(), o.side, o.reduce_only.unwrap_or(false));
            if !algo(o.kind) {
                let mut price = o.price.map(|p| num::adjust(p, m.precision.price));
                let kind = if o.kind == OrderType::Market {
                    let t = cx.store.ticker(&o.symbol).unwrap();
                    let range = self.price_range(&o.symbol).unwrap_or(0.01) * 100.0;
                    price = market_price(
                        t,
                        o.side,
                        o.max_slippage_pct.unwrap_or(0.9),
                        range,
                        touches.get(&(o.symbol.clone(), o.side)).copied(),
                    )
                    .map(|p| num::adjust(p, m.precision.price));
                    if price.is_none_or(|p| !positive(p)) {
                        return Err("WOO market IOC has no valid reference price".into());
                    }
                    "IOC"
                } else if o.time_in_force == Some(TimeInForce::PostOnly) {
                    if touches
                        .get(&(o.symbol.clone(), o.side))
                        .is_some_and(|p| crosses(o.side, price.unwrap(), *p))
                    {
                        return Err("WOO post-only order would cross current touch".into());
                    }
                    "POST_ONLY"
                } else {
                    "LIMIT"
                };
                let lots = steps.len();
                let quantities = quantities(o.amount, m)?;
                // Only a single-lot bracket links; split entries are out of scope (TEAL-185).
                let link = if quantities.len() == 1
                    && (o.stop_loss.is_some_and(|v| v > 0.0)
                        || o.take_profit.is_some_and(|v| v > 0.0))
                {
                    Some(cascade::mint(cx)?)
                } else {
                    None
                };
                for quantity in quantities {
                    let mut params = vec![
                        ("symbol".into(), symbol.clone()),
                        ("order_type".into(), kind.into()),
                        ("side".into(), side(o.side).into()),
                        ("order_quantity".into(), num::format(quantity)),
                        ("broker_id".into(), self.broker().into()),
                    ];
                    if let Some(p) = price {
                        params.push(("order_price".into(), num::format(p)));
                    }
                    if let Some(v) = o.reduce_only {
                        params.push(("reduce_only".into(), v.to_string()));
                    }
                    if let Some(v) = pside {
                        params.push(("position_side".into(), v.into()));
                    }
                    if let Some(v) = &o.client_order_id {
                        params.push(("client_order_id".into(), v.clone()));
                    } else if let Some(stem) = link {
                        params.push((
                            "client_order_id".into(),
                            cascade::entry_id(stem).to_string(),
                        ));
                    }
                    steps.push_back(write(
                        Method::Post,
                        "/v1/order",
                        params,
                        None,
                        Accepted::Regular(
                            o.client_order_id
                                .as_ref()
                                .map(|identity| OrderIdentityReceipt {
                                    symbol: o.symbol.clone(),
                                    kind: OrderIdentityKind::ClientOrderId,
                                    identity: identity.clone(),
                                }),
                            None,
                            link,
                        ),
                    ));
                }
                let sl = o.stop_loss.is_some_and(|v| v > 0.0);
                let tp = o.take_profit.is_some_and(|v| v > 0.0);
                if sl || tp {
                    for lot in steps.range_mut(lots..) {
                        if let Step::Write {
                            accepted: Accepted::Regular(_, role, _),
                            ..
                        } = lot
                        {
                            *role = Some(LegRole::Entry);
                        }
                    }
                    let mut closing = o.clone();
                    closing.side = o.side.opposite();
                    let mut legs = self.positional(
                        cx,
                        &closing,
                        o.stop_loss,
                        o.take_profit,
                        o.sl_trigger_type.or(o.trigger_type),
                        o.tp_trigger_type.or(o.trigger_type),
                        link,
                    )?;
                    // One native algo holds both legs; together they are `Other`.
                    if let Step::Write {
                        accepted: Accepted::Algo(role),
                        ..
                    } = &mut legs
                    {
                        *role = Some(match (sl, tp) {
                            (true, false) => LegRole::StopLoss,
                            (false, true) => LegRole::TakeProfit,
                            _ => LegRole::Other,
                        });
                    }
                    steps.push_back(legs);
                }
            } else if o.kind == OrderType::TrailingStopLoss {
                let t = cx.store.ticker(&o.symbol).unwrap();
                let closing = if o.side == OrderSide::Buy {
                    PositionSide::Short
                } else {
                    PositionSide::Long
                };
                let p = cx
                    .store
                    .positions()
                    .iter()
                    .find(|p| p.symbol == o.symbol && p.side == closing && positive(p.contracts))
                    .unwrap();
                let body = json(&Algo {
                    symbol: &symbol,
                    kind: Some("MARKET"),
                    algo_type: "TRAILING_STOP",
                    side: Some(side(o.side)),
                    quantity: Some(num::format(p.contracts)),
                    trigger_price: None,
                    trigger_price_type: Some(trigger(
                        o.sl_trigger_type.or(o.tp_trigger_type).or(o.trigger_type),
                    )?),
                    callback_value: Some(num::format(num::adjust(
                        (t.last - o.price.unwrap()).abs(),
                        m.precision.price,
                    ))),
                    reduce_only: true,
                    position_side: position_side(cx.store.hedged(), o.side, true),
                    child_orders: None,
                    broker_id: self.broker(),
                    client_order_id: None,
                })?;
                steps.push_back(write(
                    Method::Post,
                    "/v3/algo/order",
                    vec![],
                    Some(body),
                    Accepted::Algo(None),
                ));
            } else if o.amount > 0.0 {
                for quantity in quantities(o.amount, m)? {
                    let body = json(&Algo {
                        symbol: &symbol,
                        kind: Some("MARKET"),
                        algo_type: "STOP",
                        side: Some(side(o.side)),
                        quantity: Some(num::format(quantity)),
                        trigger_price: Some(num::format(num::adjust(
                            o.price.unwrap(),
                            m.precision.price,
                        ))),
                        trigger_price_type: Some(trigger(if o.kind == OrderType::StopLoss {
                            o.sl_trigger_type.or(o.trigger_type)
                        } else {
                            o.tp_trigger_type.or(o.trigger_type)
                        })?),
                        callback_value: None,
                        reduce_only: true,
                        position_side: position_side(cx.store.hedged(), o.side, true),
                        child_orders: None,
                        broker_id: self.broker(),
                        client_order_id: None,
                    })?;
                    steps.push_back(write(
                        Method::Post,
                        "/v3/algo/order",
                        vec![],
                        Some(body),
                        Accepted::Algo(None),
                    ));
                }
            } else {
                let stop = o.kind == OrderType::StopLoss;
                let source = if stop {
                    o.sl_trigger_type
                } else {
                    o.tp_trigger_type
                }
                .or(o.trigger_type);
                let other = cx.store.orders().iter().find(|p| {
                    p.symbol == o.symbol
                        && p.side == o.side
                        && p.status == OrderStatus::Open
                        && self.account_algo_positional(&p.id)
                        && matches!(
                            (o.kind, p.kind),
                            (OrderType::StopLoss, OrderType::TakeProfit)
                                | (OrderType::TakeProfit, OrderType::StopLoss)
                        )
                });
                steps.push_back(if let Some(other) = other {
                    let leg = swap::Leg {
                        kind: o.kind,
                        price: num::adjust(o.price.unwrap(), m.precision.price),
                        source: trigger(source)?,
                    };
                    self.join_leg(cx, other, leg)?
                } else {
                    let (sl, tp) = if stop {
                        (o.price, None)
                    } else {
                        (None, o.price)
                    };
                    self.positional(cx, &o, sl, tp, source, source, None)?
                });
            }
        }
        Ok(steps)
    }
    /// The open legs of the whole-position algo `root`, by row id.
    fn positional_legs(
        &self,
        cx: &Cx<'_, Pending>,
        root: &str,
    ) -> Result<Vec<(String, swap::Leg)>, String> {
        cx.store
            .orders()
            .iter()
            .filter(|p| {
                p.parent_id.as_deref() == Some(root)
                    && p.status == OrderStatus::Open
                    && matches!(p.kind, OrderType::StopLoss | OrderType::TakeProfit)
                    && positive(p.price)
                    && self.account_algo_positional(&p.id)
            })
            .map(|p| {
                let extra = p.extra.as_ref();
                let source = if p.kind == OrderType::StopLoss {
                    extra.and_then(|e| e.sl_trigger_type)
                } else {
                    extra.and_then(|e| e.tp_trigger_type)
                };
                Ok((
                    p.id.clone(),
                    swap::Leg {
                        kind: p.kind,
                        price: p.price,
                        source: trigger(source.or(p.trigger_type))?,
                    },
                ))
            })
            .collect()
    }
    fn swap(
        &self,
        cx: &Cx<'_, Pending>,
        row: &Order,
        mut old: Vec<swap::Leg>,
        change: swap::Change,
        phase: swap::Phase,
    ) -> Result<Step, String> {
        let m = cx.store.market(&row.symbol).ok_or("WOO market not found")?;
        swap::stop_first(&mut old);
        Ok(Step::Swap(Box::new(swap::Swap {
            symbol: row.symbol.clone(),
            native: native(m),
            side: row.side,
            position_side: position_side(cx.store.hedged(), row.side, true),
            broker: self.broker(),
            root: row.parent_id.clone().unwrap_or_else(|| row.id.clone()),
            old,
            change,
            phase,
        })))
    }
    /// Adds `leg` beside the resting `other` in place, or moves the leg already there. Only
    /// another trigger source for a resting leg still cancels the pair and places it again.
    fn join_leg(
        &self,
        cx: &Cx<'_, Pending>,
        other: &Order,
        leg: swap::Leg,
    ) -> Result<Step, String> {
        let root = other.parent_id.as_deref().unwrap_or(&other.id);
        let rows = self.positional_legs(cx, root)?;
        let phase = match rows.iter().find(|(_, old)| old.kind == leg.kind) {
            None => swap::Phase::Find(0),
            Some((id, old)) if old.source == leg.source => {
                let price = Some(num::format(leg.price));
                return edit_leg(root, id, price, Some(leg.source), None);
            }
            Some(_) => swap::Phase::Cancel,
        };
        let old = rows.into_iter().map(|(_, old)| old).collect();
        self.swap(cx, other, old, swap::Change::Add(leg), phase)
    }
    fn plan_amend(
        &self,
        cx: &Cx<'_, Pending>,
        id: &str,
        price: Option<f64>,
        amount: Option<f64>,
    ) -> Result<VecDeque<Step>, String> {
        if price.is_none() && amount.is_none()
            || price.is_some_and(|v| !positive(v))
            || amount.is_some_and(|v| !positive(v))
        {
            return Err("WOO amendment requires a positive price or amount".into());
        }
        let order = cx.store.order(id).ok_or("WOO order not found")?;
        if order.status != OrderStatus::Open {
            return Err("WOO amendment requires an open order".into());
        }
        let m = cx
            .store
            .market(&order.symbol)
            .ok_or("WOO market not found")?;
        if price.is_some_and(|v| !positive(num::adjust(v, m.precision.price))) {
            return Err("WOO amendment price rounds to zero".into());
        }
        if let Some(value) = amount
            && (quantities(value, m)?.len() != 1
                || num::adjust(value, m.precision.amount) < order.filled)
        {
            return Err("WOO amendment quantity is outside native lot limits".into());
        }
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Amendment<'a> {
            #[serde(skip_serializing_if = "Option::is_none")]
            order_id: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            price: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            callback_value: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            quantity: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            trigger_price: Option<String>,
        }
        let mut body = Amendment {
            order_id: None,
            price: None,
            callback_value: None,
            quantity: None,
            trigger_price: None,
        };
        let path = if !algo(order.kind) {
            let quantity = amount.unwrap_or(order.amount);
            if quantity < order.filled || quantities(quantity, m)?.len() != 1 {
                return Err("Invalid WOO amendment quantity".into());
            }
            body.order_id = Some(id);
            body.quantity = Some(num::format(num::adjust(quantity, m.precision.amount)));
            body.price = price.map(|v| num::format(num::adjust(v, m.precision.price)));
            format!("/v3/order/{id}")
        } else if order.kind == OrderType::TrailingStopLoss {
            // Edited in place, so a refused edit leaves the stop working (TEAL-249). The edit
            // keeps the high-water mark, so the callback is measured from it, not from last;
            // the quantity stays the whole position, as legacy's replacement placed it.
            let closing = if order.side == OrderSide::Buy {
                PositionSide::Short
            } else {
                PositionSide::Long
            };
            let contracts = cx
                .store
                .positions()
                .iter()
                .find(|p| p.symbol == order.symbol && p.side == closing && positive(p.contracts))
                .ok_or("WOO trailing stop requires an open closing-side position")?
                .contracts;
            if let Some(price) = price {
                // The callback is measured from the mark WOO holds now, read just before
                // the edit; a stored one may be stale (TEAL-249).
                return Ok(VecDeque::from([Step::TrailingRead(Box::new(
                    TrailingRead {
                        id: id.into(),
                        root: order.parent_id.clone().unwrap_or_else(|| id.into()),
                        symbol: order.symbol.clone(),
                        side: order.side,
                        price,
                        tick: m.precision.price,
                    },
                ))]));
            }
            body.quantity = Some(num::format(contracts));
            format!(
                "/v3/algo/order/{}",
                order.parent_id.as_deref().unwrap_or(id)
            )
        } else {
            let p = price.map(|v| num::format(num::adjust(v, m.precision.price)));
            let quantity = amount.map(|v| num::format(num::adjust(v, m.precision.amount)));
            let root = order.parent_id.as_deref().unwrap_or(id);
            if self.account_algo_positional(id) {
                return Ok(VecDeque::from([edit_leg(root, id, p, None, quantity)?]));
            }
            body.trigger_price = p;
            body.quantity = quantity;
            format!("/v3/algo/order/{root}")
        };
        let accepted = if order.kind == OrderType::TrailingStopLoss {
            Accepted::TrailingEdit(id.into())
        } else {
            Accepted::Ids(vec![id.into()])
        };
        Ok(VecDeque::from([write(
            Method::Put,
            path,
            vec![],
            Some(json(&body)?),
            accepted,
        )]))
    }
    /// The price edit of a trailing stop, measured from the high-water mark WOO
    /// reports for it now. WOO can still move the mark in the milliseconds between
    /// this read and the edit: that window is an accepted residual (TEAL-249).
    fn trailing_edit(
        &self,
        cx: &Cx<'_, Pending>,
        read: &TrailingRead,
        response: &Response<'_>,
    ) -> Result<Step, String> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Row {
            #[serde(deserialize_with = "id")]
            algo_order_id: String,
            algo_type: String,
            #[serde(default)]
            algo_status: Option<String>,
            #[serde(default, deserialize_with = "optional_number")]
            extreme_price: Option<f64>,
            #[serde(default)]
            trigger_price_type: Option<String>,
        }
        if response.status >= 400 {
            return Err(TRAILING_UNREAD.into());
        }
        let row: Row = Envelope::checked(response.body)
            .and_then(|e| e.payload().map(str::to_owned))
            .and_then(|data| serde_json::from_str(&data).map_err(|e| e.to_string()))
            .map_err(|_| TRAILING_UNREAD)?;
        if (row.algo_order_id != read.root && row.algo_order_id != read.id)
            || row.algo_type != "TRAILING_STOP"
            || !matches!(row.algo_status.as_deref(), Some("NEW" | "REPLACED"))
        {
            return Err(
                "WOO no longer reports this trailing stop as working; nothing was changed".into(),
            );
        }
        let extreme = row
            .extreme_price
            .filter(|v| v.is_finite() && *v > 0.0)
            .ok_or(TRAILING_UNREAD)?;
        let ticker = cx
            .store
            .ticker(&read.symbol)
            .ok_or("WOO trailing stop has no current price to check its mark against")?;
        let reference = if row.trigger_price_type.as_deref() == Some("MARKET_PRICE") {
            ticker.last
        } else {
            ticker.mark
        };
        let sell = read.side == OrderSide::Sell;
        if !positive(reference) || (sell && extreme < reference) || (!sell && extreme > reference) {
            return Err(format!(
                "WOO's high-water mark {} is behind the market {}, so the new trigger can't be placed \
                 safely; cancel and re-place the trailing stop",
                num::format(extreme),
                num::format(reference)
            ));
        }
        // The position as it stands now: a fill during the read may have changed it.
        let closing = if sell {
            PositionSide::Long
        } else {
            PositionSide::Short
        };
        let quantity = cx
            .store
            .positions()
            .iter()
            .find(|p| p.symbol == read.symbol && p.side == closing && positive(p.contracts))
            .ok_or("WOO trailing stop requires an open closing-side position")?
            .contracts;
        let callback = num::adjust(
            if sell {
                extreme - read.price
            } else {
                read.price - extreme
            },
            read.tick,
        );
        if !positive(callback) {
            return Err(format!(
                "WOO trailing stop price must be {} its high-water mark {}",
                if sell { "below" } else { "above" },
                num::format(extreme)
            ));
        }
        // Guard the trigger WOO will use: the rounded callback can move it onto the market.
        let trigger = if sell {
            extreme - callback
        } else {
            extreme + callback
        };
        if (sell && trigger >= reference) || (!sell && trigger <= reference) {
            return Err(format!(
                "A trailing stop at {} would trigger at once against the market {}; nothing was changed",
                num::format(trigger),
                num::format(reference)
            ));
        }
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Edit {
            callback_value: String,
            quantity: String,
        }
        Ok(write(
            Method::Put,
            format!("/v3/algo/order/{}", read.root),
            vec![],
            Some(json(&Edit {
                callback_value: num::format(callback),
                quantity: num::format(quantity),
            })?),
            Accepted::TrailingEdit(read.id.clone()),
        ))
    }
    fn plan_cancel(
        &self,
        cx: &Cx<'_, Pending>,
        ids: Vec<String>,
    ) -> Result<VecDeque<Step>, String> {
        let mut steps = VecDeque::new();
        let mut seen = HashSet::new();
        let named: HashSet<String> = ids.iter().cloned().collect();
        for id in ids {
            let order = cx
                .store
                .order(&id)
                .ok_or_else(|| format!("WOO order {id} not found"))?;
            if algo(order.kind) {
                let parent = order.parent_id.as_ref().unwrap_or(&id);
                if seen.insert(format!("a{parent}")) {
                    // WOO cancels the whole algo, so a leg the caller keeps goes back.
                    let legs = self.positional_legs(cx, parent)?;
                    if legs.iter().any(|(leg, _)| *leg == id)
                        && legs.iter().any(|(leg, _)| !named.contains(leg))
                    {
                        let old = legs.into_iter().map(|(_, leg)| leg).collect();
                        let change = swap::Change::Drop(order.kind);
                        steps.push_back(self.swap(cx, order, old, change, swap::Phase::Cancel)?);
                        continue;
                    }
                    steps.push_back(write(
                        Method::Delete,
                        format!("/v3/algo/order/{parent}"),
                        vec![],
                        None,
                        Accepted::Ids(vec![]),
                    ));
                }
            } else if seen.insert(format!("r{id}")) {
                let m = cx
                    .store
                    .market(&order.symbol)
                    .ok_or("WOO market not found")?;
                // Placement provenance outranks the row's client ID; a fill keeps the legs.
                let link = self
                    .trading
                    .links
                    .get(&id)
                    .copied()
                    .or_else(|| {
                        order
                            .client_order_id
                            .as_deref()
                            .and_then(cascade::entry_link)
                    })
                    .map(Some)
                    // Never seen with its client ID, or one in the reserved range that
                    // isn't an entry link: the read-back tells whether it's linked.
                    .or_else(|| {
                        match order.client_order_id.as_deref() {
                            None => !self.trading.identified.contains(&id),
                            Some(client) => cascade::reserved(client),
                        }
                        .then_some(None)
                    })
                    .filter(|_| order.filled == 0.0);
                let follow = link.map(|stem| cascade::Cascade {
                    entry: id.clone(),
                    symbol: order.symbol.clone(),
                    native: native(m),
                    stem,
                    side: order.side,
                    hedged: cx.store.hedged(),
                    cancelling: Vec::new(),
                });
                steps.push_back(write(
                    Method::Delete,
                    "/v1/order",
                    vec![("order_id".into(), id), ("symbol".into(), native(m))],
                    None,
                    Accepted::Ids(vec![]),
                ));
                if let Some(follow) = follow {
                    steps.push_back(Step::Cascade(cascade::Call::Entry(Box::new(follow), 0)));
                }
            }
        }
        // A leg this command cancels itself is never cancelled twice.
        let cancelling: Vec<String> = seen
            .iter()
            .filter_map(|key| key.strip_prefix('a').map(str::to_owned))
            .collect();
        for step in &mut steps {
            if let Step::Cascade(call) = step {
                call.cascade_mut().cancelling = cancelling.clone();
            }
        }
        Ok(steps)
    }
    pub(crate) fn trade_command(&mut self, cx: &mut Cx<'_, Pending>, command: Command) {
        let cancels = match &command {
            Command::CancelOrders { ids, .. } if ids.len() == 1 => Some(ids[0].clone()),
            _ => None,
        };
        let (command, planned) = match command {
            Command::PlaceOrders { command, orders } => {
                let planned = self.validate_places(cx, &orders).map(|()| {
                    let mut steps = VecDeque::new();
                    let mut seen = HashSet::new();
                    for o in &orders {
                        if (o.kind == OrderType::Market
                            || o.kind == OrderType::Limit
                                && o.time_in_force == Some(TimeInForce::PostOnly))
                            && seen.insert((o.symbol.clone(), o.side))
                        {
                            steps.push_back(Step::Touch {
                                symbol: o.symbol.clone(),
                                side: o.side,
                            });
                        }
                    }
                    steps.push_back(Step::Build(orders));
                    steps
                });
                (command, planned)
            }
            Command::AmendOrder {
                command,
                id,
                price,
                amount,
            } => (command, self.plan_amend(cx, &id, price, amount)),
            Command::CancelOrders { command, ids } => (command, self.plan_cancel(cx, ids)),
            Command::CancelSymbolOrders { command, symbol } => {
                let planned = if symbol.is_empty() {
                    Ok(VecDeque::from([
                        write(
                            Method::Delete,
                            "/v3/orders/pending",
                            vec![],
                            None,
                            Accepted::CancelAll,
                        ),
                        write(
                            Method::Delete,
                            "/v3/algo/orders/pending",
                            vec![],
                            None,
                            Accepted::CancelAll,
                        ),
                    ]))
                } else {
                    cx.store
                        .market(&symbol)
                        .ok_or_else(|| "WOO market not found".to_string())
                        .map(|m| {
                            VecDeque::from([write(
                                Method::Delete,
                                format!("/v3/merge/orders/pending/{}", native(m)),
                                vec![],
                                None,
                                Accepted::Ids(vec![]),
                            )])
                        })
                };
                (command, planned)
            }
            Command::SetLeverage {
                command,
                symbol,
                leverage,
                side: _,
            } => {
                let planned = cx
                    .store
                    .market(&symbol)
                    .ok_or_else(|| "WOO market not found".to_string())
                    .and_then(|m| {
                        if !positive(leverage)
                            || leverage.fract() != 0.0
                            || leverage < m.limits.leverage.min
                            || leverage > m.limits.leverage.max
                        {
                            return Err("WOO leverage is outside market limits".into());
                        }
                        let revision = self.account_revision(&symbol);
                        Ok(VecDeque::from([write(
                            Method::Post,
                            "/v1/client/futures_leverage",
                            vec![
                                ("symbol".into(), native(m)),
                                ("margin_mode".into(), "CROSS".into()),
                                ("position_side".into(), "BOTH".into()),
                                ("leverage".into(), num::format(leverage)),
                            ],
                            None,
                            Accepted::Leverage {
                                symbol: symbol.clone(),
                                leverage,
                                revision,
                            },
                        )]))
                    });
                (command, planned)
            }
            Command::FetchLeverage { command, symbol } => {
                let planned = if cx.store.market(&symbol).is_some() {
                    Ok(VecDeque::from([Step::Leverage {
                        revision: self.account_revision(&symbol),
                        symbol,
                        expected: None,
                        attempt: 0,
                    }]))
                } else {
                    Err("WOO market not found".into())
                };
                (command, planned)
            }
            Command::SetPositionMode {
                command,
                hedged,
                symbol: _,
            } => {
                let revision = self.account_revision("$mode");
                (
                    command,
                    Ok(VecDeque::from([write(
                        Method::Post,
                        "/v1/client/position_mode",
                        vec![(
                            "position_mode".into(),
                            if hedged { "HEDGE_MODE" } else { "ONE_WAY" }.into(),
                        )],
                        None,
                        Accepted::Mode { hedged, revision },
                    )])),
                )
            }
            Command::SetMarginType {
                command,
                symbol,
                isolated,
            } => {
                let planned = if isolated {
                    Err("WOO isolated margin mutation is not implemented by the TS venue".into())
                } else if cx.store.market(&symbol).is_none() {
                    Err("WOO market not found".into())
                } else {
                    Ok(VecDeque::new())
                };
                (command, planned)
            }
            _ => return,
        };
        if self.options.public_data_only
            || (self.options.credentials.is_none()
                && (self.options.key.is_none() || self.options.secret.is_none()))
        {
            cx.fail(
                command,
                not_sent("WOO trading requires credentials").kind(ErrorKind::AuthInvalid),
            );
            return;
        }
        match planned {
            Ok(steps) => {
                let root = if steps.iter().any(|step| matches!(step, Step::Cascade(_))) {
                    match cx.admit_native_independent_writes(120, 120_000) {
                        Ok(root) => Some(root),
                        Err(_) => return,
                    }
                } else {
                    None
                };
                self.trading.queue.push_back(Job {
                    command,
                    root,
                    steps,
                    ids: Vec::new(),
                    touches: HashMap::new(),
                    errors: Vec::new(),
                    effective: false,
                    unread: false,
                    split_report: None,
                    telemetry_write: None,
                    telemetry_unknown: None,
                    cascade_request: None,
                    notes: Vec::new(),
                    cancels,
                });
                self.trade_pump(cx);
            }
            Err(error) => cx.fail(command, not_sent(error)),
        }
    }
    pub(crate) fn native_cleanup_root(
        &self,
        pending: &Pending,
    ) -> Option<&safe_cex_engine::request_context::Context> {
        let Pending::Trade(request) = pending else {
            return None;
        };
        self.trading
            .active
            .as_ref()
            .filter(|job| job.command == request.command)
            .and_then(|job| job.root.as_ref())
    }

    pub(crate) fn expire_native_cleanup(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        owner: safe_cex_engine::request_context::Owner,
        error: VenueError,
    ) {
        if self
            .trading
            .active
            .as_ref()
            .is_some_and(|job| job.root.as_ref().is_some_and(|root| root.owner() == owner))
        {
            if let Some(timer) = self.trading.timer.take() {
                cx.clear_timer(timer);
            }
            self.trade_abort(cx, error);
            self.trade_pump(cx);
        } else if let Some(index) = self
            .trading
            .queue
            .iter()
            .position(|job| job.root.as_ref().is_some_and(|root| root.owner() == owner))
        {
            let job = self.trading.queue.remove(index).unwrap();
            let notes: Vec<_> = job
                .steps
                .iter()
                .filter_map(|step| match step {
                    Step::Cascade(call) => call.pending(),
                    _ => None,
                })
                .collect();
            let mut error = error;
            error.message = cascade::with_notes(error.message, &notes);
            error.presents = true;
            let _ = cx.fail_context(job.root.as_ref().unwrap(), error);
        }
    }

    fn trade_pump(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.trading.waiting || self.trading.timer.is_some() {
            return;
        }
        loop {
            if self.trading.active.is_none() {
                self.trading.active = self.trading.queue.pop_front();
            }
            let Some(job) = &mut self.trading.active else {
                return;
            };
            if !job.steps.is_empty()
                && let Some(root) = &job.root
                && let Err(error) = cx.validate_native_independent_writes(root)
            {
                self.trade_abort(
                    cx,
                    VenueError::new(format!("WOO cancellation cleanup stopped: {error:?}"))
                        .kind(ErrorKind::Timeout),
                );
                continue;
            }
            let Some(step) = job.steps.pop_front() else {
                let mut job = self.trading.active.take().unwrap();
                if job.unread {
                    self.account_refresh(cx);
                }
                if !job.notes.is_empty() {
                    // Whatever the cascade left open rides the command's failure; the
                    // cancel itself took effect, so alone it carries no refusal.
                    let mut note = VenueError::new(cascade::bounded(&job.notes));
                    note.outcome = job
                        .notes
                        .iter()
                        .any(|(_, lost)| *lost)
                        .then_some(Outcome::Unknown);
                    job.errors.push(note);
                }
                if job.errors.is_empty() {
                    if let Some(root) = &job.root {
                        let _ = cx.done_context(root, json(&job.ids).unwrap());
                    } else {
                        cx.done(job.command, json(&job.ids).unwrap());
                    }
                } else {
                    let unknown = job
                        .errors
                        .iter()
                        .any(|e| e.outcome == Some(Outcome::Unknown));
                    let message = job
                        .errors
                        .iter()
                        .map(|e| e.message.as_str())
                        .collect::<Vec<_>>()
                        .join_with("; ");
                    // Keep the rate-limit fact even when another family failed first.
                    let index = job
                        .errors
                        .iter()
                        .position(|e| e.kind == Some(ErrorKind::RateLimited))
                        .unwrap_or(0);
                    let mut error = job.errors.swap_remove(index);
                    error.message = message;
                    // Independent legs cannot prove that the whole command was refused.
                    error.outcome = unknown.then_some(Outcome::Unknown);
                    let event = job.unknown_event(cx.now, &error);
                    let error = job.beside_cancel(error);
                    if let Some(root) = &job.root {
                        let _ = cx.fail_context(root, error);
                    } else {
                        cx.fail(job.command, error);
                    }
                    emit_unknown(cx, event);
                }
                continue;
            };
            let command = job.command;
            match step {
                Step::Build(orders) => {
                    let touches =
                        std::mem::take(&mut self.trading.active.as_mut().unwrap().touches);
                    match self.build_places(cx, orders, &touches) {
                        Ok(steps) => {
                            let elements = steps
                                .iter()
                                .flat_map(|step| match step {
                                    Step::Write { accepted, .. } => vec![match accepted {
                                        Accepted::Regular(receipt, role, _) => {
                                            (receipt.as_ref().map(|r| r.identity.clone()), *role)
                                        }
                                        Accepted::Algo(role) => (None, *role),
                                        _ => (None, None),
                                    }],
                                    Step::Swap(swap) => vec![(None, None); swap.elements()],
                                    _ => vec![],
                                })
                                .enumerate()
                                .map(|(index, (client_order_id, role))| {
                                    safe_cex_engine::write_plan::Element {
                                        index,
                                        client_order_id,
                                        role,
                                    }
                                })
                                .collect();
                            let job = self.trading.active.as_mut().unwrap();
                            job.split_report = crate::split_report::SplitReport::new(elements);
                            job.steps.extend(steps);
                        }
                        Err(error) => {
                            self.trade_abort(cx, not_sent(error));
                        }
                    }
                    continue;
                }
                Step::Touch { ref symbol, .. } => {
                    let Some(m) = cx.store.market(symbol) else {
                        self.trade_abort(cx, not_sent("WOO market disappeared"));
                        continue;
                    };
                    cx.request(
                        Method::Get,
                        format!("{}/v1/public/orderbook/{}", self.rest, native(m)),
                        vec![],
                        None,
                        Pending::Trade(Request { command, step }),
                    );
                }
                Step::Write {
                    method,
                    ref path,
                    ref params,
                    ref body,
                    ..
                } => {
                    let is_algo = method == Method::Post && path == "/v3/algo/order";
                    let ready = self.trading.next_write.max(if is_algo {
                        self.trading.next_algo
                    } else {
                        0.0
                    });
                    if cx.now < ready {
                        self.trading.active.as_mut().unwrap().steps.push_front(step);
                        self.trading.timer = Some(cx.set_timer(ready - cx.now));
                        return;
                    }
                    let mut outbound = step.clone();
                    if let Step::Write { accepted, .. } = &mut outbound {
                        match accepted {
                            Accepted::Leverage {
                                symbol, revision, ..
                            } => *revision = self.account_config_write_started(symbol),
                            Accepted::Mode { revision, .. } => {
                                *revision = self.account_config_write_started("$mode")
                            }
                            _ => (),
                        }
                    }
                    if let Step::Write {
                        accepted: Accepted::Regular(Some(receipt), _, _),
                        ..
                    } = &outbound
                    {
                        cx.command_progress(command, vec![receipt.clone()]);
                    }
                    if let Some(report) =
                        self.trading.active.as_mut().unwrap().split_report.as_mut()
                    {
                        report.request_id = None;
                        report.status = None;
                    }
                    let result = self.signed(
                        cx,
                        method,
                        path,
                        params.clone(),
                        body.clone(),
                        Pending::Trade(Request {
                            command,
                            step: outbound.clone(),
                        }),
                    );
                    let request = match result {
                        Ok(request) => request,
                        Err(error) => {
                            self.trade_write_failed(cx, &outbound, not_sent(error));
                            continue;
                        }
                    };
                    if let Some(report) =
                        self.trading.active.as_mut().unwrap().split_report.as_mut()
                    {
                        report.request_id = Some(request);
                    }
                    self.trading.active.as_mut().unwrap().telemetry_write = Some((request, None));
                    self.trading.next_write =
                        cx.now + if method == Method::Put { 200.0 } else { 100.0 };
                    if is_algo {
                        self.trading.next_algo = cx.now + 500.0;
                    }
                }
                Step::Cascade(ref call) => {
                    if call.write() && cx.now < self.trading.next_write {
                        let ready = self.trading.next_write;
                        self.trading.active.as_mut().unwrap().steps.push_front(step);
                        self.trading.timer = Some(cx.set_timer(ready - cx.now));
                        return;
                    }
                    let (method, path, params) = call.http();
                    let request = match self.signed(
                        cx,
                        method,
                        &path,
                        params,
                        None,
                        Pending::Trade(Request {
                            command,
                            step: step.clone(),
                        }),
                    ) {
                        Ok(request) => request,
                        Err(error) => {
                            let note = call.unsent(&error);
                            self.trading
                                .active
                                .as_mut()
                                .unwrap()
                                .notes
                                .push((note, false));
                            continue;
                        }
                    };
                    self.trading.active.as_mut().unwrap().cascade_request = Some(request);
                    if call.write() {
                        self.trading.next_write = cx.now + 100.0;
                    }
                }
                Step::Swap(ref swap) => {
                    let write = swap.write();
                    let algo = matches!(swap.phase, swap::Phase::Place | swap::Phase::PutBack(_));
                    let ready = match (write, algo) {
                        (true, true) => self.trading.next_write.max(self.trading.next_algo),
                        (true, false) => self.trading.next_write,
                        _ => 0.0,
                    };
                    if cx.now < ready {
                        self.trading.active.as_mut().unwrap().steps.push_front(step);
                        self.trading.timer = Some(cx.set_timer(ready - cx.now));
                        return;
                    }
                    let sent = swap.http().and_then(|(method, path, body)| {
                        let pending = Pending::Trade(Request {
                            command,
                            step: step.clone(),
                        });
                        self.signed(cx, method, &path, vec![], body, pending)
                    });
                    let request = match sent {
                        Ok(request) => request,
                        Err(error) => {
                            let unsent = swap::Answer::Unsent(VenueError::new(error));
                            self.swap_answer(cx, swap.clone(), unsent);
                            if self.trading.timer.is_some() {
                                return;
                            }
                            continue;
                        }
                    };
                    if write {
                        let job = self.trading.active.as_mut().unwrap();
                        job.telemetry_write = Some((request, None));
                        if let Some(report) = job.split_report.as_mut() {
                            report.request_id = Some(request);
                            report.status = None;
                        }
                        self.trading.next_write = cx.now + 100.0;
                    }
                    if algo {
                        self.trading.next_algo = cx.now + 500.0;
                    }
                }
                Step::Leverage { ref symbol, .. } => {
                    let Some(m) = cx.store.market(symbol) else {
                        self.trade_abort(cx, not_sent("WOO market disappeared"));
                        continue;
                    };
                    let result = self.signed(
                        cx,
                        Method::Get,
                        "/v1/client/futures_leverage",
                        vec![
                            ("symbol".into(), native(m)),
                            ("margin_mode".into(), "CROSS".into()),
                            ("position_mode".into(), "ONE_WAY".into()),
                        ],
                        None,
                        Pending::Trade(Request {
                            command,
                            step: step.clone(),
                        }),
                    );
                    if let Err(error) = result {
                        self.trade_abort(cx, not_sent(error));
                        continue;
                    }
                }
                Step::TrailingRead(ref read) => {
                    let path = format!("/v3/algo/order/{}", read.root);
                    let result = self.signed(
                        cx,
                        Method::Get,
                        &path,
                        vec![],
                        None,
                        Pending::Trade(Request {
                            command,
                            step: step.clone(),
                        }),
                    );
                    if let Err(error) = result {
                        self.trade_abort(cx, not_sent(error));
                        continue;
                    }
                }
                Step::Mode { .. } => {
                    let result = self.signed(
                        cx,
                        Method::Get,
                        "/v3/accountinfo",
                        vec![],
                        None,
                        Pending::Trade(Request {
                            command,
                            step: step.clone(),
                        }),
                    );
                    if let Err(error) = result {
                        self.trade_abort(cx, not_sent(error));
                        continue;
                    }
                }
            }
            self.trading.waiting = true;
            return;
        }
    }
    fn trade_abort(&mut self, cx: &mut Cx<'_, Pending>, mut error: VenueError) {
        if let Some(mut job) = self.trading.active.take() {
            if job.unread {
                self.account_refresh(cx);
            }
            // Earlier cascade findings, and every linked entry whose cascade never ran.
            job.notes
                .extend(job.steps.iter().filter_map(|step| match step {
                    Step::Cascade(call) => call.pending(),
                    _ => None,
                }));
            // Its entry's cancel went through, so this one call failing says nothing of WOO itself.
            if job.effective
                && !job.notes.is_empty()
                && error.kind == Some(ErrorKind::VenueUnavailable)
            {
                error.kind = None;
            }
            if !job.notes.is_empty() {
                error.message = cascade::with_notes(std::mem::take(&mut error.message), &job.notes);
                if job.notes.iter().any(|(_, lost)| *lost) {
                    error.outcome = Some(Outcome::Unknown);
                }
            }
            if let Some(report) = job.split_report.as_mut() {
                if error.outcome == Some(Outcome::Unknown)
                    && !error.presents
                    && !error
                        .message
                        .contains(safe_cex_engine::UNKNOWN_OUTCOME_TEXT)
                {
                    error.message = format!(
                        "{}; {}",
                        error.message,
                        safe_cex_engine::UNKNOWN_OUTCOME_TEXT
                    );
                }
                report.failed(&error);
            }
            if !job.ids.is_empty() {
                error.message = format!(
                    "{}; accepted native IDs: {}",
                    error.message,
                    json(&job.ids).unwrap()
                );
                error = error.partial_ids(&job.ids);
            }
            if (job.effective || !job.ids.is_empty())
                && matches!(error.outcome, Some(Outcome::Rejected | Outcome::NotSent))
            {
                error.outcome = None;
            }
            let mut event = None;
            if let Some(report) = job.split_report.as_ref() {
                if error.outcome == Some(Outcome::Unknown) {
                    cx.command_error(job.command, error.message.clone());
                    let event = report.unknown_event(job.command, &job.ids);
                    cx.event(event.level, event.code, event.message, event.fields);
                }
                error = report.attach(error);
            } else {
                event = job.unknown_event(cx.now, &error);
            }
            error.presents |= !job.notes.is_empty();
            let error = job.beside_cancel(error);
            if let Some(root) = &job.root {
                let _ = cx.fail_context(root, error);
            } else {
                cx.fail(job.command, error);
            }
            emit_unknown(cx, event);
        }
        self.trading.waiting = false;
    }
    fn trade_write_failed(&mut self, cx: &mut Cx<'_, Pending>, step: &Step, mut error: VenueError) {
        if error.outcome == Some(Outcome::Unknown)
            && let Some(job) = &mut self.trading.active
            && job.telemetry_unknown.is_none()
        {
            job.telemetry_unknown = job.telemetry_write;
        }
        if let Step::Write {
            accepted: Accepted::CancelAll,
            path,
            ..
        } = step
        {
            // The two cancel families are independent; neither ambiguous write is retried.
            let job = self.trading.active.as_mut().unwrap();
            error.message = format!("{path}: {}", error.message);
            job.errors.push(error);
        } else {
            self.trade_config_finished(step);
            self.trade_abort(cx, error);
        }
    }
    /// Retries a config read, including confirmation after an accepted leverage write.
    fn trade_retry_read(&mut self, cx: &mut Cx<'_, Pending>, step: Step, error: &str) {
        let original = step.clone();
        let retry = match step {
            Step::Leverage {
                symbol,
                expected,
                revision,
                attempt,
            } if attempt < 2 => Some(Step::Leverage {
                symbol,
                expected,
                revision,
                attempt: attempt + 1,
            }),
            Step::Mode {
                hedged,
                revision,
                attempt,
                unconfirmed_write,
            } if attempt < 2 => Some(Step::Mode {
                hedged,
                revision,
                attempt: attempt + 1,
                unconfirmed_write,
            }),
            _ => None,
        };
        if let Some(step) = retry {
            self.trading.active.as_mut().unwrap().steps.push_front(step);
            self.trading.timer = Some(cx.set_timer(250.0));
        } else {
            self.trade_config_finished(&original);
            let error = match original {
                Step::Mode {
                    unconfirmed_write: Some(mut failure),
                    ..
                } => {
                    failure.message = format!(
                        "{}; mode readback remains unconfirmed: {error}",
                        failure.message
                    );
                    *failure
                }
                Step::Leverage {
                    expected: Some(_), ..
                } => VenueError::new(format!(
                    "WOO leverage write was accepted, but readback remains unconfirmed: {error}"
                ))
                .outcome(Outcome::Unknown),
                _ => not_sent(error),
            };
            self.trade_abort(cx, error);
            self.trade_pump(cx);
        }
    }
    fn trade_config_finished(&mut self, step: &Step) {
        match step {
            Step::Write {
                accepted:
                    Accepted::Leverage {
                        symbol, revision, ..
                    },
                ..
            }
            | Step::Leverage {
                symbol, revision, ..
            } => self.account_config_write_finished(symbol, *revision),
            Step::Write {
                accepted: Accepted::Mode { revision, .. },
                ..
            }
            | Step::Mode { revision, .. } => self.account_config_write_finished("$mode", *revision),
            _ => (),
        }
    }
    pub(crate) fn trade_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        response: Response<'_>,
    ) {
        if !self
            .trading
            .active
            .as_ref()
            .is_some_and(|j| j.command == request.command)
        {
            return;
        }
        self.trading.waiting = false;
        let accepted_ids = self.trading.active.as_ref().unwrap().ids.len();
        if let Step::Write { .. } = request.step
            && let Some(report) = self.trading.active.as_mut().unwrap().split_report.as_mut()
        {
            report.status = Some(response.status);
        }
        if matches!(request.step, Step::Write { .. })
            && let Some(job) = &mut self.trading.active
            && let Some((_, status)) = &mut job.telemetry_write
        {
            *status = Some(response.status);
        }
        if let Step::Cascade(call) = request.step {
            self.cascade_answer(cx, call, Ok(&response));
            self.trade_pump(cx);
            return;
        }
        if let Step::Swap(swap) = request.step {
            if swap.write() {
                let job = self.trading.active.as_mut().unwrap();
                if let Some((_, status)) = &mut job.telemetry_write {
                    *status = Some(response.status);
                }
                if let Some(report) = job.split_report.as_mut() {
                    report.status = Some(response.status);
                }
            }
            self.swap_answer(cx, swap, swap::Answer::Reply(&response));
            self.trade_pump(cx);
            return;
        }
        if let Step::Touch { ref symbol, side } = request.step {
            #[derive(Deserialize)]
            struct Touch {
                #[serde(default)]
                asks: Vec<TouchLevel>,
                #[serde(default)]
                bids: Vec<TouchLevel>,
            }
            #[derive(Deserialize)]
            struct TouchLevel {
                #[serde(deserialize_with = "number")]
                price: f64,
            }
            if response.status < 400
                && let Ok(t) = serde_json::from_str::<Touch>(response.body)
                && let Some(p) = if side == OrderSide::Buy {
                    t.asks.first()
                } else {
                    t.bids.first()
                }
                && positive(p.price)
            {
                self.trading
                    .active
                    .as_mut()
                    .unwrap()
                    .touches
                    .insert((symbol.clone(), side), p.price);
            }
            self.trade_pump(cx);
            return;
        }
        if let Step::TrailingRead(read) = request.step {
            match self.trailing_edit(cx, &read, &response) {
                Ok(step) => self.trading.active.as_mut().unwrap().steps.push_front(step),
                Err(error) => self.trade_abort(cx, not_sent(error)),
            }
            self.trade_pump(cx);
            return;
        }
        let envelope = match accepted(&response) {
            Ok(e) => e,
            Err(error) => {
                if matches!(request.step, Step::Mode { .. } | Step::Leverage { .. }) {
                    self.trade_retry_read(cx, request.step, &error);
                    return;
                }
                let error = answer_failure(&response, error);
                if let Step::Write {
                    accepted: Accepted::Mode { hedged, revision },
                    ..
                } = request.step
                    && error
                        .message
                        .to_lowercase()
                        .contains("position mode remains unchanged")
                {
                    self.trading
                        .active
                        .as_mut()
                        .unwrap()
                        .steps
                        .push_front(Step::Mode {
                            hedged,
                            revision,
                            attempt: 0,
                            unconfirmed_write: (error.outcome == Some(Outcome::Unknown))
                                .then(|| Box::new(error)),
                        });
                    self.trade_pump(cx);
                    return;
                }
                self.trade_write_failed(cx, &request.step, error);
                self.trade_pump(cx);
                return;
            }
        };
        let outcome: Result<(), String> = (|| {
            match &request.step {
                Step::Write { accepted, .. } => {
                    if nested_refusal(&envelope) {
                        return Err(NOT_ACCEPTED.into());
                    }
                    match accepted {
                        Accepted::Regular(_, _, link) => {
                            #[derive(Deserialize)]
                            struct Placed {
                                #[serde(deserialize_with = "id")]
                                order_id: String,
                            }
                            let result: Placed =
                                serde_json::from_str(response.body).map_err(|e| e.to_string())?;
                            if !native_id(&result.order_id) {
                                return Err("WOO placement returned an invalid native ID".into());
                            }
                            if let Some(stem) = link {
                                self.trading.links.insert(result.order_id.clone(), *stem);
                            }
                            self.trading
                                .active
                                .as_mut()
                                .unwrap()
                                .ids
                                .push(result.order_id);
                        }
                        Accepted::Algo(_) => {
                            let rows = algo_receipts(envelope.payload()?)?;
                            self.trading
                                .active
                                .as_mut()
                                .unwrap()
                                .ids
                                .extend(rows.into_iter().map(|r| r.order_id));
                        }
                        Accepted::CancelAll => (),
                        Accepted::TrailingEdit(id) => {
                            #[derive(Deserialize)]
                            struct Edit {
                                status: Option<String>,
                            }
                            let edit: Option<Edit> = envelope
                                .data
                                .and_then(|data| serde_json::from_str(data.get()).ok());
                            if edit.and_then(|e| e.status).as_deref() != Some("EDIT_SENT") {
                                return Err("WOO didn't confirm the trailing stop edit".into());
                            }
                            self.trading.active.as_mut().unwrap().ids.push(id.clone());
                        }
                        Accepted::Ids(ids) => self
                            .trading
                            .active
                            .as_mut()
                            .unwrap()
                            .ids
                            .extend(ids.iter().cloned()),
                        Accepted::Leverage {
                            symbol,
                            leverage,
                            revision,
                        } => {
                            self.trading
                                .active
                                .as_mut()
                                .unwrap()
                                .steps
                                .push_front(Step::Leverage {
                                    symbol: symbol.clone(),
                                    expected: Some(*leverage),
                                    revision: *revision,
                                    attempt: 0,
                                })
                        }
                        Accepted::Mode { hedged, revision } => self
                            .trading
                            .active
                            .as_mut()
                            .unwrap()
                            .steps
                            .push_front(Step::Mode {
                                hedged: *hedged,
                                revision: *revision,
                                attempt: 0,
                                unconfirmed_write: None,
                            }),
                    }
                    if !matches!(accepted, Accepted::Leverage { .. } | Accepted::Mode { .. }) {
                        cx.store.invalidate_order_snapshots();
                        // Reading after every leg spent WOO's request limit mid-ladder
                        // (TEAL-1219): the private stream carries the account until the last.
                        let job = self.trading.active.as_mut().unwrap();
                        job.unread = (job.steps.iter()).any(|s| matches!(s, Step::Write { .. }));
                        if !job.unread {
                            self.account_refresh(cx);
                        }
                    }
                }
                Step::Leverage {
                    symbol,
                    expected,
                    revision,
                    ..
                } => {
                    #[derive(Deserialize)]
                    struct Leverage {
                        symbol: String,
                        margin_mode: Option<String>,
                        position_mode: String,
                        details: Vec<Detail>,
                    }
                    #[derive(Deserialize)]
                    struct Detail {
                        position_side: String,
                        #[serde(deserialize_with = "number")]
                        leverage: f64,
                    }
                    let data: Leverage =
                        serde_json::from_str(envelope.payload()?).map_err(|e| e.to_string())?;
                    let m = cx.store.market(symbol).unwrap();
                    if data.symbol != native(m)
                        || data
                            .margin_mode
                            .as_deref()
                            .is_some_and(|mode| mode != "CROSS")
                        || data.position_mode != "ONE_WAY"
                        || data.details.len() != 1
                        || data.details[0].position_side != "BOTH"
                        || !positive(data.details[0].leverage)
                        || data.details[0].leverage.fract() != 0.0
                        || expected.is_some_and(|v| v != data.details[0].leverage)
                    {
                        return Err(
                            "WOO leverage readback did not match the requested scope/value".into(),
                        );
                    }
                    self.account_leverage_applied(
                        cx,
                        symbol,
                        data.details[0].leverage,
                        data.margin_mode.as_ref().map(|_| MarginType::Cross),
                        *revision,
                    );
                }
                Step::Mode {
                    hedged, revision, ..
                } => {
                    #[derive(Deserialize)]
                    #[serde(rename_all = "camelCase")]
                    struct Account {
                        account_mode: String,
                        position_mode: String,
                    }
                    let data: Account =
                        serde_json::from_str(envelope.payload()?).map_err(|e| e.to_string())?;
                    if data.account_mode != "FUTURES"
                        || data.position_mode != if *hedged { "HEDGE_MODE" } else { "ONE_WAY" }
                    {
                        return Err(
                            "WOO position mode readback did not match the requested mode".into(),
                        );
                    }
                    self.account_mode_applied(cx, *hedged, *revision);
                    self.account_refresh(cx);
                }
                _ => (),
            }
            Ok(())
        })();
        match outcome {
            Ok(()) => {
                if let Step::Write { .. } = &request.step
                    && let Some(job) = self.trading.active.as_mut()
                {
                    job.effective = true;
                    if let Some(report) = job.split_report.as_mut() {
                        report.placed(&job.ids[accepted_ids..]);
                    }
                }
            }
            Err(error) => {
                if matches!(request.step, Step::Mode { .. } | Step::Leverage { .. }) {
                    self.trade_retry_read(cx, request.step, &error);
                    return;
                }
                // An explicit `success: false` ack is a refusal without a code table.
                let error = if error == NOT_ACCEPTED {
                    VenueError::new(error)
                } else {
                    VenueError::new(error).outcome(Outcome::Unknown)
                };
                self.trade_write_failed(cx, &request.step, error);
            }
        }
        self.trade_pump(cx);
    }
    /// Signing/preparation failed before this physical write. Keep earlier job evidence.
    pub(crate) fn trade_sign_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        mut error: VenueError,
    ) {
        if let Step::Swap(swap) = request.step {
            if self
                .trading
                .active
                .as_ref()
                .is_some_and(|job| job.command == request.command)
            {
                self.trading.waiting = false;
                self.swap_answer(cx, swap, swap::Answer::Unsent(error));
                self.trade_pump(cx);
            }
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if !matches!(request.step, Step::Write { .. })
            && error.kind == Some(ErrorKind::RateLimited)
            && error.outcome == Some(Outcome::NotSent)
        {
            if !self
                .trading
                .active
                .as_ref()
                .is_some_and(|job| job.command == request.command)
            {
                return;
            }
            match &request.step {
                Step::Leverage {
                    expected: Some(_), ..
                }
                | Step::Mode { .. } => {
                    error.outcome = Some(Outcome::Unknown);
                    if let Step::Mode {
                        unconfirmed_write: Some(previous),
                        ..
                    } = &request.step
                    {
                        let detail = error.message;
                        error = previous.clone().outcome(Outcome::Unknown);
                        error.message = format!("{}; {}", error.message, detail);
                    }
                }
                Step::Cascade(call) => {
                    self.trading
                        .active
                        .as_mut()
                        .unwrap()
                        .notes
                        .push((call.unsent(&error.message), false));
                }
                _ => {}
            }
            self.trade_config_finished(&request.step);
            self.trade_abort(cx, error);
            self.trade_pump(cx);
            return;
        }
        if let Step::Cascade(call) = &request.step {
            if self
                .trading
                .active
                .as_ref()
                .is_some_and(|job| job.command == request.command)
            {
                self.trading.waiting = false;
                let note = call.unsent(&error.message);
                self.trading
                    .active
                    .as_mut()
                    .unwrap()
                    .notes
                    .push((note, false));
                self.trade_pump(cx);
            }
            return;
        }
        if !matches!(request.step, Step::Write { .. }) {
            self.trade_failed(cx, request, &error.message);
            return;
        }
        let Some(job) = self
            .trading
            .active
            .as_ref()
            .filter(|job| job.command == request.command)
        else {
            return;
        };
        error.outcome = Some(Outcome::NotSent);
        if !job.errors.is_empty() {
            let message = job
                .errors
                .iter()
                .map(|e| e.message.as_str())
                .collect::<Vec<_>>()
                .join_with("; ");
            let signing_failure = error.message;
            error = job
                .errors
                .iter()
                .find(|e| e.kind == Some(ErrorKind::RateLimited))
                .unwrap_or(&job.errors[0])
                .clone();
            error.message = format!("{message}; {signing_failure}");
            error.outcome = job
                .errors
                .iter()
                .any(|e| e.outcome == Some(Outcome::Unknown))
                .then_some(Outcome::Unknown);
        }
        self.trade_config_finished(&request.step);
        self.trade_abort(cx, error);
        self.trade_pump(cx);
    }
    pub(crate) fn trade_failed(&mut self, cx: &mut Cx<'_, Pending>, request: Request, error: &str) {
        if !self
            .trading
            .active
            .as_ref()
            .is_some_and(|j| j.command == request.command)
        {
            return;
        }
        self.trading.waiting = false;
        match request.step {
            Step::Touch { .. } => self.trade_pump(cx),
            Step::Cascade(call) => {
                self.cascade_answer(cx, call, Err(error));
                self.trade_pump(cx);
            }
            Step::Swap(swap) => {
                self.swap_answer(cx, swap, swap::Answer::Lost(error));
                self.trade_pump(cx);
            }
            Step::TrailingRead(_) => {
                self.trade_abort(cx, not_sent(TRAILING_UNREAD));
                self.trade_pump(cx);
            }
            Step::Mode { .. } | Step::Leverage { .. } => {
                self.trade_retry_read(cx, request.step, error)
            }
            _ => {
                let error = VenueError::new(error)
                    .kind(ErrorKind::Network)
                    .outcome(Outcome::Unknown);
                self.trade_write_failed(cx, &request.step, error);
                self.trade_pump(cx);
            }
        }
    }
    pub(crate) fn trade_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) -> bool {
        if self.trading.timer == Some(timer) {
            self.trading.timer = None;
            self.trade_pump(cx);
            true
        } else {
            false
        }
    }
}

/// WOO answered, and the answer says no.
const NOT_ACCEPTED: &str = "WOO mutation was not accepted";
fn accepted<'a>(response: &Response<'a>) -> Result<Envelope<'a>, String> {
    let envelope = Envelope::checked(response.body)?;
    if response.status >= 400 {
        return Err(format!(
            "WOO HTTP {}: {}",
            response.status, envelope.message
        ));
    }
    Ok(envelope)
}
/// The body that edits one leg of a whole-position algo in place.
fn leg_edit(
    id: &str,
    trigger_price: Option<String>,
    trigger_price_type: Option<&'static str>,
    quantity: Option<String>,
) -> Result<String, String> {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Edit<'a> {
        child_orders: [ChildEdit<'a>; 1],
    }
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct ChildEdit<'a> {
        algo_order_id: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        trigger_price: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        trigger_price_type: Option<&'static str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        quantity: Option<String>,
    }
    json(&Edit {
        child_orders: [ChildEdit {
            algo_order_id: id,
            trigger_price,
            trigger_price_type,
            quantity,
        }],
    })
}
fn edit_leg(
    root: &str,
    id: &str,
    trigger_price: Option<String>,
    trigger_price_type: Option<&'static str>,
    quantity: Option<String>,
) -> Result<Step, String> {
    Ok(write(
        Method::Put,
        format!("/v3/algo/order/{root}"),
        vec![],
        Some(leg_edit(id, trigger_price, trigger_price_type, quantity)?),
        Accepted::Ids(vec![id.into()]),
    ))
}
/// A successful envelope can still hold a result that says no.
fn nested_refusal(envelope: &Envelope<'_>) -> bool {
    #[derive(Deserialize)]
    struct Ack {
        success: Option<bool>,
    }
    envelope.data.is_some_and(|data| {
        serde_json::from_str::<Ack>(data.get()).is_ok_and(|ack| ack.success == Some(false))
    })
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AlgoReceipt {
    #[serde(deserialize_with = "id")]
    order_id: String,
    #[serde(default)]
    algo_type: String,
}
/// What an accepted algo placement created: at least one row, each with a native ID.
fn algo_receipts(data: &str) -> Result<Vec<AlgoReceipt>, String> {
    #[derive(Deserialize)]
    struct Rows {
        rows: Vec<AlgoReceipt>,
    }
    let rows = serde_json::from_str::<Rows>(data).map_or_else(|_| vec![], |r| r.rows);
    if rows.is_empty() || rows.iter().any(|r| !native_id(&r.order_id)) {
        return Err("WOO algo placement returned no valid native IDs".into());
    }
    Ok(rows)
}
/// Refused before any request was sent.
fn not_sent(message: impl Into<String>) -> VenueError {
    VenueError::new(message).outcome(Outcome::NotSent)
}

/// "Insufficient position for reduce only order.": WOO's `errorCode` under its
/// generic `-1012`, captured from a flat account (tests/fixtures/reduce-only-refusal.json).
const REDUCE_ONLY_ERROR_CODE: i64 = 302_138;

/// A trailing value out of range or off the price tick, under WOO's generic `-1000`.
/// Captured live editing a trailing stop, which kept working with its old value (TEAL-249).
const TRAILING_VALUE_ERROR_CODES: [i64; 2] = [317_065, 317_074];

#[derive(Deserialize)]
struct CodedRefusal {
    code: i64,
    #[serde(rename = "errorCode")]
    error_code: i64,
    message: String,
}

/// Only the exact captured shape: a 400 whose integer `code`, integer `errorCode`
/// and string `message` all parse. Anything else keeps the ordinary classification.
fn coded_refusal(response: &Response<'_>) -> Option<CodedRefusal> {
    let refusal = serde_json::from_str::<CodedRefusal>(response.body).ok()?;
    (response.status == 400).then_some(refusal)
}

fn reduce_only_refusal(response: &Response<'_>) -> Option<VenueError> {
    coded_refusal(response)
        .filter(|r| (r.code, r.error_code) == (-1012, REDUCE_ONLY_ERROR_CODE))
        .map(|r| VenueError::reduce_only_refused(r.message).venue_code("-1012"))
}

/// WOO already holds a whole-position order on this side (captured live, 2026-12-27).
fn second_positional(response: &Response<'_>) -> bool {
    coded_refusal(response).is_some_and(|r| {
        (r.code, r.error_code) == (-1012, 90_000)
            && r.message.contains("at most one positional TP/SL order")
    })
}

fn trailing_value_refusal(response: &Response<'_>, message: &str) -> Option<VenueError> {
    coded_refusal(response)
        .filter(|r| r.code == -1000 && TRAILING_VALUE_ERROR_CODES.contains(&r.error_code))
        .map(|_| {
            VenueError::new(message)
                .venue_code("-1000")
                .kind(ErrorKind::Rejected)
                .outcome(Outcome::Rejected)
        })
}

/// A refused write answer, classified by HTTP status and WOO's documented
/// error codes. Rate limits, 408/5xx and malformed answers do not prove a refusal.
pub(crate) fn answer_failure(response: &Response<'_>, message: String) -> VenueError {
    #[derive(Deserialize)]
    struct Code {
        code: Option<i64>,
        success: Option<bool>,
    }
    if let Some(refusal) =
        reduce_only_refusal(response).or_else(|| trailing_value_refusal(response, &message))
    {
        return refusal;
    }
    let error = VenueError::new(message);
    let rejected = |error: VenueError, kind| error.kind(kind).outcome(Outcome::Rejected);
    let parsed = serde_json::from_str::<Code>(response.body).ok();
    let code = parsed.as_ref().and_then(|c| c.code);
    let error = match code {
        Some(code) => error.venue_code(code.to_string()),
        None => error,
    };
    if second_positional(response) {
        return rejected(error, ErrorKind::Rejected);
    }
    match (response.status, code) {
        (429, _) | (_, Some(-1003)) => error.kind(ErrorKind::RateLimited).outcome(Outcome::Unknown),
        (408 | 500.., _) => error.outcome(Outcome::Unknown),
        (_, Some(-1001 | -1002)) | (401, _) => rejected(error, ErrorKind::AuthInvalid),
        (403, _) => rejected(error, ErrorKind::AuthPermission),
        (_, Some(-1000 | -1011 | -1012)) => error.outcome(Outcome::Unknown),
        (_, Some(-1004 | -1005 | -1006 | -1008 | -1101 | -1102 | -1103)) => {
            rejected(error, ErrorKind::Rejected)
        }
        // A 2xx that is not an explicit `success: false` refusal proves nothing.
        _ if response.status < 400 && parsed.is_none_or(|c| c.success != Some(false)) => {
            error.outcome(Outcome::Unknown)
        }
        (400..=499, None) => rejected(error, ErrorKind::Rejected),
        _ => error,
    }
}
