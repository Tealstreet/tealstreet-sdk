//! Foreground writes retain legacy TS sequencing; WritePlan observes outcomes.
//! An uncertain physical write is never resent.
use crate::account::Next;
use crate::sign::Params;
use crate::{Backpack, Pending, REST};
use safe_cex_engine::Level;
use safe_cex_engine::classify::{
    BatchItem, CodeTable, Intent, Native, NativeCode, Verdict, WriteFact,
};
use safe_cex_engine::log::code;
use safe_cex_engine::model::*;
use safe_cex_engine::request_context::{
    Context, Credential, HttpOwnerRetirement, Operation, Plan, PlanPolicy, Policy, Preflight,
    PreflightPolicy, PreflightPurpose, ReconciliationData, RetryPolicy, WriteResult,
    plan::{CallBound, RetryWindow, SerialCall, SerialPolicy, Slot, StepBound},
};
use safe_cex_engine::write_plan::{AppliedEffect, Element, ElementResult, LegRole, WritePlan};
use safe_cex_engine::{
    Command, CommandId, CommandWait, Cx, ErrorKind, MAX_PLANNED_ORDERS, Method, Outcome, Response,
    VenueError, num, too_many_orders,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
#[path = "trading/cascade.rs"]
mod cascade;

pub(crate) const UNKNOWN_TEXT: &str =
    "We couldn’t confirm this change. Check your open orders before trying again.";

fn with_unknown_guidance(mut error: VenueError) -> VenueError {
    if error.outcome == Some(Outcome::Unknown) {
        error.message = UNKNOWN_TEXT.into();
    }
    error
}

enum UnknownReporter {
    Venue,
    Engine,
}

const BACKPACK: CodeTable = CodeTable {
    rows: &[],
    success: &[],
    unlisted: Verdict::Unknown(None),
    status: &[],
};
/// Only a trigger amend's replacement refused with a coded 4xx (`definite_refusal`)
/// is journaled refused, so its proof read and put-back may follow.
const AMEND_REFUSAL: CodeTable = CodeTable {
    rows: &[],
    success: &[],
    unlisted: Verdict::Refused(ErrorKind::Rejected),
    status: &[],
};

#[derive(Clone)]
struct ManagedWrite {
    plan: Plan,
    slot: Slot,
    context: Context,
}

#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeOrder {
    pub(crate) symbol: String,
    pub(crate) side: &'static str,
    order_type: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    quantity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trigger_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trigger_quantity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trigger_by: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    time_in_force: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    post_only: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reduce_only: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    client_id: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    take_profit_trigger_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    take_profit_trigger_by: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stop_loss_trigger_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stop_loss_trigger_by: Option<&'static str>,
}
impl NativeOrder {
    fn attaches(&self) -> bool {
        self.take_profit_trigger_price.is_some() || self.stop_loss_trigger_price.is_some()
    }
    fn identity(&self, store: &safe_cex_engine::Store) -> Option<OrderIdentityReceipt> {
        Some(OrderIdentityReceipt {
            symbol: store
                .market_by_id(&self.symbol)
                .map_or_else(|| self.symbol.clone(), |market| market.symbol.clone()),
            kind: OrderIdentityKind::ClientOrderId,
            identity: self.client_id?.to_string(),
        })
    }

    pub(crate) fn params(&self) -> Params {
        let mut p: Params = [
            ("symbol".into(), self.symbol.clone()),
            ("side".into(), self.side.into()),
            ("orderType".into(), self.order_type.into()),
        ]
        .into();
        macro_rules! field {
            ($key:literal,$value:expr) => {
                if let Some(value) = $value {
                    p.insert($key.into(), value.to_string());
                }
            };
        }
        field!("price", self.price.as_deref());
        field!("quantity", self.quantity.as_deref());
        field!("triggerPrice", self.trigger_price.as_deref());
        field!("triggerQuantity", self.trigger_quantity.as_deref());
        field!("triggerBy", self.trigger_by);
        field!("timeInForce", self.time_in_force);
        field!("postOnly", self.post_only);
        field!("reduceOnly", self.reduce_only);
        field!("clientId", self.client_id);
        field!(
            "takeProfitTriggerPrice",
            self.take_profit_trigger_price.as_deref()
        );
        field!("takeProfitTriggerBy", self.take_profit_trigger_by);
        field!(
            "stopLossTriggerPrice",
            self.stop_loss_trigger_price.as_deref()
        );
        field!("stopLossTriggerBy", self.stop_loss_trigger_by);
        p
    }
}
#[derive(Clone)]
pub enum Step {
    Place {
        order: Box<NativeOrder>,
        optional: bool,
        /// Reporting only: this placement's part in a split bracket (AGT-214).
        role: Option<LegRole>,
    },
    Pair(Vec<NativeOrder>),
    Cancel {
        symbol: String,
        id: String,
        optional: bool,
        /// Its part in an entry-cancel TP/SL cascade (TEAL-180).
        link: Option<cascade::Link>,
    },
    /// A cascade read: the cancelled entry's history row, or one linked leg's.
    Read {
        link: cascade::Link,
    },
    CancelAll {
        symbol: String,
    },
    Leverage(f64),
    OpenOrders {
        symbol: String,
    },
    /// The order itself, before an edit that would lose a stop or take profit attached to it.
    Attachments {
        symbol: String,
        id: String,
    },
}
impl Step {
    fn reads(&self) -> bool {
        matches!(
            self,
            Self::OpenOrders { .. } | Self::Read { .. } | Self::Attachments { .. }
        )
    }

    fn places(&self) -> bool {
        matches!(self, Self::Place { .. })
    }

    fn reads_proof(&self) -> bool {
        matches!(self, Self::OpenOrders { .. })
    }

    /// A cascade's reads and leg cancels are reported through its notes, not rows.
    fn journaled(&self) -> bool {
        !matches!(
            self,
            Self::OpenOrders { .. }
                | Self::Attachments { .. }
                | Self::Read { .. }
                | Self::Cancel {
                    link: Some(cascade::Link::Leg(..)),
                    ..
                }
        )
    }

    fn cascade_leg_cancel(&self) -> bool {
        matches!(
            self,
            Self::Cancel {
                link: Some(cascade::Link::Leg(..)),
                ..
            }
        )
    }

    fn cascade_read(&self) -> bool {
        matches!(self, Self::Read { .. })
    }

    /// One of the user's own cancels, not a cascade's leg cancel.
    fn user_cancel(&self) -> bool {
        matches!(
            self,
            Self::Cancel {
                link: None | Some(cascade::Link::Entry(_)),
                ..
            }
        )
    }

    fn is_entry(&self) -> bool {
        matches!(
            self,
            Self::Place {
                optional: false,
                ..
            }
        )
    }
}

fn write_plan(steps: &[Step]) -> (WritePlan, Vec<Vec<usize>>) {
    let mut journal = vec![];
    let mut index = 0;
    let writes = steps
        .iter()
        .map(|step| {
            if !step.journaled() {
                return vec![];
            }
            let (orders, role): (&[NativeOrder], _) = match step {
                Step::Place { order, role, .. } => (std::slice::from_ref(order.as_ref()), *role),
                Step::Pair(orders) => (orders, None),
                _ => (&[], None),
            };
            let mut elements: Vec<_> = orders
                .iter()
                .map(|order| {
                    let element = Element {
                        index,
                        client_order_id: order.client_id.map(|id| id.to_string()),
                        role,
                    };
                    index += 1;
                    element
                })
                .collect();
            if elements.is_empty() {
                elements.push(Element {
                    index,
                    client_order_id: None,
                    role: None,
                });
                index += 1;
            }
            let indices = elements.iter().map(|element| element.index).collect();
            journal.extend(elements);
            indices
        })
        .collect();
    (WritePlan::new(journal), writes)
}

pub struct Request {
    managed: Option<ManagedWrite>,
    write: usize,
    command: u64,
    step: Step,
    previous: Option<OrderStatus>,
    targets: Vec<(String, f64)>,
    leverage_revision: u64,
}
pub struct Repair {
    pub(crate) old_id: String,
    pub(crate) order: NativeOrder,
    pub(crate) amount: f64,
    pub(crate) high_water: Option<f64>,
    pub(crate) uncertain: bool,
    pub(crate) terminal: bool,
}
struct Job {
    managed: Option<Plan>,
    write_plan: WritePlan,
    steps: Vec<Step>,
    elements: Vec<Vec<usize>>,
    next: usize,
    continue_rows: bool,
    skip_children: bool,
    failure: Option<VenueError>,
    waiting: bool,
    cancel_latches: Vec<String>,
    ids: Vec<String>,
    collect_ids: bool,
    amendment: bool,
    /// An amend that reads its order first, so its Plan takes one call after another.
    checks: bool,
    /// The amended order's side and kind: what its lost replacement costs.
    amended: Option<(OrderSide, OrderType)>,
    protect: Option<StopProtect>,
    /// An amend's new total, until its cancel's reply sizes the replacement.
    resize: Option<Resize>,
    refused: Option<Box<NativeOrder>>,
    restoring: bool,
    /// Linked unfilled entries whose legs follow their cancellation (TEAL-180).
    cascade: Option<cascade::Cascade>,
    /// A user's cancel: replies may reveal a link the store never knew.
    watch_links: bool,
    /// Cancelled entries whose link only the venue's reply revealed.
    missed: Vec<String>,
    /// Entries this cancel covers whose client ID the store never knew.
    unidentified: Vec<String>,
}

/// The engine seals a 408/5xx itself, with no later venue callback.
const SEALED_CAUSE: &str = "Backpack didn’t confirm an earlier call";

/// `error` with the terminal detail a cascade must still name.
fn with_note(mut error: VenueError, note: Option<&str>) -> VenueError {
    if let Some(note) = note {
        let stop = if error.message.ends_with('.') {
            ""
        } else {
            "."
        };
        error.message = format!("{}{stop} {note}", error.message);
        error.presents = true;
    }
    error
}

impl Job {
    fn attachment_target(&self) -> Option<&str> {
        if !self.amendment {
            return None;
        }
        self.steps.iter().find_map(|step| match step {
            Step::Cancel { id, .. } => Some(id.as_str()),
            _ => None,
        })
    }

    /// What every terminal must name: the cascade's unresolved legs, and the
    /// legs of entries whose link only the venue's reply revealed.
    fn cascade_detail(&self) -> Option<String> {
        let notes: Vec<String> = self
            .cascade
            .as_ref()
            .and_then(cascade::Cascade::detail)
            .into_iter()
            .chain(self.missed.iter().cloned())
            .collect();
        (!notes.is_empty()).then(|| notes.join(". "))
    }

    /// The user's own cancels a cascade's serial Plan has not attempted yet.
    fn unattempted(&self) -> Vec<&str> {
        if self.cascade.is_none() {
            return vec![];
        }
        self.steps[self.next.min(self.steps.len())..]
            .iter()
            .filter(|step| step.user_cancel())
            .filter_map(|step| match step {
                Step::Cancel { id, .. } => Some(id.as_str()),
                _ => None,
            })
            .collect()
    }

    /// What an engine-sealed failure of the call now in flight must name: the
    /// legs, compacted to leave the unattempted list its share of the budget.
    fn sealed_detail(&self) -> Option<String> {
        let skipped =
            cascade::skipped_note(&self.unattempted(), SEALED_CAUSE, cascade::SKIPPED_BUDGET);
        let room = cascade::NOTE_BUDGET - skipped.as_ref().map_or(0, String::len);
        let detail: Vec<String> = self
            .cascade
            .as_ref()
            .and_then(|cascade| cascade.legs_detail(room))
            .into_iter()
            .chain(self.missed.iter().cloned())
            .chain(skipped)
            .collect();
        (!detail.is_empty()).then(|| detail.join(". "))
    }

    /// A cascade's serial Plan ending early: every cancel it never attempted is
    /// reported not cancelled, with the cause, in its row and in the terminal text.
    fn abandon(&mut self, cause: &str) {
        if self.cascade.is_none() {
            return;
        }
        let ids: Vec<String> = self.unattempted().into_iter().map(str::to_owned).collect();
        for index in self.next.min(self.steps.len())..self.steps.len() {
            if self.steps[index].user_cancel() {
                record_failure(
                    &mut self.write_plan,
                    &self.elements[index],
                    &cascade::not_attempted(cause),
                );
            }
        }
        self.steps.truncate(self.next);
        self.elements.truncate(self.next);
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        if let (Some(note), Some(cascade)) = (
            cascade::skipped_note(&ids, cause, cascade::SKIPPED_BUDGET),
            self.cascade.as_mut(),
        ) {
            cascade.skipped(note);
        }
    }
}

struct StopProtect {
    original: Order,
    /// The original as a new order, for what the cancel's reply proves unfilled.
    restore: Box<NativeOrder>,
    /// True once that reply proves the cancel and something is left to protect.
    restorable: bool,
}

/// Backpack has no order modify: an amend cancels, then places what the fills
/// leave of the new total, counting those that landed during the cancel (TEAL-1160).
struct Resize {
    id: String,
    symbol: String,
    kind: OrderType,
    total: f64,
    /// Fills known when the edit was planned.
    filled: f64,
    step: f64,
    min: f64,
}

impl Resize {
    fn stop(&self) -> bool {
        matches!(self.kind, OrderType::StopLoss | OrderType::TakeProfit)
    }

