//! Contract V3 writes. A command is planned completely before its first write;
//! subsequent steps run only after the previous acknowledgement. Writes are
//! never retried, including when the transport cannot determine their outcome.
use crate::{Pending, Task, WeexFutures};
use safe_cex_engine::text::JoinWith;
#[path = "trading/context.rs"]
mod context;
use context::{Entry, record};
use safe_cex_engine::Level;
use safe_cex_engine::credential_selection::CredentialRole;
use safe_cex_engine::log::code;
use safe_cex_engine::model::{
    MarginType, Order, OrderExtra, OrderIdentityKind, OrderIdentityReceipt, OrderSide, OrderStatus,
    OrderType, PlaceOrderOpts, PositionSide, StopTriggerType, TimeInForce,
};
use safe_cex_engine::request_context::plan::Slot;
use safe_cex_engine::request_context::{Context, Plan};
use safe_cex_engine::write_plan::{Element, ElementResult, WritePlan};
use safe_cex_engine::{
    Command, CommandId, Cx, ErrorKind, Method, Outcome, Response, UNKNOWN_OUTCOME_TEXT, VenueError,
    num,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};

#[derive(Default)]
pub(crate) struct State {
    jobs: HashMap<CommandId, Job>,
    brackets: HashMap<String, Brackets>,
    /// Published `buyLimitPriceRatio`/`sellLimitPriceRatio` by symbol; zero is unpublished.
    pub(crate) price_limits: HashMap<String, (f64, f64)>,
}
#[derive(Clone, Copy)]
struct Brackets {
    tp: Option<StopTriggerType>,
    sl: Option<StopTriggerType>,
}
struct Job {
    steps: VecDeque<Step>,
    plan: Plan,
    native_ids: Vec<String>,
    continue_on_error: bool,
    refresh: bool,
    hedged: Option<bool>,
    /// An amend's symbol, once its cancel is proven and its replacement is issued.
    replacing: Option<String>,
    /// Named orders to cancel: a refused one does not stop the ones after it.
    cancels_named: bool,
    /// What stayed: the attached legs never sent, then each order WEEX refused to cancel.
    stayed: Vec<String>,
    refused: bool,
    journal: WritePlan,
    next_element: usize,
    native_unknown: Option<(safe_cex_engine::RequestId, u16)>,
    engine_unknown: bool,
}
impl Job {
    fn retain_native_unknown(&mut self, request: &Request, status: u16) {
        self.native_unknown.get_or_insert((
            request
                .released_request
                .expect("response follows signing release"),
            status,
        ));
    }

    /// Every Plan terminal calls this first: a retained native Unknown reports
    /// once unless a released engine failure owns this Plan's report.
    fn emit_native_unknown(&mut self, cx: &mut Cx<'_, Pending>, command: CommandId) {
        if self.engine_unknown {
            return;
        }
        let Some((request, status)) = self.native_unknown.take() else {
            return;
        };
        let error = self.journal.attach(unknown(UNKNOWN_OUTCOME_TEXT));
        let event = crate::unknown_telemetry::project(&safe_cex_engine::EngineUnknownOutcome {
            now: cx.now,
            command,
            request,
            status: Some(status),
            error: &error,
        });
        cx.event(event.level, event.code, event.message, event.fields);
    }

