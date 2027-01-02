//! Sequenced writes. A lost response reconciles account state; writes never retry.
mod beside;
mod cancel_check;
pub(crate) use cancel_check::NEVER_KNOWN;
mod cover;
mod custody;
mod modify;
mod partial_fill;
mod protective;
mod referrer;
mod schedule;
mod setting_read;
mod setting_slot;
mod small_order;
pub(crate) mod small_stop;
pub(crate) mod small_stop_watch;
mod stop_move;
pub(crate) use stop_move::moves_whole_stop;
mod trader_first;
mod unknown_telemetry;
mod write_plan;

#[derive(Clone, Copy)]
enum UnknownReporter {
    Venue,
    Engine,
}

pub(crate) fn engine_unknown_telemetry(
    facts: &safe_cex_engine::EngineUnknownOutcome<'_>,
) -> safe_cex_engine::LogEvent {
    use safe_cex_engine::write_plan::ElementResult;
    let placed = facts
        .error
        .partial
        .iter()
        .flat_map(|partial| partial.order_ids.iter().map(String::as_str));
    let unknown = facts.error.elements.iter().flat_map(|elements| {
        elements
            .0
            .iter()
            .filter(|row| matches!(row.result, ElementResult::Unknown { .. }))
            .map(|row| row.element.index)
    });
    let mut event = unknown_telemetry::event(facts.command, placed, unknown);
    event
        .fields
        .push(("request", facts.request.0.to_string().into()));
    if let Some(status) = facts
        .status
        .filter(|status: &u16| (100..=599).contains(status))
    {
        event.fields.push(("status", status.into()));
    }
    event
}

pub use cover::CoverRead;
pub(crate) use custody::PACING;
pub(crate) use referrer::Referral;
use safe_cex_engine::setting_holds::SettingKey;
use safe_cex_engine::text::JoinWith;

use crate::{
    Builder, Hyperliquid, Pending,
    account::{Placement, valid_cloid},
    sign,
};
use safe_cex_engine::log::{Level, Value, code};
use safe_cex_engine::model::*;
use safe_cex_engine::request_context::Operation;
use safe_cex_engine::{
    Command, CommandId, Cx, ErrorKind, Method, Outcome, Response, TimerId, VenueError, num,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashSet, VecDeque};

// Canonical engine wording copied under the lead's venue-local literal rule.
const ENGINE_UNKNOWN_TEXT: &str =
    "We couldn’t confirm this change. Check your open orders before trying again.";
const LINKED_UNKNOWN_TEXT: &str = "Hyperliquid could not confirm the replacement; an order may still be open. Attached protection could not be confirmed. Check open orders and TP/SL before placing another order.";

pub(crate) fn terminal_failure_text(error: &VenueError) -> String {
    // Projection consumes presents; appended stop notes also strip the final period.
    // Keep this venue-owned warning through the final formatter. An entry never reached has no
    // text here: the engine tries it again itself (`Split::never_begun`, TEAL-1306).
    if [
        LINKED_UNKNOWN_TEXT.trim_end_matches('.'),
        stop_move::UNCONFIRMED,
        protective::RESTORE_UNCONFIRMED,
        cover::CANCEL_UNCONFIRMED,
    ]
    .iter()
    .any(|start| error.message.starts_with(start))
        || error.message.contains(cancel_check::MAYBE_OPEN)
        || error.message.ends_with(safe_cex_engine::error::CANCEL_HELD)
    {
        return error.message.clone();
    }
    if !error.presents
        && error.elements.as_ref().is_some_and(|rows| {
            rows.iter().any(|row| {
                matches!(
                    row.result,
                    safe_cex_engine::write_plan::ElementResult::Unknown { .. }
                )
            })
        })
    {
        ENGINE_UNKNOWN_TEXT.into()
    } else {
        error.message.clone()
    }
}

#[derive(Default)]
pub struct Trading {
    queue: VecDeque<Job>,
    active: Option<Job>,
    inflight: bool,
    /// Jobs under way beside the active one.
    beside: Vec<beside::Beside>,
    /// When the last write was handed over, and the end of the gap after it.
    sent_at: f64,
    /// When the queue is looked at again, and the time that is due.
    beside_timer: Option<(TimerId, f64)>,
    /// The time at the last look at the queue, for where a job ends without one.
    looked_at: f64,
    /// A grid's stop went ahead of the trader's waiting actions, and none of those left since.
    stop_had_turn: bool,
    /// A sent leverage or margin change waiting for its answer.
    setting: Option<setting_slot::SentSetting>,
    /// The market of a change that ended unconfirmed, until the orders held for it are refused.
    setting_lost: Option<String>,
    /// That change's answer is being settled in `active`: no other job may start in its place.
    settling: bool,
    /// The read of a queued change is going out: what ends in it leaves the queue to its caller.
    setting_asking: bool,
    /// A cancel-then-replace amend's fresh approval read (`BUILDER_UNCONFIRMED`).
    pub(crate) builder_wait: Option<TimerId>,
    retry: Option<TimerId>,
    retry_step: usize,
    expected: HashSet<String>,
    uncertain_settings: std::collections::HashMap<String, setting_slot::Unconfirmed>,
    amend_wait: Option<(TimerId, AmendRead)>,
    /// The engine's receipt for a plain cancel answered already gone, until its check starts.
    gone_receipt: Option<safe_cex_engine::request_context::PendingCancel>,
    amend_issuing: bool,
    /// How often `orderStatus` has not known the active amend's order.
    amend_unknowns: usize,
    amend_retry: Option<(TimerId, String, AmendRead)>,
    retired_intent_timers: Vec<TimerId>,
    /// The caller's time in force for orders a modify moved: HL rests them as ALO,
    /// which must not make a later amend through the mid post-only.
    intended_tif: std::collections::HashMap<String, Option<TimeInForce>>,
    /// When a trade job last entered or left the queue: the referral write waits for quiet.
    last_write: f64,
    /// The engine retired the active job (no Cx there): `last_write` is stamped next turn.
    retired_unstamped: bool,
    /// The separate stops filled parts were given (TEAL-1292).
    separate_stops: safe_cex_engine::cover::Stops,
}
/// A read continuation is bound to one genuine preflight and its original bound.
#[derive(Clone, Copy, PartialEq)]
pub struct AmendRead {
    owner: safe_cex_engine::request_context::Owner,
    deadline: f64,
}
#[cfg(test)]
impl AmendRead {
    pub(crate) fn unowned() -> Self {
        Self {
            owner: safe_cex_engine::request_context::Owner::Background { generation: 0 },
            deadline: 0.,
        }
    }
}

/// The reads an amend of a TP/SL that may wait for an entry needs before anything is sent.
#[derive(Default)]
struct LegReads {
    status_out: bool,
    list_out: bool,
    status: Option<String>,
}
struct Job {
    custody: Option<custody::Custody>,
    command: CommandId,
    steps: VecDeque<Step>,
    ids: Vec<String>,
    /// The last write it sent.
    write: Option<Effect>,
    journal: write_plan::Journal,
    replacement: Option<String>,
    amend_source: Option<String>,
    /// Closed diagnostics for the amended order, attached to the amend's failure.
    amend_target: Option<safe_cex_engine::error::AmendTarget>,
    amend_filled: bool,
    /// The amend's cancel found its order already terminal: filled or cancelled, HL
    /// cannot say which, so a failed replacement must claim neither.
    cancel_missed: bool,
    /// Its latest cancel went by client ID, which names an order through every edit of it.
    cancel_by_cloid: bool,
    /// A plain cancel's orders HL called already gone, whose final status is being read.
    gone: Option<cancel_check::GoneCheck>,
    /// Only the open-orders list showed the source, and a list can be stale: when a cancel
    /// then finds no such order, a replacement not placed yet could be a second stop.
    listed_only: bool,
    /// The total the caller asked for, which the fresh read turns into what is left.
    amend_total: Option<f64>,
    /// The read that sizes this amend has been issued.
    amend_read: bool,
    /// A protective amend is re-reading a mark too old to outlast its cancel release.
    amend_mark_read: bool,
    amend_quote_read: bool,
    amend_quote: Option<modify::Quote>,
    /// Exclusive bound from the first sizing read through the first write release.
    amend_deadline: Option<f64>,
    /// A cancel-then-replace amend's own approval read (`BUILDER_UNCONFIRMED`).
    builder_read: ApprovalRead,
    /// A write took effect, so a later failure cannot mean nothing happened.
    effective: bool,
    /// An amend cancelling this stop before placing its replacement.
    replacing_stop: Option<(String, OrderSide, OrderType)>,
    /// The same for any other order: its symbol.
    replacing_order: Option<String>,
    /// What the failure must add: a Plan's text is projected from its recorded fact.
    stop_note: Option<String>,
    protection: Option<Box<protective::Amend>>,
    /// The sizing read admitted a price-only native modify of an unfilled linked
    /// entry, whose TP/SL children HL carries to the new oid.
    linked_entry: bool,
    /// With `linked_entry`: the source is the waiting TP or SL itself, moved in place.
    linked_leg: bool,
    /// Frame-fed: whether a fresh open-orders read listed the source as an entry's child.
    /// Frames carry no linkage, so a sized TP/SL needs this before it can be edited (F5Z).
    entry_link: Option<bool>,
    leg_reads: Option<LegReads>,
    /// A whole stop that moves by placing the new one first.
    stop_move: Option<stop_move::StopMove>,
    /// A cancel that first gives the filled part of an entry a stop of its own (TEAL-1267).
    cover: Option<Box<cover::Cover>>,
    /// A plain limit amend's fill evidence (TEAL-1185); triggers and placements have none.
    fills: Option<Box<partial_fill::Fills>>,
    /// Queued placements sharing this job's one order action.
    batch: Option<custody::Batch>,
    /// A grid's own write: the trader's own go first (`trading/trader_first.rs`).
    grid: bool,
    /// When it was asked for.
    asked_at: f64,
    /// The command's success answer when it is not the placed order IDs. Only the
    /// background referral write sets it, and its failure reports no Unknown outcome.
    result: Option<&'static str>,
    /// A leverage or margin change's read of the half it was not given.
    setting_read: Option<setting_read::SettingRead>,
}
#[derive(Clone, Copy, Default, PartialEq)]
enum ApprovalRead {
    #[default]
    NotAsked,
    Pending,
    Answered,
    /// No approval read can be issued (no account address): the amend is not gated.
    Unreadable,
}
enum Step {
    ScheduleCancel {
        time_ms: Option<u64>,
    },
    SetReferrer,
    Place(PlaceOrderOpts),
    /// Plain orders sharing one `na` order action; each keeps its own status row.
    Places(Vec<PlaceOrderOpts>),
    Restore,
    Cancel(Vec<Order>),
    /// A plain resting limit's amend: one native `batchModify` row for `source`.
    Modify {
        source: Box<Order>,
        opts: Box<PlaceOrderOpts>,
    },
    Leverage {
        symbol: String,
        /// The caller changes the margin mode, not the leverage.
        margin: bool,
        leverage: Option<f64>,
        isolated: Option<bool>,
    },
}
pub struct Request {
    plan: safe_cex_engine::request_context::Plan,
    context: safe_cex_engine::request_context::Context,
    command: CommandId,
    effect: Effect,
    order_reply: OrderReply,
    intent_deadline: Option<f64>,
    cancel_deadline: Option<f64>,
}
impl Request {
    pub(crate) fn check_intent_deadline(
        &self,
        now: f64,
    ) -> Result<(), safe_cex_engine::request_context::Error> {
        if self
            .intent_deadline
            .is_some_and(|at| !now.is_finite() || now >= at)
        {
            Err(safe_cex_engine::request_context::Error::TimedOut)
        } else {
            Ok(())
        }
    }
}
fn intent_expired() -> VenueError {
    not_sent("Hyperliquid command expired before sending; nothing was sent")
        .kind(ErrorKind::Timeout)
}
impl Job {
    /// Whether `request` is this job's current write.
    fn sent(&self, request: &Request) -> bool {
        self.command == request.command
            && self.custody.as_ref().and_then(|c| c.context()) == Some(&request.context)
    }
    fn amend_error(&self, mut error: VenueError) -> VenueError {
        if error.amend_target.is_none() {
            error.amend_target = self.amend_target;
        }
        error
    }
    fn waiting(&self) -> bool {
        self.stop_move
            .as_ref()
            .is_some_and(stop_move::StopMove::waiting)
            || self.cover.as_ref().is_some_and(|cover| cover.waiting())
            || (self.setting_read.as_ref()).is_some_and(setting_read::SettingRead::waiting)
    }
    /// Whether `older` is still waiting for a stop this cancel has to count.
    fn follows(&self, older: &Self) -> bool {
        older.waiting()
            && match (&self.cover, &older.cover) {
                (Some(cover), Some(older)) => cover.follows(older),
                _ => false,
            }
    }
    fn urgent(&self, closes: beside::Closes<'_>) -> bool {
        self.replacing_stop.is_some()
            || self.cover.is_some()
            || self.steps.iter().any(|step| match step {
                Step::Cancel(_) => self.amend_source.is_none(),
                Step::Place(_) | Step::Places(_) if self.only_closes(closes) => true,
                Step::Place(order) => {
                    matches!(order.kind, OrderType::StopLoss | OrderType::TakeProfit)
                }
                Step::Places(orders) => orders
                    .iter()
                    .any(|order| matches!(order.kind, OrderType::StopLoss | OrderType::TakeProfit)),
                _ => false,
            })
    }
    /// Whether a placement still to be sent carries this client ID.
    fn places(&self, id: &str) -> bool {
        self.steps.iter().any(|step| match step {
            Step::Place(order) => order.client_order_id.as_deref() == Some(id),
            Step::Places(orders) => orders
                .iter()
                .any(|order| order.client_order_id.as_deref() == Some(id)),
            _ => false,
        })
    }
    fn touches(&self, symbol: &str) -> bool {
        self.cover
            .as_ref()
            .is_some_and(|cover| cover.symbols().any(|held| held == symbol))
            || self.steps.iter().any(|step| match step {
                Step::ScheduleCancel { .. } | Step::Restore => true,
                Step::SetReferrer => false,
                Step::Place(order) => order.symbol == symbol,
                Step::Places(orders) => orders.iter().any(|order| order.symbol == symbol),
                Step::Cancel(orders) => orders.iter().any(|order| order.symbol == symbol),
                Step::Modify { source, .. } => source.symbol == symbol,
                Step::Leverage { symbol: market, .. } => market == symbol,
            })
    }
    fn references(&self, id: &str) -> bool {
        self.amend_source.as_deref() == Some(id)
            || self.cover.as_ref().is_some_and(|cover| cover.names(id))
            || self.steps.iter().any(|step| match step {
                Step::Place(order) => order.client_order_id.as_deref() == Some(id),
                Step::Places(orders) => orders
                    .iter()
                    .any(|order| order.client_order_id.as_deref() == Some(id)),
                Step::Cancel(orders) => orders
                    .iter()
                    .any(|order| order.id == id || order.client_order_id.as_deref() == Some(id)),
                Step::Modify { source, opts } => {
                    source.id == id || opts.client_order_id.as_deref() == Some(id)
                }
                _ => false,
            })
    }
    fn independent(&self, older: &Self) -> bool {
        if older
            .steps
            .iter()
            .any(|step| matches!(step, Step::ScheduleCancel { .. }))
            || self
                .amend_source
                .as_deref()
                .is_some_and(|id| older.references(id))
            || self
                .cover
                .as_ref()
                .is_some_and(|cover| cover.symbols().any(|symbol| older.touches(symbol)))
        {
            return false;
        }
        let place = |order: &PlaceOrderOpts| {
            !older.touches(&order.symbol)
                && order
                    .client_order_id
                    .as_deref()
                    .is_none_or(|id| !older.references(id))
        };
        self.steps.iter().all(|step| match step {
            Step::ScheduleCancel { .. }
            | Step::SetReferrer
            | Step::Restore
            | Step::Modify { .. } => false,
            Step::Place(order) => place(order),
            Step::Places(orders) => orders.iter().all(place),
            Step::Cancel(orders) => orders.iter().all(|order| {
                !older.touches(&order.symbol)
                    && !older.references(&order.id)
                    && order
                        .client_order_id
                        .as_deref()
                        .is_none_or(|id| !older.references(id))
            }),
            Step::Leverage { symbol, .. } => !older.touches(symbol),
        })
    }
}
const AMEND_READ_MS: f64 = 5_000.0;
const AMEND_RETRY_MS: f64 = 1_000.0;
/// The wait before asking once more about an order neither read knew: both can lag a new one.
const UNLISTED_RETRY_MS: f64 = 300.0;
/// The stream ended the order (filled or cancelled) while its amend was sizing; HL's
/// slightly older read can still call it open. Nothing was sent (DZG).
pub(crate) const SOURCE_ENDED: &str =
    "the order is no longer open (it may have filled or been cancelled)";
/// A cancel-then-replace amend's replacement carries the builder, which Hyperliquid
/// would refuse without an approval only after the source is gone.
const BUILDER_WAIT_MARGIN_MS: f64 = 250.0;
/// Hyperliquid's spot asset ids: 10000 plus the spot pair's index.
const SPOT_ASSETS: std::ops::Range<u32> = 10_000..100_000;
const BUILDER_UNAPPROVED: &str = "Builder fee has not been approved.";
const BUILDER_UNCONFIRMED: &str =
    "the builder fee approval is not confirmed; approve the builder fee, then retry";
/// Hyperliquid refuses an order worth less than this.
pub(crate) const MIN_ORDER_VALUE: f64 =
    safe_cex_engine::order_minimum::HYPERLIQUID_PARTIAL_STOP.value;