    /// What the cancel's reply proves filled. Backpack documents all three fields
    /// as required on it.
    fn executed(&self, body: &str) -> Option<f64> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Proof {
            id: String,
            status: String,
            executed_quantity: crate::wire::Number,
        }
        serde_json::from_str::<Proof>(body)
            .ok()
            .filter(|proof| {
                proof.id == self.id
                    && matches!(proof.status.as_str(), "Cancelled" | "Expired" | "Filled")
            })
            .map(|proof| proof.executed_quantity.0)
            .filter(|n| n.is_finite() && *n >= 0.0)
    }

    /// The replacement's quantity, or why nothing is placed.
    fn left(&self, executed: f64) -> Result<String, VenueError> {
        let symbol = &self.symbol;
        let what = if self.stop() {
            what(self.kind)
        } else {
            "order"
        };
        let filled = executed.max(self.filled);
        let rejected = |message: String| VenueError::new(message).kind(ErrorKind::Rejected);
        let left = num::left_of_total(self.total, filled).map_err(|_| {
            rejected(format!(
                "Your {symbol} {what} had already filled {} before the change, so nothing more was placed",
                num::format(filled)
            ))
        })?;
        if let Ok(quantity) = formatted(left, self.step)
            && (filled == 0.0 || left >= self.min)
        {
            return Ok(quantity);
        }
        let mut error = rejected(format!(
            "Your {symbol} {what} was cancelled and the rest was not placed: the {} left to fill is below Backpack’s minimum of {}",
            num::format(num::adjust(left, self.step)),
            num::format(self.min)
        ));
        error.protection = self
            .stop()
            .then_some(safe_cex_engine::error::Protection::Unprotected);
        Err(error)
    }
}

fn append_step(job: &mut Job, step: Step) {
    let at = job.steps.len();
    insert_steps(job, at, vec![step]);
}

/// Steps inserted at `at`; journaled rows keep their element indices only
/// because cascade steps (inserted mid-plan) carry no rows.
fn insert_steps(job: &mut Job, at: usize, steps: Vec<Step>) {
    let outcomes = job.write_plan.outcomes();
    job.steps.splice(at..at, steps);
    let (plan, elements) = write_plan(&job.steps);
    job.write_plan = plan;
    job.elements = elements;
    for outcome in outcomes {
        let _ = job.write_plan.record(outcome.element.index, outcome.result);
    }
}

fn record_failure(plan: &mut WritePlan, indices: &[usize], error: &VenueError) {
    for index in indices {
        let result = if matches!(error.outcome, Some(Outcome::NotSent | Outcome::Rejected)) {
            ElementResult::NotSent {
                error: Some(Box::new(error.clone())),
            }
        } else {
            ElementResult::Unknown {
                error: Box::new(VenueError {
                    message: UNKNOWN_TEXT.into(),
                    ..error.clone().outcome(Outcome::Unknown)
                }),
            }
        };
        let _ = plan.record(*index, result);
    }
}

#[derive(Default)]
pub struct Trading {
    pub(crate) price_limits: HashMap<String, crate::wire::PriceFilter>,
    jobs: HashMap<u64, Job>,
    next_client: u32,
    cancels: HashMap<String, (usize, OrderStatus)>,
    /// Bracket entries this client placed, by native ID (TEAL-180).
    links: cascade::Links,
    /// Bracket stems this client minted lately (TEAL-180).
    stems: std::cell::RefCell<cascade::Stems>,
}

/// A trigger amend's write: one attempt, as every Backpack write.
fn mutation_call() -> SerialCall {
    SerialCall {
        auth: Default::default(),
        operation: Operation::Mutation,
        timeout_ms: 20000,
        attempts: 1,
        pacing: None,
    }
}
/// An edit waits for this read.
const ATTACHMENTS_READ_MS: u32 = 2_000;
const ATTACHED: &str = "Backpack cannot safely amend native attached TP/SL or related orders. Edit this order on Backpack.";
const ATTACHMENTS_UNREAD: &str = "Backpack hasn’t confirmed yet whether this order has a stop loss or take profit, so it wasn’t changed. Try again in a moment.";
fn serial_call(step: &Step) -> SerialCall {
    SerialCall {
        operation: if step.reads() {
            Operation::Read
        } else {
            Operation::Mutation
        },
        timeout_ms: match step {
            Step::Attachments { .. } => ATTACHMENTS_READ_MS,
            _ => mutation_call().timeout_ms,
        },
        ..mutation_call()
    }
}
/// How a message names an amended trigger order of `kind`.
fn what(kind: OrderType) -> &'static str {
    match kind {
        OrderType::TakeProfit => "take profit",
        OrderType::StopLoss => "stop",
        _ => "trigger order",
    }
}
/// A definite refusal of an order write: a 4xx with a JSON code, except a
/// timeout, conflict or rate limit. Backpack documents no code table.
fn definite_refusal(status: u16, body: &str) -> bool {
    #[derive(Deserialize)]
    struct Failure<'a> {
        #[serde(borrow)]
        code: Option<&'a serde_json::value::RawValue>,
    }
    (400..500).contains(&status)
        && !matches!(status, 408 | 409 | 429)
        && serde_json::from_str::<Failure<'_>>(body).is_ok_and(|failure| failure.code.is_some())
}

fn gone_text(symbol: &str, side: OrderSide, kind: OrderType, unknown: bool) -> String {
    if matches!(kind, OrderType::StopLoss | OrderType::TakeProfit) {
        safe_cex_engine::error::stop_gone_text(symbol, side, kind, unknown)
    } else {
        safe_cex_engine::error::order_gone_text(symbol, unknown)
    }
}

fn client_id(id: &str) -> Result<u32, String> {
    let n = id.parse::<u32>().map_err(|_| {
        "Backpack clientOrderId must be a canonical uint32 decimal string".to_owned()
    })?;
    if n == 0 || n.to_string() != id {
        return Err("Backpack clientOrderId must be a canonical uint32 decimal string".into());
    }
    // A caller ID shaped as a bracket link would cascade to foreign legs.
    if cascade::reserved(n) {
        return Err(cascade::RESERVED_TEXT.into());
    }
    Ok(n)
}
fn trigger(kind: Option<StopTriggerType>) -> &'static str {
    match kind.unwrap_or(StopTriggerType::MarkPrice) {
        StopTriggerType::MarkPrice => "MarkPrice",
        StopTriggerType::LastPrice => "LastPrice",
        StopTriggerType::IndexPrice => "IndexPrice",
    }
}
fn formatted(n: f64, step: f64) -> Result<String, String> {
    if !n.is_finite() || n <= 0.0 || !step.is_finite() || step <= 0.0 {
        return Err("Backpack order amount/price must be positive and finite".into());
    }
    let adjusted = num::adjust(n, step);
    if adjusted <= 0.0 {
        return Err("Backpack order rounds to zero".into());
    }
    Ok(format!("{:.*}", num::decimals(step) as usize, adjusted))
}
fn ordinary(o: &PlaceOrderOpts) -> bool {
    o.kind == OrderType::Limit
        && o.trigger_price.is_none()
        && o.stop_loss.is_none()
        && o.take_profit.is_none()
        && o.close != Some(true)
        && o.client_order_id.is_none()
}

/// Multiply decimal prices without introducing a binary-float error at an inclusive edge.
/// The bounded integer product fails closed if an input cannot be represented.
fn decimal_price_product(a: f64, b: f64) -> Option<f64> {
    fn parts(value: f64) -> Option<(u128, usize)> {
        let text = value.to_string();
        let scale = text
            .split_once('.')
            .map_or(0, |(_, fraction)| fraction.len());
        Some((text.replace('.', "").parse().ok()?, scale))
    }
    let (a, a_scale) = parts(a)?;
    let (b, b_scale) = parts(b)?;
    let product = a.checked_mul(b)?;
    let scale = a_scale + b_scale;
    let mut text = format!("{product:0>width$}", width = scale + 1);
    if scale > 0 {
        text.insert(text.len() - scale, '.');
    }
    num::parse_decimal(&text).filter(|p| *p > 0.)
}

impl Backpack {
    /// Limit bands use the median of best bid, best ask and last, not the mark (TEAL-239).
    fn limit_price_refusal(&self, cx: &Cx<'_, Pending>, o: &PlaceOrderOpts) -> Option<String> {
        let filter = self.trading.price_limits.get(&o.symbol)?;
        let tick = cx.store.market(&o.symbol)?.precision.price;
        let price = num::parse_decimal(&formatted(o.price?, tick).ok()?)?;
        let active = cx.store.ticker(&o.symbol).and_then(|ticker| {
            let mut prices = [ticker.bid, ticker.ask, ticker.last];
            if !prices.iter().all(|p| p.is_finite() && *p > 0.) {
                return None;
            }
            prices.sort_by(f64::total_cmp);
            Some(prices[1])
        });
        let positive =
            |n: Option<crate::wire::Number>| n.map(|n| n.0).filter(|n| n.is_finite() && *n > 0.);
        let min_multiplier = positive(filter.min_multiplier);
        let max_multiplier = positive(filter.max_multiplier);
        if active.is_none() && (min_multiplier.is_some() || max_multiplier.is_some()) {
            return Some(format!(
                "Your {} order was not changed: Backpack's current bid, ask and last price are unavailable. Try again.",
                o.symbol,
            ));
        }
        let min_band = active
            .zip(min_multiplier)
            .and_then(|(p, m)| decimal_price_product(p, m));
        let max_band = active
            .zip(max_multiplier)
            .and_then(|(p, m)| decimal_price_product(p, m));
        if (min_multiplier.is_some() && min_band.is_none())
            || (max_multiplier.is_some() && max_band.is_none())
        {
            return Some(format!(
                "Your {} order was not changed: Backpack's price band could not be calculated. Try again.",
                o.symbol,
            ));
        }
        let bounds = [
            (true, positive(filter.min_price)),
            (false, positive(filter.max_price)),
            (true, min_band),
            (false, max_band),
        ];
        bounds.into_iter().find_map(|(lower, bound)| {
            let bound = bound.filter(|p| p.is_finite() && *p > 0.)?;
            let outside = if lower { price < bound } else { price > bound };
            outside.then(|| format!(
                "Your {} order was not changed: its price {} is {} Backpack's published limit of {}",
                o.symbol, num::format(price), if lower { "below" } else { "above" }, num::format(bound),
            ))
        })
    }