    fn gone_note(&self, unknown: bool) -> Option<String> {
        self.replacing
            .as_deref()
            .filter(|_| self.native_ids.is_empty())
            .map(|symbol| safe_cex_engine::error::order_gone_text(symbol, unknown))
            .or_else(|| (!self.stayed.is_empty()).then(|| self.stayed.join_with(" ")))
    }
}
pub(crate) struct Request {
    command: CommandId,
    call: Call,
    revision: u64,
    plan: Plan,
    slot: Slot,
    context: Context,
    elements: std::ops::Range<usize>,
    released_request: Option<safe_cex_engine::RequestId>,
}
struct ReplacementGuard {
    id: String,
    symbol: String,
    amount: f64,
    filled: f64,
}
/// Attached legs a cancel named without their entry: they stay, the other orders are cancelled.
struct KeptLegs {
    entry: String,
    legs: Vec<String>,
}
fn kept_text(kept: &[KeptLegs]) -> String {
    kept.iter()
        .map(|KeptLegs { entry, legs }| {
            let named = legs.join_with(", ");
            if legs.len() == 1 {
                format!("Order {named} is attached to order {entry}, so it wasn’t cancelled: WEEX would cancel the whole order with it. To remove it, cancel order {entry} and place it again.")
            } else {
                format!("Orders {named} are attached to order {entry}, so they weren’t cancelled: WEEX would cancel the whole order with them. To remove them, cancel order {entry} and place it again.")
            }
        })
        .collect::<Vec<_>>()
        .join_with(" ")
}
fn refused_text(call: &Call, reason: &str) -> String {
    let reason = reason.trim_end_matches('.');
    match call {
        Call::Cancel { native, .. } if native.len() == 1 => {
            let id = &native[0];
            let own = reason
                .strip_prefix(id.as_str())
                .and_then(|rest| rest.strip_prefix(": "))
                .unwrap_or(reason);
            format!("Order {id} wasn’t cancelled: {own}.")
        }
        // A batch's reasons name their own orders.
        _ => format!("Some orders weren’t cancelled: {reason}."),
    }
}
struct Step {
    replacement: Option<ReplacementGuard>,
    method: Method,
    path: &'static str,
    query: String,
    body: Option<String>,
    call: Call,
}
enum Call {
    Place {
        orders: Vec<Order>,
        batch: bool,
        protective: bool,
        brackets: Option<Brackets>,
    },
    Cancel {
        before: Vec<Order>,
        native: Vec<String>,
        all: bool,
    },
    Amend {
        before: Box<Order>,
        price: f64,
    },
    Leverage {
        symbol: String,
        leverage: f64,
        side: Option<PositionSide>,
    },
    Margin {
        symbol: String,
        margin: MarginType,
    },
    Mode {
        symbol: String,
        hedged: bool,
    },
}
impl Call {
    fn element_count(&self) -> usize {
        match self {
            Self::Place { orders, .. } => orders.len(),
            _ => 1,
        }
    }
    fn element_clients(&self) -> Vec<Option<String>> {
        match self {
            Self::Place { orders, .. } => {
                orders.iter().map(|o| o.client_order_id.clone()).collect()
            }
            _ => vec![None],
        }
    }
    fn cancels(&self) -> bool {
        matches!(self, Self::Cancel { .. })
    }
    fn changes_settings(&self) -> bool {
        matches!(
            self,
            Self::Leverage { .. } | Self::Margin { .. } | Self::Mode { .. }
        )
    }
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Regular {
    symbol: String,
    side: &'static str,
    position_side: &'static str,
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    time_in_force: Option<&'static str>,
    quantity: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    price: Option<String>,
    new_client_order_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    reduce_only: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tp_trigger_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sl_trigger_price: Option<String>,
    #[serde(rename = "TpWorkingType", skip_serializing_if = "Option::is_none")]
    tp_working_type: Option<&'static str>,
    #[serde(rename = "SlWorkingType", skip_serializing_if = "Option::is_none")]
    sl_working_type: Option<&'static str>,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Conditional {
    symbol: String,
    side: &'static str,
    position_side: &'static str,
    #[serde(rename = "type")]
    kind: &'static str,
    quantity: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    price: Option<String>,
    trigger_price: String,
    client_algo_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    preset_take_profit_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    preset_stop_loss_price: Option<String>,
    #[serde(rename = "TpWorkingType", skip_serializing_if = "Option::is_none")]
    tp_working_type: Option<&'static str>,
    #[serde(rename = "SlWorkingType", skip_serializing_if = "Option::is_none")]
    sl_working_type: Option<&'static str>,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Protective {
    symbol: String,
    client_algo_id: String,
    plan_type: &'static str,
    trigger_price: String,
    execute_price: &'static str,
    quantity: String,
    position_side: &'static str,
    trigger_price_type: &'static str,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Batch {
    batch_orders: Vec<Regular>,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CancelBatch {
    order_id_list: Vec<String>,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AmendProtective {
    order_id: String,
    trigger_price: String,
    execute_price: String,
    trigger_price_type: &'static str,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Leverage {
    symbol: String,
    margin_type: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    cross_leverage: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    isolated_long_leverage: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    isolated_short_leverage: Option<String>,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Margin {
    symbol: String,
    margin_type: &'static str,
    separated_type: &'static str,
}
#[derive(Deserialize)]
#[serde(untagged)]
enum Id {
    Text(String),
    Number(u64),
}
impl Id {
    fn id(&self) -> Result<String, String> {
        let text = match self {
            Self::Text(s) => s.clone(),
            Self::Number(n) => n.to_string(),
        };
        native_id(&text)?;
        Ok(text)
    }
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResultRow {
    #[serde(default)]
    order_id: Option<Id>,
    #[serde(default)]
    algo_id: Option<Id>,
    #[serde(default)]
    client_order_id: Option<String>,
    #[serde(default)]
    client_algo_id: Option<String>,
    success: bool,
    #[serde(default)]
    error_code: String,
    #[serde(default)]
    error_message: String,
}
impl ResultRow {
    fn aliases_consistent(&self) -> bool {
        let ids_match = match (&self.order_id, &self.algo_id) {
            (Some(order), Some(algo)) => order
                .id()
                .is_ok_and(|order| algo.id().is_ok_and(|algo| algo == order)),
            _ => true,
        };
        ids_match
            && match (&self.client_order_id, &self.client_algo_id) {
                (Some(order), Some(algo)) => order == algo,
                _ => true,
            }
    }
    /// Algo endpoints may answer with `algoId`/`clientAlgoId` instead.
    fn native(&self) -> Option<&Id> {
        self.order_id.as_ref().or(self.algo_id.as_ref())
    }
    fn client(&self) -> Option<&str> {
        self.client_order_id
            .as_deref()
            .or(self.client_algo_id.as_deref())
    }
    fn error(&self) -> String {
        if !self.error_message.is_empty() {
            self.error_message.clone()
        } else if !self.error_code.is_empty() {
            self.error_code.clone()
        } else {
            "WEEX order rejected".into()
        }
    }
}
#[derive(Deserialize)]
#[serde(untagged)]
enum Rows {
    Many(Vec<ResultRow>),
    One(ResultRow),
}
impl Rows {
    fn into_vec(self) -> Vec<ResultRow> {
        match self {
            Self::Many(v) => v,
            Self::One(v) => vec![v],
        }
    }
}
#[derive(Deserialize)]
#[serde(untagged)]
enum Code {
    Text(String),
    Number(i64),
}
impl Code {
    fn success(&self) -> bool {
        match self {
            Self::Text(s) => s == "200" || s == "0",
            Self::Number(n) => *n == 200 || *n == 0,
        }
    }
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MetadataResult {
    code: Option<Code>,
    success: Option<bool>,
    #[serde(default)]
    msg: String,
    symbol: Option<String>,
    margin_type: Option<String>,
    cross_leverage: Option<String>,
    isolated_long_leverage: Option<String>,
    isolated_short_leverage: Option<String>,
}

fn json(value: &impl Serialize) -> String {
    serde_json::to_string(value).expect("typed finite request")
}
fn native_id(id: &str) -> Result<u64, String> {
    if id.starts_with('0') || !id.bytes().all(|b| b.is_ascii_digit()) {
        return Err("WEEX requires an actual numeric order ID".into());
    }
    id.parse::<u64>()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| "WEEX invalid order ID".into())
}
fn valid_client_id(id: &str) -> bool {
    (1..=36).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".:/_-".contains(&b))
}
fn mint(cx: &Cx<'_, Pending>) -> Result<String, String> {
    safe_cex_crypto::uuid::uuid_with_entropy(|bytes| cx.fill_entropy(bytes))
        .map(|id| format!("ts{id}"))
}
fn working(t: StopTriggerType) -> Result<&'static str, String> {
    match t {
        StopTriggerType::MarkPrice => Ok("MARK_PRICE"),
        StopTriggerType::LastPrice => Ok("CONTRACT_PRICE"),
        StopTriggerType::IndexPrice => Err("WEEX index-price triggers are not supported".into()),
    }
}
fn margin_text(m: MarginType) -> &'static str {
    if m == MarginType::Isolated {
        "ISOLATED"
    } else {
        "CROSSED"
    }
}
fn mode_text(hedged: bool) -> &'static str {
    if hedged { "SEPARATED" } else { "COMBINED" }
}
fn algo(o: &Order) -> bool {
    matches!(
        o.kind,
        OrderType::Conditional
            | OrderType::StopLoss
            | OrderType::TakeProfit
            | OrderType::TrailingStopLoss
    ) || o.id.contains("__")
}
fn plain(o: &PlaceOrderOpts) -> bool {
    matches!(o.kind, OrderType::Limit | OrderType::Market)
        && o.trigger_price.is_none()
        && o.stop_loss.is_none()
        && o.take_profit.is_none()
}
fn batchable(o: &PlaceOrderOpts) -> bool {
    plain(o)
        && o.reduce_only != Some(true)
        && o.close != Some(true)
        && o.tp_trigger_type.is_none()
        && o.sl_trigger_type.is_none()
}
fn rounded(value: f64, step: f64) -> Result<f64, String> {
    let v = num::adjust(value, step);
    if value.is_finite() && value > 0.0 && v.is_finite() && v > 0.0 {
        Ok(v)
    } else {
        Err("WEEX price/quantity must be finite and positive after rounding".into())
    }
}
fn price(value: Option<f64>, step: f64) -> Result<Option<String>, String> {
    value.map(|v| rounded(v, step).map(num::format)).transpose()
}
/// Refused before any request was sent.
fn not_sent(message: impl Into<String>) -> VenueError {
    VenueError::new(message).outcome(Outcome::NotSent)
}
/// The write may have executed; reconcile before resending.
pub(crate) fn unknown(message: impl Into<String>) -> VenueError {
    VenueError::new(message).outcome(Outcome::Unknown)
}
fn post(path: &'static str, body: String, call: Call) -> Step {
    Step {
        replacement: None,
        method: Method::Post,
        path,
        query: String::new(),
        body: Some(body),
        call,
    }
}

impl WeexFutures {
    /// WEEX's published limit-price band, checked before an amend cancels (TEAL-244). WEEX
    /// does not name the band's reference price, so a breach of any live mark, last or index
    /// price refuses; without a published ratio or a live price nothing is guessed.
    fn price_limit_refusal(&self, cx: &Cx<'_, Pending>, opts: &PlaceOrderOpts) -> Option<String> {
        let tick = cx.store.market(&opts.symbol)?.precision.price;
        let price = num::adjust(opts.price?, tick);
        let (buy, sell) = self.trading.price_limits.get(&opts.symbol).copied()?;
        let ticker = cx.store.ticker(&opts.symbol)?;
        let references = [ticker.mark, ticker.last, ticker.index]
            .into_iter()
            .filter(|reference| reference.is_finite() && *reference > 0.0);
        let (direction, ratio, limit) = match opts.side {
            OrderSide::Buy if buy > 0.0 => (
                "above",
                buy,
                references.map(|r| r * (1.0 + buy)).reduce(f64::min)?,
            ),
            OrderSide::Sell if sell > 0.0 && sell < 1.0 => (
                "below",
                sell,
                references.map(|r| r * (1.0 - sell)).reduce(f64::max)?,
            ),
            _ => return None,
        };
        let breached = match opts.side {
            OrderSide::Buy => price > limit,
            OrderSide::Sell => price < limit,
        };
        breached.then(|| {
            format!(
                "Your {} order was not changed: WEEX refuses a {} limit {direction} {} ({}% from the current price)",
                opts.symbol,
                if opts.side == OrderSide::Buy { "buy" } else { "sell" },
                num::format(num::adjust(limit, 1e-8)),
                num::format(num::adjust(ratio * 100.0, 1e-6)),
            )
        })
    }
    fn replacement_brackets(
        &self,
        cx: &Cx<'_, Pending>,
        order: &Order,
    ) -> Result<Brackets, String> {
        if order
            .extra
            .as_ref()
            .is_some_and(|extra| !extra.take_profit_known || !extra.stop_loss_known)
        {
            return Err(
                "WEEX TP/SL details are not confirmed. Check the order on WEEX before editing."
                    .into(),
            );
        }
        if let Some(types) = self.trading.brackets.get(&order.id) {
            return Ok(*types);
        }
        if !algo(order) {
            // Imported regular orders have no per-leg children: use the row's
            // reported leg types, otherwise placement defaults (as TS does).
            let extra = order.extra.as_ref();
            return Ok(Brackets {
                tp: extra.and_then(|e| e.tp_trigger_type),
                sl: extra
                    .and_then(|e| e.sl_trigger_type)
                    .or(order.stop_loss.and(order.trigger_type)),
            });
        }
        let source = |kind| {
            cx.store
                .orders()
                .iter()
                .find(|child| {
                    child.parent_id.as_deref() == Some(order.id.as_str()) && child.kind == kind
                })
                .and_then(|child| child.trigger_type)
        };
        let tp = order
            .take_profit
            .map(|_| {
                source(OrderType::TakeProfit)
                    .ok_or("WEEX cannot preserve imported take-profit trigger type")
            })
            .transpose()?;
        let sl = order
            .stop_loss
            .map(|_| {
                source(OrderType::StopLoss)
                    .ok_or("WEEX cannot preserve imported stop-loss trigger type")
            })
            .transpose()?;
        Ok(Brackets { tp, sl })
    }
    fn plan_orders(
        &self,
        cx: &Cx<'_, Pending>,
        orders: Vec<PlaceOrderOpts>,
    ) -> Result<VecDeque<Step>, String> {
        if orders.iter().any(|order| {
            order.bybit_bbo.is_some() || order.bybit_slippage_tolerance_ticks.is_some()
        }) {
            return Err("Bybit BBO and TickSize controls are not supported by WEEX".into());
        }
        // AGT-115: the placeTpSlOrder payload carries no legs, so a stop-type entry would
        // drop them; refuse the whole command. Conditional entries carry them natively.
        if orders.iter().any(|o| {
            matches!(o.kind, OrderType::StopLoss | OrderType::TakeProfit)
                && o.stop_entry_with_attached_legs()
        }) {
            return Err(safe_cex_engine::model::stop_entry_legs_refusal("WEEX"));
        }
        // Validate every caller ID (including duplicates) before constructing a
        // job. No earlier row can escape when a later row is unhonorable.
        let mut seen = HashSet::new();
        for o in &orders {
            if let Some(id) = &o.client_order_id {
                if !plain(o) {
                    return Err("WEEX caller clientOrderId requires one regular order without brackets or triggers".into());
                }
                if !valid_client_id(id) {
                    return Err("WEEX clientOrderId must match ^[.A-Z:/a-z0-9_-]{1,36}$".into());
                }
                if !seen.insert(id.clone()) {
                    return Err("WEEX duplicate clientOrderId in batch".into());
                }
            }
        }
        let mut steps = VecDeque::new();
        let mut regular = Vec::new();
        let mut optimistic = Vec::new();
        for o in orders {
            let m = cx
                .store
                .market(&o.symbol)
                .ok_or_else(|| format!("Market {} not found", o.symbol))?;
            let full_protective =
                matches!(o.kind, OrderType::StopLoss | OrderType::TakeProfit) && o.amount == 0.0;
            let amount = if full_protective {
                0.0
            } else {
                rounded(o.amount, m.precision.amount)?
            };
            if o.client_order_id.is_some()
                && m.limits.amount.max > 0.0
                && amount > m.limits.amount.max
            {
                return Err(
                    "WEEX order exceeds market maximum size; a caller ID cannot span orders".into(),
                );
            }
            if !full_protective && amount < m.limits.amount.min {
                return Err("WEEX order quantity below market minimum".into());
            }
            let p = price(o.price, m.precision.price)?;
            let tp = price(o.take_profit, m.precision.price)?;
            let sl = price(o.stop_loss, m.precision.price)?;
            let tp_type = o.tp_trigger_type.unwrap_or(StopTriggerType::LastPrice);
            let sl_type = o.sl_trigger_type.unwrap_or(StopTriggerType::MarkPrice);
            let tp_working = tp.as_ref().map(|_| working(tp_type)).transpose()?;
            let sl_working = sl.as_ref().map(|_| working(sl_type)).transpose()?;
            let side = if o.side == OrderSide::Buy {
                "BUY"
            } else {
                "SELL"
            };
            let position_side = if (o.side == OrderSide::Buy) != o.reduce_only.unwrap_or(false) {
                "LONG"
            } else {
                "SHORT"
            };
            let id = match &o.client_order_id {
                Some(id) => id.clone(),
                None => mint(cx)?,
            };
            if !seen.insert(format!("native:{id}")) {
                return Err("WEEX duplicate generated clientOrderId".into());
            }
            let trigger = if o.kind == OrderType::Conditional {
                price(o.trigger_price, m.precision.price)?
            } else {
                None
            };
            let display_price = if o.kind == OrderType::Conditional {
                trigger.as_ref().map(|p| num::parse(p)).unwrap_or(0.0)
            } else {
                p.as_ref().map(|p| num::parse(p)).unwrap_or(0.0)
            };
            let bracket_types =
                (o.take_profit.is_some() || o.stop_loss.is_some()).then_some(Brackets {
                    tp: o.tp_trigger_type,
                    sl: o.sl_trigger_type,
                });
            let row = Order {
                id: format!("__weex_creating_{id}"),
                parent_id: None,
                status: OrderStatus::Creating,
                symbol: o.symbol.clone(),
                kind: o.kind,
                side: o.side,
                price: display_price,
                amount,
                filled: 0.0,
                remaining: amount,
                reduce_only: o.reduce_only.unwrap_or(false),
                close: o.close,
                client_order_id: Some(id.clone()),
                time_in_force: o.time_in_force,
                last_update: cx.now,
                trigger_type: if o.kind == OrderType::TakeProfit {
                    Some(tp_type)
                } else if o.kind == OrderType::StopLoss {
                    Some(sl_type)
                } else {
                    o.trigger_type
                },
                take_profit: tp.as_ref().map(|s| num::parse(s)),
                stop_loss: sl.as_ref().map(|s| num::parse(s)),
                extra: (o.kind == OrderType::Conditional).then_some(OrderExtra {
                    take_profit_known: true,
                    stop_loss_known: true,
                    conditional_order_price: p.as_ref().map(|s| num::parse(s)),
                    ..OrderExtra::default()
                }),
            };
            if !batchable(&o) {
                flush(&mut steps, &mut regular, &mut optimistic);
            }
            match o.kind {
                OrderType::Limit | OrderType::Market => {
                    if o.trigger_price.is_some() {
                        return Err("WEEX regular orders cannot carry a triggerPrice".into());
                    }
                    if o.kind == OrderType::Limit && p.is_none() {
                        return Err("WEEX limit price is required".into());
                    }
                    let payload = Regular {
                        symbol: o.symbol.clone(),
                        side,
                        position_side,
                        kind: if o.kind == OrderType::Limit {
                            "LIMIT"
                        } else {
                            "MARKET"
                        },
                        time_in_force: (o.kind == OrderType::Limit).then_some(
                            match o.time_in_force.unwrap_or(TimeInForce::GoodTillCancel) {
                                TimeInForce::GoodTillCancel => "GTC",
                                TimeInForce::ImmediateOrCancel => "IOC",
                                TimeInForce::FillOrKill => "FOK",
                                TimeInForce::PostOnly => "POST_ONLY",
                            },
                        ),
                        quantity: num::format(amount),
                        price: if o.kind == OrderType::Limit { p } else { None },
                        new_client_order_id: id,
                        reduce_only: o.reduce_only.filter(|v| *v),
                        tp_trigger_price: tp,
                        sl_trigger_price: sl,
                        tp_working_type: tp_working,
                        sl_working_type: sl_working,
                    };
                    if batchable(&o) {
                        regular.push(payload);
                        optimistic.push(row);
                        if regular.len() == 5 {
                            flush(&mut steps, &mut regular, &mut optimistic);
                        }
                    } else {
                        steps.push_back(post(
                            "/capi/v3/order",
                            json(&payload),
                            Call::Place {
                                orders: vec![row],
                                batch: false,
                                protective: false,
                                brackets: bracket_types,
                            },
                        ));
                    }
                }
                OrderType::Conditional => {
                    if o.reduce_only == Some(true) || o.close == Some(true) {
                        return Err("WEEX opening conditional cannot close a position".into());
                    }
                    let payload = Conditional {
                        symbol: o.symbol,
                        side,
                        position_side,
                        kind: if p.is_some() { "STOP" } else { "STOP_MARKET" },
                        quantity: num::format(amount),
                        price: p,
                        trigger_price: trigger
                            .ok_or("WEEX opening conditional requires triggerPrice")?,
                        client_algo_id: id,
                        preset_take_profit_price: tp,
                        preset_stop_loss_price: sl,
                        tp_working_type: tp_working,
                        sl_working_type: sl_working,
                    };
                    steps.push_back(post(
                        "/capi/v3/algoOrder",
                        json(&payload),
                        Call::Place {
                            orders: vec![row],
                            batch: false,
                            protective: false,
                            brackets: bracket_types,
                        },
                    ));
                }
                OrderType::StopLoss | OrderType::TakeProfit => {
                    let payload = Protective {
                        symbol: o.symbol,
                        client_algo_id: id,
                        plan_type: if o.kind == OrderType::TakeProfit {
                            "TAKE_PROFIT"
                        } else {
                            "STOP_LOSS"
                        },
                        trigger_price: p.ok_or("WEEX protective order requires price")?,
                        execute_price: "0",
                        quantity: num::format(amount),
                        position_side,
                        trigger_price_type: working(if o.kind == OrderType::TakeProfit {
                            tp_type
                        } else {
                            sl_type
                        })?,
                    };
                    steps.push_back(post(
                        "/capi/v3/placeTpSlOrder",
                        json(&payload),
                        Call::Place {
                            orders: vec![row],
                            batch: false,
                            protective: true,
                            brackets: None,
                        },
                    ));
                }
                OrderType::TrailingStopLoss => {
                    return Err("WEEX trailing stop loss is not supported".into());
                }
            }
        }
        flush(&mut steps, &mut regular, &mut optimistic);
        Ok(steps)
    }