/// Batched order actions weigh `1 + floor(n / 40)`: up to 39 orders cost one request, 40 cost two.
/// https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/rate-limits-and-user-limits
const MAX_BATCH: usize = 40;
/// Set in the class of orders that share an action (`batch_class`) when they are stops.
const STOPS: u32 = 2;
#[derive(Clone, Copy, PartialEq, Eq)]
enum OrderReply {
    Rows,
    Attached,
    FullPosition,
    /// Several independent orders: one row each, and a lone error row proves nothing.
    Independent,
}
impl OrderReply {
    fn for_action(action: &Action, spot: bool) -> Self {
        let Action::Order {
            orders, grouping, ..
        } = action
        else {
            return Self::Rows;
        };
        if *grouping == "na" && orders.len() > 1 {
            return Self::Independent;
        }
        if spot {
            return Self::Rows;
        }
        match (*grouping, orders.as_slice()) {
            ("positionTpsl", [order])
                if order.r && order.s == "0" && matches!(order.t, WireType::Trigger { .. }) =>
            {
                Self::FullPosition
            }
            ("normalTpsl", [parent, children @ ..])
                if !children.is_empty()
                    && matches!(parent.t, WireType::Limit { .. })
                    && children.iter().all(|child| {
                        child.r
                            && child.a == parent.a
                            && child.b != parent.b
                            && child.s == parent.s
                            && matches!(child.t, WireType::Trigger { .. })
                    }) =>
            {
                Self::Attached
            }
            _ => Self::Rows,
        }
    }
}
#[derive(Clone)]
enum Effect {
    ScheduleCancel,
    SetReferrer,
    Place(Vec<Placement>),
    Cancel(Vec<Order>),
    /// `record` is the order the modify asks for, under the client ID it carries.
    Modify {
        source: Box<Order>,
        record: Box<Placement>,
        /// The client ID's record before the modify, restored when it does not apply.
        previous: Option<Box<Placement>>,
    },
    Leverage {
        symbol: String,
        leverage: f64,
        isolated: bool,
        /// The caller changed the margin mode, not the leverage.
        margin: bool,
        /// What was already unknown about the market when this was sent.
        before: Option<setting_slot::Unconfirmed>,
    },
}
impl Effect {
    fn control_name(&self) -> &'static str {
        match self {
            Self::SetReferrer => "setReferrer",
            _ => "scheduleCancel",
        }
    }
    fn is_cancel(&self) -> bool {
        matches!(self, Self::Cancel(_))
    }
    pub(super) fn changes_setting(&self) -> bool {
        matches!(self, Self::Leverage { .. })
    }
    /// The background referral write: silent, and nothing to reconcile.
    fn is_referral(&self) -> bool {
        matches!(self, Self::SetReferrer)
    }
    /// An account control with an empty `default` reply and no order rows.
    fn is_account_control(&self) -> bool {
        matches!(self, Self::ScheduleCancel | Self::SetReferrer)
    }
}
#[derive(Clone, Serialize)]
struct OrderWire {
    a: u32,
    b: bool,
    p: String,
    s: String,
    r: bool,
    t: WireType,
    #[serde(skip_serializing_if = "String::is_empty")]
    c: String,
}
#[derive(Clone, Serialize)]
#[serde(untagged)]
enum WireType {
    Limit { limit: LimitWire },
    Trigger { trigger: TriggerWire },
}
#[derive(Clone, Serialize)]
struct LimitWire {
    tif: &'static str,
}
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct TriggerWire {
    is_market: bool,
    trigger_px: String,
    tpsl: &'static str,
}
#[derive(Serialize)]
struct ModifyWire {
    oid: u64,
    order: OrderWire,
}
#[derive(Serialize)]
struct CancelWire {
    a: u32,
    o: u64,
}
#[derive(Serialize)]
struct CancelByCloidWire {
    asset: u32,
    cloid: String,
}
#[derive(Serialize)]
#[serde(tag = "type")]
enum Action {
    #[serde(rename = "scheduleCancel")]
    ScheduleCancel {
        #[serde(skip_serializing_if = "Option::is_none")]
        time: Option<u64>,
    },
    #[serde(rename = "order")]
    Order {
        orders: Vec<OrderWire>,
        grouping: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        builder: Option<Builder>,
    },
    #[serde(rename = "cancel")]
    Cancel { cancels: Vec<CancelWire> },
    /// An edit gives an order a new ID and keeps its client ID, so this also ends one just edited
    /// in another session (TEAL-1596).
    #[serde(rename = "cancelByCloid")]
    CancelByCloid { cancels: Vec<CancelByCloidWire> },
    /// Never carries `always_place` (`a`): it can place after a failed cancel, and HL
    /// refuses an action hashed with `a: false`.
    #[serde(rename = "batchModify")]
    BatchModify { modifies: Vec<ModifyWire> },
    #[serde(rename = "setReferrer")]
    SetReferrer { code: &'static str },
    #[serde(rename = "updateLeverage")]
    Leverage {
        asset: u32,
        #[serde(rename = "isCross")]
        is_cross: bool,
        leverage: u32,
    },
}
impl Action {
    /// The time after which Hyperliquid must refuse it: only for a grid's own shared stop, which
    /// always goes alone. Without one the action is signed and sent as before.
    fn expiry(&self) -> Result<Option<u64>, VenueError> {
        use safe_cex_engine::client_order_id::expiry;
        let Self::Order { orders, .. } = self else {
            return Ok(None);
        };
        let own = |order: &OrderWire| expiry(&order.c);
        match orders.as_slice() {
            [order] => match &order.t {
                WireType::Trigger { trigger } if order.r && trigger.tpsl == "sl" => Ok(own(order)),
                _ => Ok(None),
            },
            // The others would expire with it, and without it the grid could take a stop that
            // rests for dead.
            all if all.iter().any(|order| own(order).is_some()) => Err(not_sent(
                "A stop that expires can’t be sent with other orders",
            )),
            _ => Ok(None),
        }
    }
}
#[derive(Deserialize)]
struct Reply<'a> {
    #[serde(borrow)]
    status: &'a str,
    #[serde(borrow)]
    response: &'a serde_json::value::RawValue,
}
#[derive(Deserialize)]
struct ReplyData {
    r#type: String,
    #[serde(default)]
    data: Option<Statuses>,
}
#[derive(Deserialize)]
struct Statuses {
    statuses: Vec<Status>,
}
#[derive(Deserialize)]
#[serde(untagged)]
enum Status {
    Error { error: String },
    Resting { resting: Oid },
    Filled { filled: Oid },
    Text(String),
}
#[derive(Deserialize)]
struct Oid {
    oid: u64,
    /// The order's client ID, on every row that has one (live 2026-12-30).
    #[serde(default)]
    cloid: Option<String>,
    /// The filled size, on a `filled` row only.
    #[serde(default, rename = "totalSz")]
    total_size: Option<String>,
}
impl Hyperliquid {
    pub(crate) fn trade_command(&mut self, cx: &mut Cx<'_, Pending>, command: Command) {
        if self.spot {
            match &command {
                Command::SetLeverage { leverage, .. } => {
                    if *leverage == 1.0 {
                        let _ = cx.done_local_setting("[]".into(), |_| {});
                    } else {
                        let error = not_sent("Hyperliquid spot supports 1x leverage only");
                        cx.refuse_command(Operation::Mutation, error.kind(ErrorKind::Unsupported));
                    }
                    return;
                }
                Command::SetMarginType { isolated, .. } => {
                    if !isolated {
                        let _ = cx.done_local_setting("[]".into(), |_| {});
                    } else {
                        let error = not_sent("Hyperliquid spot supports cross margin only");
                        cx.refuse_command(Operation::Mutation, error.kind(ErrorKind::Unsupported));
                    }
                    return;
                }
                _ => {}
            }
        }
        // TS: leverage and margin on a merged spot pair are silent no-ops (always 1x cross).
        if let Command::SetLeverage { symbol, .. } | Command::SetMarginType { symbol, .. } =
            &command
            && self.spot_market(cx, symbol)
        {
            let _ = cx.done_local_setting("[]".into(), |_| {});
            return;
        }
        let mut replacement = None;
        let mut amend_source = None;
        let mut amend_target = None;
        let mut fills = None;
        let without_stop = matches!(command, Command::CancelOrdersWithoutStop { .. });
        let mut replacing_stop = None;
        let mut replacing_order = None;
        let mut amend_size = None;
        let mut cover = None;
        let grid = trader_first::from_grid(cx.store, &command);
        let (command, steps) = match command {
            Command::PlaceOrders {
                command,
                mut orders,
            } => {
                // HL accepts a cloid already on a live order, and a cloid lookup then
                // cannot tell them apart; only a modify carries one forward (TEAL-29, TEAL-48).
                if let Some(id) = orders
                    .iter()
                    .filter_map(|o| o.client_order_id.as_deref())
                    .find(|id| {
                        self.client_id_held(cx, id) || self.trading.jobs().any(|job| job.places(id))
                    })
                {
                    cx.refuse_command(Operation::Mutation, not_sent(client_id_taken(id)));
                    return;
                }
                if let Err(error) = self.preflight(cx, &orders) {
                    cx.refuse_command(Operation::Mutation, not_sent(error));
                    return;
                }
                if !self.spot {
                    small_stop::mark_whole(cx.store, &mut orders);
                    if let Some(reason) = small_order::refusal(cx.store, &orders) {
                        let error = safe_cex_engine::order_minimum::refused(reason);
                        cx.refuse_command(Operation::Mutation, error);
                        return;
                    }
                }
                if !self.spot
                    && let Some(small) = small_stop::small_stop(cx.store, &orders)
                {
                    let refusal = not_sent(small.refusal("nothing was sent"));
                    cx.refuse_command(Operation::Mutation, refusal.kind(ErrorKind::InvalidInput));
                    return;
                }
                (command, self.place_steps(orders))
            }
            // A row a snapshot dropped may still rest: its kept copy names its market
            // (AGT-394, TEAL-289).
            Command::CancelOrders { command, ids }
            | Command::CancelOrdersWithoutStop { command, ids } => {
                let orders = ids
                    .iter()
                    .map(|id| self.cancel_target(cx, id).cloned())
                    .collect::<Result<Vec<_>, String>>();
                let orders = match orders {
                    Ok(orders) => orders,
                    Err(error) => {
                        cx.refuse_command(Operation::Mutation, not_sent(error));
                        return;
                    }
                };
                if without_stop {
                    self.account
                        .without_stop
                        .extend(orders.iter().map(|order| order.id.clone()));
                    (command, VecDeque::from([Step::Cancel(orders)]))
                } else {
                    let (steps, protects) = self.split_cover(cx, orders);
                    cover = protects;
                    (command, steps)
                }
            }
            Command::CoverFilledPart { command, id } => {
                cover = self.keep_cover(cx, &id);
                (command, VecDeque::new())
            }
            // An algo's own lost order is still cancelled by its id and symbol. Any other
            // caller's rowless id needs its row or kept copy: "never placed" on the wrong
            // asset would read as cancelled while the order rests on its real one (TEAL-25).
            Command::CancelOrdersWithSymbols {
                command,
                orders,
                own_orders,
            } => {
                let orders = orders
                    .iter()
                    .map(|named| {
                        match self.cancel_target(cx, &named.id) {
                            Ok(order) => Ok(order.clone()),
                            // The stand-in is cancelled by oid, which a client ID is not.
                            Err(_) if own_orders && !valid_cloid(&named.id) => {
                                Ok(named.limit_stand_in())
                            }
                            // A grid's stop that the exchange never named goes by its client ID,
                            // but not while open orders have that: which one is meant isn't sure.
                            Err(_)
                                if own_orders && self.names_unlisted_grid_order(cx, &named.id) =>
                            {
                                Ok(named.limit_stand_in())
                            }
                            Err(error) => Err(error),
                        }
                    })
                    .collect::<Result<Vec<_>, String>>();
                let orders = match orders {
                    Ok(orders) => orders,
                    Err(error) => {
                        cx.refuse_command(Operation::Mutation, not_sent(error));
                        return;
                    }
                };
                // An algo's own orders carry no stop.
                if own_orders {
                    (command, VecDeque::from([Step::Cancel(orders)]))
                } else {
                    let (steps, protects) = self.split_cover(cx, orders);
                    cover = protects;
                    (command, steps)
                }
            }
            Command::CancelSymbolOrders { command, symbol } => (
                command,
                VecDeque::from([Step::Cancel(
                    cx.store
                        .orders()
                        .iter()
                        .filter(|o| o.symbol == symbol)
                        .cloned()
                        .collect(),
                )]),
            ),
            Command::AmendOrder {
                command,
                id,
                price,
                amount,
            } => {
                if (self.trading.jobs()).any(|job| job.amend_source.as_deref() == Some(id.as_str()))
                {
                    cx.refuse_command(
                        Operation::Mutation,
                        not_sent("Hyperliquid order already has an amendment pending"),
                    );
                    return;
                }
                let Some(old) = cx.store.order(&id).cloned() else {
                    let reason = self.unmatched_client_id(cx, &id, "changed");
                    let reason = reason.unwrap_or_else(|| "Order not found".into());
                    cx.refuse_command(Operation::Mutation, not_sent(reason));
                    return;
                };
                let target = self.amend_target(cx, &old);
                let linked = self.account.native_linked_orders.contains(&id);
                let linked_refusal =
                    |text: &str| safe_cex_engine::protective_amend::refused(Some(text.to_owned()));
                let leg = linked && !self.account.native_linked_parents.contains(&id);
                if leg && !self.moves_waiting_leg(cx, &old, amount) {
                    cx.refuse_command(
                        Operation::Mutation,
                        linked_refusal(protective::LINKED_LEG).amend_target(target),
                    );
                    return;
                }
                if linked && (old.filled > 0. || amount.is_some_and(|total| total != old.amount)) {
                    cx.refuse_command(
                        Operation::Mutation,
                        linked_refusal(protective::LINKED_ENTRY).amend_target(target),
                    );
                    return;
                }
                if matches!(old.kind, OrderType::StopLoss | OrderType::TakeProfit) {
                    replacing_stop = Some((old.symbol.clone(), old.side, old.kind));
                } else {
                    replacing_order = Some(old.symbol.clone());
                }
                if !matches!(old.status, OrderStatus::Open | OrderStatus::Creating) {
                    cx.refuse_command(
                        Operation::Mutation,
                        not_sent("Hyperliquid order is not available for amendment")
                            .amend_target(target),
                    );
                    return;
                }
                amend_size = amount;
                let mut opts = PlaceOrderOpts {
                    symbol: old.symbol.clone(),
                    kind: old.kind,
                    side: old.side,
                    price: Some(price.unwrap_or(old.price)),
                    // A partly filled order re-sends only what is left.
                    amount: amount.unwrap_or(if old.filled > 0.0 {
                        old.remaining
                    } else {
                        old.amount
                    }),
                    reduce_only: Some(old.reduce_only),
                    time_in_force: self
                        .trading
                        .intended_tif
                        .get(&old.id)
                        .copied()
                        .unwrap_or(old.time_in_force),
                    trigger_price: None,
                    stop_loss: None,
                    take_profit: None,
                    trigger_type: None,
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
                if opts.kind == OrderType::TakeProfit
                    && let Some(reference) = cx
                        .store
                        .ticker(&opts.symbol)
                        .and_then(tp_projection_reference)
                {
                    {
                        let above = opts.price.unwrap_or(0.0) > reference;
                        if (opts.side == OrderSide::Sell && !above)
                            || (opts.side == OrderSide::Buy && above)
                        {
                            opts.kind = OrderType::StopLoss;
                        }
                    }
                }
                // Modify without always_place excludes triggers; always_place can place after failed cancel.
                // https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/exchange-endpoint#modify-an-order
                let native = modifiable(cx, &old, &opts);
                // Cancel-then-replace would drop the entry's attached children.
                if linked && !leg && !native {
                    cx.refuse_command(
                        Operation::Mutation,
                        linked_refusal(protective::LINKED_ENTRY).amend_target(target),
                    );
                    return;
                }
                if limit_amend(&old, &opts)
                    && (native || post_only(&opts))
                    && let Err(detail) = self.amend_quote_check(cx, &opts)
                    && detail != modify::QUOTE_UNAVAILABLE
                {
                    cx.refuse_command(
                        Operation::Mutation,
                        modify::quote_refusal(&old.symbol, detail, linked).amend_target(target),
                    );
                    return;
                }
                // A crossing ALO modify loses the order; turning it GTC could fill a post-only one.
                if !native && limit_amend(&old, &opts) && post_only(&opts) {
                    cx.refuse_command(
                        Operation::Mutation,
                        not_sent(modify::unchanged(&old.symbol, modify::POST_ONLY_CROSSES))
                            .amend_target(target),
                    );
                    return;
                }
                // A modified order keeps its client ID, or has none; a replacement never reuses one.
                let cloid = match native {
                    true => Ok(old.client_order_id.clone().filter(|c| valid_cloid(c))),
                    // A stop moved by hand stays whose it was, as where an amend keeps the order.
                    false => mint_cloid(cx).map(|minted| match old.kind {
                        OrderType::StopLoss => {
                            Some(keep_namespace(old.client_order_id.as_deref(), minted))
                        }
                        _ => Some(minted),
                    }),
                };
                let cloid = match cloid {
                    Ok(c) => c,
                    Err(e) => {
                        cx.refuse_command(Operation::Mutation, not_sent(e).amend_target(target));
                        return;
                    }
                };
                opts.client_order_id = cloid.clone();
                replacement = cloid;
                if let Err(error) = self.preflight(cx, std::slice::from_ref(&opts)) {
                    cx.refuse_command(Operation::Mutation, not_sent(error).amend_target(target));
                    return;
                }
                fills = limit_amend(&old, &opts).then(Box::default);
                amend_source = Some(id);
                amend_target = Some(target);
                let steps = if native {
                    replacing_order = None;
                    VecDeque::from([Step::Modify {
                        source: Box::new(old),
                        opts: Box::new(opts),
                    }])
                } else {
                    VecDeque::from([Step::Cancel(vec![old]), Step::Place(opts)])
                };
                (command, steps)
            }
            Command::SetLeverage {
                command,
                symbol,
                leverage,
                side: _,
            } => (
                command,
                VecDeque::from([setting_read::change(symbol, Some(leverage), None)]),
            ),
            Command::SetMarginType {
                command,
                symbol,
                isolated,
            } => (
                command,
                VecDeque::from([setting_read::change(symbol, None, Some(isolated))]),
            ),
            Command::SetPositionMode { hedged, .. } => {
                if hedged {
                    cx.refuse_command(
                        Operation::Mutation,
                        not_sent("Hyperliquid supports one-way positions only")
                            .kind(ErrorKind::Unsupported),
                    );
                } else {
                    let _ = cx.done_local_setting("[]".into(), |store| store.set_hedged(false));
                }
                return;
            }
            _ => return,
        };
        let setting_read = self.setting_read_for(cx, steps.front());
        self.enqueue_trade(
            cx,
            Job {
                setting_read,
                custody: None,
                command,
                steps,
                ids: Vec::new(),
                write: None,
                journal: Default::default(),
                replacement,
                amend_deadline: None,
                amend_source,
                amend_target,
                amend_total: amend_size,
                amend_read: false,
                amend_quote_read: false,
                amend_quote: None,
                amend_mark_read: false,
                amend_filled: false,
                cancel_missed: false,
                cancel_by_cloid: false,
                gone: None,
                listed_only: false,
                builder_read: ApprovalRead::NotAsked,
                effective: false,
                replacing_stop,
                replacing_order,
                stop_note: None,
                protection: None,
                linked_entry: false,
                linked_leg: false,
                entry_link: None,
                leg_reads: None,
                stop_move: None,
                cover,
                fills,
                batch: None,
                grid,
                asked_at: cx.now,
                result: None,
            },
        );
    }
    fn amend_target(
        &self,
        cx: &Cx<'_, Pending>,
        order: &Order,
    ) -> safe_cex_engine::error::AmendTarget {
        use safe_cex_engine::error::MarketClass;
        let market = if self.spot_market(cx, &order.symbol) {
            MarketClass::Spot
        } else if self
            .coin(cx, &order.symbol)
            .is_some_and(|coin| coin.contains(':'))
        {
            MarketClass::BuilderPerp
        } else {
            MarketClass::Perp
        };
        safe_cex_engine::error::AmendTarget::new(order.kind, order.reduce_only, market)
    }
    /// Known linkage fences this job's writes unless the sizing read admitted it.
    fn linkage_fenced(&self, job: &Job) -> bool {
        !job.linked_entry
            && job
                .amend_source
                .as_ref()
                .is_some_and(|id| self.account.native_linked_orders.contains(id))
    }
    fn preflight(&self, cx: &Cx<'_, Pending>, orders: &[PlaceOrderOpts]) -> Result<(), String> {
        let mut seen = HashSet::new();
        for o in orders {
            if o.bybit_bbo.is_some() || o.bybit_slippage_tolerance_ticks.is_some() {
                return Err(
                    "Bybit BBO and TickSize controls are not supported by Hyperliquid".into(),
                );
            }
            let m = cx
                .store
                .market(&o.symbol)
                .ok_or_else(|| format!("Market {} not found", o.symbol))?;
            if let Some(id) = o.client_order_id.as_deref() {
                if !valid_cloid(id) {
                    return Err("Hyperliquid client order ID must be 0x followed by 32 lowercase hex characters".into());
                }
                if !seen.insert(id) {
                    return Err("Duplicate Hyperliquid client order ID in batch".into());
                }
                if m.limits.amount.max > 0.
                    && num::adjust(o.amount, m.precision.amount) > m.limits.amount.max
                {
                    return Err(
                        "Caller client order ID cannot be split across native orders".into(),
                    );
                }
            }
            if self.spot && !matches!(o.kind, OrderType::Limit | OrderType::Market) {
                return Err("Hyperliquid spot order type is not supported".into());
            }
            if !matches!(
                o.kind,
                OrderType::Limit | OrderType::Market | OrderType::TakeProfit | OrderType::StopLoss
            ) {
                return Err("Hyperliquid order type is not supported".into());
            }
            // AGT-115: `wires` groups legs only with a limit or market entry; a trigger entry would
            // be placed without them, so the whole batch is refused before any write.
            if o.stop_entry_with_attached_legs() {
                return Err(safe_cex_engine::model::stop_entry_legs_refusal(
                    "Hyperliquid",
                ));
            }
            if !o.amount.is_finite()
                || o.amount < 0.0
                || (o.amount == 0.0 && matches!(o.kind, OrderType::Limit | OrderType::Market))
            {
                return Err("Invalid Hyperliquid order amount".into());
            }
            if o.kind != OrderType::Market && o.price.is_none_or(|p| !p.is_finite() || p <= 0.0) {
                return Err("Invalid Hyperliquid order price".into());
            }
            if [o.stop_loss, o.take_profit]
                .into_iter()
                .flatten()
                .any(|p| !p.is_finite() || p < 0.0)
            {
                return Err("Invalid bracket trigger price".into());
            }
            if o.kind != OrderType::Limit {
                self.base_price(cx, &o.symbol)?;
            }
        }
        Ok(())
    }
    /// Consecutive orders of one class (`batch_class`) share an `na` order action, in caller
    /// order. Brackets, targets and stops for the whole position keep an action of their own.
    fn place_steps(&self, orders: Vec<PlaceOrderOpts>) -> VecDeque<Step> {
        fn flush(steps: &mut VecDeque<Step>, batch: &mut Vec<PlaceOrderOpts>) {
            match batch.len() {
                0 => {}
                1 => steps.extend(batch.pop().map(Step::Place)),
                _ => steps.push_back(Step::Places(std::mem::take(batch))),
            }
        }
        let mut steps = VecDeque::new();
        let mut batch = Vec::new();
        let mut class = None;
        for order in orders {
            let key = self.batch_class(&order);
            if key.is_none() || key != class || batch.len() == MAX_BATCH {
                flush(&mut steps, &mut batch);
                class = key;
            }
            match key {
                Some(_) => batch.push(order),
                None => steps.push_back(Step::Place(order)),
            }
        }
        flush(&mut steps, &mut batch);
        steps
    }
    /// The orders that may share an action: plain ones, or reduce-only stops of their own size,
    /// never both, on one DEX: core perps, spot, or one HIP-3 DEX. Without a confirmed
    /// approval a reducing order carries no builder where an opening one must, so the two
    /// never share an action then (the builder is per action). A stop that expires shares none:
    /// the expiry is per action too, and the others would expire with it (`Action::expiry`).
    fn batch_class(&self, order: &PlaceOrderOpts) -> Option<u32> {
        let id = order.client_order_id.as_deref();
        if (id.and_then(safe_cex_engine::client_order_id::expiry)).is_some() {
            return None;
        }
        let plain = matches!(order.kind, OrderType::Limit | OrderType::Market)
            && [order.stop_loss, order.take_profit]
                .into_iter()
                .flatten()
                .all(|price| price == 0.0);
        // A stop of its own size that only reduces is one `na` row too. One for the whole
        // position has a grouping of its own, and one without the flag could open.
        let stop = order.kind == OrderType::StopLoss
            && order.amount != 0.0
            && self.sent_reduce_only(order);
        let asset = *self.assets.get(&order.symbol)?;
        let dex = match asset {
            0..10_000 => 0,
            10_000..100_000 => 1,
            _ => asset / 10_000,
        };
        let split = self.opening_builder().is_some()
            && self.reducing_builder().is_none()
            && self.needs_no_approval(order);
        let stops = if stop { STOPS } else { 0 };
        (plain || stop).then_some((dex << 2) | stops | u32::from(split))
    }
    /// An order that never needs the builder approval: a perp order that only reduces or
    /// protects (reduce-only, or a position TP/SL), or any spot order, since Hyperliquid
    /// takes the builder fee only on spot sells and selling a holding is closing (TEAL-950).
    fn needs_no_approval(&self, opts: &PlaceOrderOpts) -> bool {
        self.spot_asset(&opts.symbol)
            || opts.reduce_only == Some(true)
            || (matches!(opts.kind, OrderType::TakeProfit | OrderType::StopLoss)
                && opts.amount == 0.0)
    }
    /// A spot pair, in the standalone spot venue or merged into the perp account.
    pub(crate) fn spot_market(&self, cx: &Cx<'_, Pending>, symbol: &str) -> bool {
        self.spot
            || cx
                .store
                .market(symbol)
                .is_some_and(|m| m.is_spot == Some(true))
    }
    /// Whether this order leaves as reduce-only. A position TP/SL always closes, so it says so
    /// (TEAL-486); spot has no flag, and the engine marks a `close` reduce-only (TEAL-1370).
    fn sent_reduce_only(&self, opts: &PlaceOrderOpts) -> bool {
        let trigger = matches!(opts.kind, OrderType::TakeProfit | OrderType::StopLoss);
        !self.spot_asset(&opts.symbol)
            && ((trigger && opts.amount == 0.0) || opts.reduce_only == Some(true))
    }
    fn spot_asset(&self, symbol: &str) -> bool {
        self.spot || (self.assets.get(symbol)).is_some_and(|asset| SPOT_ASSETS.contains(asset))
    }
    fn base_price(&self, cx: &Cx<'_, Pending>, symbol: &str) -> Result<f64, String> {
        let t = cx.store.ticker(symbol).ok_or("Missing ticker price data")?;
        // Spot prices at the mid: a watched pair's last is its newest print, which a
        // thin book can leave far enough off the mid that an IOC limit never fills.
        let mid = t.mid_price.unwrap_or(0.0);
        if self.spot {
            return [mid, t.last]
                .into_iter()
                .find(|p| p.is_finite() && *p > 0.0)
                .ok_or_else(|| "Missing valid ticker price data".into());
        }
        let candidates = if self.spot_market(cx, symbol) {
            [mid, t.last, t.mark, t.index]
        } else {
            [t.mark, t.last, t.mid_price.unwrap_or(0.0), t.index]
        };
        candidates
            .into_iter()
            .find(|p| p.is_finite() && *p > 0.0)
            .ok_or_else(|| "Missing valid ticker price data".into())
    }
    fn wires(
        &self,
        cx: &Cx<'_, Pending>,
        opts: &PlaceOrderOpts,
    ) -> Result<(Vec<OrderWire>, &'static str), String> {
        let m = cx.store.market(&opts.symbol).ok_or("Market not found")?;
        let asset = *self
            .assets
            .get(&opts.symbol)
            .ok_or("Market asset index not found")?;
        let size = num::adjust(opts.amount, m.precision.amount);
        let trigger = matches!(opts.kind, OrderType::TakeProfit | OrderType::StopLoss);
        // `small_stop::mark_whole` decided this when the command arrived.
        let positional = trigger && opts.amount == 0.0;
        if let Some(reason) = small_stop::no_size(cx.store, opts) {
            return Err(reason);
        }
        let p = if opts.kind == OrderType::Limit {
            opts.price.unwrap_or(0.0)
        } else {
            self.base_price(cx, &opts.symbol)?
                * if opts.side == OrderSide::Buy {
                    1.05
                } else {
                    0.95
                }
        };
        let spot = self.spot || m.is_spot == Some(true);
        let price = price_wire(p, m.precision.amount, spot)?;
        let cloid = match &opts.client_order_id {
            Some(c) => c.clone(),
            None => mint_cloid(cx)?,
        };
        let t = if trigger {
            WireType::Trigger {
                trigger: TriggerWire {
                    is_market: true,
                    trigger_px: price_wire(opts.price.unwrap_or(0.0), m.precision.amount, spot)?,
                    tpsl: if opts.kind == OrderType::TakeProfit {
                        "tp"
                    } else {
                        "sl"
                    },
                },
            }
        } else {
            WireType::Limit {
                limit: LimitWire {
                    // A market order takes what its price cap allows and never rests (TEAL-1057).
                    tif: if opts.kind == OrderType::Market {
                        "Ioc"
                    } else if opts.time_in_force == Some(TimeInForce::PostOnly) {
                        "Alo"
                    } else {
                        "Gtc"
                    },
                },
            }
        };
        let main = OrderWire {
            a: asset,
            b: opts.side == OrderSide::Buy,
            p: price,
            s: float_wire(if positional { 0.0 } else { size })?,
            r: self.sent_reduce_only(opts),
            t,
            c: cloid,
        };
        let mut wires = vec![main];
        // AGT-117: a market entry is a marketable limit, so it groups its legs the same way;
        // each leg's `p` is the slippage-capped parent price (verified live 2026-11-21).
        if matches!(opts.kind, OrderType::Limit | OrderType::Market) {
            for (kind, value) in [("sl", opts.stop_loss), ("tp", opts.take_profit)] {
                // Like TS, a zero bracket price means no bracket on every market.
                if let Some(trigger) = value.filter(|p| *p != 0.0) {
                    wires.push(OrderWire {
                        a: asset,
                        b: opts.side != OrderSide::Buy,
                        p: wires[0].p.clone(),
                        s: float_wire(size)?,
                        r: !spot,
                        t: WireType::Trigger {
                            trigger: TriggerWire {
                                is_market: true,
                                trigger_px: price_wire(trigger, m.precision.amount, spot)?,
                                tpsl: kind,
                            },
                        },
                        c: safe_cex_engine::client_order_id::inherit_prefix(
                            opts.client_order_id.as_deref(),
                            mint_cloid(cx)?,
                            10,
                            kind == "tp",
                        ),
                    });
                }
            }
        }
        let grouping = if positional {
            "positionTpsl"
        } else if wires.len() > 1 {
            "normalTpsl"
        } else {
            "na"
        };
        Ok((wires, grouping))
    }
    fn pump_active(&mut self, cx: &mut Cx<'_, Pending>) {
        self.clear_retired_intent_timers(cx);
        if self.trading.inflight
            || self.trading.builder_wait.is_some()
            || self.trading.amend_wait.is_some()
        {
            return;
        }
        if self.trading.active.is_none() && !self.trading.settling {
            self.trading.active = self.next_trade(cx);
        }
        if self.trading.active.is_none() {
            return;
        }
        // A job back from waiting for its new stop takes its turn again.
        if self.trading.active.as_ref().is_some_and(|job| {
            (job.stop_move.is_some() || job.cover.is_some())
                && job.gone.is_none()
                && job.custody.as_ref().is_some_and(custody::Custody::parked)
        }) {
            self.release_trade_builder(cx);
            return;
        }
        if self.trading.active.as_ref().is_some_and(|job| {
            job.releases_source()
                && job
                    .amend_deadline
                    .is_some_and(|deadline| !before_amend_deadline(cx.now, deadline))
        }) {
            self.expire_amend(cx);
            return;
        }
        if !self.trade_entry_ready(cx) {
            return;
        }
        if self.await_new_stop(cx) {
            self.pump_trades(cx);
            return;
        }
        if self.cover_next(cx) {
            return;
        }
        let job = self.trading.active.as_mut().unwrap();
        if job.steps.is_empty() {
            let outcome = match job.take_gone_error() {
                Some(error) => Err(error),
                None => Self::stop_move_outcome(job),
            };
            self.finish_trade(cx, outcome);
            return;
        }
        if job.amend_filled && !(job.effective && job.stop_move.is_some()) {
            self.finish_trade(cx, Err(not_sent("Hyperliquid amendment source was filled")));
            return;
        }
        if job.releases_source()
            && let Some(source) = &job.amend_source
            && cx.store.order(source).is_none_or(|order| {
                !matches!(order.status, OrderStatus::Open | OrderStatus::Creating)
            })
        {
            self.finish_trade(
                cx,
                Err(
                    not_sent(format!("Hyperliquid amendment not sent: {SOURCE_ENDED}"))
                        .kind(ErrorKind::Rejected),
                ),
            );
            return;
        }
        // Partial fills send no orderUpdates, so the stored row can be far behind:
        // an amend sizes itself from a fresh read, before anything is canceled.
        if job.releases_source()
            && !job.amend_read
            && let Some(source) = job.amend_source.clone()
        {
            if let Err(error) = self.park_trade_builder(cx) {
                self.finish_trade(cx, Err(error));
                return;
            }
            // Asked beside the sizing read: a read issued from its reply would be revoked.
            // A page with no account address reads the approval once the amend's role read
            // resolves one (`builder_after_role`). With neither (a vault saved with no
            // application id) no answer can come: the amend is not gated on one, and the
            // venue decides, since losing an entry never adds risk.
            let gated = self.unconfirmed_builder(self.trading.active.as_ref().unwrap());
            let read = gated
                && (self.check_builder(cx, true)
                    || (self.user().is_none() && self.options.key.is_some()));
            let job = self.trading.active.as_mut().unwrap();
            if read {
                job.builder_read = ApprovalRead::Pending;
            } else if gated {
                job.builder_read = ApprovalRead::Unreadable;
            }
            job.amend_read = true;
            self.trading.amend_unknowns = 0;
            let job = self.trading.active.as_mut().unwrap();
            // FIFO time uses the caller's bound; only eligible sizing spends this budget.
            job.amend_deadline = Some(job.custody.as_ref().unwrap().amend_deadline(cx.now));
            let amend = job.amend_owner().unwrap();
            self.trading.amend_wait = Some((cx.set_timer(amend.deadline - cx.now), amend));
            self.trading.amend_issuing = true;
            self.read_amend_source(cx, &source, amend);
            self.trading.amend_issuing = false;
            return;
        }
        let job = self.trading.active.as_ref().unwrap();
        if self.unconfirmed_builder(job) {
            if job.builder_read == ApprovalRead::Pending {
                // Its approval read is still out: wait within the amend's own bound, ending
                // first so an unanswered read refuses with its own reason, not as expired.
                let deadline = job.amend_deadline.unwrap_or(cx.now + AMEND_READ_MS);
                if let Err(error) = self.park_trade_builder(cx) {
                    self.finish_trade(cx, Err(error));
                    return;
                }
                let wait = (deadline - cx.now - BUILDER_WAIT_MARGIN_MS).max(0.);
                self.trading.builder_wait = Some(cx.set_timer(wait));
                return;
            }
            self.finish_trade(
                cx,
                Err(not_sent(format!(
                    "Hyperliquid amendment not sent: {BUILDER_UNCONFIRMED}"
                ))
                .kind(ErrorKind::Rejected)),
            );
            return;
        }
        self.batch_queued_placements(cx);
        self.place_stop_first();
        if let Some(held) = self.cancels_stop_while_held(cx) {
            self.finish_trade(cx, Err(held));
            return;
        }
        let step = self
            .trading
            .active
            .as_mut()
            .unwrap()
            .steps
            .pop_front()
            .unwrap();
        if let Some(job) = self.trading.active.as_mut() {
            job.journal.begin(&step);
            job.remember_modify(&step);
        }
        let prepared = self.prepare_write(cx, step);
        let (action, effect) = match prepared {
            Ok(v) => v,
            Err(error) => {
                let error = if error == protective::LINKED_ENTRY {
                    safe_cex_engine::protective_amend::refused(Some(error))
                } else {
                    not_sent(error)
                };
                self.finish_trade(cx, Err(error));
                return;
            }
        };
        if matches!(&effect,Effect::Cancel(orders) if orders.is_empty()) {
            self.pump_trades(cx);
            return;
        }
        if let Some(job) = self.trading.active.as_mut() {
            job.journal.prepared(&effect);
            job.cancel_by_cloid = matches!(action, Action::CancelByCloid { .. });
        }
        let changed = match &effect {
            Effect::Leverage { symbol, .. } => Some(symbol.clone()),
            _ => None,
        };
        match self.submit_trade(cx, &action, effect) {
            Err(error) => self.finish_trade(cx, Err(error)),
            Ok(()) => {
                if let Some(symbol) = changed {
                    self.step_aside(cx, symbol);
                }
            }
        }
    }
    fn take_next_trade(&mut self) -> Option<Job> {
        let index = self.next_in_queue()?;
        self.take_queued(index)
    }
    fn next_in_queue(&self) -> Option<usize> {
        let queue = &self.trading.queue;
        let closes = |order: &PlaceOrderOpts| self.sent_reduce_only(order);
        let waiting = self.held_jobs();
        if let Some(index) = (0..queue.len()).find(|index| self.stop_is_due(&waiting, *index)) {
            return Some(index);
        }
        queue
            .iter()
            .enumerate()
            .filter(|(index, _)| !waiting[*index] && !self.trader_waits(&waiting, *index))
            .find_map(|(index, job)| {
                (job.urgent(&closes)
                    && queue
                        .iter()
                        .zip(&waiting)
                        .take(index)
                        .all(|(older, waits)| *waits || job.independent(older)))
                .then_some(index)
            })
            .or_else(|| waiting.iter().position(|waits| !waits))
    }
    fn remember_trade_effect(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        _command: CommandId,
        effect: &Effect,
    ) {
        if let Effect::Leverage { symbol, margin, .. } = effect {
            self.setting_sent(symbol, *margin);
            self.acknowledge_settings(cx, symbol);
        }
        match effect {
            Effect::Place(records) => {
                for record in records {
                    self.note_unchecked_order(&record.order);
                }
            }
            Effect::Modify { record, .. } => self.note_unchecked_order(&record.order),
            _ => {}
        }
        if let Effect::Cancel(orders) = effect {
            for order in orders {
                cx.store.set_order_status(&order.id, OrderStatus::Canceling);
            }
        }
        if let Effect::Modify { record, .. } = effect
            && let Some(c) = &record.order.client_order_id
        {
            self.account.records.insert(c.clone(), (**record).clone());
        }
        if let Effect::Place(records) = effect {
            for record in records {
                if let Some(c) = &record.order.client_order_id {
                    self.account.forget_minted_stop(c);
                }
            }
            // The stop's client ID was minted here, and the open orders may never list it.
            if let [entry, legs @ ..] = records.as_slice()
                && matches!(entry.order.kind, OrderType::Limit | OrderType::Market)
                && let Some(stop) = legs
                    .iter()
                    .find(|leg| leg.order.kind == OrderType::StopLoss)
                && let (Some(entry), Some(stop)) =
                    (&entry.order.client_order_id, &stop.order.client_order_id)
            {
                self.account.minted_stop(entry, stop);
            }
            for record in records {
                if let Some(c) = &record.order.client_order_id {
                    self.account.records.insert(c.clone(), record.clone());
                }
                if record.order.symbol.contains('|')
                    || (!record.order.reduce_only
                        && matches!(
                            record.order.kind,
                            OrderType::StopLoss | OrderType::TakeProfit
                        ))
                {
                    self.account.preplacements.push_back(record.clone());
                }
            }
        }
        if self.account.records.len() > 500 {
            // Evict expired, store-backed and acknowledged records before a pending one
            // (no oid yet, or a trigger's cloid placeholder) that alone holds a client ID.
            let stored: HashSet<&str> = cx
                .store
                .orders()
                .iter()
                .filter_map(|o| o.client_order_id.as_deref())
                .collect();
            let alone = |cloid: &str, record: &Placement| {
                let pending = record.order.id.is_empty() || record.order.id == cloid;
                pending
                    && cx.now - record.at < crate::account::RECORD_TTL_MS
                    && !stored.contains(cloid)
            };
            let mut order: Vec<_> = self
                .account
                .records
                .iter()
                .map(|(cloid, record)| (alone(cloid, record), record.at, cloid.clone()))
                .collect();
            order.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)));
            let excess = self.account.records.len() - 500;
            for (_, _, cloid) in order.into_iter().take(excess) {
                self.account.records.remove(&cloid);
            }
        }
        while self.account.preplacements.len() > 500 {
            self.account.preplacements.pop_front();
        }
    }
    fn publish_trade_receipts(
        &self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        effect: &Effect,
    ) {
        if let Effect::Modify { record, .. } = effect {
            self.publish_trade_receipts(cx, command, &Effect::Place(vec![(**record).clone()]));
        }
        let Effect::Place(records) = effect else {
            return;
        };
        let receipts = |records: &[Placement]| {
            records
                .iter()
                .filter_map(|record| {
                    Some(OrderIdentityReceipt {
                        symbol: record.order.symbol.clone(),
                        kind: OrderIdentityKind::ClientOrderId,
                        identity: record.order.client_order_id.clone()?,
                    })
                })
                .collect()
        };
        match self
            .trading
            .active
            .as_ref()
            .and_then(|job| job.batch.as_ref())
        {
            // Each batched command learns only its own orders' identities.
            Some(batch) => {
                for (member, rows) in &batch.members {
                    if let Some(own) = records.get(rows.clone()) {
                        cx.command_progress(*member, receipts(own));
                    }
                }
            }
            None => cx.command_progress(command, receipts(records)),
        }
    }
    fn prepare_write(
        &self,
        cx: &mut Cx<'_, Pending>,
        step: Step,
    ) -> Result<(Action, Effect), String> {
        if self
            .trading
            .active
            .as_ref()
            .filter(|job| !job.effective && !job.cancel_missed)
            .is_some_and(|job| self.linkage_fenced(job))
        {
            return Err("Hyperliquid attached TP/SL children were observed during amendment; replacement withheld. Check the order and protection.".into());
        }
        self.present_linked_amend(cx);
        match step {
            Step::ScheduleCancel { time_ms } => {
                let time = schedule::deadline(time_ms.map(|time| time as f64), cx.protocol_now())?;
                Ok((Action::ScheduleCancel { time }, Effect::ScheduleCancel))
            }
            Step::SetReferrer => Ok((
                Action::SetReferrer {
                    code: referrer::CODE,
                },
                Effect::SetReferrer,
            )),

            Step::Place(opts) => {
                // An order sent or seen while this one waited may hold its cloid by now.
                if let Some(id) = opts
                    .client_order_id
                    .as_deref()
                    .filter(|id| self.client_id_held(cx, id))
                {
                    return Err(client_id_taken(id));
                }
                if self
                    .trading
                    .active
                    .as_ref()
                    .is_some_and(|job| job.protection.is_some())
                {
                    return self.prepare_protective_replace(cx, opts);
                }
                let (wires, grouping) = self.wires(cx, &opts)?;
                let records = placement_records(cx, &opts.symbol, &wires);
                Ok((
                    Action::Order {
                        // Decided before `wires` moves into the action.
                        builder: self.placement_builder(&wires),
                        orders: wires,
                        grouping,
                    },
                    Effect::Place(records),
                ))
            }
            Step::Places(orders) => {
                if let Some(id) = orders
                    .iter()
                    .filter_map(|o| o.client_order_id.as_deref())
                    .find(|id| self.client_id_held(cx, id))
                {
                    return Err(client_id_taken(id));
                }
                let mut wires = Vec::with_capacity(orders.len());
                let mut records = Vec::with_capacity(orders.len());
                for opts in &orders {
                    let (row, grouping) = self.wires(cx, opts)?;
                    if grouping != "na" || row.len() != 1 {
                        return Err("Hyperliquid batch row is not a plain order".into());
                    }
                    records.extend(placement_records(cx, &opts.symbol, &row));
                    wires.extend(row);
                }
                Ok((
                    Action::Order {
                        // Decided before `wires` moves into the action.
                        builder: self.placement_builder(&wires),
                        orders: wires,
                        grouping: "na",
                    },
                    Effect::Place(records),
                ))
            }
            Step::Restore => self.prepare_protective_restore(cx),
            Step::Modify { source, opts } if self.moving_leg() => {
                let (mut wires, grouping) = self.wires(cx, &opts)?;
                if grouping != "na" || wires.len() != 1 {
                    return Err("Hyperliquid amendment is not a plain TP/SL".into());
                }
                if opts.client_order_id.is_none() {
                    wires[0].c.clear();
                }
                let oid = (source.id.parse()).map_err(|_| "Invalid Hyperliquid order ID")?;
                let mut record = placement_records(cx, &opts.symbol, &wires)
                    .pop()
                    .ok_or("Hyperliquid amendment has no order")?;
                record.with_legs = false;
                let order = wires.pop().ok_or("Hyperliquid amendment has no order")?;
                let previous = (source.client_order_id.as_ref())
                    .and_then(|c| self.account.records.get(c))
                    .cloned()
                    .map(Box::new);
                Ok((
                    Action::BatchModify {
                        modifies: vec![ModifyWire { oid, order }],
                    },
                    Effect::Modify {
                        previous,
                        source,
                        record: Box::new(record),
                    },
                ))
            }
            Step::Modify { source, opts } => {
                self.amend_quote_check(cx, &opts).map_err(|detail| {
                    if self
                        .trading
                        .active
                        .as_ref()
                        .is_some_and(|job| job.linked_entry)
                        && detail == modify::POST_ONLY_CROSSES
                    {
                        protective::LINKED_ENTRY.into()
                    } else {
                        modify::unchanged(&source.symbol, detail)
                    }
                })?;
                // The book can move during the queue wait and sizing read.
                if !modifiable(cx, &source, &opts) {
                    let detail = match post_only(&opts) {
                        true => modify::POST_ONLY_CROSSES,
                        false => modify::NOW_EXECUTABLE,
                    };
                    return Err(modify::unchanged(&source.symbol, detail));
                }
                let (mut wires, grouping) = self.wires(cx, &opts)?;
                if grouping != "na" || wires.len() != 1 {
                    return Err("Hyperliquid amendment is not a plain limit order".into());
                }
                if opts.client_order_id.is_none() {
                    wires[0].c.clear();
                }
                let oid = source
                    .id
                    .parse()
                    .map_err(|_| "Invalid Hyperliquid order ID")?;
                let mut record = placement_records(cx, &opts.symbol, &wires)
                    .pop()
                    .ok_or("Hyperliquid amendment has no order")?;
                let carried = |id: &String| self.account.records.get(id);
                record.with_legs = source
                    .client_order_id
                    .as_ref()
                    .and_then(carried)
                    .is_none_or(|before| before.with_legs);
                // HL rests the modified order as ALO even when we send GTC (live, TEAL-29: fixture
                // `hyperliquid-batch-modify.json` case `accepted_new_oid_original_cancelled`).
                record.order.time_in_force = Some(TimeInForce::PostOnly);
                let order = wires.pop().ok_or("Hyperliquid amendment has no order")?;
                Ok((
                    Action::BatchModify {
                        modifies: vec![ModifyWire { oid, order }],
                    },
                    Effect::Modify {
                        previous: record
                            .order
                            .client_order_id
                            .as_ref()
                            .and_then(|c| self.account.records.get(c))
                            .cloned()
                            .map(Box::new),
                        source,
                        record: Box::new(record),
                    },
                ))
            }
            Step::Cancel(orders) => {
                let asset = |order: &Order| {
                    (self.assets.get(&order.symbol).copied()).ok_or("Unknown cancel market")
                };
                // A filled part is protected for the order that was read, so an edit of it since
                // must not go with this cancel.
                let as_read = (self.trading.active.as_ref())
                    .and_then(|job| job.cover.as_ref())
                    .is_some_and(|cover| cover.cancels_as_read(&orders));
                let cloids: Option<Vec<_>> = (orders.iter())
                    .map(|order| cancel_cloid(cx, order).filter(|_| !as_read))
                    .collect();
                let cloids = cloids.filter(|cloids| !cloids.is_empty());
                let action = match cloids {
                    Some(cloids) => Action::CancelByCloid {
                        cancels: orders
                            .iter()
                            .zip(cloids)
                            .map(|(order, cloid)| {
                                Ok(CancelByCloidWire {
                                    asset: asset(order)?,
                                    cloid,
                                })
                            })
                            .collect::<Result<_, String>>()?,
                    },
                    None => Action::Cancel {
                        cancels: orders
                            .iter()
                            .map(|order| {
                                Ok(CancelWire {
                                    a: asset(order)?,
                                    o: (order.id.parse())
                                        .map_err(|_| "Invalid Hyperliquid order ID")?,
                                })
                            })
                            .collect::<Result<_, String>>()?,
                    },
                };
                Ok((action, Effect::Cancel(orders)))
            }
            Step::Leverage {
                symbol,
                margin,
                leverage,
                isolated,
            } => {
                let isolated =
                    isolated.or_else(|| self.isolated_only.contains(&symbol).then_some(true));
                if let Some(refusal) = self.setting_refusal(cx, &symbol, margin, leverage, isolated)
                {
                    return Err(refusal);
                }
                // `setting_read` filled in the half the caller did not give.
                let (Some(leverage), Some(isolated)) = (leverage, isolated) else {
                    return Err(crate::setup_problem::CHANGE_NOT_SENT.into());
                };
                let asset = *self.assets.get(&symbol).ok_or("Unknown leverage asset")?;
                Ok((
                    Action::Leverage {
                        asset,
                        is_cross: !isolated,
                        leverage: leverage as u32,
                    },
                    Effect::Leverage {
                        before: self.trading.uncertain_settings.get(&symbol).copied(),
                        symbol,
                        leverage,
                        isolated,
                        margin,
                    },
                ))
            }
        }
    }
    /// An action that opens or increases a position carries the builder whatever the approval
    /// read says: Hyperliquid refuses an unapproved one, so none fills fee-free. One that only
    /// reduces or protects carries it only with a confirmed approval, so a trader is never
    /// refused for reducing risk; so does every spot action, since the fee is taken only on
    /// spot sells (TEAL-950, lead decisions 2026-12-21).
    fn placement_builder(&self, wires: &[OrderWire]) -> Option<Builder> {
        let opens = wires
            .iter()
            .any(|wire| !SPOT_ASSETS.contains(&wire.a) && !wire.r);
        if opens {
            self.opening_builder()
        } else {
            self.reducing_builder()
        }
    }
    fn opening_builder(&self) -> Option<Builder> {
        (!self.options.skip_builder_fee).then(|| self.builder())
    }
    fn reducing_builder(&self) -> Option<Builder> {
        (self.account.builder_approved == Some(true))
            .then(|| self.opening_builder())
            .flatten()
    }
    /// A cancel-then-replace amend whose opening perp replacement would carry an unconfirmed
    /// builder. A reducing or spot replacement carries none then, so it is never gated.
    fn unconfirmed_builder(&self, job: &Job) -> bool {
        job.amend_source.is_some()
            && matches!(job.steps.front(), Some(Step::Cancel(_)))
            && job.builder_read != ApprovalRead::Unreadable
            && matches!(job.steps.get(1), Some(Step::Place(opts)) if !self.needs_no_approval(opts))
            && !self.options.skip_builder_fee
            && self.account.builder_approved != Some(true)
    }
    /// Hyperliquid refusing an order for its builder proves the approval is gone: the
    /// next cancel-then-replace amend must not trust an older read.
    fn note_builder_refusal(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        parsed: &Result<(String, Vec<Status>), ReplyError>,
    ) {
        let refused = |text: &str| custody::table_message(text) == BUILDER_UNAPPROVED;
        let unapproved = match parsed {
            Ok((_, statuses)) => statuses
                .iter()
                .any(|status| matches!(status, Status::Error { error } if refused(error))),
            Err(error) => !error.uncertain && refused(&error.message),
        };
        if unapproved && !self.options.skip_builder_fee {
            self.account.builder_approved = Some(false);
            cx.hold_setting(crate::BUILDER_HOLD.clone());
        }
    }
    /// The amend's role read resolved the account: ask for the approval it is waiting on.
    pub(crate) fn builder_after_role(&mut self, cx: &mut Cx<'_, Pending>) {
        let waiting = self
            .trading
            .active
            .as_ref()
            .is_some_and(|job| job.builder_read == ApprovalRead::Pending);
        if waiting && self.account.builder_approved != Some(true) && !self.check_builder(cx, true) {
            if let Some(job) = self.trading.active.as_mut() {
                job.builder_read = ApprovalRead::Unreadable;
            }
            self.builder_result(cx);
        }
    }
    pub(crate) fn builder_result(&mut self, cx: &mut Cx<'_, Pending>) {
        self.builder_answered(cx);
        while (self.trading).bring_job(|job| job.builder_read == ApprovalRead::Pending) {
            self.builder_answered(cx);
        }
    }
    fn builder_answered(&mut self, cx: &mut Cx<'_, Pending>) {
        if let Some(job) = self.trading.active.as_mut()
            && job.builder_read == ApprovalRead::Pending
        {
            job.builder_read = ApprovalRead::Answered;
        }
        if let Some(timer) = self.trading.builder_wait.take() {
            cx.clear_timer(timer);
            self.release_trade_builder(cx);
        }
    }
    pub(crate) fn trade_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        result: Result<Response<'_>, &str>,
    ) {
        if self.takes_setting_slot(&request) {
            self.settle_setting(cx, |venue, cx| venue.trade_response(cx, request, result));
            return;
        }
        self.trading.bring_job(|job| job.sent(&request));
        if !self.trade_valid(cx, &request) {
            return;
        }
        self.trading.inflight = false;
        if request.effect.is_account_control() {
            let status = result.as_ref().ok().map(|response| response.status);
            let outcome = schedule::reply(result, request.effect.control_name());
            if request.effect.is_referral() {
                self.referrer_answered(cx, &outcome);
            }
            let reported = match &outcome {
                Ok(()) => self.report_trade_batch(cx, &request, &[], "", false),
                Err(error) => self.report_trade_failure(
                    cx,
                    &request,
                    &ReplyError {
                        message: error.message.clone(),
                        uncertain: error.outcome != Some(Outcome::Rejected),
                    },
                    error.venue_message.as_deref(),
                ),
            };
            if let Err(error) = reported {
                self.finish_trade(cx, Err(error.venue_error()));
                return;
            }
            if outcome.is_ok() {
                self.settle_write_rows(&request, &[], status);
            }
            self.finish_trade(cx, outcome);
            return;
        }

        let idempotent_cancel = !self.spot;
        let status = result.as_ref().ok().map(|r| r.status);
        let parsed = result.map_err(ReplyError::uncertain).and_then(|r| {
            if (200..300).contains(&r.status) {
                parse_reply(r.body)
            } else {
                Err(ReplyError::uncertain(format!(
                    "Hyperliquid HTTP {}: {}",
                    r.status, r.body
                )))
            }
        });
        self.note_builder_refusal(cx, &parsed);
        #[cfg(not(target_arch = "wasm32"))]
        note_requests_refused(cx, &parsed);
        let (kind, statuses) = match parsed {
            Ok(s) => s,
            Err(e) => {
                if idempotent_cancel
                    && request.effect.is_cancel()
                    && only_terminal_cancel(&e.message)
                {
                    let count = if let Effect::Cancel(orders) = &request.effect {
                        orders.len()
                    } else {
                        0
                    };
                    (
                        "cancel".into(),
                        (0..count)
                            .map(|_| Status::Error {
                                error: e.message.clone(),
                            })
                            .collect(),
                    )
                } else {
                    if let Err(error) = self.report_trade_failure(cx, &request, &e, None) {
                        self.finish_trade(cx, Err(error.venue_error()));
                        return;
                    }
                    self.restore_cancel(cx, &request.effect);
                    self.settings_answered(cx, &request.effect);
                    self.schedule_orders(cx);
                    let error = VenueError::new(e.message);
                    let rejected =
                        |error: VenueError, kind| error.kind(kind).outcome(Outcome::Rejected);
                    let error = match status {
                        None => error.kind(ErrorKind::Network).outcome(Outcome::Unknown),
                        // A top-level `status: "err"` is Hyperliquid's explicit refusal.
                        Some(200..=299) if !e.uncertain => rejected(error, ErrorKind::Rejected),
                        Some(401) => rejected(error, ErrorKind::AuthInvalid),
                        Some(403) => rejected(error, ErrorKind::AuthPermission),
                        Some(429) => rejected(error, ErrorKind::RateLimited),
                        Some(400..=407 | 409..=499) => rejected(error, ErrorKind::Rejected),
                        _ => error.outcome(Outcome::Unknown),
                    };
                    if error.outcome == Some(Outcome::Rejected) {
                        self.release_client_ids(&request.effect, |_| true);
                    }
                    self.finish_trade(cx, Err(error));
                    return;
                }
            }
        };
        let valid_shape = match &request.effect {
            Effect::ScheduleCancel | Effect::SetReferrer => unreachable!(),
            Effect::Cancel(orders) => {
                kind == "cancel"
                    && statuses.len() == orders.len()
                    && statuses.iter().all(|s| {
                        matches!(s,Status::Text(t)if t=="success")
                            || matches!(s, Status::Error { .. })
                    })
            }
            Effect::Place(records) => {
                // A refused parent answers one error row for all its legs.
                kind == "order"
                    && (request.order_reply != OrderReply::Independent
                        || answers_match(&statuses, records))
                    && (statuses.len() == records.len()
                        || (request.order_reply != OrderReply::Independent
                            && matches!(statuses.as_slice(), [Status::Error { .. }])))
                    && (request.order_reply != OrderReply::Attached
                        || matches!(
                            statuses.first(),
                            Some(
                                Status::Resting { .. }
                                    | Status::Filled { .. }
                                    | Status::Error { .. }
                            )
                        ))
            }
            Effect::Modify { .. } => {
                kind == "order"
                    && matches!(
                        statuses.as_slice(),
                        [Status::Resting { .. } | Status::Filled { .. } | Status::Error { .. }]
                    )
            }
            Effect::Leverage { .. } => kind == "default" && statuses.is_empty(),
        };
        if !valid_shape {
            let _ =
                cx.http_write_unproven(&request.context, "Invalid Hyperliquid command response");
            self.restore_cancel(cx, &request.effect);
            self.mark_settings_uncertain(cx, &request.effect);
            self.schedule_orders(cx);
            self.finish_trade(cx, Err(unproven("Invalid Hyperliquid command response")));
            return;
        }
        if let Effect::Modify { .. } = &request.effect {
            self.modify_reply(cx, request, statuses);
            return;
        }
        let errors = statuses
            .iter()
            .filter_map(|status| match status {
                Status::Error { error } => Some(custody::refusal_text(error).into_owned()),
                _ => None,
            })
            .collect::<Vec<_>>();
        let accepted = statuses.iter().any(|status| match status {
            Status::Error { error } => {
                idempotent_cancel && kind == "cancel" && only_terminal_cancel(error)
            }
            _ => true,
        });
        let batch_error = if errors.is_empty()
            || (idempotent_cancel
                && request.effect.is_cancel()
                && errors.iter().all(|e| only_terminal_cancel(e)))
        {
            None
        } else {
            Some(
                VenueError::new(errors.join_with(", "))
                    .kind(ErrorKind::Rejected)
                    .outcome(if accepted {
                        Outcome::Unknown
                    } else {
                        Outcome::Rejected
                    }),
            )
        };
        if let Err(error) = self.report_trade_batch(
            cx,
            &request,
            &statuses,
            &errors.join_with(", "),
            idempotent_cancel,
        ) {
            self.finish_trade(cx, Err(error.venue_error()));
            return;
        }
        self.settle_write_rows(&request, &statuses, status);
        let full_position = request.order_reply == OrderReply::FullPosition;
        let placing_first = self.placing_stop_first() || self.placing_cover();
        // Independent rows have no parent, so a deferred row proves nothing.
        let independent = request.order_reply == OrderReply::Independent;
        let cancelled = request.effect.is_cancel();
        let mut missed = Vec::new();
        match request.effect {
            Effect::ScheduleCancel | Effect::SetReferrer | Effect::Modify { .. } => unreachable!(),
            Effect::Place(records) => {
                if statuses.is_empty() {
                    self.schedule_orders(cx);
                    self.finish_trade(cx, Err(unproven("Invalid response from Hyperliquid API")));
                    return;
                }
                // One unrecognised row must not drop its batch siblings' acknowledgements.
                let mut unrecognised = false;
                for (index, status) in statuses.into_iter().enumerate() {
                    let (id, resting) = match status {
                        Status::Error { .. } => continue,
                        Status::Resting { resting } => (Some(resting.oid.to_string()), true),
                        Status::Filled { filled } => {
                            if let Some(record) = records.get(index) {
                                notice_partial_fill(cx, &record.order, &filled);
                            }
                            if !self.spot
                                && let Some(record) = records.get(index)
                                && cx
                                    .store
                                    .market(&record.order.symbol)
                                    .is_some_and(|market| market.is_spot != Some(true))
                            {
                                self.schedule_position_refresh(cx, &record.order.symbol);
                            }
                            (Some(filled.oid.to_string()), false)
                        }
                        // Ruled: a rested full-position trigger has no oid, and [] reads as nothing
                        // placed; its cloid is the pending id, and the order read names it.
                        Status::Text(s) if s == "waitingForTrigger" && full_position => {
                            self.schedule_orders(cx);
                            let cloid = records
                                .get(index)
                                .and_then(|r| r.order.client_order_id.clone());
                            (cloid, false)
                        }
                        Status::Text(s)
                            if !independent
                                && (s == "waitingForTrigger" || s == "waitingForFill") =>
                        {
                            (None, false)
                        }
                        _ => {
                            unrecognised = true;
                            continue;
                        }
                    };
                    let Some(id) = id else {
                        self.schedule_orders(cx);
                        continue;
                    };
                    self.trading.active.as_mut().unwrap().ids.push(id.clone());
                    if let Some(mut record) = records.get(index).cloned() {
                        record.order.id = id.clone();
                        let live_id = cx.store.order(&id).map(|o| o.id.clone()).or_else(|| {
                            let cloid = record.order.client_order_id.as_ref()?;
                            cx.store
                                .orders()
                                .iter()
                                .find(|o| o.client_order_id.as_ref() == Some(cloid))
                                .map(|o| o.id.clone())
                        });
                        // A stream row can precede its ACK. Merge accepted parameters while
                        // retaining that row's newer fills, status and observation time.
                        if let Some(live_id) = live_id {
                            cx.store.update_order(&live_id, |live| {
                                if live.symbol == record.order.symbol
                                    && live.side == record.order.side
                                    && (live.client_order_id.is_none()
                                        || live.client_order_id == record.order.client_order_id)
                                {
                                    live.kind = record.order.kind;
                                    live.price = record.order.price;
                                    live.reduce_only = record.order.reduce_only;
                                    live.client_order_id = record.order.client_order_id.clone();
                                    live.time_in_force = record.order.time_in_force;
                                }
                            });
                            record.order.id = live_id;
                        }
                        if let Some(cloid) = &record.order.client_order_id
                            && !self.account.suppressed.contains_key(&record.order.id)
                        {
                            self.account.records.insert(cloid.clone(), record.clone());
                        }
                        if self.spot {
                            self.apply_spot_ack_fills(&mut record.order);
                        }
                        if resting {
                            self.acknowledge_order_write(cx, &record.order.symbol);
                            if !record.order.symbol.contains('|') {
                                record.order.status = OrderStatus::Open;
                            }
                        }
                        // A stop placed first must be shown by a list, not by its own answer.
                        if resting
                            && !placing_first
                            && (!self.spot || record.order.remaining > 0.0)
                            && cx.store.order(&id).is_none()
                            && !self.account.suppressed.contains_key(&id)
                        {
                            cx.store.upsert_order(record.order.clone());
                        }
                        if record.order.symbol.contains('|') {
                            self.account.pending.insert(id.clone(), record);
                            self.trading.expected.insert(id);
                            if self.trading.retry.is_none() {
                                self.trading.retry_step = 0;
                                self.trading.retry = Some(cx.set_timer(300.0));
                            }
                        }
                    }
                }
                if unrecognised {
                    self.schedule_orders(cx);
                    self.finish_trade(cx, Err(unproven("Unknown Hyperliquid order status")));
                    return;
                }
            }
            Effect::Cancel(orders) => {
                let plain = self.trading.active.as_ref().is_some_and(Job::plain_cancel);
                for (row, (o, status)) in orders.into_iter().zip(statuses).enumerate() {
                    if let Status::Error { error } = &status
                        && !(idempotent_cancel && only_terminal_cancel(error))
                    {
                        restore_cancel_status(cx, &o);
                        continue;
                    }
                    if matches!(status, Status::Text(_))
                        && let Some(job) = self.trading.active.as_mut()
                        && let Some(cover) = job.cover.as_mut()
                    {
                        cover.note_cancelled(&o);
                    }
                    if matches!(status, Status::Error { .. })
                        && let Some(job) = self.trading.active.as_mut()
                    {
                        job.cancel_missed = true;
                        if plain {
                            missed.push((row, o.clone()));
                        } else if let Some(cover) = job.cover.as_mut() {
                            cover.note_gone();
                        }
                    }
                    self.acknowledge_order_write(cx, &o.symbol);
                    self.account.suppressed.insert(o.id.clone(), cx.now);
                    cx.store.remove_orders(&[&o.id]);
                    self.account
                        .preplacements
                        .retain(|p| p.order.symbol != o.symbol || p.order.side != o.side);
                    self.account.pending.remove(&o.id);
                }
            }
            Effect::Leverage {
                symbol,
                leverage,
                isolated,
                ..
            } => {
                self.settings_reconciled(&symbol);
                self.acknowledge_settings(cx, &symbol);
                let margin = if isolated {
                    MarginType::Isolated
                } else {
                    MarginType::Cross
                };
                cx.store.update_setting(&symbol, |s| {
                    s.leverage = leverage;
                    s.margin_type = Some(margin);
                });
                cx.store.update_positions(|p| {
                    if p.symbol == symbol {
                        p.leverage = leverage;
                        p.margin_type = Some(margin);
                    }
                });
                // Frame-fed: hold the confirmed rails until the source re-reads them.
                cx.hold_setting(SettingKey::Leverage(symbol.clone()));
                cx.hold_setting(SettingKey::MarginType(symbol.clone()));
            }
        }
        if self
            .trading
            .active
            .as_ref()
            .is_some_and(|job| job.listed_only && job.cancel_missed && !job.effective)
        {
            self.schedule_orders(cx);
            let error = not_sent(format!("Hyperliquid amendment not sent: {SOURCE_ENDED}"))
                .kind(ErrorKind::Rejected);
            self.finish_trade(cx, Err(error));
            return;
        }
        if let Some(job) = self.trading.active.as_mut()
            && (batch_error.is_none() || accepted)
        {
            job.effective = true;
        }
        if let Some(error) = batch_error {
            self.schedule_orders(cx);
            self.finish_trade(cx, Err(error));
            return;
        }
        if self.spot {
            self.refresh_account(cx);
        }
        if cancelled
            && (self.read_final_fills(cx, &request.context, None)
                || self.cover_cancelled(cx, &request.context))
        {
            return;
        }
        if self.check_gone_cancels(cx, &request.context, missed) {
            return;
        }
        self.pump_trades(cx);
    }
    pub(crate) fn amend_source_filled(&mut self, id: &str) {
        for job in self.trading.jobs_mut() {
            if job.amend_source.as_deref() == Some(id) {
                job.amend_filled = true;
            }
        }
    }
    /// After a failed answer: a frame-fed page trusts a proven refusal, since it reads nothing back.
    fn settings_answered(&mut self, cx: &mut Cx<'_, Pending>, effect: &Effect) {
        let refused = self.trading.active.as_ref().is_some_and(|job| {
            job.journal.row_outcomes().last().is_some_and(|row| {
                matches!(
                    row.result,
                    safe_cex_engine::write_plan::ElementResult::NotSent { .. }
                )
            })
        });
        match effect {
            Effect::Leverage { symbol, before, .. } if refused && cx.frame_fed() => {
                self.setting_refused(symbol, *before);
            }
            // Its re-read is only a check: the change had no effect, so no order is refused.
            Effect::Leverage { symbol, margin, .. } if refused => {
                self.setting_sent(symbol, *margin);
                self.reread_setting(cx, symbol);
            }
            _ => self.mark_settings_uncertain(cx, effect),
        }
    }
    fn mark_settings_uncertain(&mut self, cx: &mut Cx<'_, Pending>, effect: &Effect) {
        let Effect::Leverage { symbol, margin, .. } = effect else {
            return;
        };
        self.setting_sent(symbol, *margin);
        self.trading.setting_lost = Some(symbol.clone());
        self.reread_setting(cx, symbol);
    }
    pub(crate) fn reconcile_settings(&mut self, cx: &mut Cx<'_, Pending>) {
        for symbol in self
            .trading
            .uncertain_settings
            .keys()
            .cloned()
            .collect::<Vec<_>>()
        {
            self.refresh_uncertain_settings(cx, &symbol);
        }
    }
    pub(crate) fn settings_reconciled(&mut self, symbol: &str) {
        self.trading.uncertain_settings.remove(symbol);
    }
    pub(crate) fn settings_uncertain(&self, symbol: &str) -> bool {
        self.trading.uncertain_settings.contains_key(symbol)
    }
    /// A caller client ID is held by a stored order, or by the record of a placement that
    /// may be live unstored (Unknown, or an oid-less full-position trigger) until a terminal
    /// frame, a proven refusal or the record's expiry releases it (TEAL-48).
    fn client_id_held(&self, cx: &Cx<'_, Pending>, id: &str) -> bool {
        self.account
            .records
            .get(id)
            .is_some_and(|record| cx.now - record.at < crate::account::RECORD_TTL_MS)
            || cx
                .store
                .orders()
                .iter()
                .any(|o| o.client_order_id.as_deref() == Some(id))
    }
    /// The order a cancel names. The engine has already swapped a listed row's cloid for its
    /// oid, so a cloid seen here matched no single row.
    fn cancel_target<'s>(&self, cx: &'s Cx<'_, Pending>, id: &str) -> Result<&'s Order, String> {
        cx.store
            .order(id)
            .or_else(|| cx.store.lost_order(id))
            .ok_or_else(|| {
                self.unmatched_client_id(cx, id, "cancelled")
                    .unwrap_or_else(|| unreconciled_cancel(cx.store, id))
            })
    }
    fn names_unlisted_grid_order(&self, cx: &Cx<'_, Pending>, id: &str) -> bool {
        let same = |order: &Order| order.client_order_id.as_deref() == Some(id);
        valid_cloid(id)
            && id.starts_with(safe_cex_engine::client_order_id::GRID_MARKER)
            && !cx.store.orders().iter().any(same)
    }
    /// Why a cloid names no single open order, when the account can tell (TEAL-1121).
    fn unmatched_client_id(&self, cx: &Cx<'_, Pending>, id: &str, done: &str) -> Option<String> {
        if !valid_cloid(id) {
            return None;
        }
        // HL keeps no cloid unique, so two rows cannot say which one is meant.
        let shared = |o: &Order| o.client_order_id.as_deref() == Some(id);
        if cx.store.orders().iter().any(shared) {
            return Some(format!(
                "More than one open order has the client ID {id}, so none was {done}. Use the order in Open Orders."
            ));
        }
        (cx.store.loaded().orders && self.client_id_held(cx, id)).then(|| {
            format!(
                "Hyperliquid hasn’t listed order {id} yet, so it can’t be matched and wasn’t {done}. Try again in a moment."
            )
        })
    }
    /// A refused placement never rested, so its record no longer holds its cloid.
    fn release_client_ids(&mut self, effect: &Effect, refused: impl Fn(usize) -> bool) {
        let Effect::Place(records) = effect else {
            return;
        };
        for (row, record) in records.iter().enumerate() {
            if let Some(cloid) = &record.order.client_order_id
                && refused(row)
            {
                self.account.records.remove(cloid);
            }
        }
    }
    fn restore_cancel(&mut self, cx: &mut Cx<'_, Pending>, effect: &Effect) {
        // A frame for the unchanged order must not adopt the modify's price or tif.
        if let Effect::Modify {
            record, previous, ..
        } = effect
            && let Some(cloid) = &record.order.client_order_id
        {
            match previous {
                Some(previous) => {
                    self.account
                        .records
                        .insert(cloid.clone(), (**previous).clone());
                }
                None => {
                    self.account.records.remove(cloid);
                }
            }
        }
        if let Effect::Cancel(orders) = effect {
            for o in orders {
                restore_cancel_status(cx, o);
            }
        }
    }
    fn finish_trade(&mut self, cx: &mut Cx<'_, Pending>, result: Result<(), VenueError>) {
        self.finish_trade_with_reporter(cx, result, UnknownReporter::Venue);
    }

    fn finish_trade_with_reporter(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        result: Result<(), VenueError>,
        reporter: UnknownReporter,
    ) {
        if let Some((timer, _)) = self.trading.amend_wait.take() {
            cx.clear_timer(timer);
        }
        if let Some((timer, _, _)) = self.trading.amend_retry.take() {
            cx.clear_timer(timer);
        }
        self.trading.inflight = false;
        self.trading.last_write = cx.now;
        if let Err(error) = &result
            && let Some(job) = self.trading.active.as_mut()
        {
            job.journal.record_failure(error.clone());
        }
        let result = match result {
            Err(error) if self.cut_failed(cx, error.clone()) => Ok(()),
            Err(error) => match self
                .cover_failed(cx, error)
                .and_then(|error| self.protective_trade_failure(cx, error))
            {
                Some(error) => Err(error),
                None => return,
            },
            other => other,
        };
        if let Some(mut job) = self.trading.active.take() {
            if let Some(timer) = self.trading.builder_wait.take() {
                cx.clear_timer(timer);
            }
            let result = if result.is_ok() {
                job.protection
                    .as_ref()
                    .and_then(|p| p.restored_error())
                    .map_or(result, Err)
            } else {
                result
            };
            // An admitted entry modify that HL accepted kept its children; a lost or
            // unproven one cannot say what happened to them, as a write after a cancel cannot.
            let kept_children = job.linked_entry && result.is_ok();
            let unknown_entry = job.linked_entry
                && result
                    .as_ref()
                    .is_err_and(|error| error.outcome == Some(Outcome::Unknown));
            let result = if (job.effective || unknown_entry)
                && !kept_children
                && job
                    .amend_source
                    .as_ref()
                    .is_some_and(|id| self.account.native_linked_orders.contains(id))
            {
                // A definite refusal after the cancel keeps its reason and its "declined" note.
                let refused = job.ids.is_empty()
                    && result.as_ref().is_err_and(|error| {
                        error.outcome == Some(Outcome::Rejected)
                            && error.kind != Some(ErrorKind::RateLimited)
                    });
                let message = if job.ids.is_empty() {
                    if refused
                        || job.journal.row_outcomes().last().is_some_and(|row| {
                            matches!(
                                row.result,
                                safe_cex_engine::write_plan::ElementResult::NotSent { .. }
                            )
                        })
                    {
                        format!(
                            "{} Attached protection could not be confirmed. Check open orders and TP/SL.",
                            result
                                .as_ref()
                                .err()
                                .map_or("Replacement was not placed.", |error| error
                                    .message
                                    .as_str())
                        )
                    } else {
                        LINKED_UNKNOWN_TEXT.into()
                    }
                } else if result.as_ref().is_err_and(|error| {
                    error.protection == Some(safe_cex_engine::error::Protection::Restored)
                }) {
                    "Order placed after the requested change was declined. Attached protection could not be confirmed; check TP/SL.".into()
                } else {
                    "Order replaced. Attached protection could not be confirmed; check TP/SL."
                        .into()
                };
                let mut error = result.err().unwrap_or_else(|| unproven(&message));
                if !refused {
                    error.outcome = Some(Outcome::Unknown);
                }
                error.protection = None;
                error.presents = true;
                error.message = message;
                Err(error)
            } else {
                result
            };
            if let Err(mut error) = result {
                error = error.partial_ids(&job.ids);
                let unknown = error.outcome != Some(Outcome::Rejected)
                    || error.kind == Some(ErrorKind::RateLimited);
                if job.effective
                    && error.protection.is_none()
                    && job.ids.is_empty()
                    && let Some((symbol, side, kind)) = &job.replacing_stop
                {
                    let text = if job.cancel_missed {
                        safe_cex_engine::error::stop_closed_text
                    } else {
                        safe_cex_engine::error::stop_gone_text
                    };
                    job.stop_note = Some(text(symbol, *side, *kind, unknown));
                }
                if job.effective
                    && job.ids.is_empty()
                    && !job.amend_filled
                    && let Some(symbol) = &job.replacing_order
                {
                    let text = if job.cancel_missed {
                        safe_cex_engine::error::order_closed_text
                    } else {
                        safe_cex_engine::error::order_gone_text
                    };
                    job.stop_note = Some(text(symbol, unknown));
                }
                if (job.effective || !job.ids.is_empty())
                    && matches!(error.outcome, Some(Outcome::Rejected | Outcome::NotSent))
                {
                    error.outcome = Some(Outcome::Unknown);
                }
                self.finish_trade_owner(cx, &job, Err(error), reporter);
                self.pump_trades(cx);
                return;
            }
            let data = if let Some(result) = job.result {
                serde_json::to_string(result).unwrap()
            } else if job.cover.as_ref().is_some_and(|cover| !cover.keeps()) {
                // A cancel answers no order IDs; the notice names the stop it placed.
                "[]".into()
            } else if let Some(client_order_id) = job.replacement.as_ref() {
                #[derive(Serialize)]
                #[serde(rename_all = "camelCase")]
                struct Replacement {
                    order_ids: Vec<String>,
                    client_order_id: String,
                }
                serde_json::to_string(&Replacement {
                    order_ids: job.ids.clone(),
                    client_order_id: client_order_id.clone(),
                })
                .unwrap()
            } else {
                serde_json::to_string(&job.ids).unwrap()
            };
            self.finish_trade_owner(cx, &job, Ok(data), reporter);
        }
        self.pump_trades(cx);
    }
    fn expire_amend(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.cover_reading() {
            self.cover_unread(cx);
            return;
        }
        if self
            .trading
            .active
            .as_ref()
            .is_some_and(Job::reading_final_fills)
        {
            self.final_fills_unread(cx);
            return;
        }
        let message = if let Some(Step::Modify { source, .. }) = self
            .trading
            .active
            .as_ref()
            .filter(|job| job.amend_quote_read)
            .and_then(|job| job.steps.front())
        {
            modify::unchanged(&source.symbol, modify::QUOTE_UNAVAILABLE)
        } else if self
            .trading
            .active
            .as_ref()
            .is_some_and(|job| job.amend_mark_read)
        {
            protective::STALE_MARK.into()
        } else {
            "Hyperliquid amendment not sent: the order read did not answer".into()
        };
        self.finish_trade(cx, Err(not_sent(message).kind(ErrorKind::Timeout)));
    }
    /// The entry-link proof `id`'s amend still needs: a sized TP/SL, unread. Frames never carry it;
    /// elsewhere only an entry that waits in the same coin could hold it.
    pub(crate) fn amend_entry_link_unread(&self, cx: &Cx<'_, Pending>, id: &str) -> bool {
        // Once its reads are out they are waited for, whatever the entry does meanwhile.
        let asked = (self.trading.active.as_ref()).is_some_and(|job| job.leg_reads.is_some());
        (cx.frame_fed() || asked || self.may_wait(cx, id))
            && self
                .trading
                .active
                .as_ref()
                .is_some_and(|job| job.entry_link.is_none())
            && cx.store.order(id).is_some_and(|order| {
                matches!(order.kind, OrderType::StopLoss | OrderType::TakeProfit)
                    && order.amount > 0.
            })
    }
    /// Which of the two reads of a TP/SL that may wait for an entry must go out now: its own status and
    /// the open orders. Together, so a stop's move waits no longer than for one; a retry sends only
    /// the one that failed.
    pub(crate) fn ask_leg_reads(&mut self) -> (bool, bool) {
        let Some(job) = self.trading.active.as_mut() else {
            return (false, false);
        };
        let reads = job.leg_reads.get_or_insert_default();
        let status = reads.status.is_none() && !std::mem::replace(&mut reads.status_out, true);
        let list = !std::mem::replace(&mut reads.list_out, true);
        (status, list)
    }
    /// Keeps the status until the open orders say whether the TP/SL waits: on the status alone a waiting
    /// stop would be cancelled and a working one placed. `false` when nothing is waited for.
    pub(crate) fn hold_leg_status(&mut self, raw: &str) -> bool {
        let Some(job) = self.trading.active.as_mut() else {
            return false;
        };
        let (Some(reads), None) = (job.leg_reads.as_mut(), job.entry_link) else {
            return false;
        };
        reads.status_out = false;
        reads.status = Some(raw.to_owned());
        true
    }
    /// The open orders are in: the status held for them, or `Some(None)` while it is still to come.
    pub(crate) fn take_leg_status(&mut self) -> Option<Option<String>> {
        let reads = self.trading.active.as_mut()?.leg_reads.as_mut()?;
        Some(reads.status.take())
    }
    pub(crate) fn leg_read_failed(&mut self, list: bool) {
        let job = self.trading.active.as_mut();
        if let Some(reads) = job.and_then(|job| job.leg_reads.as_mut()) {
            match list {
                true => reads.list_out = false,
                false => reads.status_out = false,
            }
        }
    }
    fn may_wait(&self, cx: &Cx<'_, Pending>, id: &str) -> bool {
        let known = self.account.entry_of_leg.contains_key(id);
        !known
            && cx.store.order(id).is_some_and(|leg| {
                cx.store.orders().iter().any(|order| {
                    order.symbol == leg.symbol
                        && order.side != leg.side
                        && order.kind == OrderType::Limit
                        && !order.reduce_only
                        && order.status == OrderStatus::Open
                })
            })
    }
    pub(crate) fn set_amend_entry_link(&mut self, linked: bool) {
        if let Some(job) = self.trading.active.as_mut() {
            job.entry_link = Some(linked);
        }
    }
    pub(crate) fn amend_entry_link(&self) -> Option<bool> {
        self.trading.active.as_ref()?.entry_link
    }
    pub(crate) fn amend_read_current(&mut self, id: &str, amend: AmendRead) -> bool {
        self.trading.bring_amend(amend);
        self.trading.active.as_ref().is_some_and(|job| {
            // A cancel's own reads name no single order.
            (job.amend_source.as_deref() == Some(id)
                || (id.is_empty() && job.cover.as_ref().is_some_and(|cover| cover.is_reading())))
                && job.amend_owner() == Some(amend)
                && self
                    .trading
                    .amend_wait
                    .is_some_and(|(_, current)| current == amend)
        })
    }
    pub(crate) fn amend_read_pending(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        id: &str,
        amend: AmendRead,
    ) -> bool {
        if !self.amend_read_current(id, amend) {
            return false;
        }
        if !before_amend_deadline(cx.now, amend.deadline) {
            self.expire_amend(cx);
            return false;
        }
        true
    }
    /// `orderStatus` can answer `unknownOid` for seconds about an order that is still resting
    /// (TEAL-1129), so the open orders say what became of it. Nothing has been sent.
    pub(crate) fn amend_source_unknown(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        id: &str,
        amend: AmendRead,
    ) {
        self.trading.amend_unknowns += 1;
        let symbol = self.amend_original().map(|order| order.symbol.clone());
        let id = id.to_owned();
        let request = crate::account::Request::AmendOpen { id, amend };
        self.read_amend_orders(cx, symbol.as_deref(), request);
    }
    /// The amended order's own open row sizes and proves the amend as `orderStatus` would have.
    pub(crate) fn amend_source_relisted(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        id: &str,
        amend: AmendRead,
        rows: &[crate::wire::OrderRow<'_>],
    ) {
        // An entry elsewhere in the list may hold this order as its leg.
        rows.iter().for_each(|row| self.observe_order_links(row));
        let listed = rows.iter().find(|row| row.oid.to_string() == id);
        let found = match listed {
            Some(row) => Ok(Some(row)),
            None => self.follow_amend_source(cx, rows),
        };
        match found {
            Ok(Some(row)) => {
                let id = row.oid.to_string();
                if let Some(job) = self.trading.active.as_mut() {
                    job.listed_only = true;
                }
                // This row also proves what a plain limit has filled (TEAL-1185).
                self.set_amend_fills(Some((row.orig_sz, row.sz)));
                let captured = self.capture_protective_source(cx, &id, row);
                let read = captured.map(|()| ("open", row.orig_sz, row.sz));
                self.amend_source_read(cx, &id, amend, read);
            }
            Ok(None) if self.trading.amend_unknowns < 2 => {
                let timer = cx.set_timer(UNLISTED_RETRY_MS);
                self.trading.amend_retry = Some((timer, id.to_owned(), amend));
            }
            Ok(None) => self.amend_source_read(cx, id, amend, Err(SOURCE_ENDED.to_owned())),
            Err(error) => self.amend_source_read(cx, id, amend, Err(error.to_owned())),
        }
    }
    /// The amended order as the caller's command found it.
    fn amend_original(&self) -> Option<&Order> {
        self.trading
            .active
            .as_ref()?
            .steps
            .iter()
            .find_map(|step| match step {
                Step::Cancel(orders) => orders.first(),
                Step::Modify { source, .. } => Some(&**source),
                _ => None,
            })
    }
    /// Another session's edit rests the same order under a new oid with its cloid: the one
    /// listed row that still is that order takes the amend's place.
    fn follow_amend_source<'r, 'a>(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        rows: &'r [crate::wire::OrderRow<'a>],
    ) -> Result<Option<&'r crate::wire::OrderRow<'a>>, &'static str> {
        const CHANGED: &str = "the order was changed elsewhere, so it wasn’t changed again. Check it in Open Orders and try again";
        let Some(old) = self.amend_original().cloned() else {
            return Ok(None);
        };
        let cloid = old.client_order_id.as_deref().filter(|c| valid_cloid(c));
        let mut same = rows
            .iter()
            .filter(|row| cloid.is_some() && row.cloid.as_deref() == cloid);
        let Some(row) = same.next() else {
            return Ok(None);
        };
        if same.next().is_some() {
            return Err(CHANGED);
        }
        let new = self.map_order(cx, row).ok_or(CHANGED)?;
        let job = self.trading.active.as_mut().ok_or(CHANGED)?;
        let wanted = job.steps.iter().find_map(|step| match step {
            Step::Place(opts) => Some(opts.price),
            Step::Modify { opts, .. } => Some(opts.price),
            _ => None,
        });
        // A size-only edit carries the old price, which must not undo the other session's.
        let repriced = new.price != old.price && wanted == Some(Some(old.price));
        // A new total counted the old order's fills, which the new row does not carry.
        let resized = job.amend_total.is_some() && new.amount != old.amount;
        if (new.symbol != old.symbol)
            || new.side != old.side
            || new.kind != old.kind
            || new.reduce_only != old.reduce_only
            || (new.amount == 0.) != (old.amount == 0.)
            || repriced
            || resized
            || self.account.suppressed.contains_key(&new.id)
        {
            return Err(CHANGED);
        }
        cx.store.remove_orders(&[&old.id]);
        cx.store.upsert_order(new.clone());
        job.amend_source = Some(new.id.clone());
        for step in &mut job.steps {
            match step {
                Step::Cancel(orders) => *orders = vec![new.clone()],
                Step::Modify { source, .. } => **source = new.clone(),
                _ => {}
            }
        }
        Ok(Some(row))
    }
    /// The fresh read an amend waits on, or its failure: nothing has been canceled yet.
    pub(crate) fn amend_source_read(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        id: &str,
        amend: AmendRead,
        read: Result<(&str, f64, f64), String>,
    ) {
        if !self.amend_read_pending(cx, id, amend) {
            return;
        }
        let spot_account = self.spot;
        // A job popped inside another's callback cannot open a read until it returns.
        if read.is_err() && std::mem::take(&mut self.trading.amend_issuing) {
            self.trading.amend_retry = Some((cx.set_timer(1.0), id.to_owned(), amend));
            return;
        }
        // A 429 clears soon; the read bound still ends the wait.
        if read.as_ref().is_err_and(|error| error.contains("HTTP 429")) {
            self.trading.amend_retry = Some((cx.set_timer(AMEND_RETRY_MS), id.to_owned(), amend));
            return;
        }
        if let Ok(("open" | "triggered", total, left)) = read
            && self.list_amend_source(cx, id, amend, (total, left))
        {
            return;
        }
        if let Some((timer, _)) = self.trading.amend_wait.take() {
            cx.clear_timer(timer);
        }
        let job = self.trading.active.as_mut().unwrap();
        let sized = read.and_then(|(status, total, left)| {
            if !matches!(status, "open" | "triggered") {
                return Err(format!("Hyperliquid order is already {status}"));
            }
            // HL's status keeps an open order's placement size: the listing says what is left.
            let left = if job.fills.is_some() {
                let listed = job.listed_fill(total).ok_or(partial_fill::FILL_UNKNOWN)?;
                let stored = cx.store.order(id).map_or(0., |order| order.filled);
                total - listed.max(stored.min(total))
            } else {
                left
            };
            if total > 0. && left <= 0. { return Err("Hyperliquid amendment source was filled; order unchanged".into()); }
            let filled = (total - left).max(0.0);
            if job.linked_entry && filled > 0. {
                return Err(protective::LINKED_ENTRY.into());
            }
            let source = cx.store.order(id).ok_or(SOURCE_ENDED)?;
            let (reduce_only, old_price) = (source.reduce_only, source.price);
            let Some(opts) = job.steps.iter_mut().find_map(|step| match step {
                Step::Place(opts) => Some(opts),
                Step::Modify { source, opts } => {
                    source.reduce_only = reduce_only;
                    Some(&mut **opts)
                },
                _ => None,
            }) else {
                return Err("Hyperliquid amendment has no replacement".into());
            };
            opts.reduce_only = Some(reduce_only);
            // A full-position stop has no size to carry.
            if total > 0.0 {
                opts.amount = match job.amend_total {
                    Some(amended) => num::left_of_total(amended, filled)?,
                    None => left,
                };
            }
            if job.fills.is_some() {
                let market = cx.store.market(&opts.symbol).ok_or("Market not found")?;
                opts.amount = safe_cex_engine::cover::lot_floor(opts.amount, market.precision.amount);
                if opts.amount <= 0. {
                    return Err("Hyperliquid replacement remainder is below the lot minimum; the order was not changed".into());
                }
            }
            let (remaining, value, min) = amend_value(cx, opts, spot_account)?;
            if opts.amount > 0. && (remaining < min || remaining <= 0.) {
                return Err("Hyperliquid replacement remainder is below the lot minimum; the order was not changed".into());
            }
            let trigger = matches!(opts.kind, OrderType::StopLoss | OrderType::TakeProfit);
            // A trigger that is not reduce-only is a stop entry, held to the minimum as when placed.
            let too_small = if trigger {
                small_order::worth_too_little(cx.store, opts).is_some()
            } else {
                opts.amount > 0. && value < MIN_ORDER_VALUE
            };
            if trigger && opts.reduce_only == Some(true) {
                if let Some(small) = small_stop::small_move(cx.store, opts, (old_price, left)) {
                    return Err(small.refusal("the old one was kept"));
                }
            } else if too_small {
                return Err(format!("Hyperliquid would refuse the replacement: {} left is worth under ${MIN_ORDER_VALUE}; the order was not changed", opts.amount));
            }
            job.count_fills(filled);
            Ok((total, filled, left))
        });
        match sized {
            Ok((total, filled, left)) => {
                cx.store.update_order(id, |order| {
                    order.amount = total;
                    order.filled = filled;
                    order.remaining = left;
                });
                if let Some(symbol) = self.protective_mark_unfresh(cx, amend.deadline) {
                    // Still parked under the same owner and bound as the sizing read.
                    self.trading.active.as_mut().unwrap().amend_mark_read = true;
                    self.trading.amend_wait = Some((cx.set_timer(amend.deadline - cx.now), amend));
                    self.read_amend_mark(cx, id, amend, &symbol);
                    return;
                }
                if self.read_missing_amend_quote(cx, id, amend) {
                    return;
                }
                self.release_trade_builder(cx);
            }
            Err(error)
                if [protective::LINKED_LEG, protective::LINKED_ENTRY].contains(&error.as_str()) =>
            {
                let error = safe_cex_engine::protective_amend::refused(Some(error));
                self.finish_trade(cx, Err(error));
            }
            Err(error) => {
                let ended = error == SOURCE_ENDED;
                let mut error = match error.starts_with(protective::NOT_MOVED) {
                    true => not_sent(error),
                    false => not_sent(format!("Hyperliquid amendment not sent: {error}")),
                };
                if ended {
                    error = error.kind(ErrorKind::Rejected);
                }
                self.finish_trade(cx, Err(error));
            }
        }
    }
    /// The on-demand mark a protective amend waits on; nothing has been canceled yet.
    pub(crate) fn amend_mark_answered(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        id: &str,
        amend: AmendRead,
        symbol: &str,
        read: Result<(f64, f64), String>,
    ) {
        if !self.amend_read_pending(cx, id, amend) {
            return;
        }
        // A 429 clears soon; the read bound still ends the wait.
        if read.as_ref().is_err_and(|error| error.contains("HTTP 429")) {
            self.trading.amend_retry = Some((cx.set_timer(AMEND_RETRY_MS), id.to_owned(), amend));
            return;
        }
        if let Some((timer, _)) = self.trading.amend_wait.take() {
            cx.clear_timer(timer);
        }
        let mark = read.ok().filter(|(mark, _)| mark.is_finite() && *mark > 0.);
        match mark {
            Some((mark, issued_at)) => {
                protective::apply_read_mark(cx, symbol, mark, issued_at);
                self.release_trade_builder(cx);
            }
            None => self.finish_trade(cx, Err(not_sent(protective::STALE_MARK))),
        }
    }
    pub(crate) fn trade_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) {
        self.clear_retired_intent_timers(cx);
        if self.beside_timer(cx, timer) {
            return;
        }
        if self.setting_read_timer(cx, timer) {
            return;
        }
        self.trading.bring_timer(timer);
        if self.expire_trade_intent(cx, timer) {
            return;
        }
        self.look_for_new_stop(cx, timer);
        self.look_for_cover(cx, timer);
        if self.gone_check_timer(cx, timer) {
            return;
        }
        if self
            .trading
            .amend_retry
            .as_ref()
            .is_some_and(|(t, _, _)| *t == timer)
            && let Some((_, id, amend)) = self.trading.amend_retry.take()
        {
            match self.protective_mark_reading() {
                _ if self.cover_reading() => self.read_cover_again(cx),
                _ if self
                    .trading
                    .active
                    .as_ref()
                    .is_some_and(Job::reading_final_fills) =>
                {
                    self.read_amend_final(cx, &id, amend)
                }
                Some(symbol) => self.read_amend_mark(cx, &id, amend, &symbol),
                None => self.read_amend_source(cx, &id, amend),
            }
        }
        if let Some((current, amend)) = self.trading.amend_wait
            && current == timer
            && self
                .trading
                .active
                .as_ref()
                .is_some_and(|job| job.amend_owner() == Some(amend))
        {
            self.expire_amend(cx);
        }
        if self.trading.builder_wait == Some(timer) {
            self.trading.builder_wait = None;
            if let Some(job) = self.trading.active.as_mut() {
                job.builder_read = ApprovalRead::Answered;
            }
            self.release_trade_builder(cx);
        }
        if self.trading.retry == Some(timer) {
            self.trading.retry = None;
            self.trading.expected.retain(|id| {
                cx.store
                    .order(id)
                    .is_none_or(|o| o.status != OrderStatus::Open)
            });
            if !self.trading.expected.is_empty() {
                self.refresh_orders(cx);
                self.trading.retry_step += 1;
                if let Some(delay) =
                    [300.0, 700.0, 1500.0, 3000.0, 5000.0].get(self.trading.retry_step)
                {
                    self.trading.retry = Some(cx.set_timer(*delay));
                } else {
                    self.trading.expected.clear();
                }
            }
        }
    }
}
impl Job {
    /// The next write is the one that gives up the amend source (its cancel or modify).
    fn releases_source(&self) -> bool {
        self.stop_move.is_none()
            && matches!(
                self.steps.front(),
                Some(Step::Cancel(_) | Step::Modify { .. })
            )
    }
    fn amend_owner(&self) -> Option<AmendRead> {
        Some(AmendRead {
            owner: self.custody.as_ref()?.owner(),
            deadline: self.amend_deadline?,
        })
    }
}