    fn native(&self, cx: &Cx<'_, Pending>, o: &PlaceOrderOpts) -> Result<NativeOrder, String> {
        let m = cx
            .store
            .market(&o.symbol)
            .ok_or_else(|| format!("Market not found: {}", o.symbol))?;
        if !m.active || m.is_read_only == Some(true) {
            return Err("Backpack market is not placeable".into());
        }
        if matches!(o.kind, OrderType::TrailingStopLoss | OrderType::Conditional) {
            return Err("Backpack unsupported order type".into());
        }
        if let Some(id) = &o.client_order_id {
            client_id(id)?;
            if !matches!(o.kind, OrderType::Limit | OrderType::Market)
                || o.trigger_price.is_some()
                || o.stop_loss.is_some()
                || o.take_profit.is_some()
                || o.close == Some(true)
                || (m.limits.amount.max > 0.0 && o.amount > m.limits.amount.max)
            {
                return Err("Backpack clientOrderId requires one ordinary native order".into());
            }
        }
        let stop = matches!(o.kind, OrderType::StopLoss | OrderType::TakeProfit);
        let triggered = stop || o.trigger_price.is_some();
        let limit = o.kind == OrderType::Limit;
        let qty = formatted(o.amount, m.precision.amount)?;
        if o.amount < m.limits.amount.min
            || (m.limits.amount.max > 0.0 && o.amount > m.limits.amount.max)
        {
            return Err("Backpack order amount is outside market bounds".into());
        }
        let mut native = NativeOrder {
            symbol: m.id.clone(),
            side: if o.side == OrderSide::Buy {
                "Bid"
            } else {
                "Ask"
            },
            order_type: if limit { "Limit" } else { "Market" },
            price: None,
            quantity: None,
            trigger_price: None,
            trigger_quantity: None,
            trigger_by: None,
            time_in_force: None,
            post_only: None,
            reduce_only: (stop || o.reduce_only == Some(true)).then_some(true),
            client_id: o
                .client_order_id
                .as_ref()
                .map(|id| client_id(id))
                .transpose()?,
            take_profit_trigger_price: None,
            take_profit_trigger_by: None,
            stop_loss_trigger_price: None,
            stop_loss_trigger_by: None,
        };
        if limit {
            native.price = Some(formatted(
                o.price.ok_or("Backpack limit order needs price")?,
                m.precision.price,
            )?);
            native.post_only = Some(o.time_in_force == Some(TimeInForce::PostOnly));
            native.time_in_force = Some(match o.time_in_force {
                Some(TimeInForce::ImmediateOrCancel) => "IOC",
                Some(TimeInForce::FillOrKill) => "FOK",
                _ => "GTC",
            });
        }
        if triggered {
            native.trigger_price = Some(formatted(
                o.trigger_price
                    .or(o.price)
                    .ok_or("Backpack trigger order needs trigger price")?,
                m.precision.price,
            )?);
            native.trigger_quantity = Some(qty);
            native.trigger_by = Some(trigger(if o.kind == OrderType::TakeProfit {
                o.tp_trigger_type.or(o.trigger_type)
            } else {
                o.sl_trigger_type.or(o.trigger_type)
            }));
        } else {
            native.quantity = Some(qty);
        }
        if !limit {
            if let Some(price) = o.take_profit {
                let p = formatted(price, m.precision.price)?;
                native.take_profit_trigger_price = Some(p);
                native.take_profit_trigger_by = Some(trigger(o.tp_trigger_type));
            }
            if let Some(price) = o.stop_loss {
                let p = formatted(price, m.precision.price)?;
                native.stop_loss_trigger_price = Some(p);
                native.stop_loss_trigger_by = Some(trigger(o.sl_trigger_type));
            }
        }
        Ok(native)
    }
    fn placement_steps(
        &self,
        cx: &Cx<'_, Pending>,
        o: &PlaceOrderOpts,
    ) -> Result<Vec<Step>, String> {
        let main = self.native(cx, o)?;
        let mut steps = vec![Step::Place {
            order: Box::new(main.clone()),
            optional: false,
            role: None,
        }];
        if o.kind == OrderType::Limit {
            let m = cx.store.market(&o.symbol).unwrap();
            // A limit entry shares its client ID stem with its legs, so its cancel
            // can find them from any client (TEAL-180). Backpack never splits an entry.
            let legs: Vec<_> = [
                (OrderType::StopLoss, o.stop_loss),
                (OrderType::TakeProfit, o.take_profit),
            ]
            .into_iter()
            .filter_map(|(kind, trigger)| trigger.map(|_| kind))
            .collect();
            let stem = (!legs.is_empty())
                .then(|| self.trading.stems.borrow_mut().mint(cx))
                .transpose()?;
            if let (Some(stem), Step::Place { order, .. }) = (stem, &mut steps[0]) {
                order.client_id = Some(cascade::entry_id(stem, &legs));
            }
            for (price, kind, role) in [
                (o.take_profit, o.tp_trigger_type, LegRole::TakeProfit),
                (o.stop_loss, o.sl_trigger_type, LegRole::StopLoss),
            ] {
                if let Some(price) = price {
                    let mut order = main.clone();
                    order.side = if o.side == OrderSide::Buy {
                        "Ask"
                    } else {
                        "Bid"
                    };
                    order.order_type = "Market";
                    order.price = None;
                    order.quantity = None;
                    order.time_in_force = None;
                    order.post_only = None;
                    order.client_id = stem.map(|stem| {
                        cascade::leg_id(
                            stem,
                            if role == LegRole::StopLoss {
                                OrderType::StopLoss
                            } else {
                                OrderType::TakeProfit
                            },
                        )
                    });
                    order.reduce_only = Some(true);
                    order.trigger_price = Some(formatted(price, m.precision.price)?);
                    order.trigger_quantity = Some(formatted(o.amount, m.precision.amount)?);
                    order.trigger_by = Some(trigger(kind));
                    steps.push(Step::Place {
                        order: Box::new(order),
                        optional: true,
                        role: Some(role),
                    });
                }
            }
            if let [Step::Place { role, .. }, _, ..] = steps.as_mut_slice() {
                *role = Some(LegRole::Entry);
            }
        }
        Ok(steps)
    }
    fn generated_client(
        &mut self,
        cx: &Cx<'_, Pending>,
        used: &HashSet<u32>,
    ) -> Result<u32, String> {
        if self.trading.next_client == 0 {
            let random = safe_cex_crypto::uuid::uuid_with_entropy(|bytes| cx.fill_entropy(bytes))?;
            self.trading.next_client = u32::from_le_bytes(
                safe_cex_crypto::sha256(random.as_bytes())[..4]
                    .try_into()
                    .unwrap(),
            )
            .max(1);
        }
        for _ in 0..4096 {
            let id = self.trading.next_client;
            self.trading.next_client = self.trading.next_client.wrapping_add(1).max(1);
            if !cascade::reserved(id)
                && !used.contains(&id)
                && !cx.store.orders().iter().any(|o| {
                    o.client_order_id
                        .as_ref()
                        .is_some_and(|s| s == &id.to_string())
                })
            {
                return Ok(id);
            }
        }
        Err("Backpack cannot mint unique batch IDs".into())
    }
    fn prepare_place(
        &mut self,
        cx: &Cx<'_, Pending>,
        orders: Vec<PlaceOrderOpts>,
    ) -> Result<Vec<Step>, String> {
        if orders.iter().any(|order| {
            order.bybit_bbo.is_some() || order.bybit_slippage_tolerance_ticks.is_some()
        }) {
            return Err("Bybit BBO and TickSize controls are not supported by Backpack".into());
        }
        let mut caller = HashSet::new();
        let mut prepared = Vec::new();
        for o in &orders {
            if let Some(id) = &o.client_order_id
                && !caller.insert(client_id(id)?)
            {
                return Err("Backpack duplicated caller clientOrderId".into());
            }
            prepared.push(self.placement_steps(cx, o)?);
        }
        let eligible = |o: &PlaceOrderOpts| {
            ordinary(o)
                && cx
                    .store
                    .market(&o.symbol)
                    .is_some_and(|m| m.limits.amount.max > 0.0 && o.amount <= m.limits.amount.max)
        };
        let mut steps = Vec::new();
        let mut i = 0;
        while i < orders.len() {
            if i + 1 < orders.len() && eligible(&orders[i]) && eligible(&orders[i + 1]) {
                let mut pair = vec![];
                for p in &prepared[i..i + 2] {
                    let Step::Place { order, .. } = &p[0] else {
                        unreachable!()
                    };
                    let mut order = (**order).clone();
                    let id = self.generated_client(cx, &caller)?;
                    caller.insert(id);
                    order.client_id = Some(id);
                    pair.push(order);
                }
                steps.push(Step::Pair(pair));
                i += 2;
            } else {
                steps.append(&mut prepared[i]);
                i += 1;
            }
        }
        Ok(steps)
    }
    fn reject_fixed_setting(cx: &mut Cx<'_, Pending>, message: &str) {
        match cx.command_wait() {
            Some(CommandWait::Remaining(_)) => {}
            Some(CommandWait::Expired) => {
                let _ = cx.reject_expired_command(Operation::Mutation);
                return;
            }
            None => {
                let _ = cx.reject_unstamped_command(Operation::Mutation);
                return;
            }
        }
        let Ok(context) = cx.admit_http_command(Policy {
            operation: Operation::Mutation,
            credential: None,
            timeout_ms: 20_000,
            pacing: None,
            retry: RetryPolicy::Never,
        }) else {
            return;
        };
        let _ = cx.fail_context(&context, not_sent(message).kind(ErrorKind::Unsupported));
    }

    pub(crate) fn trade_command(&mut self, cx: &mut Cx<'_, Pending>, command: Command) {
        let continue_rows = matches!(
            &command,
            Command::PlaceOrders { .. } | Command::CancelOrders { .. }
        );
        let managed = matches!(
            &command,
            Command::PlaceOrders { .. }
                | Command::CancelOrders { .. }
                | Command::CancelSymbolOrders { .. }
                | Command::AmendOrder { .. }
                | Command::SetLeverage { .. }
        );
        let cascades = matches!(&command, Command::CancelOrders { ids, .. }
            if cascade::any_linked(cx.store, &self.trading.links, ids));
        let preflight = if managed {
            let credential = self.options.identity.as_ref().map(|identity| Credential {
                slot: safe_cex_engine::CredentialSlot::Primary,
                reference: identity.credential.clone(),
            });
            let Ok(preflight) = cx.begin_preflight(PreflightPolicy {
                purpose: PreflightPurpose::WriteAfterReads,
                // A guarded amend's proof read, or a TP/SL cascade's reads.
                read_credential: credential
                    .clone()
                    .filter(|_| cascades || matches!(&command, Command::AmendOrder { .. })),
                write_credential: credential,
            }) else {
                return;
            };
            if self.options.public_data_only {
                let _ = cx.fail_preflight(
                    &preflight,
                    not_sent("Backpack writes are disabled in public-data-only mode")
                        .kind(ErrorKind::AuthInvalid),
                );
                return;
            }
            if self.options.identity.is_none() {
                let _ = cx.fail_preflight(
                    &preflight,
                    not_sent("Backpack managed signing identity unavailable")
                        .kind(ErrorKind::AuthInvalid),
                );
                return;
            }
            Some(preflight)
        } else {
            None
        };
        let mut protect = None;
        let mut linked = None;
        let mut resize = None;
        let watch_links = matches!(&command, Command::CancelOrders { .. });
        let cancel_ids = match &command {
            Command::CancelOrders { ids, .. } => ids.clone(),
            _ => vec![],
        };
        let (id, plan) = match command {
            Command::PlaceOrders { command, orders } => {
                (command, self.prepare_place(cx, orders).map(|s| (s, true)))
            }
            Command::CancelOrders { command, ids } => {
                let steps = ids
                    .iter()
                    .map(|id| {
                        let order = cx
                            .store
                            .order(id)
                            .ok_or_else(|| format!("Order not found: {id}"))?;
                        Ok(Step::Cancel {
                            symbol: order.symbol.clone(),
                            id: id.clone(),
                            optional: true,
                            link: None,
                        })
                    })
                    .collect::<Result<Vec<_>, String>>()
                    .map(|mut steps| {
                        // An unfilled linked entry also takes its legs (TEAL-180).
                        if cascades {
                            linked = cascade::attach(cx, &self.trading.links, &mut steps, &ids);
                        }
                        (steps, false)
                    });
                (command, steps)
            }
            Command::CancelSymbolOrders { command, symbol } => (
                command,
                if cx.store.market(&symbol).is_some() {
                    Ok((vec![Step::CancelAll { symbol }], false))
                } else {
                    Err(format!("Market not found: {symbol}"))
                },
            ),
            Command::AmendOrder {
                command,
                id,
                price,
                amount,
            } => {
                let plan = (|| {
                    let old = cx
                        .store
                        .order(&id)
                        .ok_or_else(|| format!("Order not found: {id}"))?
                        .clone();
                    if matches!(old.status, OrderStatus::Closed | OrderStatus::Canceled) {
                        return Err("Backpack cannot amend a terminal order".into());
                    }
                    if self.account.native_attachments.contains(&id) {
                        return Err(ATTACHED.into());
                    }
                    if amount.unwrap_or(old.amount) <= 0. {
                        return Err("Backpack amended total must be positive".into());
                    }
                    let total = amount.unwrap_or(old.amount);
                    let left = num::left_of_total(total, old.filled)?;
                    let edited = |price: Option<f64>, amount: f64| PlaceOrderOpts {
                        symbol: old.symbol.clone(),
                        kind: old.kind,
                        side: old.side,
                        amount,
                        price: Some(price.unwrap_or(old.price)),
                        trigger_price: None,
                        stop_loss: None,
                        take_profit: None,
                        reduce_only: Some(old.reduce_only),
                        time_in_force: old.time_in_force,
                        trigger_type: old.trigger_type,
                        tp_trigger_type: None,
                        sl_trigger_type: None,
                        client_order_id: None,
                        close: None,
                        stp_mode: None,
                        max_slippage_pct: None,
                        bybit_bbo: None,
                        bybit_slippage_tolerance_ticks: None,
                        implied_volatility: None,
                        attached_stop_scope: None,
                        replaces_order_id: None,
                    };
                    let mut o = edited(price, left);
                    let execution_price = old
                        .extra
                        .as_ref()
                        .and_then(|extra| extra.conditional_order_price);
                    // A trigger-limit's edited price is its trigger; its own limit stays (TEAL-1160).
                    if let Some(limit) = execution_price {
                        o.trigger_price = o.price.replace(limit);
                    }
                    if matches!(old.kind, OrderType::StopLoss | OrderType::TakeProfit)
                        || execution_price.is_some()
                    {
                        let unfilled = num::left_of_total(old.amount, old.filled)?;
                        let mut original = edited(None, unfilled);
                        original.trigger_type = old.trigger_type;
                        if let Some(price) = execution_price {
                            original.price = Some(price);
                            original.trigger_price = Some(old.price);
                        }
                        protect = Some(StopProtect {
                            original: old.clone(),
                            restore: Box::new(self.native(cx, &original)?),
                            restorable: false,
                        });
                    }
                    if old.kind == OrderType::Limit
                        && execution_price.is_none()
                        && let Some(refusal) = self.limit_price_refusal(cx, &o)
                    {
                        return Err(refusal);
                    }
                    let market = cx
                        .store
                        .market(&old.symbol)
                        .ok_or_else(|| format!("Market not found: {}", old.symbol))?;
                    if old.filled > 0.0 && left < market.limits.amount.min {
                        return Err(format!(
                            "Your {} order was not changed: the {} left to fill is below Backpack’s minimum of {}",
                            old.symbol,
                            num::format(num::adjust(left, market.precision.amount)),
                            num::format(market.limits.amount.min)
                        ));
                    }
                    resize = Some(Resize {
                        id: id.clone(),
                        symbol: old.symbol.clone(),
                        kind: old.kind,
                        total,
                        filled: old.filled,
                        step: market.precision.amount,
                        min: market.limits.amount.min,
                    });
                    let mut steps = self.placement_steps(cx, &o)?;
                    steps.insert(
                        0,
                        Step::Cancel {
                            symbol: old.symbol.clone(),
                            id: id.clone(),
                            optional: false,
                            link: None,
                        },
                    );
                    // Not known is never "none": the replacement would go out without it.
                    if !self.account.plain_orders.contains(&id) {
                        let symbol = old.symbol.clone();
                        steps.insert(0, Step::Attachments { symbol, id });
                    }
                    Ok((steps, true))
                })();
                (command, plan)
            }
            Command::SetLeverage {
                command, leverage, ..
            } => (
                command,
                if leverage.is_finite() && leverage > 0.0 {
                    Ok((vec![Step::Leverage(leverage)], false))
                } else {
                    Err("Backpack leverage must be positive and finite".into())
                },
            ),
            Command::SetMarginType { .. } => {
                Self::reject_fixed_setting(cx, "Backpack only supports cross margin");
                return;
            }
            Command::SetPositionMode { .. } => {
                Self::reject_fixed_setting(cx, "Backpack position mode is fixed");
                return;
            }
            _ => return,
        };
        if self.trading.jobs.contains_key(&u64::from(id)) {
            let _ = cx.fail_preflight(
                preflight.as_ref().unwrap(),
                not_sent("Backpack command is already active"),
            );
            return;
        }
        match plan {
            Ok((steps, collect_ids)) => {
                let checks = matches!(steps.first(), Some(Step::Attachments { .. }));
                let amendment =
                    checks || collect_ids && matches!(steps.first(), Some(Step::Cancel { .. }));
                let amended = steps.get(usize::from(checks)).and_then(|step| match step {
                    Step::Cancel { id, .. } if collect_ids => {
                        cx.store.order(id).map(|o| (o.side, o.kind))
                    }
                    _ => None,
                });
                let preflight = preflight.as_ref().unwrap();
                let (write_plan, elements) = write_plan(&steps);
                if steps.is_empty() {
                    let _ = cx.done_empty_plan(preflight, "[]".into());
                    return;
                }
                // A cascade's reads and leg cancels follow each entry, so it runs serially.
                let serial = protect.is_some() || linked.is_some() || checks;
                let admitted = if serial {
                    self.admit_serial(cx, preflight, serial_call(&steps[0]))
                } else {
                    self.admit_trade(cx, preflight, &steps, continue_rows)
                };
                let plan = match admitted {
                    Ok(plan) => plan,
                    Err(error) => {
                        let error = write_plan.attach(error);
                        let _ = cx.fail_preflight(preflight, error);
                        return;
                    }
                };
                self.trading.jobs.insert(
                    u64::from(id),
                    Job {
                        managed: Some(plan),
                        write_plan,
                        steps,
                        elements,
                        next: 0,
                        // A serial cascade decides each failure itself.
                        continue_rows: continue_rows && linked.is_none(),
                        skip_children: false,
                        failure: None,
                        waiting: false,
                        cancel_latches: vec![],
                        ids: vec![],
                        collect_ids,
                        amendment,
                        checks,
                        amended,
                        protect,
                        resize,
                        refused: None,
                        restoring: false,
                        cascade: linked,
                        unidentified: if watch_links {
                            cascade::unidentified(cx.store, &self.trading.links, &cancel_ids)
                        } else {
                            vec![]
                        },
                        watch_links,
                        missed: vec![],
                    },
                );
                self.run_trade(cx, u64::from(id));
            }
            Err(e) => {
                let _ = cx.fail_preflight(
                    preflight.as_ref().unwrap(),
                    not_sent(e).kind(ErrorKind::InvalidInput),
                );
            }
        }
    }
    fn admit_serial(
        &self,
        cx: &mut Cx<'_, Pending>,
        preflight: &Preflight,
        first: SerialCall,
    ) -> Result<Plan, VenueError> {
        cx.admit_serial_plan(
            preflight,
            first,
            SerialPolicy {
                credential: self.options.identity.as_ref().map(|identity| Credential {
                    slot: safe_cex_engine::CredentialSlot::Primary,
                    reference: identity.credential.clone(),
                }),
                pacing: None,
                refusals_complete: false,
            },
        )
        .map(|(plan, _)| plan)
        .map_err(|error| error.venue_error())
    }
    fn admit_trade(
        &self,
        cx: &mut Cx<'_, Pending>,
        preflight: &Preflight,
        steps: &[Step],
        independent_calls: bool,
    ) -> Result<Plan, VenueError> {
        if let Some(reason) = too_many_orders("Backpack", MAX_PLANNED_ORDERS, steps.len()) {
            return Err(not_sent(reason).kind(ErrorKind::InvalidInput));
        }
        let calls: Vec<_> = steps
            .iter()
            .map(|_| CallBound {
                timeout_ms: 20000,
                attempts: 1,
                retry_window: RetryWindow::Shared,
                after_refusal: &[],
            })
            .collect();
        let bounds: Vec<_> = calls
            .iter()
            .map(|call| StepBound {
                wait_ms: 0,
                calls: std::slice::from_ref(call),
            })
            .collect();
        cx.admit_plan_with_terminals(
            preflight,
            &bounds,
            PlanPolicy {
                independent_calls,
                operation: Operation::Mutation,
                credential: self.options.identity.as_ref().map(|identity| Credential {
                    slot: safe_cex_engine::CredentialSlot::Primary,
                    reference: identity.credential.clone(),
                }),
                pacing: None,
                retry: RetryPolicy::Never,
            },
            &[],
        )
        .map_err(|error| error.venue_error())
    }