    fn plan_cancel(
        &self,
        cx: &Cx<'_, Pending>,
        ids: Vec<String>,
    ) -> Result<(VecDeque<Step>, Vec<KeptLegs>), String> {
        let mut steps = VecDeque::new();
        let mut kept: Vec<KeptLegs> = Vec::new();
        let mut normal = Vec::new();
        let mut algo_orders = Vec::new();
        let mut seen = HashSet::new();
        let named: HashSet<String> = ids.iter().cloned().collect();
        for id in ids {
            if !seen.insert(id.clone()) {
                continue;
            }
            let order = cx.store.order(&id).cloned();
            let base = id.split("__").next().unwrap_or("");
            native_id(base)?;
            let base = base.to_owned();
            // TEAL-1128: the leg has no id of its own and no request removes it alone, so
            // cancelling it would end its entry and the other leg too.
            if id != base && !named.contains(&base) {
                match kept.iter_mut().find(|k| k.entry == base) {
                    Some(k) => k.legs.push(id),
                    None => kept.push(KeptLegs {
                        entry: base,
                        legs: vec![id],
                    }),
                }
                continue;
            }
            if order.as_ref().is_some_and(algo) || id.contains("__") {
                algo_orders.push((id, base.clone(), order));
            } else {
                normal.push((id, base.clone(), order));
            }
        }
        for chunk in normal.chunks(10) {
            let native: Vec<_> = chunk.iter().map(|(_, base, _)| base.clone()).collect();
            let body = CancelBatch {
                order_id_list: native.clone(),
            };
            steps.push_back(Step {
                replacement: None,
                method: Method::Delete,
                path: "/capi/v3/batchOrders",
                query: String::new(),
                body: Some(json(&body)),
                call: Call::Cancel {
                    before: chunk.iter().filter_map(|(_, _, o)| o.clone()).collect(),
                    native,
                    all: false,
                },
            });
        }
        // An entry named with its TP/SL rows shares one native selector: cancel it once.
        let mut native_seen = HashSet::new();
        for (_, base, _) in &algo_orders {
            if !native_seen.insert(base.clone()) {
                continue;
            }
            steps.push_back(Step {
                replacement: None,
                method: Method::Delete,
                path: "/capi/v3/algoOrder",
                query: format!("orderId={base}"),
                body: None,
                call: Call::Cancel {
                    before: cx
                        .store
                        .orders()
                        .iter()
                        .filter(|o| o.id.split("__").next() == Some(base.as_str()))
                        .cloned()
                        .collect(),
                    native: vec![base.clone()],
                    all: false,
                },
            });
        }
        Ok((steps, kept))
    }