fn before_amend_deadline(now: f64, deadline: f64) -> bool {
    now.is_finite() && deadline.is_finite() && now < deadline
}
impl Request {
    pub(crate) fn check_cancel_deadline(
        &self,
        now: f64,
    ) -> Result<(), safe_cex_engine::request_context::Error> {
        if self
            .cancel_deadline
            .is_some_and(|deadline| !before_amend_deadline(now, deadline))
        {
            Err(safe_cex_engine::request_context::Error::TimedOut)
        } else {
            Ok(())
        }
    }
}

struct ReplyError {
    message: String,
    uncertain: bool,
}
impl ReplyError {
    fn uncertain(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            uncertain: true,
        }
    }
}
/// The account has used up its requests. Each write that arrives after its expiry would cost five.
#[cfg(not(target_arch = "wasm32"))]
fn note_requests_refused(
    cx: &mut Cx<'_, Pending>,
    parsed: &Result<(String, Vec<Status>), ReplyError>,
) {
    let refused = |text: &str| text.starts_with(custody::REQUESTS_USED_UP);
    let refused = match parsed {
        Ok((_, statuses)) => statuses
            .iter()
            .any(|status| matches!(status, Status::Error { error } if refused(error))),
        Err(error) => refused(&error.message),
    };
    if refused {
        cx.store.exchange_time.requests_refused_at = Some(cx.now);
    }
}
fn parse_reply(raw: &str) -> Result<(String, Vec<Status>), ReplyError> {
    let reply = serde_json::from_str::<Reply>(raw)
        .map_err(|_| ReplyError::uncertain("Invalid response from Hyperliquid API"))?;
    if reply.status == "err" {
        let message = serde_json::from_str::<String>(reply.response.get())
            .map_err(|_| ReplyError::uncertain("Invalid Hyperliquid rejection response"))?;
        return Err(ReplyError {
            message,
            uncertain: false,
        });
    }
    if reply.status != "ok" {
        return Err(ReplyError::uncertain("Invalid Hyperliquid response status"));
    }
    let data = serde_json::from_str::<ReplyData>(reply.response.get())
        .map_err(|_| ReplyError::uncertain("Invalid Hyperliquid response data"))?;
    Ok((
        data.r#type,
        data.data.map_or_else(Vec::new, |data| data.statuses),
    ))
}
/// Only listed rows were marked Canceling. A kept Creating/Updating copy is not
/// terminal evidence; restoring it through Store::update_order would discard it.
fn restore_cancel_status(cx: &mut Cx<'_, Pending>, order: &Order) {
    if cx.store.order(&order.id).is_some() {
        cx.store.update_order(&order.id, |live| {
            if live.status == OrderStatus::Canceling {
                live.status = order.status;
            }
        });
    }
}