    pub(crate) fn trade_plan_ready(&mut self, cx: &mut Cx<'_, Pending>, plan: &Plan) {
        let command = self
            .trading
            .jobs
            .iter()
            .find(|(_, job)| {
                job.managed
                    .as_ref()
                    .is_some_and(|own| own.owner() == plan.owner())
            })
            .map(|(id, _)| *id);
        if let Some(command) = command {
            self.run_trade(cx, command);
        }
    }

    pub(crate) fn trade_attachment_veto(&self, request: &Request) -> Result<(), VenueError> {
        let blocked = self
            .trading
            .jobs
            .get(&request.command)
            .and_then(Job::attachment_target)
            .is_some_and(|id| self.account.native_attachments.contains(id));
        if blocked {
            Err(not_sent(
                "Backpack native attached TP/SL or related order details arrived during amendment; the pending write was not sent. Check the order on Backpack.",
            ))
        } else {
            Ok(())
        }
    }

    fn run_trade(&mut self, cx: &mut Cx<'_, Pending>, command: u64) {
        let Some(job) = self.trading.jobs.get_mut(&command) else {
            return;
        };
        if job.waiting {
            return;
        }
        if job.next < job.steps.len()
            && job
                .attachment_target()
                .is_some_and(|id| self.account.native_attachments.contains(id))
        {
            let error = not_sent(
                "Backpack native attached TP/SL or related order details arrived during amendment; replacement withheld. Check the order and protection on Backpack.",
            );
            for indices in &job.elements[job.next..] {
                record_failure(&mut job.write_plan, indices, &error);
            }
            if let Some(plan) = &job.managed {
                let error = job.write_plan.attach(if job.next == 0 {
                    error
                } else {
                    VenueError::new(error.message)
                });
                let _ = cx.fail_plan(plan, error);
            }
            return;
        }
        let complete = job.next == job.steps.len();
        if complete && let Some(plan) = &job.managed {
            // A command whose own calls all completed still fails while a leg is unresolved.
            let detail = job.cascade_detail();
            if let Some(error) = job.failure.take().or_else(|| {
                detail.as_ref().map(|_| {
                    VenueError::new(
                        "Backpack cancelled the entry, but not every stop-loss or take-profit placed with it",
                    )
                    .kind(ErrorKind::Rejected)
                    .outcome(Outcome::Rejected)
                })
            }) {
                let error = job.write_plan.attach(with_note(error, detail.as_deref()));
                if detail.is_some() {
                    let _ = cx.override_plan_failure_message(plan, &error.message);
                }
                let _ = cx.fail_plan(plan, error);
                return;
            }
            let result = if job.collect_ids {
                serde_json::to_string(&job.ids).unwrap()
            } else {
                "[]".into()
            };
            let _ = cx.done_plan(plan, result);
            return;
        }
        let Some(plan) = &job.managed else { return };
        let Some(slot) = cx
            .plan_slots(plan)
            .ok()
            .and_then(|slots| slots.into_iter().next())
        else {
            return;
        };
        let write = job.next;
        let Some(step) = job.steps.get(write).cloned() else {
            return;
        };
        job.next += 1;
        if job.skip_children && matches!(step, Step::Place { optional: true, .. }) {
            if let Err(reason) = cx.retire_unissued_plan_call(plan, &slot) {
                let error = job.write_plan.attach(reason.venue_error());
                let _ = cx.fail_plan(plan, error);
                return;
            }
            self.run_trade(cx, command);
            return;
        }
        job.skip_children = false;
        let intent = match &step {
            Step::Place { .. } | Step::Pair(..) => Intent::Place,
            Step::Cancel { .. } if job.amendment => Intent::Amend,
            Step::Cancel { .. } | Step::CancelAll { .. } => Intent::Cancel,
            Step::Leverage(..) => Intent::Setting,
            Step::OpenOrders { .. } | Step::Read { .. } | Step::Attachments { .. } => Intent::Read,
        };
        let context = match if step.reads() {
            cx.plan_leg_context(plan, &slot)
        } else {
            cx.plan_leg_context_with_intent(plan, &slot, intent)
        } {
            Ok(context) => context,
            Err(error) => {
                let error = error.venue_error().outcome(Outcome::NotSent);
                record_failure(&mut job.write_plan, &job.elements[write], &error);
                let error = job.write_plan.attach(error);
                let _ = cx.fail_plan(plan, error);
                return;
            }
        };
        record_failure(
            &mut job.write_plan,
            &job.elements[write],
            &VenueError::new("Backpack write awaiting response").outcome(Outcome::Unknown),
        );
        job.waiting = true;
        if job.cascade.is_some() || !job.missed.is_empty() {
            if let (
                Some(cascade),
                Step::Cancel {
                    link: Some(link), ..
                },
            ) = (job.cascade.as_mut(), &step)
            {
                cascade.sent(*link);
            }
            // An engine-sealed failure shows these words: they carry the cascade's report.
            let words = with_note(
                VenueError::new(UNKNOWN_TEXT),
                job.sealed_detail().as_deref(),
            );
            let words = if cx.independent_write_plan_active(&context) {
                UNKNOWN_TEXT.to_owned()
            } else {
                words.message
            };
            let _ = cx.present_plan_failure(plan, words);
        }
        let managed = ManagedWrite {
            plan: plan.clone(),
            slot,
            context,
        };
        let mut previous = None;
        let mut targets = vec![];
        {
            let receipts = match &step {
                Step::Place { order, .. } => order.identity(cx.store).into_iter().collect(),
                Step::Pair(orders) => orders
                    .iter()
                    .filter_map(|order| order.identity(cx.store))
                    .collect(),
                _ => vec![],
            };
            cx.command_progress(command as CommandId, receipts);
        }
        let (method, path, params, body) = match &step {
            Step::Place { order, .. } => (
                Method::Post,
                "/api/v1/order",
                order.params(),
                serde_json::to_string(order).unwrap(),
            ),
            Step::Pair(rows) => {
                let params = rows.iter().map(NativeOrder::params).collect();
                let body = serde_json::to_string(rows).unwrap();
                let delivery = Request {
                    managed: Some(managed),
                    write,
                    command,
                    step,
                    previous,
                    targets,
                    leverage_revision: self.account.leverage_revision,
                };
                self.send_managed_trade(cx, delivery, Method::Post, "/api/v1/orders", params, body);
                return;
            }
            Step::Cancel { symbol, id, .. } => {
                cx.store.invalidate_order_snapshots();
                previous = cx.store.order(id).map(|o| o.status);
                if let Some(order) = cx.store.order(id) {
                    job.cancel_latches.push(id.clone());
                    targets.push((id.clone(), self.order_stream_time(id)));
                    let state = self
                        .trading
                        .cancels
                        .entry(id.clone())
                        .or_insert((0, order.status));
                    state.0 += 1;
                    previous = Some(state.1);
                }
                if cx.store.order(id).is_some_and(|o| {
                    !matches!(o.status, OrderStatus::Closed | OrderStatus::Canceled)
                }) {
                    cx.store.set_order_status(id, OrderStatus::Canceling);
                }
                let p: Params = [
                    ("symbol".into(), symbol.clone()),
                    ("orderId".into(), id.clone()),
                ]
                .into();
                (
                    Method::Delete,
                    "/api/v1/order",
                    p.clone(),
                    serde_json::to_string(&p).unwrap(),
                )
            }
            Step::CancelAll { symbol } => {
                cx.store.invalidate_order_snapshots();
                targets = cx
                    .store
                    .orders()
                    .iter()
                    .filter(|o| {
                        o.symbol == *symbol
                            && !matches!(o.status, OrderStatus::Closed | OrderStatus::Canceled)
                    })
                    .map(|o| (o.id.clone(), self.order_stream_time(&o.id)))
                    .collect();
                let p: Params = [("symbol".into(), symbol.clone())].into();
                (
                    Method::Delete,
                    "/api/v1/orders",
                    p.clone(),
                    serde_json::to_string(&p).unwrap(),
                )
            }
            Step::OpenOrders { symbol } => {
                let params: Params = [("symbol".into(), symbol.clone())].into();
                let delivery = Request {
                    managed: Some(managed),
                    write,
                    command,
                    step,
                    previous,
                    targets,
                    leverage_revision: self.account.leverage_revision,
                };
                self.send_managed_read(cx, delivery, "/api/v1/orders", params);
                return;
            }
            Step::Attachments { symbol, id } => {
                let params: Params = [
                    ("symbol".into(), symbol.clone()),
                    ("orderId".into(), id.clone()),
                ]
                .into();
                let delivery = Request {
                    managed: Some(managed),
                    write,
                    command,
                    step,
                    previous,
                    targets,
                    leverage_revision: self.account.leverage_revision,
                };
                self.send_managed_read(cx, delivery, "/api/v1/order", params);
                return;
            }
            Step::Read { link } => {
                let (path, params) = job
                    .cascade
                    .as_ref()
                    .expect("a cascade read")
                    .read_request(*link);
                let delivery = Request {
                    managed: Some(managed),
                    write,
                    command,
                    step,
                    previous,
                    targets,
                    leverage_revision: self.account.leverage_revision,
                };
                self.send_managed_read(cx, delivery, path, params);
                return;
            }
            Step::Leverage(leverage) => {
                self.account.leverage_revision += 1;
                let p: Params = [("leverageLimit".into(), num::format(*leverage))].into();
                (
                    Method::Patch,
                    "/api/v1/account",
                    p.clone(),
                    serde_json::to_string(&p).unwrap(),
                )
            }
        };
        let delivery = Request {
            managed: Some(managed),
            write,
            command,
            step,
            previous,
            targets,
            leverage_revision: self.account.leverage_revision,
        };
        self.send_managed_trade(cx, delivery, method, path, vec![params], body);
    }