    pub(crate) fn trade_command(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: Command,
    ) -> Option<Command> {
        match &command {
            Command::PlaceOrders { command, .. }
            | Command::CancelOrders { command, .. }
            | Command::CancelSymbolOrders { command, .. }
            | Command::AmendOrder { command, .. }
            | Command::SetLeverage { command, .. }
            | Command::SetMarginType { command, .. }
            | Command::SetPositionMode { command, .. } => {
                let _ = command;
            }
            _ => return Some(command),
        };
        let primary = self
            .slots
            .select(CredentialRole::Mutation)
            .ok()
            .map(|(_, identity)| identity);
        let entry = Entry::begin(cx, primary)?;
        // Serialize settings admission: a later command must be planned from
        // acknowledged settings, never an older in-flight mode/margin cache.
        if let Command::SetLeverage { command: id, .. }
        | Command::SetMarginType { command: id, .. }
        | Command::SetPositionMode { command: id, .. } = &command
            && self.trading.jobs.values().any(|job| job.refresh)
        {
            if self.trading.jobs.contains_key(id) {
                cx.notice(
                    Level::Error,
                    code::COMMAND_UNSUPPORTED,
                    "WEEX command ID is already in flight",
                );
            } else {
                entry.reject(
                    cx,
                    not_sent(
                        "WEEX account settings update is already in flight; wait for its result",
                    ),
                );
            }
            return None;
        }
        self.trading.brackets.retain(|id, _| {
            cx.store
                .order(id)
                .is_some_and(|o| !matches!(o.status, OrderStatus::Canceled | OrderStatus::Closed))
        });
        let mut kept = Vec::new();
        let mut cancels_named = false;
        let mut continue_on_error = false;
        let mut refresh = false;
        let mut hedged = None;
        let (id, planned) = match command {
            Command::PlaceOrders { command, orders } => (command, self.plan_orders(cx, orders)),
            Command::CancelOrders { command, ids } => {
                cancels_named = true;
                let planned = self.plan_cancel(cx, ids).and_then(|(steps, legs)| {
                    kept = legs;
                    if steps.is_empty() && !kept.is_empty() {
                        return Err(kept_text(&kept));
                    }
                    Ok(steps)
                });
                (command, planned)
            }
            Command::AmendOrder {
                command,
                id,
                price: new_price,
                amount,
            } => {
                let planned = (|| {
                    let o = cx.store.order(&id).ok_or("WEEX order not found")?.clone();
                    if matches!(o.status, OrderStatus::Closed | OrderStatus::Canceled) {
                        return Err("WEEX cannot amend a terminal order".into());
                    }
                    if matches!(o.kind, OrderType::StopLoss | OrderType::TakeProfit) {
                        if amount.is_some() || new_price.is_none() {
                            return Err("WEEX TP/SL quantity amendment is not supported".into());
                        }
                        if id.contains("__") {
                            return Err(
                                "WEEX virtual TP/SL amendment requires the protective order ID"
                                    .into(),
                            );
                        }
                        native_id(&id)?;
                        let m = cx.store.market(&o.symbol).ok_or("WEEX market not found")?;
                        let price = rounded(new_price.unwrap(), m.precision.price)?;
                        let execute = o
                            .extra
                            .as_ref()
                            .and_then(|e| e.conditional_order_price)
                            .unwrap_or(0.0);
                        let payload = AmendProtective {
                            order_id: id,
                            trigger_price: num::format(price),
                            execute_price: num::format(execute),
                            trigger_price_type: working(o.trigger_type.unwrap_or(
                                if o.kind == OrderType::TakeProfit {
                                    StopTriggerType::LastPrice
                                } else {
                                    StopTriggerType::MarkPrice
                                },
                            ))?,
                        };
                        Ok(VecDeque::from([post(
                            "/capi/v3/modifyTpSlOrder",
                            json(&payload),
                            Call::Amend {
                                before: Box::new(o),
                                price,
                            },
                        )]))
                    } else {
                        if new_price.is_none() && amount.is_none() {
                            return Err("WEEX amendment requires price or amount".into());
                        }
                        if self.account.has_unreconciled_fills() {
                            return Err("WEEX fills are awaiting order reconciliation; wait before amending".into());
                        }
                        let conditional = o.kind == OrderType::Conditional;
                        let brackets = self.replacement_brackets(cx, &o)?;
                        let opts = PlaceOrderOpts {
                            symbol: o.symbol.clone(),
                            kind: o.kind,
                            side: o.side,
                            amount: amount
                                .map(|total| safe_cex_engine::num::left_of_total(total, o.filled))
                                .transpose()?
                                .unwrap_or(o.remaining),
                            price: if conditional {
                                o.extra
                                    .as_ref()
                                    .and_then(|e| e.conditional_order_price)
                                    .filter(|v| *v > 0.0)
                            } else {
                                Some(new_price.unwrap_or(o.price)).filter(|v| *v > 0.0)
                            },
                            trigger_price: conditional.then_some(new_price.unwrap_or(o.price)),
                            stop_loss: o.stop_loss,
                            take_profit: o.take_profit,
                            reduce_only: Some(o.reduce_only),
                            time_in_force: o.time_in_force,
                            trigger_type: o.trigger_type,
                            tp_trigger_type: brackets.tp,
                            sl_trigger_type: brackets.sl,
                            client_order_id: None,
                            close: o.close,
                            stp_mode: None,
                            max_slippage_pct: None,
                            bybit_bbo: None,
                            bybit_slippage_tolerance_ticks: None,
                            implied_volatility: None,
                            attached_stop_scope: None,
                            replaces_order_id: None,
                        };
                        // WEEX has no regular-order modify: a replacement it refuses after the
                        // cancel has landed loses the order, so a band breach never cancels (TEAL-244).
                        if opts.kind == OrderType::Limit
                            && let Some(refusal) = self.price_limit_refusal(cx, &opts)
                        {
                            return Err(refusal);
                        }
                        // Replacement preflight runs before the destructive cancel.
                        let mut replacement = self.plan_orders(cx, vec![opts])?;
                        if let Some(step) = replacement.front_mut() {
                            step.replacement = Some(ReplacementGuard {
                                id: o.id.clone(),
                                symbol: o.symbol.clone(),
                                amount: o.amount,
                                filled: o.filled,
                            });
                        }
                        let (mut cancel, _) = self.plan_cancel(cx, vec![o.id])?;
                        cancel.extend(replacement);
                        Ok(cancel)
                    }
                })();
                (command, planned)
            }
            Command::CancelSymbolOrders { command, symbol } => {
                continue_on_error = true;
                let planned = if cx.store.market(&symbol).is_none() {
                    Err("WEEX market not found".into())
                } else {
                    Ok([false, true]
                        .into_iter()
                        .map(|is_algo| Step {
                            replacement: None,
                            method: Method::Delete,
                            path: if is_algo {
                                "/capi/v3/algoOpenOrders"
                            } else {
                                "/capi/v3/allOpenOrders"
                            },
                            query: format!("symbol={symbol}"),
                            body: None,
                            call: Call::Cancel {
                                before: cx
                                    .store
                                    .orders()
                                    .iter()
                                    .filter(|o| {
                                        o.symbol == symbol
                                            && algo(o) == is_algo
                                            && !matches!(
                                                o.status,
                                                OrderStatus::Closed | OrderStatus::Canceled
                                            )
                                    })
                                    .cloned()
                                    .collect(),
                                native: vec![],
                                all: true,
                            },
                        })
                        .collect())
                };
                (command, planned)
            }
            Command::SetLeverage {
                command,
                symbol,
                leverage,
                side,
            } => {
                refresh = true;
                let planned = (|| {
                    let m = cx.store.market(&symbol).ok_or("WEEX market not found")?;
                    if !leverage.is_finite() || leverage <= 0.0 {
                        return Err("WEEX invalid leverage".into());
                    }
                    let leverage = num::clamp_leverage(
                        leverage,
                        m.limits.leverage.min,
                        m.limits.leverage.max,
                    )?;
                    let margin = cx
                        .store
                        .setting(&symbol)
                        .and_then(|s| s.margin_type)
                        .ok_or("WEEX symbol settings not loaded")?;
                    let side = side.filter(|_| margin == MarginType::Isolated);
                    let setting = cx.store.setting(&symbol);
                    let config = self.account.configs.get(&symbol);
                    let long = if side == Some(PositionSide::Short) {
                        config
                            .map(|c| c.isolated_long_leverage)
                            .or_else(|| setting.and_then(|s| s.buy_leverage))
                            .ok_or("WEEX current long leverage is unknown")?
                    } else {
                        leverage
                    };
                    let short = if side == Some(PositionSide::Long) {
                        config
                            .map(|c| c.isolated_short_leverage)
                            .or_else(|| setting.and_then(|s| s.sell_leverage))
                            .ok_or("WEEX current short leverage is unknown")?
                    } else {
                        leverage
                    };
                    if !long.is_finite() || long <= 0.0 || !short.is_finite() || short <= 0.0 {
                        return Err("WEEX current side leverage is invalid".into());
                    }
                    let value = num::format(leverage);
                    let payload = Leverage {
                        symbol: symbol.clone(),
                        margin_type: margin_text(margin),
                        cross_leverage: (margin == MarginType::Cross).then_some(value.clone()),
                        isolated_long_leverage: (margin == MarginType::Isolated)
                            .then(|| num::format(long)),
                        isolated_short_leverage: (margin == MarginType::Isolated)
                            .then(|| num::format(short)),
                    };
                    Ok(VecDeque::from([post(
                        "/capi/v3/account/leverage",
                        json(&payload),
                        Call::Leverage {
                            symbol,
                            leverage,
                            side,
                        },
                    )]))
                })();
                (command, planned)
            }
            Command::SetMarginType {
                command,
                symbol,
                isolated,
            } => {
                refresh = true;
                let margin = if isolated {
                    MarginType::Isolated
                } else {
                    MarginType::Cross
                };
                let planned = if cx.store.market(&symbol).is_none() {
                    Err("WEEX market not found".into())
                } else {
                    let payload = Margin {
                        symbol: symbol.clone(),
                        margin_type: margin_text(margin),
                        separated_type: mode_text(
                            self.account
                                .configs
                                .get(&symbol)
                                .map_or(cx.store.hedged(), |c| c.hedged),
                        ),
                    };
                    Ok(VecDeque::from([post(
                        "/capi/v3/account/marginType",
                        json(&payload),
                        Call::Margin { symbol, margin },
                    )]))
                };
                (command, planned)
            }
            Command::SetPositionMode {
                command,
                hedged: value,
                symbol,
            } => {
                refresh = true;
                hedged = symbol.is_none().then_some(value);
                let symbols: HashSet<_> = cx
                    .store
                    .positions()
                    .iter()
                    .map(|p| p.symbol.clone())
                    .collect();
                let mut symbols: Vec<_> = if let Some(symbol) = symbol {
                    vec![symbol]
                } else if symbols.is_empty() {
                    cx.store
                        .markets()
                        .iter()
                        .map(|m| m.symbol.clone())
                        .collect()
                } else {
                    symbols.into_iter().collect()
                };
                symbols.sort();
                let planned = symbols
                    .into_iter()
                    .map(|symbol| {
                        cx.store
                            .market(&symbol)
                            .ok_or("WEEX position mode market not found")?;
                        let margin = cx
                            .store
                            .setting(&symbol)
                            .and_then(|s| s.margin_type)
                            .ok_or("WEEX symbol settings not loaded")?;
                        Ok(post(
                            "/capi/v3/account/marginType",
                            json(&Margin {
                                symbol: symbol.clone(),
                                margin_type: margin_text(margin),
                                separated_type: mode_text(value),
                            }),
                            Call::Mode {
                                symbol,
                                hedged: value,
                            },
                        ))
                    })
                    .collect::<Result<VecDeque<_>, String>>();
                (command, planned)
            }
            other => return Some(other),
        };
        let steps = match planned {
            Ok(v) => v,
            Err(error) => {
                entry.reject(cx, not_sent(error).kind(ErrorKind::InvalidInput));
                return None;
            }
        };
        if !steps.is_empty() && !self.slots.has_primary() {
            entry.reject(
                cx,
                not_sent("WEEX private credentials required").kind(ErrorKind::AuthInvalid),
            );
            return None;
        }
        if steps.is_empty() {
            entry.empty(cx);
            return None;
        }
        let plan = entry.admit(cx, steps.len())?;
        let sent = steps
            .iter()
            .map(|step| step.call.element_count())
            .sum::<usize>();
        let mut journal = WritePlan::new(
            steps
                .iter()
                .flat_map(|step| step.call.element_clients())
                .chain(kept.iter().map(|_| None))
                .enumerate()
                .map(|(index, client_order_id)| Element {
                    index,
                    client_order_id,
                    role: None,
                })
                .collect(),
        );
        for (index, legs) in kept.iter().enumerate() {
            let error = not_sent(kept_text(std::slice::from_ref(legs)));
            let _ = journal.record(
                sent + index,
                ElementResult::NotSent {
                    error: Some(Box::new(error)),
                },
            );
        }
        self.trading.jobs.insert(
            id,
            Job {
                cancels_named,
                refused: false,
                stayed: if kept.is_empty() {
                    Vec::new()
                } else {
                    vec![kept_text(&kept)]
                },
                steps,
                plan,
                native_ids: Vec::new(),
                continue_on_error,
                refresh,
                hedged,
                replacing: None,
                journal,
                next_element: 0,
                native_unknown: None,
                engine_unknown: false,
            },
        );
        self.trade_next(cx, id);
        None
    }