/// The client ID that names this order alone. With two open orders of one client ID Hyperliquid
/// ends the newer, so those go by order ID. Algos supply their own IDs and HL returns only the ID,
/// so one made here and one given to us are treated alike.
fn cancel_cloid(cx: &Cx<'_, Pending>, order: &Order) -> Option<String> {
    // Only `names_unlisted_grid_order` gives a cancel an order whose ID is a client ID.
    if valid_cloid(&order.id) {
        return Some(order.id.clone());
    }
    let cloid = (order.client_order_id.as_deref()).filter(|id| valid_cloid(id))?;
    let other =
        |open: &Order| open.id != order.id && open.client_order_id.as_deref() == Some(cloid);
    let mut known = cx.store.orders().iter().chain(cx.store.lost_orders());
    (!known.any(other)).then(|| cloid.to_owned())
}

/// Why a cancel of `id` with no row or kept copy is refused unsent.
fn unreconciled_cancel(store: &safe_cex_engine::Store, id: &str) -> String {
    if store.loaded().orders {
        format!(
            "Order {id} isn’t among your open orders, so it wasn’t cancelled. Check Open Orders."
        )
    } else {
        format!(
            "Open orders are still loading, so order {id} wasn’t cancelled. Try again in a moment."
        )
    }
}
fn only_terminal_cancel(error: &str) -> bool {
    let prefix = "Order was never placed, already canceled, or filled";
    error.strip_prefix(prefix).is_some_and(|s| {
        s.trim_start_matches('.').trim().is_empty()
            || s.trim_start_matches('.')
                .trim()
                .strip_prefix("asset=")
                .is_some_and(|s| s.bytes().all(|b| b.is_ascii_digit()))
    })
}