    fn send_managed_read(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        delivery: Request,
        path: &str,
        params: Params,
    ) {
        let identity = self
            .options
            .identity
            .as_ref()
            .expect("admitted identity")
            .clone();
        let query = crate::sign::query(&params);
        let recipe = crate::sign::Http::new(
            identity,
            crate::sign::Request {
                method: Method::Get,
                path: path.into(),
                rows: vec![params],
                body: None,
                window: self
                    .options
                    .recv_window
                    .filter(|window| window.is_finite() && *window > 0.)
                    .map_or(60000, |window| window.min(60000.) as u32),
            },
        );
        if let Err((Pending::Trade(delivery), error)) = cx.request_signed_managed(
            delivery.managed.as_ref().unwrap().context.clone(),
            None,
            Method::Get,
            format!("{REST}{path}?{query}"),
            None,
            Box::new(recipe),
            Pending::Trade(delivery),
        ) {
            self.trade_failed(cx, delivery, error.venue_error());
        }
    }
    fn send_managed_trade(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        delivery: Request,
        method: Method,
        path: &str,
        rows: Vec<Params>,
        body: String,
    ) {
        let identity = self
            .options
            .identity
            .as_ref()
            .expect("admitted identity")
            .clone();
        let window = self
            .options
            .recv_window
            .filter(|window| window.is_finite() && *window > 0.)
            .map_or(60000, |window| window.min(60000.) as u32);
        let recipe = crate::sign::Http::new(
            identity,
            crate::sign::Request {
                method,
                path: path.into(),
                rows,
                body: Some(body.clone()),
                window,
            },
        );
        if let Err((Pending::Trade(delivery), error)) = cx.request_signed_managed(
            delivery.managed.as_ref().unwrap().context.clone(),
            None,
            method,
            format!("{REST}{path}"),
            Some(body),
            Box::new(recipe),
            Pending::Trade(delivery),
        ) {
            let error = error.venue_error().outcome(Outcome::NotSent);
            self.trade_failed(cx, delivery, error);
        }
    }
    pub(crate) fn trade_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        response: Response<'_>,
    ) {
        let mut recorded = false;
        let mut ended = None;
        if let Some(managed) = &request.managed {
            if cx
                .validate_plan_delivery(&managed.plan, &managed.context)
                .is_err()
            {
                return;
            }
            if let Some(job) = self.trading.jobs.get_mut(&request.command) {
                job.waiting = false;
            }
            if request.step.reads_proof() {
                return self.proof_response(cx, request, response);
            }
            if let Step::Read { link } = request.step {
                return self.cascade_read(cx, request, link, response);
            }
            if matches!(request.step, Step::Attachments { .. }) {
                return self.attachments_answer(cx, &request, response);
            }
            if let Step::Pair(orders) = &request.step
                && (200..300).contains(&response.status)
                && !refused_in_body(response.body)
            {
                match pair_fact(cx, managed, orders, response.body) {
                    Ok((result, elements)) => {
                        self.record_write(&request, elements);
                        match result {
                            WriteResult::Accepted { .. } => recorded = true,
                            WriteResult::Rejected(error)
                            | WriteResult::KnownPartial(error)
                            | WriteResult::PartialUnknown(error)
                            | WriteResult::Failed(error) => {
                                if self.continue_reported_failure(
                                    cx,
                                    &request,
                                    error.clone(),
                                    false,
                                    true,
                                ) {
                                    return;
                                }
                                let error = self.plan_failure(
                                    cx,
                                    &request,
                                    error,
                                    false,
                                    UnknownReporter::Venue,
                                );
                                let _ = cx.fail_plan(&managed.plan, error);
                                return;
                            }
                        }
                    }
                    Err(error) => {
                        let error = self.plan_failure(
                            cx,
                            &request,
                            error.venue_error(),
                            true,
                            UnknownReporter::Venue,
                        );
                        let _ = cx.fail_plan(&managed.plan, error);
                        return;
                    }
                }
            }
        }
        let result = (|| {
            if !(200..300).contains(&response.status) {
                return Err(format!(
                    "Backpack HTTP {}: {}",
                    response.status,
                    refusal_text(response.body)
                ));
            }
            // Some API errors are returned with HTTP 200.
            if refused_in_body(response.body) {
                return Err(format!(
                    "Backpack write rejected: {}",
                    refusal_text(response.body)
                ));
            }
            match &request.step {
                Step::Place { order, .. } => {
                    #[derive(Deserialize)]
                    struct Placed<'a> {
                        #[serde(borrow)]
                        id: &'a str,
                    }
                    let row: Placed<'_> =
                        serde_json::from_str(response.body).map_err(|e| e.to_string())?;
                    if row.id.trim().is_empty() {
                        return Err("Backpack placement missing order ID".into());
                    }
                    accept_trade(cx, &request, vec![row.id.into()])?;
                    recorded = request.managed.is_some();
                    self.record_write(
                        &request,
                        vec![ElementResult::Placed {
                            order_ids: vec![row.id.into()],
                        }],
                    );
                    cx.store.invalidate_order_snapshots();
                    self.trading.links.remember(row.id, order.client_id);
                    self.note_attachments(row.id, order.attaches());
                    if let Some(job) = self.trading.jobs.get_mut(&request.command) {
                        job.ids.push(row.id.into());
                    }
                }
                Step::Pair(orders) => {
                    #[derive(Deserialize)]
                    #[serde(rename_all = "camelCase")]
                    struct Row<'a> {
                        #[serde(borrow)]
                        operation: &'a str,
                        #[serde(borrow)]
                        id: &'a str,
                        client_id: u32,
                        #[serde(borrow)]
                        symbol: &'a str,
                        #[serde(borrow)]
                        side: &'a str,
                        #[serde(borrow)]
                        order_type: &'a str,
                    }
                    let rows: Vec<Row<'_>> =
                        serde_json::from_str(response.body).map_err(|e| e.to_string())?;
                    if rows.len() != orders.len() {
                        return Err("Backpack batch response count mismatch".into());
                    }
                    let mut ids = HashMap::new();
                    let mut unique = HashSet::new();
                    for r in rows {
                        let expected = orders
                            .iter()
                            .find(|o| o.client_id == Some(r.client_id))
                            .ok_or("Backpack unknown batch clientId")?;
                        if r.operation != "Ok"
                            || r.id.trim().is_empty()
                            || expected.symbol != r.symbol
                            || expected.side != r.side
                            || expected.order_type != r.order_type
                            || ids.insert(r.client_id, r.id.to_owned()).is_some()
                            || !unique.insert(r.id)
                        {
                            return Err("Backpack invalid batch response identity".into());
                        }
                    }
                    // Only a fully validated batch acknowledgement supersedes reads.
                    cx.store.invalidate_order_snapshots();
                    for o in orders {
                        let client = o.client_id.ok_or("Backpack missing planned client ID")?;
                        let id = ids.remove(&client).ok_or("Backpack missing batch ID")?;
                        self.note_attachments(&id, o.attaches());
                        if let Some(job) = self.trading.jobs.get_mut(&request.command) {
                            job.ids.push(id);
                        }
                    }
                }
                Step::Cancel { id, symbol, .. } => {
                    let step = cx.store.market(symbol).map(|m| m.precision.amount);
                    if let Some(protect) = self
                        .trading
                        .jobs
                        .get_mut(&request.command)
                        .and_then(|job| job.protect.as_mut())
                    {
                        #[derive(Deserialize)]
                        #[serde(rename_all = "camelCase")]
                        struct Proof {
                            status: String,
                            executed_quantity: crate::wire::Number,
                        }
                        // Fills that landed during the cancel are left out of the put-back too.
                        let unfilled = serde_json::from_str::<Proof>(response.body)
                            .ok()
                            .filter(|proof| proof.status == "Cancelled")
                            .and_then(|proof| {
                                let filled = proof.executed_quantity.0.max(protect.original.filled);
                                num::left_of_total(protect.original.amount, filled).ok()
                            })
                            .zip(step)
                            .and_then(|(left, step)| formatted(left, step).ok());
                        protect.restorable = unfilled.is_some();
                        if unfilled.is_some() {
                            protect.restore.trigger_quantity = unfilled;
                        }
                    }
                    validate_ack(response.body)?;
                    let resize = self
                        .trading
                        .jobs
                        .get(&request.command)
                        .and_then(|job| job.resize.as_ref());
                    let executed = resize.and_then(|resize| resize.executed(response.body));
                    // A stop still gets its planned replacement: it is reduce-only, and
                    // withholding it would leave the position with no stop.
                    if executed.is_none() && resize.is_some_and(|resize| !resize.stop()) {
                        return Err("Backpack did not report the cancelled order's fills".into());
                    }
                    accept_trade(cx, &request, vec![])?;
                    recorded = request.managed.is_some();
                    self.record_write(
                        &request,
                        vec![ElementResult::Applied {
                            effect: AppliedEffect::Cancel,
                            target_order_id: Some(id.clone()),
                            position_key: None,
                        }],
                    );
                    cx.store.invalidate_order_snapshots();
                    self.finish_trade_cancel(request.command, id);
                    let unchanged = request
                        .targets
                        .first()
                        .is_some_and(|(_, stamp)| *stamp == self.order_stream_time(id));
                    cx.store.update_order(id, |o| {
                        if unchanged
                            && !matches!(o.status, OrderStatus::Closed | OrderStatus::Canceled)
                        {
                            o.status = OrderStatus::Canceled;
                        }
                    });
                    if let Some(job) = self.trading.jobs.get_mut(&request.command)
                        && let Some(resize) = job.resize.take()
                        && let Some(executed) = executed
                    {
                        let streamed = cx.store.order(id).map_or(0.0, |order| order.filled);
                        match (
                            resize.left(executed.max(streamed)),
                            job.steps.get_mut(job.next),
                        ) {
                            (Ok(left), Some(Step::Place { order, .. })) => {
                                if order.trigger_quantity.is_some() {
                                    order.trigger_quantity = Some(left);
                                } else {
                                    order.quantity = Some(left);
                                }
                            }
                            (Err(error), _) => ended = Some(error),
                            _ => {}
                        }
                    }
                    let link = match &request.step {
                        Step::Cancel { link, .. } => *link,
                        _ => None,
                    };
                    if let Some(job) = self.trading.jobs.get_mut(&request.command) {
                        match (link, job.cascade.as_mut()) {
                            (Some(cascade::Link::Entry(index)), Some(cascade)) => {
                                let follow = cascade.after_entry_cancel(index, response.body);
                                let at = job.next;
                                insert_steps(job, at, follow);
                            }
                            (Some(cascade::Link::Leg(index, kind)), Some(cascade)) => {
                                cascade.after_leg_reply(index, kind, response.body);
                            }
                            (None, _) if job.watch_links => {
                                if let Some(cascade) = job.cascade.as_mut() {
                                    cascade.after_user_cancel(id, response.body);
                                }
                                if let Some(note) = cascade::missed_link(
                                    cx.store,
                                    &self.trading.links,
                                    id,
                                    response.body,
                                    &job.unidentified,
                                ) {
                                    job.missed.push(note);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                Step::CancelAll { .. } => {
                    if request.managed.is_some() {
                        validate_ack(response.body)?;
                    }
                    accept_trade(cx, &request, vec![])?;
                    recorded = request.managed.is_some();
                    self.record_write(
                        &request,
                        vec![ElementResult::Applied {
                            effect: AppliedEffect::Cancel,
                            target_order_id: None,
                            position_key: None,
                        }],
                    );
                    cx.store.invalidate_order_snapshots();
                    for (id, stamp) in &request.targets {
                        let unchanged = self.order_stream_time(id) == *stamp;
                        cx.store.update_order(id, |o| {
                            if unchanged
                                && !matches!(o.status, OrderStatus::Closed | OrderStatus::Canceled)
                            {
                                o.status = OrderStatus::Canceled;
                            }
                        });
                    }
                }
                Step::OpenOrders { .. } | Step::Read { .. } | Step::Attachments { .. } => {
                    unreachable!("reads are answered apart")
                }
                Step::Leverage(leverage) => {
                    // Documented: PATCH /api/v1/account answers 200 with no content.
                    if request.managed.is_some() && !response.body.trim().is_empty() {
                        validate_ack(response.body)?;
                    }
                    accept_trade(cx, &request, vec![])?;
                    recorded = request.managed.is_some();
                    self.record_write(
                        &request,
                        vec![ElementResult::Applied {
                            effect: AppliedEffect::Settings,
                            target_order_id: None,
                            position_key: None,
                        }],
                    );
                    if request.leverage_revision == self.account.leverage_revision {
                        self.account.leverage_revision += 1;
                        self.account.leverage = *leverage;
                        self.account.positions_revision += 1;
                        self.leverage_settings(cx);
                        cx.store.update_positions(|p| p.leverage = *leverage);
                        self.positions_read(cx, Next::None);
                    }
                }
            }
            Ok(())
        })();
        if let Some(error) = ended {
            return self.end_amend(cx, &request, error);
        }
        match result {
            Ok(()) => {
                if self
                    .trading
                    .jobs
                    .get(&request.command)
                    .is_some_and(|job| job.protect.is_some())
                {
                    return self.continue_guarded(cx, &request);
                }
                if self
                    .trading
                    .jobs
                    .get(&request.command)
                    .is_some_and(|job| job.cascade.is_some() || job.checks)
                {
                    return self.advance_serial(cx, &request);
                }
                if let Some(managed) = &request.managed {
                    if let Err(error) =
                        cx.finish_plan_call(&managed.plan, &managed.slot, &managed.context)
                    {
                        let error = self.plan_failure(
                            cx,
                            &request,
                            error.venue_error(),
                            false,
                            UnknownReporter::Venue,
                        );
                        let _ = cx.fail_plan(&managed.plan, error);
                        return;
                    }
                    self.run_trade(cx, request.command);
                    return;
                }
                self.run_trade(cx, request.command)
            }
            Err(e) => {
                if let Some(managed) = &request.managed {
                    if recorded {
                        // An amend's cancel landed but its remainder cannot be re-placed.
                        let gone = match &request.step {
                            Step::Cancel { id, .. }
                                if self
                                    .trading
                                    .jobs
                                    .get(&request.command)
                                    .is_some_and(|job| job.amendment) =>
                            {
                                cx.store
                                    .order(id)
                                    .map(|o| gone_text(&o.symbol, o.side, o.kind, false))
                            }
                            _ => None,
                        };
                        let error = self.plan_failure(
                            cx,
                            &request,
                            VenueError::new(e),
                            false,
                            UnknownReporter::Venue,
                        );
                        let _ = match &gone {
                            Some(gone) => cx.fail_plan_noted(&managed.plan, error, gone),
                            None => cx.fail_plan(&managed.plan, error),
                        };
                        return;
                    }
                    let unproven =
                        (200..300).contains(&response.status) && !refused_in_body(response.body);
                    let amend_refusal = !unproven
                        && request.step.places()
                        && definite_refusal(response.status, response.body)
                        && self
                            .trading
                            .jobs
                            .get(&request.command)
                            .is_some_and(|job| job.protect.is_some() && job.ids.is_empty());
                    let fact = if unproven {
                        let error =
                            with_unknown_guidance(VenueError::new(e).outcome(Outcome::Unknown));
                        cx.http_write_unproven(&managed.context, &error.message)
                            .map(|()| error)
                    } else {
                        native_failure(
                            cx,
                            &managed.context,
                            if amend_refusal {
                                &AMEND_REFUSAL
                            } else {
                                &BACKPACK
                            },
                            response.body,
                            &e,
                        )
                    };
                    let error = match fact {
                        Ok(error) => error,
                        Err(error) => {
                            let error = self.plan_failure(
                                cx,
                                &request,
                                error.venue_error(),
                                true,
                                UnknownReporter::Venue,
                            );
                            let _ = cx.fail_plan(&managed.plan, error);
                            return;
                        }
                    };
                    if amend_refusal
                        && let Step::Place { order, .. } = &request.step
                        && let Some(job) = self.trading.jobs.get_mut(&request.command)
                    {
                        job.refused = Some(order.clone());
                    }
                    self.managed_trade_failed(cx, request, error, true);
                    return;
                }
                let error = if !(200..300).contains(&response.status) {
                    http_failure(response.status, e)
                } else if refused_in_body(response.body) {
                    // Backpack's error codes are undocumented here; leave the outcome unset.
                    VenueError::new(e)
                } else {
                    // The write was answered with an acknowledgement that does not prove it.
                    VenueError::new(e).outcome(Outcome::Unknown)
                };
                self.trade_failed(cx, request, error)
            }
        }
    }
    /// The edit goes on only once the order itself shows nothing attached.
    fn attachments_answer(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: &Request,
        response: Response<'_>,
    ) {
        let Step::Attachments { symbol, id } = &request.step else {
            return;
        };
        let attached = (200..300)
            .contains(&response.status)
            .then(|| serde_json::from_str::<crate::wire::OrderRow<'_>>(response.body).ok())
            .flatten()
            .filter(|row| row.id == id.as_str() && row.symbol == symbol.as_str())
            .map(|row| row.attachments.linked());
        if let Some(attached) = attached {
            self.note_attachments(id, attached);
        }
        // A private message may have named one while the read was out.
        let refusal = match attached {
            _ if self.account.native_attachments.contains(id) => ATTACHED,
            Some(_) => return self.advance_serial(cx, request),
            None => ATTACHMENTS_UNREAD,
        };
        self.end_amend(cx, request, not_sent(refusal));
    }
    /// An amend that ends before its replacement goes out.
    fn end_amend(&mut self, cx: &mut Cx<'_, Pending>, request: &Request, mut error: VenueError) {
        let Some(managed) = &request.managed else {
            return;
        };
        error.presents = true;
        if let Some(job) = self.trading.jobs.get_mut(&request.command) {
            let withheld = not_sent(error.message.clone());
            for indices in &job.elements[job.next..] {
                record_failure(&mut job.write_plan, indices, &withheld);
            }
            error = job.write_plan.attach(error);
        }
        let _ = cx.finish_plan_call(&managed.plan, &managed.slot, &managed.context);
        let _ = cx.override_plan_failure_message(&managed.plan, &error.message);
        let _ = cx.fail_plan(&managed.plan, error);
    }
    pub(crate) fn trade_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        error: VenueError,
    ) {
        if request.managed.is_some() {
            self.managed_trade_failed(cx, request, error, false);
            return;
        }
        let error = with_unknown_guidance(error);
        if let Step::Cancel { id, .. } = &request.step
            && self.finish_trade_cancel(request.command, id)
            && let Some(previous) = request.previous
        {
            let unchanged = request
                .targets
                .first()
                .is_some_and(|(_, stamp)| *stamp == self.order_stream_time(id));
            cx.store.update_order(id, |o| {
                if o.status == OrderStatus::Canceling && unchanged {
                    o.status = previous;
                }
            });
        }
        self.trading.jobs.remove(&request.command);
        cx.notice(Level::Warn, code::ORDER_REJECTED, &error.message);
    }

    fn continue_guarded(&mut self, cx: &mut Cx<'_, Pending>, request: &Request) {
        let managed = request.managed.as_ref().expect("a streamed amend");
        let job = self
            .trading
            .jobs
            .get(&request.command)
            .expect("an active amend");
        let protect = job.protect.as_ref().expect("a guarded amend");
        let symbol = protect.original.symbol.clone();
        let what = what(protect.original.kind);
        if let Some(next) = job.steps.get(job.next).filter(|_| !job.restoring) {
            match cx.continue_serial_plan(
                &managed.plan,
                &managed.slot,
                &managed.context,
                serial_call(next),
            ) {
                Ok(_) => self.run_trade(cx, request.command),
                Err(reason) => {
                    let _ = cx.fail_plan(&managed.plan, reason.venue_error());
                }
            }
            return;
        }
        let _ = cx.finish_plan_call(&managed.plan, &managed.slot, &managed.context);
        if job.restoring {
            let mut error = VenueError::new(format!(
                "Your {symbol} {what} is unchanged: its replacement was refused, so the original was put back as a new order"
            ));
            error.protection = Some(safe_cex_engine::error::Protection::Restored);
            error.presents = true;
            let _ = cx.fail_plan(
                &managed.plan,
                job.write_plan.attach(error.partial_ids(&job.ids)),
            );
        } else {
            let _ = cx.done_plan(&managed.plan, serde_json::to_string(&job.ids).unwrap());
        }
    }

    fn guarded_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        error: VenueError,
        data: bool,
    ) {
        let managed = request.managed.as_ref().expect("a streamed amend");
        let job = self
            .trading
            .jobs
            .get(&request.command)
            .expect("an active amend");
        let protect = job.protect.as_ref().expect("a guarded amend");
        let (symbol, side, kind) = (
            protect.original.symbol.clone(),
            protect.original.side,
            protect.original.kind,
        );
        let what = what(kind);
        let refused = job.refused.is_some();
        // A definite refusal is put back only once an open-orders read shows
        // nothing like the replacement resting.
        if request.step.places()
            && refused
            && !job.restoring
            && job.ids.is_empty()
            && protect.restorable
            && data
        {
            let next = Step::OpenOrders {
                symbol: protect.original.symbol.clone(),
            };
            let call = serial_call(&next);
            if cx
                .continue_serial_plan(&managed.plan, &managed.slot, &managed.context, call)
                .is_ok()
            {
                let job = self.trading.jobs.get_mut(&request.command).unwrap();
                append_step(job, next);
                return self.run_trade(cx, request.command);
            }
        }
        let mut error = error;
        error.presents = true;
        let removed = |detail: &str| {
            format!("Your {symbol} {what} was removed: {detail}, please re-place it")
        };
        let (message, protection) = match (&request.step, job.restoring, refused) {
            (Step::OpenOrders { .. }, ..) => (
                removed("its replacement was refused and nothing could prove it absent"),
                Some(safe_cex_engine::error::Protection::Unprotected),
            ),
            (_, true, true) => (
                removed("its replacement and the put-back were both refused"),
                Some(safe_cex_engine::error::Protection::Unprotected),
            ),
            (_, true, false) => (
                format!(
                    "Your {symbol} replacement {what} was declined, and restoring the original wasn’t confirmed. Check your open orders before adding protection."
                ),
                None,
            ),
            (_, false, true) => (
                removed("its replacement was refused"),
                Some(safe_cex_engine::error::Protection::Unprotected),
            ),
            (_, false, false) => (gone_text(&symbol, side, kind, true), None),
        };
        // A guided text keeps its action last; the refusal forms keep their parenthesis.
        error.message = if message.contains(". Check ") {
            safe_cex_engine::error::with_detail(&message, &error.message)
        } else {
            format!("{message} ({})", error.message)
        };
        error.protection = protection;
        if data {
            let _ = cx.finish_plan_call(&managed.plan, &managed.slot, &managed.context);
        }
        let error = job.write_plan.attach(error);
        if data && error.outcome == Some(Outcome::Unknown) {
            let event = crate::unknown_telemetry::event(request.command, &error);
            cx.event(event.level, event.code, event.message, event.fields);
        }
        let _ = cx.fail_plan(&managed.plan, error);
    }

    fn proof_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        response: Response<'_>,
    ) {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Open {
            #[serde(default)]
            client_id: Option<u32>,
            #[serde(default)]
            side: String,
            #[serde(default)]
            trigger_price: Option<crate::wire::Number>,
            #[serde(default)]
            trigger_quantity: Option<crate::wire::Number>,
        }
        let rows = (200..300)
            .contains(&response.status)
            .then(|| serde_json::from_str::<Vec<Open>>(response.body).ok())
            .flatten();
        let Some(rows) = rows else {
            let error = VenueError::new("Backpack open-orders proof read failed");
            return self.guarded_failed(cx, request, error, true);
        };
        let job = self
            .trading
            .jobs
            .get(&request.command)
            .expect("an active amend");
        let replacement = job.refused.as_ref().expect("a refused replacement");
        let number = |text: &Option<String>| text.as_deref().and_then(|t| t.parse::<f64>().ok());
        let resting = rows.iter().any(|row| match replacement.client_id {
            Some(id) => row.client_id == Some(id),
            None => {
                row.side == replacement.side
                    && row.trigger_price.map(|n| n.0) == number(&replacement.trigger_price)
                    && row.trigger_quantity.map(|n| n.0) == number(&replacement.trigger_quantity)
            }
        });
        let managed = request.managed.as_ref().expect("a streamed amend");
        if resting {
            let protect = job.protect.as_ref().expect("a guarded amend");
            let order = &protect.original;
            let mut error = VenueError::new(gone_text(&order.symbol, order.side, order.kind, true));
            error.presents = true;
            let _ = cx.finish_plan_call(&managed.plan, &managed.slot, &managed.context);
            let _ = cx.fail_plan(&managed.plan, job.write_plan.attach(error));
            return;
        }
        let protect = job.protect.as_ref().expect("a guarded amend");
        let restore = Step::Place {
            order: protect.restore.clone(),
            optional: false,
            role: None,
        };
        // A 408 or 5xx on the put-back is sealed before this venue sees it:
        // say what is unknown rather than repeat the replacement's refusal.
        let words = format!(
            "Your {} replacement {} was declined, and restoring the original wasn’t confirmed. Check your open orders before adding protection.",
            protect.original.symbol,
            what(protect.original.kind)
        );
        if let Err(reason) = cx.present_plan_failure(&managed.plan, words) {
            let error = VenueError::new(reason.venue_error().message);
            return self.guarded_failed(cx, request, error, true);
        }
        if let Err(reason) = cx.continue_serial_plan(
            &managed.plan,
            &managed.slot,
            &managed.context,
            serial_call(&restore),
        ) {
            let error = VenueError::new(reason.venue_error().message);
            return self.guarded_failed(cx, request, error, true);
        }
        let job = self.trading.jobs.get_mut(&request.command).unwrap();
        append_step(job, restore);
        job.restoring = true;
        // The put-back is judged by its own answer, not the replacement's.
        job.refused = None;
        self.run_trade(cx, request.command);
    }

    fn record_write(&mut self, request: &Request, results: Vec<ElementResult>) {
        let Some(job) = self.trading.jobs.get_mut(&request.command) else {
            return;
        };
        let Some(indices) = job.elements.get(request.write) else {
            return;
        };
        for (index, mut result) in indices.iter().zip(results) {
            if let ElementResult::Unknown { error } = &mut result {
                error.message = UNKNOWN_TEXT.into();
            }
            let _ = job.write_plan.record(*index, result);
        }
    }

    fn plan_failure(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: &Request,
        mut error: VenueError,
        pending: bool,
        reporter: UnknownReporter,
    ) -> VenueError {
        error = with_unknown_guidance(error);
        if let Some(job) = self.trading.jobs.get_mut(&request.command) {
            if pending {
                record_failure(&mut job.write_plan, &job.elements[request.write], &error);
            }
            error = job.write_plan.attach(error);
            // A cascade composes its own detail; a plain cancel still names
            // entries whose link only their reply revealed.
            if job.cascade.is_none() && !job.missed.is_empty() {
                error = with_note(error, Some(&job.missed.join(". ")));
                if let Some(managed) = &request.managed {
                    let _ = cx.override_plan_failure_message(&managed.plan, &error.message);
                }
            }
        }
        if error.outcome == Some(Outcome::Unknown) {
            if let Some(managed) = &request.managed {
                // The venue path has already composed its own user-facing
                // message for an unknown write; keep it verbatim. The local
                // outcome gate here is intentional and must not be dropped.
                let _ = cx.override_plan_failure_message(&managed.plan, &error.message);
            }
            if matches!(reporter, UnknownReporter::Venue) {
                let event = crate::unknown_telemetry::event(request.command, &error);
                cx.event(event.level, event.code, event.message, event.fields);
            }
        }
        error
    }

    pub(crate) fn trade_unproven_evidence(
        &self,
        request: &Request,
        response: Response<'_>,
        evidence: &mut safe_cex_engine::request_context::UnprovenEvidence,
    ) {
        request.unproven_evidence(response, evidence);
        let Some(job) = self.trading.jobs.get(&request.command) else {
            return;
        };
        // The engine seals this terminal itself: a cascade's unattempted cancels
        // still report not cancelled, with the cause.
        let unattempted: Vec<usize> = (job.next.min(job.steps.len())..job.steps.len())
            .filter(|index| job.cascade.is_some() && job.steps[*index].user_cancel())
            .flat_map(|index| job.elements[index].iter().copied())
            .collect();
        if request.step.cascade_leg_cancel() {
            return;
        }
        if unattempted.is_empty() {
            evidence.write_plan(&job.write_plan);
            return;
        }
        let outcomes = job.write_plan.outcomes();
        let mut plan = WritePlan::new(outcomes.iter().map(|row| row.element.clone()).collect());
        for row in outcomes {
            let _ = plan.record(row.element.index, row.result);
        }
        for index in unattempted {
            let _ = plan.record(
                index,
                ElementResult::NotSent {
                    error: Some(Box::new(cascade::not_attempted(SEALED_CAUSE))),
                },
            );
        }
        evidence.write_plan(&plan);
    }

    fn managed_trade_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        error: VenueError,
        data: bool,
    ) {
        let mut error = error;
        if !data && error.outcome.is_none() {
            error.outcome = Some(Outcome::Unknown);
        }
        error = with_unknown_guidance(error);
        if matches!(request.step, Step::Attachments { .. }) {
            return self.end_amend(cx, &request, not_sent(ATTACHMENTS_UNREAD));
        }
        let managed = request.managed.as_ref().expect("foreground delivery");
        let optional = matches!(
            request.step,
            Step::Place { optional: true, .. } | Step::Cancel { optional: true, .. }
        );
        if let Step::Cancel { id, .. } = &request.step {
            let last = self.finish_trade_cancel(request.command, id);
            if last
                && error.outcome == Some(Outcome::NotSent)
                && let Some(previous) = request.previous
                && request
                    .targets
                    .first()
                    .is_some_and(|(_, stamp)| *stamp == self.order_stream_time(id))
            {
                cx.store.update_order(id, |order| {
                    if order.status == OrderStatus::Canceling {
                        order.status = previous;
                    }
                });
            }
        }
        if self
            .trading
            .jobs
            .get(&request.command)
            .is_some_and(|job| job.cascade.is_some())
        {
            return self.cascade_failed(cx, request, error, data);
        }
        if self
            .trading
            .jobs
            .get(&request.command)
            .is_some_and(|job| job.protect.is_some())
            && (request.step.places() || request.step.reads_proof())
        {
            if let Some(job) = self.trading.jobs.get_mut(&request.command) {
                record_failure(&mut job.write_plan, &job.elements[request.write], &error);
            }
            return self.guarded_failed(cx, request, error, data);
        }
        let gone = match &request.step {
            Step::Place { order, .. } => self
                .trading
                .jobs
                .get(&request.command)
                .filter(|job| job.ids.is_empty())
                .and_then(|job| job.amended)
                .map(|(side, kind)| {
                    gone_text(
                        &order.symbol,
                        side,
                        kind,
                        error.outcome != Some(Outcome::NotSent),
                    )
                }),
            _ => None,
        };
        if optional {
            cx.notice(Level::Error, code::CHILD_LEG_FAILED, &error.message);
        }
        if self.continue_reported_failure(cx, &request, error.clone(), true, data) {
            return;
        }
        let reporter = if data {
            UnknownReporter::Venue
        } else {
            UnknownReporter::Engine
        };
        let error = self.plan_failure(cx, &request, error, true, reporter);
        let _ = match &gone {
            Some(gone) => cx.fail_plan_noted(&managed.plan, error, gone),
            None => cx.fail_plan(&managed.plan, error),
        };
    }

    /// Continue a cascade's serial Plan with its next call, or finish this one.
    fn advance_serial(&mut self, cx: &mut Cx<'_, Pending>, request: &Request) {
        let managed = request.managed.as_ref().expect("a managed cascade");
        let Some(job) = self.trading.jobs.get_mut(&request.command) else {
            return;
        };
        let settled = match job.steps.get(job.next) {
            Some(next) => cx
                .continue_serial_plan(
                    &managed.plan,
                    &managed.slot,
                    &managed.context,
                    serial_call(next),
                )
                .map(drop),
            None => cx.finish_plan_call(&managed.plan, &managed.slot, &managed.context),
        };
        if let Err(reason) = settled {
            let cause = reason.venue_error();
            job.abandon(&format!(
                "the command couldn’t continue ({})",
                cause.message
            ));
            let error = with_note(cause, job.cascade_detail().as_deref());
            let error = job.write_plan.attach(error);
            let _ = cx.override_plan_failure_message(&managed.plan, &error.message);
            let _ = cx.fail_plan(&managed.plan, error);
            return;
        }
        self.run_trade(cx, request.command);
    }

    /// A cascade read writes nothing: it only decides which legs follow (TEAL-180).
    fn cascade_read(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        link: cascade::Link,
        response: Response<'_>,
    ) {
        let Some(job) = self.trading.jobs.get_mut(&request.command) else {
            return;
        };
        if let Some(cascade) = job.cascade.as_mut() {
            let follow = cascade.after_read(link, response.status, response.body);
            if !follow.is_empty() {
                let managed = request.managed.as_ref().expect("managed cascade");
                if let Err(error) = cx.plan_independent_writes(&managed.context, 120, 120_000) {
                    let error = with_note(error.venue_error(), job.sealed_detail().as_deref());
                    let _ = cx.fail_plan(&managed.plan, job.write_plan.attach(error));
                    return;
                }
            }
            let at = job.next;
            insert_steps(job, at, follow);
        }
        self.advance_serial(cx, &request);
    }

    /// A cascade's failed call. A definite refusal lets later cancels continue;
    /// anything unsent or unproven ends the command, naming what may stay open.
    fn cascade_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        error: VenueError,
        data: bool,
    ) {
        let managed = request.managed.as_ref().expect("a managed cascade");
        let Some(job) = self.trading.jobs.get_mut(&request.command) else {
            return;
        };
        job.waiting = false;
        record_failure(&mut job.write_plan, &job.elements[request.write], &error);
        let refused = data && error.outcome == Some(Outcome::Rejected);
        let not_sent = error.outcome == Some(Outcome::NotSent);
        if let Some(cascade) = job.cascade.as_mut() {
            match &request.step {
                Step::Read { link } => cascade.read_lost(
                    *link,
                    &format!("Backpack’s follow-up check failed: {}", error.message),
                ),
                Step::Cancel {
                    link: Some(link @ cascade::Link::Leg(index, kind)),
                    ..
                } => {
                    if not_sent {
                        cascade.not_sent(*link, "its cancel wasn’t sent");
                    } else {
                        cascade.after_leg_cancel(*index, *kind, Some(&error));
                    }
                }
                Step::Cancel {
                    link: Some(cascade::Link::Entry(index)),
                    ..
                } if refused || not_sent => cascade.entry_refused(*index),
                _ => {}
            }
        }
        let independent_leg =
            request.step.cascade_leg_cancel() && cx.independent_write_plan_active(&managed.context);
        if independent_leg || (refused && !request.step.cascade_read()) {
            if (independent_leg || request.step.user_cancel()) && job.failure.is_none() {
                job.failure = Some(error);
            }
            return self.advance_serial(cx, &request);
        }
        job.abandon(&if not_sent {
            format!("an earlier call wasn’t sent ({})", error.message)
        } else {
            "Backpack didn’t confirm an earlier call".to_owned()
        });
        let detail = job.cascade_detail();
        let reporter = if data {
            UnknownReporter::Venue
        } else {
            UnknownReporter::Engine
        };
        // Guidance replaces an Unknown's text, so the cascade's report follows it.
        let error = self.plan_failure(cx, &request, error, false, reporter);
        let error = with_note(error, detail.as_deref());
        let _ = cx.override_plan_failure_message(&managed.plan, &error.message);
        let _ = cx.fail_plan(&managed.plan, error);
    }

    fn continue_reported_failure(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: &Request,
        error: VenueError,
        pending: bool,
        data: bool,
    ) -> bool {
        if !matches!(error.outcome, Some(Outcome::NotSent | Outcome::Rejected)) {
            return false;
        }
        let Some(job) = self
            .trading
            .jobs
            .get_mut(&request.command)
            .filter(|job| job.continue_rows)
        else {
            return false;
        };
        let Some(managed) = &request.managed else {
            return false;
        };
        job.waiting = false;
        if pending {
            record_failure(&mut job.write_plan, &job.elements[request.write], &error);
        }
        job.skip_children = request.step.is_entry();
        if job.failure.is_none() {
            job.failure = Some(error);
        }
        let finished = if data {
            cx.finish_plan_call(&managed.plan, &managed.slot, &managed.context)
        } else {
            cx.finish_plan_failed_call(&managed.plan, &managed.slot, &managed.context)
        };
        if let Err(reason) = finished {
            let error = job.write_plan.attach(reason.venue_error());
            let _ = cx.fail_plan(&managed.plan, error);
            return true;
        }
        self.run_trade(cx, request.command);
        true
    }

    pub(crate) fn trade_retired(&mut self, owner: &HttpOwnerRetirement) {
        let command = self
            .trading
            .jobs
            .iter()
            .find(|(_, job)| {
                job.managed
                    .as_ref()
                    .is_some_and(|plan| owner.matches_plan(plan))
            })
            .map(|(command, _)| *command);
        if let Some(command) = command
            && let Some(job) = self.trading.jobs.remove(&command)
        {
            for id in job.cancel_latches {
                self.finish_cancel(&id);
            }
        }
    }

    fn finish_trade_cancel(&mut self, command: u64, id: &str) -> bool {
        if let Some(job) = self.trading.jobs.get_mut(&command)
            && let Some(index) = job.cancel_latches.iter().position(|own| own == id)
        {
            job.cancel_latches.remove(index);
            return self.finish_cancel(id);
        }
        false
    }

    fn finish_cancel(&mut self, id: &str) -> bool {
        let Some(state) = self.trading.cancels.get_mut(id) else {
            return false;
        };
        state.0 -= 1;
        if state.0 == 0 {
            self.trading.cancels.remove(id);
            true
        } else {
            false
        }
    }
}