    fn trade_next(&mut self, cx: &mut Cx<'_, Pending>, command: CommandId) {
        let Some(job) = self.trading.jobs.get_mut(&command) else {
            return;
        };
        if let Some(step) = job.steps.pop_front() {
            if let Some(guard) = &step.replacement
                && !cx.store.order(&guard.id).is_some_and(|order| {
                    order.status == OrderStatus::Canceled
                        && order.amount == guard.amount
                        && order.filled == guard.filled
                })
            {
                job.emit_native_unknown(cx, command);
                let _ = cx.fail_plan(&job.plan, "WEEX order changed while canceling; replacement not submitted; reconcile before retrying");
                self.refresh_account(cx);
                return;
            }
            if let Some(guard) = &step.replacement {
                job.replacing = Some(guard.symbol.clone());
            }
            let plan = job.plan.clone();
            let slot = match cx.plan_slots(&plan).and_then(|slots| {
                slots
                    .into_iter()
                    .next()
                    .ok_or(safe_cex_engine::request_context::Error::State)
            }) {
                Ok(slot) => slot,
                Err(error) => {
                    job.emit_native_unknown(cx, command);
                    let _ = cx.fail_plan(&plan, error.venue_error());
                    return;
                }
            };
            let leg = if matches!(&step.call, Call::Place { .. }) {
                cx.plan_leg_context_with_intent(
                    &plan,
                    &slot,
                    safe_cex_engine::classify::Intent::Place,
                )
            } else {
                cx.plan_leg_context(&plan, &slot)
            };
            let context = match leg {
                Ok(context) => context,
                Err(error) => {
                    job.emit_native_unknown(cx, command);
                    let _ = cx.fail_plan(&plan, error.venue_error());
                    return;
                }
            };
            if matches!(
                &step.call,
                Call::Place { .. } | Call::Cancel { .. } | Call::Amend { .. }
            ) {
                self.account.invalidate_orders();
            } else {
                self.account.invalidate_settings();
                let scope = match &step.call {
                    Call::Leverage { symbol, .. } | Call::Margin { symbol, .. } => {
                        Some(symbol.as_str())
                    }
                    _ => None,
                };
                if let Err(error) = cx.store.metadata_write_started(command, scope) {
                    job.emit_native_unknown(cx, command);
                    let _ = cx.fail_plan(&plan, error);
                    return;
                }
            }
            match &step.call {
                Call::Place { orders, .. } => {
                    for o in orders {
                        cx.store.upsert_order(o.clone());
                    }
                }
                Call::Cancel { before, .. } => {
                    for o in before {
                        cx.store.update_order(&o.id, |row| {
                            if !matches!(row.status, OrderStatus::Closed | OrderStatus::Canceled) {
                                row.status = OrderStatus::Canceling;
                            }
                        });
                    }
                }
                Call::Amend { before, .. } => {
                    cx.store.set_order_status(&before.id, OrderStatus::Updating);
                }
                _ => {}
            }
            if let Call::Place { orders, .. } = &step.call {
                cx.command_progress(
                    command,
                    orders
                        .iter()
                        .filter_map(|order| {
                            order
                                .client_order_id
                                .as_ref()
                                .map(|identity| OrderIdentityReceipt {
                                    symbol: order.symbol.clone(),
                                    kind: OrderIdentityKind::ClientOrderId,
                                    identity: identity.clone(),
                                })
                        })
                        .collect(),
                );
            }
            let identity = self
                .slots
                .select(CredentialRole::Mutation)
                .expect("admitted write credential")
                .1
                .clone();
            let mut pairs = step
                .query
                .split('&')
                .filter(|p| !p.is_empty())
                .collect::<Vec<_>>();
            pairs.sort_unstable_by_key(|p| p.split('=').next().unwrap_or(""));
            let path_query = if pairs.is_empty() {
                step.path.to_owned()
            } else {
                format!("{}?{}", step.path, pairs.join_with("&"))
            };
            let recipe =
                crate::dispatch_signing::Http::new(identity, step.method, path_query, step.body);
            let (url, _, body) = recipe.unsigned();
            let count = step.call.element_count();
            let elements = job.next_element..job.next_element + count;
            job.next_element += count;
            for index in elements.clone() {
                let _ = job.journal.record(
                    index,
                    ElementResult::Unknown {
                        error: Box::new(unknown(UNKNOWN_OUTCOME_TEXT)),
                    },
                );
            }
            // An unclear answer the engine seals itself must still name what stayed.
            if !job.stayed.is_empty() {
                let words = format!("{} {UNKNOWN_OUTCOME_TEXT}", job.stayed.join_with(" "));
                let _ = cx.present_plan_failure(&plan, words);
            }
            let pending = Pending {
                task: Task::Trade(Request {
                    command,
                    call: step.call,
                    revision: self.account.order_revision(),
                    plan,
                    slot,
                    context: context.clone(),
                    elements,
                    released_request: None,
                }),
                invalid: false,
                skipped: Vec::new(),
                seed_generation: self.seed_generation,
            };
            if let Err((pending, error)) = cx.request_signed_managed(
                context,
                None,
                step.method,
                url,
                body,
                Box::new(recipe),
                pending,
            ) && let Task::Trade(request) = pending.task
            {
                self.trade_failed(cx, request, error.venue_error());
            }
        } else {
            job.emit_native_unknown(cx, command);
            let plan = job.plan.clone();
            let result = json(&job.native_ids);
            let refresh = job.refresh;
            let hedged = job.hedged;
            if let Some(hedged) = hedged {
                cx.store.set_hedged(hedged);
            }
            let _ = if job.stayed.is_empty() {
                cx.done_plan(&plan, result)
            } else {
                let mut words = job.stayed.join_with(" ");
                if !job.refused {
                    words.push_str(" Your other orders were cancelled.");
                }
                let _ = cx.override_plan_failure_message(&plan, &words);
                cx.fail_plan(&plan, job.journal.attach(not_sent(words)))
            };
            if refresh {
                self.refresh_account(cx);
            }
        }
    }