/// HL's modify cancels the order, then places the new one as a resting ALO, so a refused
/// placement still loses it (live, TEAL-29). It is used only for a limit on the passive side
/// of the mid (mark when there is no mid). Otherwise a GTC keeps cancel-then-replace and a
/// post-only amend is refused.
fn modifiable(cx: &Cx<'_, Pending>, old: &Order, opts: &PlaceOrderOpts) -> bool {
    if !limit_amend(old, opts) {
        return false;
    }
    let Some(price) = opts.price.filter(|p| p.is_finite() && *p > 0.0) else {
        return false;
    };
    let reference = cx.store.ticker(&opts.symbol).and_then(|t| {
        [t.mid_price.unwrap_or(0.0), t.mark]
            .into_iter()
            .find(|p| p.is_finite() && *p > 0.0)
    });
    reference.is_some_and(|mid| match opts.side {
        OrderSide::Buy => price < mid,
        OrderSide::Sell => price > mid,
    })
}

fn client_id_taken(id: &str) -> String {
    format!("Hyperliquid client order ID {id} is already on an open order")
}

/// An amended order's lot-rounded amount, its value, and the market's lot minimum.
/// HL values a limit at the price it receives, after wire rounding (TEAL-246).
fn amend_value(
    cx: &Cx<'_, Pending>,
    opts: &PlaceOrderOpts,
    spot_account: bool,
) -> Result<(f64, f64, f64), String> {
    let market = cx.store.market(&opts.symbol).ok_or("Market not found")?;
    let amount = num::adjust(opts.amount, market.precision.amount);
    let price = match (opts.kind, opts.price) {
        (OrderType::Limit, Some(price)) => {
            let spot = spot_account || market.is_spot == Some(true);
            price_wire(price, market.precision.amount, spot)?
                .parse()
                .unwrap_or(0.0)
        }
        (_, price) => price.unwrap_or(0.0),
    };
    Ok((amount, amount * price, market.limits.amount.min))
}