impl Backpack {
    pub(crate) fn trigger_repair(
        &self,
        cx: &Cx<'_, Pending>,
        row: &crate::wire::OrderRow<'_>,
        proof: Option<f64>,
    ) -> Result<Repair, String> {
        if matches!(
            crate::account::status(&row.status),
            OrderStatus::Closed | OrderStatus::Canceled
        ) {
            return Err("Backpack repair order is already terminal".into());
        }
        if row.attachments.linked() || self.account.native_attachments.contains(row.id.as_ref()) {
            return Err(
                "Backpack cannot safely repair native attached TP/SL or related orders".into(),
            );
        }
        let market = cx
            .store
            .market(&row.symbol)
            .ok_or("Backpack repair market missing")?;
        let quantity = row.base_quantity()?;
        let amount = row.trigger_quantity.as_ref().map_or(quantity, |n| n.0);
        let trigger = formatted(
            row.trigger_price
                .as_ref()
                .ok_or("Backpack repair trigger missing")?
                .0,
            market.precision.price,
        )?;
        let quantity = formatted(amount, market.precision.amount)?;
        let limit = row.order_type.eq_ignore_ascii_case("Limit");
        let price = if limit {
            Some(formatted(row.price, market.precision.price)?)
        } else {
            None
        };
        Ok(Repair {
            amount,
            high_water: proof,
            uncertain: proof.is_none(),
            terminal: false,
            old_id: row.id.to_string(),
            order: NativeOrder {
                symbol: row.symbol.to_string(),
                side: if row.side == "Bid" { "Bid" } else { "Ask" },
                order_type: if limit { "Limit" } else { "Market" },
                price,
                trigger_price: Some(trigger),
                trigger_quantity: Some(quantity),
                trigger_by: Some("MarkPrice"),
                reduce_only: row.reduce_only,
                post_only: limit.then_some(row.post_only || row.time_in_force == "PO"),
                time_in_force: limit.then_some(match row.time_in_force.as_ref() {
                    "IOC" => "IOC",
                    "FOK" => "FOK",
                    _ => "GTC",
                }),
                ..Default::default()
            },
        })
    }
}