    pub(crate) fn trade_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        error: VenueError,
    ) {
        // Engine failure routing consumes this request's Pending exactly once;
        // a late failure has no Pending and cannot reach a reused command here.
        cx.store.metadata_write_finished(request.command);
        rollback(
            cx,
            &request.call,
            request.revision == self.account.order_revision(),
        );
        self.account.invalidate_orders();
        if let Some(job) = self.trading.jobs.get_mut(&request.command) {
            // Released engine failures own terminal telemetry for this Plan.
            job.engine_unknown |= request.released_request.is_some();
            for index in request.elements.clone() {
                let _ = job
                    .journal
                    .record(index, context::failed_element(error.clone()));
            }
        }
        if self
            .trading
            .jobs
            .get(&request.command)
            .is_some_and(|job| job.continue_on_error)
            && cx
                .finish_plan_failed_call(&request.plan, &request.slot, &request.context)
                .is_ok()
        {
            self.trade_next(cx, request.command);
            self.refresh_account(cx);
            return;
        }
        let error = match self.trading.jobs.get_mut(&request.command) {
            Some(job) => {
                job.emit_native_unknown(cx, request.command);
                job.journal.attach(error.clone())
            }
            None => error.clone(),
        };
        let gone = self
            .trading
            .jobs
            .get(&request.command)
            .and_then(|job| job.gone_note(error.outcome == Some(Outcome::Unknown)));
        let _ = match &gone {
            Some(gone) => cx.fail_plan_noted(&request.plan, error, gone),
            None => cx.fail_plan(&request.plan, error),
        };
        self.refresh_account(cx);
    }