fn limit_amend(old: &Order, opts: &PlaceOrderOpts) -> bool {
    old.kind == OrderType::Limit && opts.kind == OrderType::Limit
}

/// Post-only by the caller's intent, or an ALO row whose intent was lost with a reload.
fn post_only(opts: &PlaceOrderOpts) -> bool {
    opts.time_in_force == Some(TimeInForce::PostOnly)
}

/// The price a take profit amended through is judged against, when mark, last and
/// index agree within 25%; otherwise the TP-to-SL projection does not run.
pub(crate) fn tp_projection_reference(t: &safe_cex_engine::model::Ticker) -> Option<f64> {
    let prices = [t.mark, t.last, t.index]
        .into_iter()
        .filter(|v| v.is_finite() && *v > 0.0)
        .collect::<Vec<_>>();
    let reference = *prices.first()?;
    prices
        .iter()
        .all(|p| (p - reference).abs() / reference <= 0.25)
        .then_some(reference)
}

/// Hyperliquid answers a partly filled IOC as plainly `filled`; only `totalSz` tells.
fn notice_partial_fill(cx: &mut Cx<'_, Pending>, order: &Order, row: &Oid) {
    let Some(filled) = row.total_size.as_deref().map(num::parse) else {
        return;
    };
    if order.time_in_force != Some(TimeInForce::ImmediateOrCancel)
        || !filled.is_finite()
        || filled >= order.amount * (1.0 - 1e-9)
    {
        return;
    }
    let side = if order.side == OrderSide::Buy {
        "buy"
    } else {
        "sell"
    };
    cx.event(
        Level::Warn,
        code::ORDER_PARTIALLY_FILLED,
        format!(
            "Only {filled} of {} {} was filled by your market {side}. The rest was cancelled.",
            order.amount, order.symbol,
        ),
        vec![
            ("orderId", row.oid.to_string().into()),
            ("symbol", order.symbol.as_str().into()),
            ("side", Value::StaticStr(side)),
            ("amount", order.amount.into()),
            ("filled", filled.into()),
        ],
    );
}