/// Backpack answers some refused writes with HTTP 200 and an error body.
fn refused_in_body(body: &str) -> bool {
    #[derive(Deserialize)]
    struct Failure<'a> {
        #[serde(borrow)]
        error: Option<&'a serde_json::value::RawValue>,
        #[serde(borrow)]
        code: Option<&'a serde_json::value::RawValue>,
    }
    body.trim_start().starts_with('{')
        && serde_json::from_str::<Failure<'_>>(body)
            .is_ok_and(|error| error.error.is_some() || error.code.is_some())
}

/// The venue's own reason and code for a failed request, never its whole reply.
pub(crate) fn refusal_text(body: &str) -> String {
    use serde_json::value::RawValue;
    #[derive(Deserialize)]
    struct Reply<'a> {
        #[serde(borrow)]
        code: Option<&'a RawValue>,
        #[serde(borrow)]
        message: Option<&'a RawValue>,
        #[serde(borrow)]
        error: Option<&'a RawValue>,
    }
    fn text(raw: Option<&RawValue>) -> Option<String> {
        serde_json::from_str::<String>(raw?.get()).ok()
    }
    const NO_REASON: &str = "no reason given";
    let (message, code) = match serde_json::from_str::<Reply<'_>>(body) {
        Err(_) => (body.to_owned(), None),
        Ok(reply) => {
            let nested = reply
                .error
                .and_then(|error| serde_json::from_str::<Reply<'_>>(error.get()).ok());
            let (raw_code, raw_message) = nested.map_or((reply.code, reply.message), |nested| {
                (nested.code, nested.message)
            });
            let code = text(raw_code).or_else(|| {
                safe_cex_engine::classify::decode_int(raw_code?.get()).map(|code| code.to_string())
            });
            let message = text(raw_message).or_else(|| text(reply.error));
            (message.unwrap_or_default(), code)
        }
    };
    // Cleaned apart, so a long message is cut and its code stays.
    let message = safe_cex_engine::diagnostic::venue_reason(&message);
    let code = safe_cex_engine::diagnostic::venue_reason(code.as_deref().unwrap_or_default());
    match (message.is_empty(), code.is_empty()) {
        (false, false) => format!("{message}, code {code}"),
        (false, true) => message,
        (true, false) => format!("code {code}"),
        (true, true) => NO_REASON.into(),
    }
}