    pub(crate) fn trade_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        response: Response<'_>,
    ) {
        if cx
            .validate_plan_delivery(&request.plan, &request.context)
            .is_err()
        {
            return;
        }
        cx.store.metadata_write_finished(request.command);
        if context::rate_limited(cx, &request.context) {
            self.paused_until = self
                .paused_until
                .max(cx.now + crate::rate::delay(response, cx.protocol_now()));
        }
        let assessment = match record(cx, &request.context, &request.call, response) {
            Ok(result) => result,
            Err(error) => {
                self.trade_failed(cx, request, error.venue_error());
                return;
            }
        };
        let elements = context::element_results(&request.call, response, &assessment);
        let mut assessed = assessment.result;
        let native_unknown = assessed.is_err()
            && elements
                .iter()
                .any(|result| matches!(result, ElementResult::Unknown { .. }));
        let owned = request.revision == self.account.order_revision();
        // A fill frame can revoke ownership before the cumulative order frame
        // changes cached quantities. Never replace from that stale amount.
        let replacement_lost = !owned
            && request.call.cancels()
            && self.trading.jobs.get(&request.command).is_some_and(|job| {
                job.steps
                    .front()
                    .is_some_and(|step| step.replacement.is_some())
            });
        let result = if assessment.publish {
            self.apply_trade_response(cx, &request.call, response.body, owned)
        } else {
            rollback(cx, &request.call, owned);
            assessed.clone()
        };
        self.account.invalidate_orders();
        if result.is_err() || replacement_lost {
            self.refresh_account(cx);
        }
        if request.call.changes_settings() {
            self.account.invalidate_settings();
        }
        if request.call.cancels() {
            let terminal: Vec<_> = cx
                .store
                .orders()
                .iter()
                .filter(|o| o.status == OrderStatus::Canceled && o.last_update == cx.now)
                .map(|o| o.id.clone())
                .collect();
            for id in terminal {
                self.account.terminal(id, cx.now);
            }
        }
        if replacement_lost {
            // The guard's terminal still reports a native Unknown answer, once.
            if let Some(job) = self.trading.jobs.get_mut(&request.command) {
                if native_unknown {
                    job.retain_native_unknown(&request, response.status);
                }
                job.emit_native_unknown(cx, request.command);
            }
            let _ = cx.fail_plan(&request.plan, "WEEX order changed while canceling; replacement not submitted; reconcile before retrying");
            return;
        }
        let Some(job) = self.trading.jobs.get_mut(&request.command) else {
            return;
        };
        let mut unknown_indices = Vec::new();
        for (index, result) in request.elements.clone().zip(elements) {
            if matches!(result, ElementResult::Unknown { .. }) {
                unknown_indices.push(index);
            }
            let _ = job.journal.record(index, result);
        }
        if !unknown_indices.is_empty()
            && let Err(error) = &mut assessed
        {
            error.message = context::unknown_message(&error.message);
            error.presents = true;
            // The venue path already composed a batch-unknown summary over
            // `error.message`. Replace the projected text on any outcome
            // (the aggregate failure here can be `Rejected`), not only
            // `Unknown`.
            let _ = cx.override_plan_failure_message(&request.plan, &error.message);
            cx.command_error(request.command, &error.message);
            job.retain_native_unknown(&request, response.status);
            // Bulk cancellation keeps both families; report once at its terminal.
            if !job.continue_on_error {
                job.emit_native_unknown(cx, request.command);
            }
        }
        match assessed {
            Ok(ids) => job.native_ids.extend(ids),
            Err(error)
                if job.cancels_named
                    && unknown_indices.is_empty()
                    && error.outcome != Some(Outcome::Unknown) =>
            {
                job.refused = true;
                job.stayed.push(refused_text(&request.call, &error.message));
            }
            Err(error) if !job.continue_on_error => {
                let error = job.journal.attach(error);
                let gone = job.gone_note(error.outcome == Some(Outcome::Unknown));
                let _ = match &gone {
                    Some(gone) => cx.fail_plan_noted(&request.plan, error, gone),
                    None => cx.fail_plan(&request.plan, error),
                };
                return;
            }
            Err(_) => {}
        }
        if let Err(error) = cx.finish_plan_call(&request.plan, &request.slot, &request.context) {
            job.emit_native_unknown(cx, request.command);
            let error = job.journal.attach(error.venue_error());
            let _ = cx.fail_plan(&request.plan, error);
            return;
        }
        self.trade_next(cx, request.command);
    }

    pub(crate) fn retire_trade(
        &mut self,
        owner: &safe_cex_engine::request_context::HttpOwnerRetirement,
    ) {
        self.trading
            .jobs
            .retain(|_, job| !owner.matches_plan(&job.plan));
    }

    pub(crate) fn trade_unproven_evidence(
        &self,
        request: &Request,
        body: &str,
        evidence: &mut safe_cex_engine::request_context::UnprovenEvidence,
    ) {
        request.unproven_evidence(body, evidence);
        if let Some(job) = self.trading.jobs.get(&request.command) {
            evidence.write_plan(&job.journal);
        }
    }

    fn apply_trade_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        call: &Call,
        body: &str,
        owned: bool,
    ) -> Result<Vec<String>, VenueError> {
        let result = (|| match call {
            Call::Place {
                orders,
                batch,
                protective,
                brackets,
            } => apply_place(
                cx,
                &mut self.trading.brackets,
                *brackets,
                orders,
                *batch,
                *protective,
                body,
            ),
            Call::Cancel {
                before,
                native,
                all,
            } => apply_cancel(cx, before, native, *all, body, owned),
            Call::Amend { before, price } => {
                let response = serde_json::from_str::<ResultRow>(body)
                    .map_err(|_| unknown("WEEX’s TP/SL edit reply couldn’t be read"))?;
                if !response.success {
                    Err(response.error().into())
                } else {
                    cx.store.update_order(&before.id, |o| {
                        if owned && o.status == OrderStatus::Updating {
                            o.status = before.status;
                            o.price = *price;
                            o.last_update = cx.now;
                        }
                    });
                    Ok(vec![before.id.clone()])
                }
            }
            Call::Leverage {
                symbol,
                leverage,
                side,
            } => {
                metadata(body, Some(symbol))?;
                cx.store.update_setting(symbol, |s| {
                    if *side != Some(PositionSide::Short) {
                        s.leverage = *leverage;
                        s.buy_leverage = Some(*leverage);
                    }
                    if *side != Some(PositionSide::Long) {
                        s.sell_leverage = Some(*leverage);
                    }
                });
                if let Some(config) = self.account.configs.get_mut(symbol) {
                    if *side != Some(PositionSide::Short) {
                        config.setting.leverage = *leverage;
                        config.setting.buy_leverage = Some(*leverage);
                    }
                    if *side != Some(PositionSide::Long) {
                        config.setting.sell_leverage = Some(*leverage);
                    }
                    if config.setting.margin_type == Some(MarginType::Isolated) {
                        if *side != Some(PositionSide::Short) {
                            config.isolated_long_leverage = *leverage;
                        }
                        if *side != Some(PositionSide::Long) {
                            config.isolated_short_leverage = *leverage;
                        }
                    }
                }
                cx.store.update_positions(|p| {
                    if p.symbol == *symbol && side.is_none_or(|selected| selected == p.side) {
                        p.leverage = *leverage;
                    }
                });
                Ok(vec![])
            }
            Call::Margin { symbol, margin } => {
                metadata(body, None)?;
                cx.store
                    .update_setting(symbol, |s| s.margin_type = Some(*margin));
                if let Some(config) = self.account.configs.get_mut(symbol) {
                    config.setting.margin_type = Some(*margin);
                }
                Ok(vec![])
            }
            Call::Mode { symbol, hedged } => {
                metadata(body, None)?;
                let setting = cx.store.setting(symbol).unwrap_or_default();
                let config = self
                    .account
                    .configs
                    .entry(symbol.clone())
                    .or_insert_with(|| crate::account::Config {
                        setting,
                        hedged: *hedged,
                        isolated_long_leverage: setting.buy_leverage.unwrap_or(f64::NAN),
                        isolated_short_leverage: setting.sell_leverage.unwrap_or(f64::NAN),
                    });
                config.hedged = *hedged;
                cx.store.update_positions(|p| {
                    if p.symbol == *symbol {
                        p.position_mode = Some(if *hedged {
                            safe_cex_engine::model::PositionMode::Hedged
                        } else {
                            safe_cex_engine::model::PositionMode::Oneway
                        });
                    }
                });
                let any_hedged = self.account.configs.values().any(|config| config.hedged)
                    || cx.store.positions().iter().any(|p| {
                        p.position_mode == Some(safe_cex_engine::model::PositionMode::Hedged)
                    });
                cx.store.set_hedged(any_hedged);
                Ok(vec![])
            }
        })();
        if result.is_err() {
            rollback(cx, call, owned);
        }
        result
    }
}
fn flush(steps: &mut VecDeque<Step>, payloads: &mut Vec<Regular>, orders: &mut Vec<Order>) {
    if payloads.is_empty() {
        return;
    }
    let body = json(&Batch {
        batch_orders: std::mem::take(payloads),
    });
    steps.push_back(post(
        "/capi/v3/batchOrders",
        body,
        Call::Place {
            orders: std::mem::take(orders),
            batch: true,
            protective: false,
            brackets: None,
        },
    ));
}
fn rollback(cx: &mut Cx<'_, Pending>, call: &Call, owned: bool) {
    match call {
        Call::Place { orders, .. } => {
            let ids: Vec<_> = orders.iter().map(|o| o.id.as_str()).collect();
            cx.store.remove_orders(&ids);
        }
        Call::Cancel { before, .. } => {
            for o in before {
                cx.store.update_order(&o.id, |row| {
                    if owned && row.status == OrderStatus::Canceling {
                        row.status = o.status;
                    }
                });
            }
        }
        Call::Amend { before, .. } => {
            cx.store.update_order(&before.id, |row| {
                if owned && row.status == OrderStatus::Updating {
                    row.status = before.status;
                }
            });
        }
        _ => {}
    }
}
fn apply_place(
    cx: &mut Cx<'_, Pending>,
    provenance: &mut HashMap<String, Brackets>,
    brackets: Option<Brackets>,
    orders: &[Order],
    batch: bool,
    protective: bool,
    body: &str,
) -> Result<Vec<String>, VenueError> {
    let rows = place_rows(orders, batch, protective, body)?;
    let correlated = rows
        .iter()
        .enumerate()
        .map(|(i, row)| {
            let client = if protective || !batch {
                row.client()
                    .filter(|_| !protective)
                    .unwrap_or_else(|| orders[i].client_order_id.as_deref().unwrap())
            } else {
                row.client().unwrap()
            };
            (client, row)
        })
        .collect::<HashMap<_, _>>();
    let mut ids = Vec::new();
    let mut errors = Vec::new();
    for order in orders {
        let client = order.client_order_id.as_deref().unwrap();
        let row = correlated
            .get(client)
            .ok_or_else(|| unknown("WEEX response omitted a clientOrderId"))?;
        cx.store.remove_orders(&[&order.id]);
        if row.success {
            let id = row.native().unwrap().id()?;
            if cx.store.order(&id).is_some() {
                // An execution/private update can precede this REST ack; its
                // quantities and terminal state are authoritative.
                cx.store.update_order(&id, |o| {
                    o.client_order_id = order.client_order_id.clone();
                    o.time_in_force = order.time_in_force;
                    o.take_profit = order.take_profit;
                    o.stop_loss = order.stop_loss;
                });
            } else {
                let mut accepted = order.clone();
                accepted.id = id.clone();
                accepted.status = OrderStatus::Open;
                accepted.last_update = cx.now;
                cx.store.upsert_order(accepted);
            }
            if let Some(brackets) = brackets {
                provenance.insert(id.clone(), brackets);
            }
            ids.push(id);
        } else {
            errors.push(format!("{client}: {}", row.error()));
        }
    }
    if errors.is_empty() {
        Ok(ids)
    } else {
        Err(errors.join_with("; ").into())
    }
}
fn apply_cancel(
    cx: &mut Cx<'_, Pending>,
    before: &[Order],
    native: &[String],
    all: bool,
    body: &str,
    owned: bool,
) -> Result<Vec<String>, VenueError> {
    let results = cancel_rows(native, all, body)?;
    let mut errors = Vec::new();
    for (id, row) in results {
        if row.success {
            // A private event may introduce an order after cancel-all was
            // dispatched. The accepted response names the authoritative IDs.
            let affected: Vec<_> = cx
                .store
                .orders()
                .iter()
                .filter(|o| o.id.split("__").next() == Some(id.as_str()))
                .map(|o| o.id.clone())
                .collect();
            for id in affected {
                cx.store.update_order(&id, |current| {
                    if current.status != OrderStatus::Closed {
                        current.status = OrderStatus::Canceled;
                        current.last_update = cx.now;
                    }
                });
            }
        } else {
            errors.push(format!("{id}: {}", row.error()));
        }
    }
    // A cancel-all response is an acknowledgement per native order, not an
    // instruction to mark every cached order canceled. Unreported rows await
    // reconciliation; explicitly rejected rows retain their original status.
    for o in before {
        cx.store.update_order(&o.id, |row| {
            if owned && row.status == OrderStatus::Canceling {
                row.status = o.status;
            }
        });
    }
    if errors.is_empty() {
        Ok(vec![])
    } else {
        Err(errors.join_with("; ").into())
    }
}
fn metadata(body: &str, symbol: Option<&String>) -> Result<(), VenueError> {
    let row = serde_json::from_str::<MetadataResult>(body)
        .map_err(|_| unknown("WEEX’s settings reply couldn’t be read"))?;
    if row.success == Some(false) || row.code.as_ref().is_some_and(|c| !c.success()) {
        return Err(if row.msg.is_empty() {
            "WEEX settings update rejected".to_owned()
        } else {
            row.msg
        }
        .into());
    }
    if row.success == Some(true) || row.code.as_ref().is_some_and(Code::success) {
        return Ok(());
    }
    if symbol.is_some_and(|s| row.symbol.as_ref() == Some(s))
        && matches!(row.margin_type.as_deref(), Some("CROSSED" | "ISOLATED"))
        && (row.cross_leverage.is_some()
            || row.isolated_long_leverage.is_some()
            || row.isolated_short_leverage.is_some())
    {
        return Ok(());
    }
    Err(unknown(
        "WEEX settings response has no success acknowledgement",
    ))
}