/// The pending store rows for one order's wires, in wire order.
/// Whether every row that names a client ID names the one sent in its place. If not, the rows
/// are not in the order sent, and none of them says which order it is about.
fn answers_match(statuses: &[Status], sent: &[Placement]) -> bool {
    statuses.iter().zip(sent).all(|(status, placement)| {
        let (Status::Resting { resting: row } | Status::Filled { filled: row }) = status else {
            return true;
        };
        match (&row.cloid, &placement.order.client_order_id) {
            (Some(answered), Some(sent)) => answered.eq_ignore_ascii_case(sent),
            _ => true,
        }
    })
}
fn placement_records(cx: &Cx<'_, Pending>, symbol: &str, wires: &[OrderWire]) -> Vec<Placement> {
    wires
        .iter()
        .map(|wire| {
            let (kind, price, tif) = match &wire.t {
                WireType::Limit { limit } => (
                    OrderType::Limit,
                    num::parse(&wire.p),
                    crate::account::tif(limit.tif),
                ),
                WireType::Trigger { trigger } => (
                    if trigger.tpsl == "tp" {
                        OrderType::TakeProfit
                    } else {
                        OrderType::StopLoss
                    },
                    num::parse(&trigger.trigger_px),
                    None,
                ),
            };
            let amount = num::parse(&wire.s);
            Placement {
                at: cx.now,
                with_legs: wires.len() > 1,
                order: Order {
                    id: String::new(),
                    parent_id: None,
                    status: OrderStatus::Creating,
                    symbol: symbol.to_owned(),
                    kind,
                    side: if wire.b {
                        OrderSide::Buy
                    } else {
                        OrderSide::Sell
                    },
                    price,
                    amount,
                    filled: 0.0,
                    remaining: amount,
                    reduce_only: wire.r,
                    close: None,
                    client_order_id: (!wire.c.is_empty()).then(|| wire.c.clone()),
                    time_in_force: tif,
                    last_update: cx.now,
                    trigger_type: None,
                    take_profit: None,
                    stop_loss: None,
                    extra: None,
                },
            }
        })
        .collect()
}