/// A rejected HTTP write: 408 and 5xx do not prove the venue refused it.
pub(crate) fn http_failure(status: u16, message: String) -> VenueError {
    let error = VenueError::new(message);
    with_unknown_guidance(match status {
        408 | 500.. => error.outcome(Outcome::Unknown),
        401 => error
            .kind(ErrorKind::AuthInvalid)
            .outcome(Outcome::Rejected),
        403 => error
            .kind(ErrorKind::AuthPermission)
            .outcome(Outcome::Rejected),
        429 => error
            .kind(ErrorKind::RateLimited)
            .outcome(Outcome::Rejected),
        _ => error.kind(ErrorKind::Rejected).outcome(Outcome::Rejected),
    })
}

/// Refused before any request was sent.
fn not_sent(message: impl Into<String>) -> VenueError {
    VenueError::new(message).outcome(Outcome::NotSent)
}

fn validate_ack(body: &str) -> Result<(), String> {
    if !body.trim_start().starts_with(['{', '[']) {
        return Err("Backpack invalid write acknowledgement".into());
    }
    serde_json::from_str::<serde::de::IgnoredAny>(body)
        .map(|_| ())
        .map_err(|error| error.to_string())
}

fn accept_trade(
    cx: &mut Cx<'_, Pending>,
    request: &Request,
    ids: Vec<String>,
) -> Result<(), String> {
    if let Some(managed) = &request.managed {
        cx.http_write_fact(
            &managed.context,
            WriteFact::Accepted { order_ids: ids },
            None,
        )
        .map_err(|error| error.venue_error().message)?;
    }
    Ok(())
}

fn native_failure(
    cx: &mut Cx<'_, Pending>,
    context: &Context,
    table: &CodeTable,
    body: &str,
    message: &str,
) -> Result<VenueError, safe_cex_engine::request_context::Error> {
    #[derive(Deserialize)]
    struct Failure<'a> {
        #[serde(borrow)]
        code: Option<&'a serde_json::value::RawValue>,
        #[serde(borrow)]
        message: Option<&'a str>,
        #[serde(borrow)]
        error: Option<&'a serde_json::value::RawValue>,
    }
    let failure = serde_json::from_str::<Failure<'_>>(body).ok();
    let raw = failure.as_ref().and_then(|failure| failure.code);
    let text = raw.and_then(|raw| serde_json::from_str::<String>(raw.get()).ok());
    let error_text = failure
        .as_ref()
        .and_then(|failure| failure.error)
        .and_then(|raw| serde_json::from_str::<String>(raw.get()).ok());
    let code = raw
        .and_then(|raw| safe_cex_engine::classify::decode_int(raw.get()))
        .map(NativeCode::Int)
        .or_else(|| text.as_deref().map(NativeCode::Text))
        .unwrap_or(NativeCode::None);
    let native = Native {
        code,
        message: failure
            .as_ref()
            .and_then(|failure| failure.message)
            .or(error_text.as_deref())
            .unwrap_or(""),
    };
    let fact = cx.classify_write(context, table, Some(&native), message)?;
    let error = with_unknown_guidance(fact.error().clone());
    cx.http_write_fact(
        context,
        WriteFact::Failed {
            fact,
            known_effects: false,
        },
        None,
    )?;
    Ok(error)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PairRow {
    operation: String,
    id: String,
    client_id: u32,
    symbol: String,
    side: String,
    order_type: String,
}
fn pair_rows(body: &str) -> (Vec<PairRow>, usize) {
    let raw: Vec<&serde_json::value::RawValue> = serde_json::from_str(body).unwrap_or_default();
    let rows = raw
        .iter()
        .filter_map(|raw| serde_json::from_str(raw.get()).ok())
        .collect();
    (rows, raw.len())
}
fn correlated_pair_row<'a>(expected: &NativeOrder, rows: &'a [PairRow]) -> Option<&'a PairRow> {
    let mut matched = rows
        .iter()
        .filter(|row| Some(row.client_id) == expected.client_id);
    let row = matched.next()?;
    if matched.next().is_some()
        || row.symbol != expected.symbol
        || row.side != expected.side
        || row.order_type != expected.order_type
    {
        return None;
    }
    Some(row)
}

fn pair_fact(
    cx: &mut Cx<'_, Pending>,
    managed: &ManagedWrite,
    orders: &[NativeOrder],
    body: &str,
) -> Result<(WriteResult, Vec<ElementResult>), safe_cex_engine::request_context::Error> {
    let (rows, count) = pair_rows(body);
    let mut items = vec![];
    let mut results = vec![];
    for expected in orders {
        let row = correlated_pair_row(expected, &rows);
        if let Some(row) = row
            && row.operation == "Ok"
            && !row.id.trim().is_empty()
            && rows.iter().filter(|other| other.id == row.id).count() == 1
        {
            items.push(BatchItem::Accepted(&row.id));
            results.push(ElementResult::Placed {
                order_ids: vec![row.id.clone()],
            });
        } else {
            let native = Native {
                code: NativeCode::None,
                message: "Backpack invalid batch response identity",
            };
            let fact =
                cx.classify_write(&managed.context, &BACKPACK, Some(&native), native.message)?;
            let error = Box::new(fact.error().clone());
            results.push(match error.outcome {
                Some(Outcome::Rejected | Outcome::NotSent) => {
                    ElementResult::NotSent { error: Some(error) }
                }
                _ => ElementResult::Unknown { error },
            });
            if row.is_some() {
                items.push(BatchItem::Native(native));
            }
        }
    }
    if count > orders.len() && items.len() == orders.len() {
        // A real extra native row invalidates the complete-batch proof.
        items.push(BatchItem::Native(Native {
            code: NativeCode::None,
            message: "Backpack unexpected batch response row",
        }));
    }
    let result = cx.http_write_batch(
        &managed.context,
        &BACKPACK,
        orders.len(),
        &items,
        "Backpack invalid batch response identity",
        None,
    )?;
    match &result {
        WriteResult::Accepted { .. } => {}
        WriteResult::Rejected(error)
        | WriteResult::KnownPartial(error)
        | WriteResult::PartialUnknown(error)
        | WriteResult::Failed(error) => {
            if error.outcome == Some(Outcome::Unknown) {
                let _ = cx.present_plan_failure(
                    &managed.plan,
                    with_unknown_guidance(error.clone()).message,
                );
            }
        }
    }
    Ok((result, results))
}

impl Request {
    pub(crate) fn unproven_evidence(
        &self,
        response: Response<'_>,
        evidence: &mut safe_cex_engine::request_context::UnprovenEvidence,
    ) {
        if self.managed.is_none() {
            return;
        }
        #[derive(Deserialize)]
        struct Envelope<'a> {
            #[serde(borrow)]
            code: Option<&'a serde_json::value::RawValue>,
            message: Option<&'a str>,
            id: Option<&'a str>,
        }
        if let Ok(row) = serde_json::from_str::<Envelope<'_>>(response.body) {
            if let Some(raw) = row.code {
                if let Ok(text) = serde_json::from_str::<String>(raw.get()) {
                    evidence.venue_code(&text);
                } else if let Some(code) = safe_cex_engine::classify::decode_int(raw.get()) {
                    evidence.venue_code(&code.to_string());
                }
            }
            if let Some(message) = row.message {
                evidence.venue_message(message);
            }
            if let Step::Place { .. } = self.step
                && let Some(id) = row.id.filter(|id| !id.trim().is_empty())
            {
                evidence.order_id(id);
            }
        }
        if let Step::Pair(orders) = &self.step {
            let (rows, _) = pair_rows(response.body);
            for order in orders {
                if let Some(row) = correlated_pair_row(order, &rows)
                    && row.operation == "Ok"
                    && !row.id.trim().is_empty()
                    && rows.iter().filter(|other| other.id == row.id).count() == 1
                    && !evidence.order_id(&row.id)
                {
                    break;
                }
            }
        }
    }

    pub(crate) fn reconciliation(
        &self,
    ) -> Result<ReconciliationData, safe_cex_engine::request_context::Error> {
        if self.managed.is_none() {
            return Err(safe_cex_engine::request_context::Error::Invalid);
        }
        #[derive(Serialize)]
        struct Late<'a> {
            kind: &'static str,
            ids: Vec<&'a str>,
            clients: Vec<u32>,
            symbol: Option<&'a str>,
        }
        let (kind, ids, clients) = match &self.step {
            Step::Place { order, .. } => ("place", vec![], order.client_id.into_iter().collect()),
            Step::Pair(orders) => (
                "pair",
                vec![],
                orders.iter().filter_map(|order| order.client_id).collect(),
            ),
            Step::Cancel { id, .. } => ("cancel", vec![id.as_str()], vec![]),
            Step::CancelAll { .. } => ("cancelAll", vec![], vec![]),
            Step::Leverage(..) => ("leverage", vec![], vec![]),
            Step::OpenOrders { .. } | Step::Read { .. } | Step::Attachments { .. } => {
                return Err(safe_cex_engine::request_context::Error::Invalid);
            }
        };
        let symbol = match &self.step {
            Step::CancelAll { symbol } => Some(symbol.as_str()),
            _ => None,
        };
        let text = serde_json::to_string(&Late {
            kind,
            ids,
            clients,
            symbol,
        })
        .map_err(|_| safe_cex_engine::request_context::Error::Invalid)?;
        ReconciliationData::new(text)
    }
}

// Rule 5 (Sam, 2026-11-20): display wording only; outcome and no-retry checks stay.
impl Backpack {
    pub(crate) fn independent_cleanup_expired(
        &self,
        owner: safe_cex_engine::request_context::Owner,
        mut error: VenueError,
    ) -> VenueError {
        let safe_cex_engine::request_context::Owner::Command { id, .. } = owner else {
            return error;
        };
        let Some(job) = self.trading.jobs.get(&u64::from(id)) else {
            return error;
        };
        if let Some(detail) = job.sealed_detail() {
            error.message = format!("{}. {detail}", error.message);
            error.presents = true;
        }
        job.write_plan.attach(error)
    }
}

#[cfg(test)]
mod managed_repair_gate_tests {
    use super::*;
    #[test]
    fn identity_only_account_repair_stops_before_job_creation_or_write() {
        use safe_cex_engine::signing::{Identity, KeyRef};
        use safe_cex_engine::test_support::ProbeVenue;
        let venue = Backpack::new(crate::Options {
            identity: Some(Identity::new(
                KeyRef("credential".into()),
                Some(KeyRef("signing".into())),
            )),
            ..Default::default()
        });
        let probe = ProbeVenue::new(venue, |venue: &mut Backpack, cx: &mut Cx<'_, Pending>| {
            let reason = venue
                .repair_primary()
                .expect_err("installed identity is not native readiness");
            venue.repair_local_refusal(cx, reason);
            assert!(venue.repairs_is_empty());
            assert!(venue.trading.jobs.is_empty());
            assert!(venue.trading.cancels.is_empty());
        });
        let mut e = safe_cex_engine::test_support::seeded_engine(probe);
        e.start(1000.);
        let actions = e.drain_actions().collect::<Vec<_>>();
        assert!(actions.iter().any(|action| matches!(action,
            safe_cex_engine::Action::Notice(safe_cex_engine::Notice::Event(event))
            if event.message == "Backpack automatic trigger repair awaits managed account signing")));
        assert!(
            !actions
                .iter()
                .any(|action| matches!(action, safe_cex_engine::Action::ManagedHttp(_)))
        );
        assert!(!actions.iter().any(|action| matches!(action,
            safe_cex_engine::Action::Http(http) if http.method != Method::Get)));
    }

    #[test]
    fn a_refusal_says_the_reason_and_code_only() {
        for (body, said) in [
            (
                r#"{"code":"INVALID_ORDER","message":"Bad \"price\"","detail":"made-up"}"#,
                r#"Bad "price", code INVALID_ORDER"#,
            ),
            (r#"{"message":"rejected"}"#, "rejected"),
            (r#"{"code":4001}"#, "code 4001"),
            (
                r#"{"error":{"code":4001,"message":"expired"}}"#,
                "expired, code 4001",
            ),
            (r#"{"error":"refused"}"#, "refused"),
            (r#"{"detail":"made-up"}"#, "no reason given"),
            ("", "no reason given"),
            (" \n", "no reason given"),
            ("unavailable\n", "unavailable"),
            ("try\r\nagain", "try again"),
            (r#"{"message":"try\nagain"}"#, "try again"),
            (
                "<html>\r\n<head><title>502 Bad Gateway</title></head>\r\n</html>",
                "an HTML page",
            ),
        ] {
            assert_eq!(super::refusal_text(body), said, "{body}");
        }
        let long = "a page ".repeat(100);
        assert_eq!(super::refusal_text(&long).len(), 200);
        assert_eq!(
            super::refusal_text(&format!(r#"{{"code":4001,"message":"{long}"}}"#)),
            format!("{}, code 4001", &long[..200])
        );
    }
}