fn place_rows(
    orders: &[Order],
    batch: bool,
    protective: bool,
    body: &str,
) -> Result<Vec<ResultRow>, VenueError> {
    let decoded: Rows =
        serde_json::from_str(body).map_err(|_| unknown("WEEX’s order reply couldn’t be read"))?;
    if batch && !matches!(&decoded, Rows::Many(_)) {
        return Err(unknown("WEEX batch response must be an array"));
    }
    let rows = decoded.into_vec();
    if rows.len() != orders.len() {
        return Err(unknown("WEEX order response row count mismatch"));
    }
    let mut correlated = HashMap::new();
    let mut native_ids = HashSet::new();
    for (i, row) in rows.iter().enumerate() {
        if context::contradictory(row) {
            return Err(unknown("WEEX contradictory order acknowledgement"));
        }
        // A single non-batch write has exactly one possible correlation.
        let client = match row.client() {
            Some(client) if !protective => client,
            _ if protective || !batch => orders[i].client_order_id.as_deref().unwrap(),
            _ => return Err(unknown("WEEX response missing echoed clientOrderId")),
        };
        if !orders
            .iter()
            .any(|o| o.client_order_id.as_deref() == Some(client))
            || correlated.insert(client, row).is_some()
        {
            return Err(unknown("WEEX response has unknown/duplicate clientOrderId"));
        }
        if row.success {
            let id = row
                .native()
                .ok_or_else(|| unknown("WEEX accepted order missing orderId"))?
                .id()?;
            if !native_ids.insert(id) {
                return Err(unknown("WEEX response duplicated a native orderId"));
            }
        }
    }
    Ok(rows)
}

fn cancel_rows(
    native: &[String],
    all: bool,
    body: &str,
) -> Result<Vec<(String, ResultRow)>, VenueError> {
    let rows = serde_json::from_str::<Rows>(body)
        .map_err(|_| unknown("WEEX’s cancellation reply couldn’t be read"))?
        .into_vec();
    let mut seen = HashSet::new();
    let mut results = Vec::new();
    for row in rows {
        if context::contradictory(&row) {
            return Err(unknown("WEEX contradictory cancellation acknowledgement"));
        }
        let id = row
            .native()
            .ok_or_else(|| unknown("WEEX cancellation missing orderId"))?
            .id()?;
        if !seen.insert(id.clone()) || (!all && !native.contains(&id)) {
            return Err(unknown(
                "WEEX cancellation returned unknown/duplicate orderId",
            ));
        }
        results.push((id, row));
    }
    if !all && seen.len() != native.len() {
        return Err(unknown("WEEX cancellation response row count mismatch"));
    }
    Ok(results)
}

#[derive(Serialize, Deserialize)]
enum LateTargets {
    Cancel(Vec<String>),
    Place(Vec<String>),
    Other,
}
impl Request {
    pub(crate) fn observe_release(&mut self, request: safe_cex_engine::RequestId) {
        self.released_request = Some(request);
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn withdraw_release(&mut self) {
        self.released_request = None;
    }

    pub(crate) fn unproven_evidence(
        &self,
        body: &str,
        evidence: &mut safe_cex_engine::request_context::UnprovenEvidence,
    ) {
        context::capture_ids(&self.call, body, evidence);
    }
    pub(crate) fn reconciliation(
        &self,
    ) -> Result<
        safe_cex_engine::request_context::ReconciliationData,
        safe_cex_engine::request_context::Error,
    > {
        let targets = match &self.call {
            Call::Cancel {
                native,
                before,
                all,
            } => {
                let mut ids = if *all {
                    before
                        .iter()
                        .map(|order| order.id.split("__").next().unwrap_or("").to_owned())
                        .collect::<Vec<_>>()
                } else {
                    native.clone()
                };
                ids.sort();
                ids.dedup();
                LateTargets::Cancel(ids)
            }
            Call::Place { orders, .. } => LateTargets::Place(
                orders
                    .iter()
                    .filter_map(|order| order.client_order_id.clone())
                    .collect(),
            ),
            _ => LateTargets::Other,
        };
        let data = serde_json::to_string(&targets)
            .map_err(|_| safe_cex_engine::request_context::Error::Invalid)?;
        safe_cex_engine::request_context::ReconciliationData::new(data)
    }
}