/// A fresh cloid under `original`'s first eight hex digits, where Auto SL's tag sits (TEAL-1182).
fn keep_namespace(original: Option<&str>, minted: String) -> String {
    safe_cex_engine::client_order_id::inherit_prefix(original, minted, 10, false)
}
fn mint_cloid(cx: &Cx<'_, Pending>) -> Result<String, String> {
    let mut bytes = [0u8; 16];
    cx.fill_entropy(&mut bytes)?;
    Ok(format!("0x{}", safe_cex_crypto::hex(&bytes)))
}
fn float_wire(value: f64) -> Result<String, String> {
    if !value.is_finite() {
        return Err("Nonfinite order number".into());
    }
    let text = format!("{value:.8}");
    if (text.parse::<f64>().unwrap() - value).abs() >= 1e-9 {
        return Err("Order number exceeds wire precision".into());
    }
    let text = text.trim_end_matches('0').trim_end_matches('.');
    Ok(if text == "-0" {
        "0".into()
    } else {
        text.into()
    })
}
fn price_wire(price: f64, amount_step: f64, spot: bool) -> Result<String, String> {
    if !price.is_finite() || price <= 0.0 {
        return Err("Invalid order price".into());
    }
    let significant = round_decimal(price, (4 - price.log10().floor() as i32).max(0));
    let decimals = (if spot { 8 } else { 6 }) - num::decimals(amount_step) as i32;
    float_wire(round_decimal(significant, decimals.max(0)))
}

/// Half-up on the decimal digits the user sees: binary rounding misses exact ties by a tick.
fn round_decimal(value: f64, places: i32) -> f64 {
    let text = format!("{value}");
    let (whole, fraction) = text.split_once('.').unwrap_or((&text, ""));
    let places = places as usize;
    if fraction.len() <= places {
        return value;
    }
    let digits = format!("{whole}{}", &fraction[..places]);
    let Ok(kept) = digits.parse::<u128>() else {
        return value;
    };
    let kept = kept + u128::from(fraction.as_bytes()[places] >= b'5');
    format!("{kept}e-{places}").parse().unwrap_or(value)
}

/// Refused before any request was sent.
fn not_sent(message: impl Into<String>) -> VenueError {
    VenueError::new(message).outcome(Outcome::NotSent)
}

/// A 2xx answer that does not prove what happened.
fn unproven(message: impl Into<String>) -> VenueError {
    VenueError::new(message).outcome(Outcome::Unknown)
}

// Rule 5 (Sam, 2026-11-20): display wording only; outcome and no-retry checks stay.
#[cfg(test)]
mod signing_tests {
    use super::*;
    #[test]
    fn price_ties_round_up_in_decimal() {
        for (price, wire) in [
            (1.00185, "1.0019"),
            (1.00395, "1.004"),
            (1.00805, "1.0081"),
            (10.12345, "10.123"),
        ] {
            assert_eq!(price_wire(price, 0.1, false).unwrap(), wire, "{price}");
        }
    }
    #[test]
    fn schedule_encoding_hash_and_signature_match_independent_ts_vectors() {
        #[derive(serde::Deserialize)]
        struct Vector {
            mainnet: bool,
            vault: Option<String>,
            time: Option<u64>,
            nonce: u64,
            msgpack: String,
            hash: String,
            signature: SignatureVector,
        }
        #[derive(serde::Deserialize)]
        struct SignatureVector {
            r: String,
            s: String,
            v: u8,
        }
        let vectors: Vec<Vector> = serde_json::from_str(include_str!(
            "../../../../packages/safe-cex/src/__tests__/fixtures/hyperliquidScheduleCancel.json"
        ))
        .unwrap();
        for row in vectors {
            let action = Action::ScheduleCancel { time: row.time };
            let nonce = row.nonce;
            let vault = row.vault.as_deref();
            assert_eq!(
                format!(
                    "0x{}",
                    safe_cex_crypto::hex(&rmp_serde::to_vec_named(&action).unwrap())
                ),
                row.msgpack
            );
            assert_eq!(
                format!(
                    "0x{}",
                    safe_cex_crypto::hex(&sign::action_hash(&action, vault, nonce).unwrap())
                ),
                row.hash
            );
            let signature = sign::sign(
                &action,
                vault,
                nonce,
                row.mainnet,
                &format!("0x{}", "11".repeat(32)),
            )
            .unwrap();
            assert_eq!(signature.r, row.signature.r);
            assert_eq!(signature.s, row.signature.s);
            assert_eq!(signature.v, row.signature.v);
        }
    }

    // Official Python SDK test_l1_action_signing_order_with_cloid_matches.
    #[test]
    fn official_order_with_cloid_signature_pins_msgpack_key_order() {
        let action = Action::Order {
            orders: vec![OrderWire {
                a: 1,
                b: true,
                p: "100".into(),
                s: "100".into(),
                r: false,
                t: WireType::Limit {
                    limit: LimitWire { tif: "Gtc" },
                },
                c: "0x00000000000000000000000000000001".into(),
            }],
            grouping: "na",
            builder: None,
        };
        let s = sign::sign(
            &action,
            None,
            0,
            true,
            "0x0123456789012345678901234567890123456789012345678901234567890123",
        )
        .unwrap();
        assert_eq!(
            s.r,
            "0x041ae18e8239a56cacbc5dad94d45d0b747e5da11ad564077fcac71277a946e3"
        );
        assert_eq!(
            s.s,
            "0x3c61f667e747404fe7eea8f90ab0e76cc12ce60270438b2058324681a00116da"
        );
        assert_eq!(s.v, 27);
    }
    #[test]
    fn leverage_is_an_integer_in_signed_msgpack() {
        let action = Action::Leverage {
            asset: 0,
            is_cross: true,
            leverage: 20,
        };
        let mut expected = vec![0x84, 0xa4];
        expected.extend_from_slice(b"type");
        expected.push(0xae);
        expected.extend_from_slice(b"updateLeverage");
        expected.push(0xa5);
        expected.extend_from_slice(b"asset");
        expected.extend_from_slice(&[0, 0xa7]);
        expected.extend_from_slice(b"isCross");
        expected.extend_from_slice(&[0xc3, 0xa8]);
        expected.extend_from_slice(b"leverage");
        expected.push(20);
        assert_eq!(rmp_serde::to_vec_named(&action).unwrap(), expected);
    }

    /// Dispatch encodes msgpack from the action's JSON; it must equal rmp_serde's
    /// struct encoding for every wire shape, the official vectors included.
    #[test]
    fn dispatch_msgpack_from_json_equals_rmp_serde_for_every_action() {
        let mut actions = remote_actions();
        actions.push(Action::Order {
            orders: vec![OrderWire {
                a: 1,
                b: true,
                p: "100".into(),
                s: "100".into(),
                r: false,
                t: WireType::Limit {
                    limit: LimitWire { tif: "Gtc" },
                },
                c: "0x00000000000000000000000000000001".into(),
            }],
            grouping: "na",
            builder: None,
        });
        actions.push(Action::Leverage {
            asset: 0,
            is_cross: true,
            leverage: 20,
        });
        actions.push(Action::ScheduleCancel { time: None });
        for action in &actions {
            let json = serde_json::to_string(action).unwrap();
            assert_eq!(
                sign::statement::msgpack(&json).unwrap(),
                rmp_serde::to_vec_named(action).unwrap(),
                "{json}"
            );
        }
    }

    fn remote_actions() -> Vec<Action> {
        let order = |t: WireType, c: &str| OrderWire {
            a: 10_000,
            b: false,
            p: "0.000123".into(),
            s: "1234.5".into(),
            r: true,
            t,
            c: c.into(),
        };
        vec![
            Action::Order {
                orders: vec![
                    order(
                        WireType::Limit {
                            limit: LimitWire { tif: "Alo" },
                        },
                        "0x0000000000000000000000000000abcd",
                    ),
                    order(
                        WireType::Trigger {
                            trigger: TriggerWire {
                                is_market: true,
                                trigger_px: "99999.5".into(),
                                tpsl: "sl",
                            },
                        },
                        "0xffffffffffffffffffffffffffffffff",
                    ),
                ],
                grouping: "normalTpsl",
                builder: Some(crate::Builder {
                    b: "0x1719884eb866cb12b2287399b15f7db5e7d775ea".into(),
                    f: 25,
                }),
            },
            Action::Cancel {
                cancels: vec![
                    CancelWire { a: 0, o: 1 },
                    CancelWire {
                        a: 4_294_967_295,
                        o: u64::MAX,
                    },
                ],
            },
            Action::Leverage {
                asset: 300,
                is_cross: false,
                leverage: 3,
            },
            Action::ScheduleCancel {
                time: Some(1_700_000_000_000),
            },
            Action::ScheduleCancel { time: None },
            Action::SetReferrer {
                code: referrer::CODE,
            },
        ]
    }

    /// A referrer is set once and never changes: a device signs only Tealstreet's own
    /// code, for the account itself, whatever a compromised server asks.
    #[test]
    fn a_device_signs_only_the_tealstreet_referral_code_for_its_own_account() {
        let vault = "0x1719884eb866cb12b2287399b15f7db5e7d775ea";
        let derive = |action: &str, vault: Option<&str>| {
            let json = serde_json::value::RawValue::from_string(action.into()).unwrap();
            let statement = sign::statement::encode(&json, 7, vault, None, true).unwrap();
            sign::statement::derive(
                &statement,
                &sign::statement::Account {
                    mainnet: true,
                    vault,
                },
            )
        };
        assert!(derive(r#"{"type":"setReferrer","code":"TEALSTREET"}"#, None).is_ok());
        for action in [
            r#"{"type":"setReferrer","code":"MMCSI"}"#,
            r#"{"type":"setReferrer","code":"tealstreet"}"#,
            r#"{"type":"setReferrer"}"#,
            r#"{"type":"setReferrer","code":7}"#,
            r#"{"type":"setReferrer","code":"TEALSTREET","extra":1}"#,
            r#"{"type":"setReferrer","code":"TEALSTREET","code":"MMCSI"}"#,
        ] {
            assert!(derive(action, None).is_err(), "{action}");
        }
        assert!(derive(r#"{"type":"setReferrer","code":"TEALSTREET"}"#, Some(vault)).is_err());
    }

    /// A remote device re-derives exactly the digest local signing signs, so a
    /// deterministic signature and the body built from it are byte-identical.
    #[test]
    fn remote_statement_derives_the_local_digest_for_every_issued_action() {
        let vault = "0x1719884eb866cb12b2287399b15f7db5e7d775ea";
        for action in remote_actions() {
            let json = serde_json::value::to_raw_value(&action).unwrap();
            for (vault, mainnet) in [
                (None, true),
                (None, false),
                (Some(vault), true),
                (Some(vault), false),
            ] {
                // The engine never sets a vault's referrer, and a device refuses one.
                if vault.is_some() && matches!(action, Action::SetReferrer { .. }) {
                    continue;
                }
                for nonce in [0, 1_700_000_000_123, u64::MAX] {
                    let statement =
                        sign::statement::encode(&json, nonce, vault, None, mainnet).unwrap();
                    let local = sign::agent_digest(
                        sign::action_hash(&action, vault, nonce).unwrap(),
                        mainnet,
                    );
                    let account = sign::statement::Account { mainnet, vault };
                    assert_eq!(sign::statement::derive(&statement, &account), Ok(local));
                    // A device on the other network or vault never signs it.
                    let other = sign::statement::Account {
                        mainnet: !mainnet,
                        vault,
                    };
                    assert!(sign::statement::derive(&statement, &other).is_err());
                    let other = sign::statement::Account {
                        mainnet,
                        vault: if vault.is_some() {
                            None
                        } else {
                            Some(vault_other())
                        },
                    };
                    assert!(sign::statement::derive(&statement, &other).is_err());
                }
            }
        }
    }
    fn vault_other() -> &'static str {
        "0x0000000000000000000000000000000000000001"
    }

    #[test]
    fn remote_statement_refuses_fund_movement_and_unknown_shapes() {
        let account = sign::statement::Account {
            mainnet: true,
            vault: None,
        };
        let statement = |action: &str| {
            format!(r#"{{"kind":"l1","action":{action},"nonce":1,"isMainnet":true}}"#)
        };
        for action in [
            r#"{"type":"withdraw3","hyperliquidChain":"Mainnet","signatureChainId":"0xa4b1","amount":"1","time":1,"destination":"0x0000000000000000000000000000000000000001"}"#,
            r#"{"type":"usdSend","hyperliquidChain":"Mainnet","signatureChainId":"0xa4b1","amount":"1","time":1,"destination":"0x0000000000000000000000000000000000000001"}"#,
            r#"{"type":"approveAgent","agentAddress":"0x0000000000000000000000000000000000000001","nonce":1}"#,
            r#"{"type":"vaultTransfer","vaultAddress":"0x0000000000000000000000000000000000000001","isDeposit":false,"usd":1}"#,
            r#"{"type":"order","type":"cancel","cancels":[]}"#,
            r#"{"cancels":[]}"#,
            r#"["order"]"#,
        ] {
            assert!(
                sign::statement::derive(&statement(action), &account).is_err(),
                "{action}"
            );
        }
        let allowed = statement(r#"{"type":"cancel","cancels":[{"a":0,"o":1}]}"#);
        assert!(sign::statement::derive(&allowed, &account).is_ok());
        for refused in [
            allowed.replace(r#""kind":"l1""#, r#""kind":"user""#),
            allowed.replace(r#""nonce":1"#, r#""nonce":1,"expiresAfter":2"#),
            allowed.replace(r#""nonce":1"#, r#""nonce":1,"extra":true"#),
            allowed.replace(r#""nonce":1"#, r#""nonce":-1"#),
        ] {
            assert!(
                sign::statement::derive(&refused, &account).is_err(),
                "{refused}"
            );
        }
    }

    #[test]
    fn only_one_grid_stop_may_carry_an_expiry() {
        let account = sign::statement::Account {
            mainnet: true,
            vault: None,
        };
        let stop = r#"{"a":5,"b":false,"p":"90","s":"0.13","r":true,"t":{"trigger":{"isMarket":true,"triggerPx":"100","tpsl":"sl"}},"c":"0x74736764f00000000000000000000001"}"#;
        let derive = |orders: &str, expiry: &str| {
            let statement = format!(
                r#"{{"kind":"l1","action":{{"type":"order","orders":[{orders}],"grouping":"na"}},"nonce":1{expiry},"isMainnet":true}}"#
            );
            sign::statement::derive(&statement, &account)
        };
        let expiry = r#","expiresAfter":2"#;
        let signed = derive(stop, expiry).unwrap();
        // The device signs the very time it was shown.
        assert_ne!(signed, derive(stop, "").unwrap());
        assert_ne!(signed, derive(stop, r#","expiresAfter":3"#).unwrap());
        for other in [
            stop.replace(r#""r":true"#, r#""r":false"#),
            stop.replace(r#""sl""#, r#""tp""#),
            stop.replace("0x74736764", "0x74736173"),
            stop.replace(r#","c":"0x74736764f00000000000000000000001""#, ""),
            format!("{stop},{stop}"),
            String::new(),
        ] {
            assert!(derive(&other, "").is_ok(), "{other}");
            assert!(derive(&other, expiry).is_err(), "{other}");
        }
    }
}
