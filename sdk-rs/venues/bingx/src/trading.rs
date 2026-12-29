//! Trading commands are preflighted completely, then issued one write at a time:
//! ordered writes on a streamed serial Plan, native continue-on-error cancels as
//! independent calls of a complete Plan.
use crate::Pending;
#[path = "trading/band.rs"]
mod band;
#[path = "trading/cascade.rs"]
mod cascade;
#[path = "trading/context.rs"]
mod context;
#[path = "trading/diagnostics.rs"]
mod diagnostics;
#[path = "trading/position_mode.rs"]
pub(crate) mod position_mode;
#[path = "trading/reference.rs"]
mod reference;
pub use band::{BandRead, PriceBand};
pub use position_mode::ModeRead;
pub use reference::ReferenceRead;
#[path = "trading/protection.rs"]
pub(crate) mod protection;
#[path = "trading/venue_state.rs"]
mod venue_state;
#[path = "trading/write_plan.rs"]
mod write_plan;

/// BingX key refusals (common codes): bad signature, key without the permission,
/// incorrect key, IP not whitelisted. Reads and writes share this one list.
pub(crate) const KEY_REFUSALS: [i64; 4] = [100001, 100004, 100413, 100419];
use crate::sign::{Credentials, Params};
pub(crate) use cascade::{OPEN_ORDERS, not_open, order_end};
use context::{Entry, SERIAL, TABLE};
use safe_cex_engine::cancel_split::{
    CancelGroup, HELD_LEG, PART_FILLED_LEG, kept_leg, stops_the_rest,
};
use safe_cex_engine::classify::{Intent, Native, NativeCode, Verdict, WriteFact};
use safe_cex_engine::error::{GONE_ORDER_TEXT, already_filled, closed_unconfirmed};
use safe_cex_engine::gone_order::OrderEnd;
use safe_cex_engine::model::{
    MarginType, Order, OrderIdentityKind, OrderIdentityReceipt, OrderSide, OrderStatus, OrderType,
    PlaceOrderOpts, PositionSide, StopTriggerType, TimeInForce,
};
use safe_cex_engine::request_context::plan::Slot;
use safe_cex_engine::request_context::{
    Context, Error, HttpOwnerRetirement, Plan, Preflight, ReconciliationData,
};
use safe_cex_engine::setting_holds::SettingKey;
use safe_cex_engine::write_plan::LegRole;
use safe_cex_engine::{
    Command, CommandId, Cx, ErrorKind, Method, Outcome, Response, VenueError, num,
};
use serde::Deserialize;
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet, VecDeque},
};
use write_plan::Journals;

/// The bound of a clean-up: with it, the calls behind a lost one still go out.
const BOUND_CALLS: usize = 120;
const BOUND_MS: u32 = 120_000;

pub(crate) const ORDER: &str = "/openApi/swap/v2/trade/order";
/// What one REST order row says about the TP/SL on the order with the given id.
pub type ReadsRow = fn(&str, &str, &Cx<'_, Pending>) -> RowProtection;
pub enum RowProtection {
    /// Free of TP/SL; `shown` when the row carries both fields, readable and empty.
    Free {
        shown: bool,
    },
    Attached {
        stop: bool,
        take: bool,
    },
    Unclear,
}
const REPLACED_UNCONFIRMED: &str =
    "Order replaced. Attached protection could not be confirmed; check TP/SL.";
const REPLACED_WITHOUT: &str =
    "Order replaced. This order no longer has its TP/SL; add them again if you still want them.";
const NOT_REPLACED_UNCONFIRMED: &str = "The original order was cancelled and its replacement was not placed. Attached protection could not be confirmed. Check open orders and TP/SL.";
const LINKED_DURING: &str = "TP/SL was seen on the order during the change";
const UNKNOWN_DURING: &str = "an update during the change could not show its TP/SL";
const CANCEL_ALL: &str = "/openApi/swap/v2/trade/allOpenOrders";
const AMEND: &str = "/openApi/swap/v1/trade/amend";
const REPLACE: &str = "/openApi/swap/v1/trade/cancelReplace";
const UNKNOWN_WORDS: &str =
    "We couldn’t confirm this change. Check your open orders before trying again.";
const MISSING_ORDER_WORDS: &str = "BingX order was already filled or cancelled; check Open Orders";

pub struct Request {
    shape: Option<safe_cex_engine::error::bingx_write_shape::BingxWriteShape>,
    write: usize,
    command: CommandId,
    call: Call,
    plan: Plan,
    slot: Slot,
    context: Context,
    method: Method,
    path: &'static str,
    params: Params,
    protective: bool,
    /// The guarded placement after a proven cancel: its final Claim re-checks the original.
    replacement: bool,
    /// A LIMIT price move's first destructive write: its final Claim re-checks the band.
    banded: bool,
}
impl Request {
    pub fn settings_scope(&self) -> Option<Option<&str>> {
        match &self.call {
            Call::Leverage { symbol, .. } | Call::Margin { symbol, .. } => Some(Some(symbol)),
            Call::Mode { .. } => Some(None),
            _ => None,
        }
    }
    pub(crate) fn validate(&self, cx: &Cx<'_, Pending>) -> bool {
        cx.validate_plan_delivery(&self.plan, &self.context).is_ok()
    }
    pub(crate) fn reconciliation(&self) -> Result<ReconciliationData, Error> {
        ReconciliationData::new(self.command.to_string())
    }

    pub fn changes_settings(&self) -> bool {
        matches!(
            self.call,
            Call::Leverage { .. } | Call::Margin { .. } | Call::Mode { .. }
        )
    }
    pub fn accepts_placement(&self, response: Response<'_>) -> bool {
        self.places_order() && validated_placement(response).is_ok()
    }
    pub fn reconciles_orders(&self) -> bool {
        matches!(self.call, Call::Amend { .. } | Call::Replace { .. })
    }
    pub fn places_order(&self) -> bool {
        matches!(self.call, Call::Place)
    }
    /// A replaced order's confirmation read: it writes nothing.
    pub fn confirms_protection(&self) -> bool {
        matches!(self.call, Call::Reprove { .. })
    }
}
enum Call {
    Place,
    Cancel {
        ids: Vec<String>,
        symbol: String,
        absent_ok: bool,
        /// A stop or take profit.
        stop: bool,
        /// Its part in an entry-cancel TP/SL cascade (TEAL-179).
        link: Option<cascade::Link>,
    },
    /// A cascade read: the cancelled entry's own row, or one linked leg's.
    Read {
        link: cascade::Link,
    },
    /// One read of a moved order's TP/SL: the replaced order's own row when the stream only
    /// omitted it, or the new order's when TP/SL was seen on the old one (TEAL-1261).
    Reprove {
        id: String,
        placed: bool,
    },
    /// The position mode, re-read after BingX refused leverage for it.
    ReadMode,
    Amend {
        id: String,
        symbol: String,
        quantity: f64,
        step: f64,
    },
    Replace {
        old_id: String,
    },
    Leverage {
        symbol: String,
        leverage: f64,
        side: Option<PositionSide>,
    },
    Margin {
        symbol: String,
        isolated: bool,
    },
    Mode {
        hedged: bool,
    },
}
struct Step {
    receipts: Vec<OrderIdentityReceipt>,
    method: Method,
    path: &'static str,
    params: Params,
    call: Call,
    /// Reporting only: this placement's part in a split bracket (AGT-214).
    role: Option<LegRole>,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum MovedProtection {
    Kept,
    Gone,
}
#[derive(Default)]
struct Job {
    steps: VecDeque<Step>,
    continue_on_error: bool,
    continue_after_refusal: bool,
    sets_both_hedged_sides: bool,
    leverage: Option<position_mode::LeverageChange>,
    // A trigger move cancels before placing; a failed placement must say so.
    replaces_cancelled: Option<(String, OrderSide, OrderType)>,
    /// The original stop at its old trigger, sent once if BingX refuses the replacement or
    /// the replacement never leaves.
    restore: Option<Step>,
    /// How the put-back differs from the original; `None` when BingX's own copy is replayed.
    restore_change: Option<String>,
    /// Why the replacement isn't there, while the original is being put back.
    restoring: Option<String>,
    /// Why the replacement never left; `None` when it did.
    unsent: Option<VenueError>,
    restored: bool,
    /// The outcome to report once a read of the original settles its TP/SL.
    after_read: Option<VenueError>,
    // A limit's cancelReplace may cancel and then refuse the placement.
    replaces_order: Option<String>,
    /// What BingX's reply said became of that order; outranks "may still be open".
    replace_reported: Option<String>,
    guard: Option<protection::Guard>,
    amend_source: Option<String>,
    amend_source_terminal: bool,
    attachment_unconfirmed: bool,
    /// The order showed TP/SL, or was still open without ruling them out, during the move.
    attachment_seen: bool,
    /// Anything beyond the source's bare omission: a row, linkage or fence.
    attachment_evidence: bool,
    /// The replaced order's own row proved it carried no protection (TEAL-510).
    attachment_reproved: bool,
    /// What the new order's own row proved about TP/SL seen on the old one (TEAL-1261).
    moved_protection: Option<MovedProtection>,
    /// Closed words for why protection stayed unconfirmed, shown in the warning (F94).
    attachment_cause: Option<String>,
    // A LIMIT price move, judged against the band at admission and final Claim.
    band: Option<band::BandCheck>,
    cancelled: bool,
    // A failed bracket leaves the placed entry without the protection the user asked for.
    entry_with_brackets: Option<(String, usize)>,
    /// Linked unfilled entries whose legs follow their cancellation (TEAL-179).
    cascade: Option<cascade::Cascade>,
    /// Cancelled entries whose link only the venue's reply revealed.
    missed: Vec<String>,
    /// Entries this cancel covers whose client ID the store never knew.
    unidentified: Vec<String>,
    /// Each entry with a stop-loss or take-profit of its own that the same cancel names, as the
    /// store had them when it was planned: a fill takes the entry's row away.
    named_legs: Vec<(String, String)>,
    /// Entries BingX called gone whose read is still to come, with their symbols.
    gone_entries: HashMap<String, String>,
    /// When the bound of the clean-up now running was taken.
    bounded_at: Option<f64>,
}
struct Run {
    #[cfg(test)]
    refusals: std::sync::Arc<std::sync::Mutex<Refusals>>,
    job: Job,
    writes: Journals,
    plan: Plan,
    /// A serial Plan's next admitted call; independent Plans list their slots.
    next: Option<Slot>,
    native_ids: Vec<String>,
    error: Option<VenueError>,
}

const UNKNOWN_LIST_CAP: usize = 16;

fn bounded_unknown_list<T: AsRef<str>>(entries: impl Iterator<Item = T>) -> String {
    let mut list = String::new();
    for entry in entries.take(UNKNOWN_LIST_CAP) {
        let entry = entry.as_ref();
        let separator = usize::from(!list.is_empty());
        if list.len() + separator + entry.len() > safe_cex_engine::log::MAX_LOG_BYTES {
            break;
        }
        if separator != 0 {
            list.push(',');
        }
        list.push_str(entry);
    }
    list
}

fn unknown_indices(error: &VenueError) -> impl Iterator<Item = usize> + '_ {
    error
        .elements
        .iter()
        .flat_map(|elements| elements.iter())
        .filter_map(|element| {
            matches!(
                element.result,
                safe_cex_engine::write_plan::ElementResult::Unknown { .. }
            )
            .then_some(element.element.index)
        })
}

fn unknown_event<'a>(
    command: CommandId,
    request: Option<safe_cex_engine::RequestId>,
    status: Option<u16>,
    order_ids: impl Iterator<Item = &'a str>,
    indices: impl Iterator<Item = usize>,
) -> safe_cex_engine::LogEvent {
    let order_ids =
        bounded_unknown_list(order_ids.filter(|id| {
            (1..=32).contains(&id.len()) && id.bytes().all(|byte| byte.is_ascii_digit())
        }));
    let indices = bounded_unknown_list(
        indices
            .filter(|index| u16::try_from(*index).is_ok())
            .map(|index| index.to_string()),
    );
    let mut fields = vec![
        ("command", format!("bingx-perp-{command}").into()),
        ("outcome", "unknown".into()),
        ("placedOrderIds", order_ids.into()),
        ("unknownIndices", indices.into()),
    ];
    if let Some(request) = request {
        fields.push(("request", request.0.to_string().into()));
    }
    if let Some(status) = status.filter(|status| (100..=599).contains(status)) {
        fields.push(("status", u32::from(status).into()));
    }
    safe_cex_engine::LogEvent {
        level: safe_cex_engine::Level::Warn,
        code: "order.outcome_unknown",
        message: safe_cex_engine::UNKNOWN_OUTCOME_TEXT.into(),
        fields,
    }
}

pub fn engine_unknown_telemetry(
    facts: &safe_cex_engine::EngineUnknownOutcome<'_>,
) -> safe_cex_engine::LogEvent {
    unknown_event(
        facts.command,
        Some(facts.request),
        facts.status,
        facts
            .error
            .partial
            .iter()
            .flat_map(|partial| partial.order_ids.iter())
            .map(String::as_str),
        unknown_indices(facts.error),
    )
}

/// The read of a linked entry's own row.
fn entry_read(step: &Step) -> bool {
    matches!(
        step.call,
        Call::Read {
            link: cascade::Link::Entry(_)
        }
    )
}

impl Run {
    /// A venue-decoded Unknown seals its command at once, so it reports here; an
    /// engine-sealed Unknown reports through the engine hook instead.
    fn emit_native_unknown(
        &self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        status: u16,
        sealed: &VenueError,
    ) {
        let event = unknown_event(
            command,
            None,
            Some(status),
            self.native_ids.iter().map(String::as_str),
            unknown_indices(sealed),
        );
        cx.event(event.level, event.code, event.message, event.fields);
    }

    /// An engine-refused proven reply seals here too, so its Unknown reports once
    /// with the same scrubbed fields; an unreportable field never drops the event.
    fn fail_reporting(
        &self,
        cx: &mut Cx<'_, Pending>,
        request: &Request,
        status: u16,
        error: VenueError,
    ) {
        let unknown = error.outcome == Some(Outcome::Unknown);
        if cx.fail_plan(&request.plan, error.clone()).is_ok() && unknown {
            self.emit_native_unknown(cx, request.command, status, &error);
        }
    }

    /// An entry that is live or may have filled keeps its stop: its named legs are not cancelled.
    fn hold_legs(&mut self, entry: &str, why: &str) {
        let Job {
            steps,
            missed,
            named_legs,
            ..
        } = &mut self.job;
        steps.retain(|step| {
            let Call::Cancel {
                ids, link: None, ..
            } = &step.call
            else {
                return true;
            };
            let own = |leg: &String| named_legs.iter().any(|(id, own)| id == entry && own == leg);
            let Some(leg) = ids.first().filter(|id| own(id)) else {
                return true;
            };
            self.writes
                .withhold(leg, &VenueError::new(why).outcome(Outcome::NotSent));
            missed.push(kept_leg(leg, why));
            false
        });
    }

    /// Queues a closed entry's read, and its named legs behind it: every cancel that doesn't
    /// depend on that read goes first, so no slow answer holds one up (TEAL-1367).
    fn queue_entry_read(&mut self, index: usize, read: Vec<Step>) {
        let entry = (self.job.cascade.as_ref())
            .and_then(|cascade| cascade.entry_id(cascade::Link::Entry(index)))
            .unwrap_or_default();
        let own = |step: &Step| {
            matches!(&step.call, Call::Cancel { ids, link: None, .. }
                if self.job.named_legs.iter().any(|(id, leg)| id == entry && ids.contains(leg)))
        };
        let (legs, mut steps): (VecDeque<Step>, VecDeque<Step>) =
            std::mem::take(&mut self.job.steps)
                .into_iter()
                .partition(own);
        let at = (steps.iter().rposition(entry_read))
            .or_else(|| steps.iter().rposition(|step| cascade::user_cancel(&step)))
            .map_or(0, |last| last + 1);
        for (offset, step) in read.into_iter().chain(legs).enumerate() {
            steps.insert(at + offset, step);
        }
        self.job.steps = steps;
    }

    /// Takes the bound that lets the other calls go on past a lost one, anew after a read that
    /// came back in time. One an uncertain write still needs is kept as it is.
    fn take_bound(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: &Request,
    ) -> Result<(), safe_cex_engine::request_context::Error> {
        let context = &request.context;
        let answered = matches!(request.call, Call::Read { .. }) && cx.now < context.deadline();
        if answered {
            cx.end_independent_writes(context);
        }
        if cx.independent_write_plan_active(context) {
            return Ok(());
        }
        cx.plan_independent_writes(context, BOUND_CALLS, BOUND_MS)?;
        self.job.bounded_at = Some(cx.now);
        Ok(())
    }

    /// Before a closed entry's read goes out: with the bound, a lost read stops nothing else.
    /// Where none is given the read still goes, as only closed entries' legs wait behind it.
    /// Past the time of a bound nothing answered under, the entry keeps its legs unread.
    fn bound_entry_read(&mut self, cx: &mut Cx<'_, Pending>, request: &Request) {
        while let Some(Call::Read {
            link: link @ cascade::Link::Entry(index),
        }) = self.job.steps.front().map(|step| &step.call)
        {
            let (link, index) = (*link, *index);
            let ends = cx.now + f64::from(SERIAL.timeout_ms);
            let fits = |at: f64| ends < at + f64::from(BOUND_MS);
            if self.take_bound(cx, request).is_err() || self.job.bounded_at.is_none_or(fits) {
                return;
            }
            self.job.steps.pop_front();
            let Some(cascade) = self.job.cascade.as_mut() else {
                return;
            };
            cascade.unread(index);
            let entry = cascade.entry_id(link).unwrap_or_default().to_owned();
            self.gone_entry_read(&entry, "");
        }
    }

    /// The read of an entry BingX called gone, before any of its named legs is cancelled
    /// (TEAL-1361): only one cancelled with nothing filled lets them go.
    fn gone_entry_read(&mut self, entry: &str, body: &str) {
        let Some(symbol) = self.job.gone_entries.remove(entry) else {
            return;
        };
        let end = order_end(body, entry);
        if let Some(end) = end {
            self.writes.ended(entry, end, &symbol);
        }
        let filled = cascade::cancelled_fill(body, entry);
        if filled == Some(0.0) || !self.job.named_legs.iter().any(|(id, _)| id == entry) {
            return;
        }
        let part = filled.is_some_and(|filled| filled > 0.0);
        self.hold_legs(entry, if part { PART_FILLED_LEG } else { HELD_LEG });
        let why = match end {
            Some(OrderEnd::Filled(amount)) => already_filled(&symbol, amount),
            Some(OrderEnd::Cancelled) => return,
            _ => closed_unconfirmed(&symbol, GONE_ORDER_TEXT, false),
        };
        self.error.get_or_insert(why);
    }

    /// Every terminal names the legs a cascade left unresolved or unchecked.
    fn failure(&self, error: VenueError) -> VenueError {
        let mut error = self.writes.failure(error);
        // A cancelReplace goes out only for an order proven free of TP/SL. When it placed
        // nothing, a row lost to its own cancel is no reason to warn about them.
        let names_attachment = self.job.replaces_order.is_none()
            || !self.native_ids.is_empty()
            || self.job.attachment_seen;
        if self.job.attachment_unconfirmed
            && names_attachment
            && (self.job.cancelled
                || !self.native_ids.is_empty()
                || self.job.replace_reported.is_some()
                || error.outcome == Some(Outcome::Unknown))
        {
            error.message = if !self.native_ids.is_empty() {
                self.job.replaced_unconfirmed(None)
            } else if let Some(reported) = &self.job.replace_reported {
                let (reported, _) = safe_cex_engine::error::split_action(reported);
                format!(
                    "{reported}. Attached protection could not be confirmed. Check open orders and TP/SL before placing another order."
                )
            } else if error.outcome == Some(Outcome::Unknown) {
                "BingX could not confirm the replacement; an order may still be open. Attached protection could not be confirmed. Check open orders and TP/SL before placing another order.".into()
            } else {
                NOT_REPLACED_UNCONFIRMED.into()
            };
            error.outcome = Some(Outcome::Unknown);
            error.protection = None;
            error.presents = true;
        } else if self.job.attachment_unconfirmed
            && self.job.replace_reported.is_none()
            && error.outcome == Some(Outcome::Unknown)
        {
            // Nothing is known of either order: the wording hosts keep on screen.
            error.message = safe_cex_engine::error::UNCONFIRMED_ORDER.into();
        }
        if let Some(detail) = self.cascade_detail() {
            let stop = if error.message.ends_with('.') {
                ""
            } else {
                "."
            };
            error.message = format!("{}{stop} {detail}", error.message);
            error.presents = true;
        }
        error
    }
}
/// Earlier writes that a later failure cannot roll back.
fn partial_failure_note(run: &Run, request: &Request, may_be_live: bool) -> Option<String> {
    if run.job.sets_both_hedged_sides
        && let Call::Leverage {
            symbol,
            side: Some(PositionSide::Short),
            ..
        } = &request.call
    {
        return Some(format!(
            "LONG leverage was updated for {symbol}, but SHORT leverage update was not confirmed"
        ));
    }
    if !request.places_order() {
        return None;
    }
    if let Some((symbol, side, kind)) = &run.job.replaces_cancelled {
        // Nothing was declined when the replacement never left; its own words say what is gone.
        if run.job.unsent.is_some() && !may_be_live {
            return None;
        }
        return Some(safe_cex_engine::error::stop_gone_text(
            symbol,
            *side,
            *kind,
            may_be_live,
        ));
    }
    let (symbol, lots) = run.job.entry_with_brackets.as_ref()?;
    let placed = run.writes.placed_count(*lots);
    if placed == 0 {
        return None;
    }
    let placement = if placed == *lots {
        "placed"
    } else {
        "partially placed"
    };
    let state = if may_be_live { "may not be" } else { "is not" };
    Some(format!(
        "Your {symbol} entry was {placement}, but its stop or take profit {state} in place"
    ))
}
struct Observation {
    order: Order,
    native_kind: String,
    position_side: String,
    attached: Option<bool>,
    native_status: String,
    original: Option<protection::Original>,
}
type NativeMetadata = (
    String,
    String,
    Option<bool>,
    String,
    Option<protection::Original>,
);

/// Test seam: the engine refuses the next calls after a confirmed cancel, then the next
/// placement legs, with these.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct Refusals {
    pub calls: VecDeque<Error>,
    pub legs: VecDeque<Error>,
}

#[derive(Default)]
pub struct Trading {
    #[cfg(test)]
    pub(crate) refusals: std::sync::Arc<std::sync::Mutex<Refusals>>,
    replacement_ids: VecDeque<String>,
    jobs: HashMap<CommandId, Run>,
    references: HashMap<String, protection::References>,
    /// Retired settings writes whose metadata custody finishes at the next callback.
    retired_settings: Vec<CommandId>,
    observed: HashMap<String, Observation>,
    native_protection: HashSet<String>,
    unconfirmed_protection: HashSet<String>,
    /// Frame-fed: source observations whose order has not been ingested yet.
    pending_observed: HashMap<String, NativeMetadata>,
    /// The account's mode was read: by this engine, or by its data source (VENUE_STATE).
    mode_known: bool,
    /// Set by this engine's own evidence: `Some(true)` read or written, `Some(false)`
    /// refused by BingX, so the stored mode is unknown until read again.
    mode_change: Option<bool>,
    /// Completed mode writes, and refusals that overtook a read: a read sent before the
    /// latest one may answer with the old mode.
    mode_writes: u64,
    /// The command whose mode read is in flight, and the commands waiting on it, in order.
    mode_read: Option<Preflight>,
    mode_waiters: Vec<position_mode::ModeWaiter>,
    mode_blank_reported: bool,
    /// tradeMinUSDT by contract id. Market limits carry no value minimum.
    min_order_value: HashMap<String, f64>,
    /// tradingRules limit-price ratios by contract id, with their receipt time.
    price_bands: HashMap<String, (PriceBand, f64)>,
    /// Bracket entries this client placed, by native id (TEAL-179).
    links: cascade::Links,
    /// Stop moves admitted, by market: a cascade's open-orders read checks
    /// none overlapped it.
    moves: HashMap<String, u64>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Id<'a> {
    Text(#[serde(borrow)] Cow<'a, str>),
    Number(u64),
}
impl Id<'_> {
    fn text(&self) -> String {
        match self {
            Self::Text(s) => s.to_string(),
            Self::Number(n) => n.to_string(),
        }
    }
}
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Data<'a> {
    #[serde(default, borrow)]
    order_id: Option<Id<'a>>,
    #[serde(default, borrow, rename = "orderID")]
    order_id_text: Option<Id<'a>>,
    #[serde(default, borrow)]
    symbol: Cow<'a, str>,
    #[serde(default, borrow)]
    status: Cow<'a, str>,
    #[serde(default, borrow)]
    quantity: Option<Number<'a>>,
    #[serde(default, borrow, alias = "filled")]
    executed_qty: Option<Number<'a>>,
    #[serde(default, borrow, deserialize_with = "object_order")]
    order: Option<Box<Data<'a>>>,
    #[serde(default, borrow)]
    new_order_id: Option<Id<'a>>,
    #[serde(default, borrow, deserialize_with = "object_order")]
    new_order_response: Option<Box<Data<'a>>>,
    #[serde(default, borrow)]
    cancel_result: Cow<'a, str>,
    #[serde(default, borrow)]
    cancel_order_id: Option<Id<'a>>,
    #[serde(default, borrow)]
    new_order_result: Cow<'a, str>,
    #[serde(default, borrow)]
    replace_result: Cow<'a, str>,
    // Raw, so an odd reason never makes an accepted reply unreadable.
    #[serde(default, borrow)]
    cancel_msg: Option<&'a serde_json::value::RawValue>,
    #[serde(default, borrow)]
    replace_msg: Option<&'a serde_json::value::RawValue>,
    #[serde(default)]
    failed: Option<Vec<serde::de::IgnoredAny>>,
}
impl Data<'_> {
    fn has_order_claim(&self) -> bool {
        self.cancel_order_id.is_some()
            || self.order_id.is_some()
            || self.order_id_text.is_some()
            || self.new_order_id.is_some()
            || self.order.is_some()
            || self.new_order_response.is_some()
            || !self.status.is_empty()
            || self.quantity.is_some()
            || !self.cancel_result.is_empty()
            || !self.new_order_result.is_empty()
            || !self.replace_result.is_empty()
    }
    fn evidence_ids(&self, ids: &mut Vec<String>) {
        for id in self
            .order_id
            .iter()
            .chain(self.order_id_text.iter())
            .chain(self.new_order_id.iter())
            .chain(self.cancel_order_id.iter())
        {
            let id = id.text();
            if !id.trim().is_empty() {
                ids.push(id);
            }
        }
        for nested in self.order.iter().chain(self.new_order_response.iter()) {
            nested.evidence_ids(ids);
        }
    }

    fn id(&self) -> Result<Option<String>, String> {
        let nested = self.order.as_ref().map(|o| o.id()).transpose()?.flatten();
        // The legacy capture sends a blank `orderID` alias beside the real
        // `orderId`; a blank alias names nothing, but a blank `orderId` still fails.
        matching_id(
            self.order_id_text
                .as_ref()
                .map(Id::text)
                .filter(|id| !id.trim().is_empty())
                .into_iter()
                .chain(self.order_id.as_ref().map(Id::text))
                .chain(nested),
        )
    }
    fn matches_symbol(&self, symbol: &str) -> bool {
        (self.symbol.is_empty() || self.symbol.replace('-', "") == symbol)
            && self.order.as_ref().is_none_or(|o| o.matches_symbol(symbol))
            && self
                .new_order_response
                .as_ref()
                .is_none_or(|o| o.matches_symbol(symbol))
    }
    fn proves_cancel(&self, ids: &[String]) -> bool {
        ids.len() == 1
            && self.id().ok().flatten().as_deref() == Some(&ids[0])
            && (matches!(self.status.as_ref(), "CANCELED" | "CANCELLED" | "EXPIRED")
                || self.order.as_ref().is_some_and(|o| o.proves_cancel(ids)))
            && (self.executed_qty.as_ref().is_some_and(|n| n.value() == 0.0)
                || self.order.as_ref().is_some_and(|o| o.proves_cancel(ids)))
            && self.canceled().is_ok()
            && self.unfilled()
            && self.failed.as_ref().is_none_or(Vec::is_empty)
    }
    fn unfilled(&self) -> bool {
        self.executed_qty.as_ref().is_none_or(|n| n.value() == 0.0)
            && self.order.as_ref().is_none_or(|o| o.unfilled())
    }
    fn canceled(&self) -> Result<(), String> {
        if !self.status.is_empty()
            && !matches!(self.status.as_ref(), "CANCELED" | "CANCELLED" | "EXPIRED")
        {
            return Err(format!(
                "BingX cancellation acknowledgement reports order status {}",
                self.status
            ));
        }
        if let Some(order) = &self.order {
            order.canceled()?;
        }
        Ok(())
    }
    fn accepted(&self) -> Result<(), String> {
        if !self.status.is_empty()
            && !matches!(
                self.status.as_ref(),
                "NEW" | "OPEN" | "PENDING" | "WORKING" | "PARTIALLY_FILLED" | "FILLED"
            )
        {
            return Err(format!(
                "BingX acknowledgement reports order status {}",
                self.status
            ));
        }
        if let Some(order) = &self.order {
            order.accepted()?;
        }
        Ok(())
    }
}
fn matching_id(ids: impl Iterator<Item = String>) -> Result<Option<String>, String> {
    let mut result = None;
    for id in ids {
        if id.trim().is_empty() {
            return Err("BingX acknowledgement contains an empty order id".into());
        }
        if result.as_ref().is_some_and(|previous| previous != &id) {
            return Err("BingX acknowledgement contains contradictory order ids".into());
        }
        result = Some(id);
    }
    Ok(result)
}
#[derive(Deserialize)]
#[serde(untagged)]
enum Number<'a> {
    Text(#[serde(borrow)] Cow<'a, str>),
    Bare(f64),
}
impl Number<'_> {
    fn value(&self) -> f64 {
        match self {
            Self::Text(s) => s.parse().unwrap_or(f64::NAN),
            Self::Bare(n) => *n,
        }
    }
}
#[derive(Deserialize)]
struct Envelope<'a> {
    code: i64,
    #[serde(default, borrow)]
    msg: Cow<'a, str>,
    #[serde(default, borrow, deserialize_with = "object_data")]
    data: Option<Data<'a>>,
}

fn object_data<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Data<'de>>, D::Error> {
    struct OptionalObject;
    struct Object;
    impl<'de> serde::de::Visitor<'de> for Object {
        type Value = Data<'de>;
        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a BingX acknowledgement object")
        }
        fn visit_map<M: serde::de::MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
            Data::deserialize(serde::de::value::MapAccessDeserializer::new(map))
        }
    }
    impl<'de> serde::de::Visitor<'de> for OptionalObject {
        type Value = Option<Data<'de>>;
        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a BingX acknowledgement object or null")
        }
        fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_some<D: serde::Deserializer<'de>>(
            self,
            value: D,
        ) -> Result<Self::Value, D::Error> {
            value.deserialize_map(Object).map(Some)
        }
    }
    deserializer.deserialize_option(OptionalObject)
}

fn object_order<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Box<Data<'de>>>, D::Error> {
    object_data(deserializer).map(|data| data.map(Box::new))
}
fn parse_envelope(body: &str) -> Result<Envelope<'_>, serde_json::Error> {
    if !body.trim_start().starts_with('{') {
        return Err(serde::de::Error::custom(
            "BingX acknowledgement is not an object",
        ));
    }
    serde_json::from_str(body)
}

/// The write may have executed; reconcile before resending.
fn unknown(message: impl Into<String>) -> VenueError {
    VenueError::new(message).outcome(Outcome::Unknown)
}
/// BingX's own reason, which a code-0 cancelReplace reply carries beside its results.
fn replace_reason(data: &Data<'_>) -> Option<String> {
    [data.replace_msg, data.cancel_msg]
        .into_iter()
        .flatten()
        .filter_map(|raw| serde_json::from_str::<String>(raw.get()).ok())
        .find(|reason| !reason.trim().is_empty())
}
fn result_succeeded(result: &str) -> bool {
    matches!(result, "SUCCESS" | "true" | "TRUE")
}
/// Whether a cancelReplace reply names its new order failed, with nothing beside it that says
/// otherwise: another result, a new order, or a cancel of some other order.
fn replacement_declined(data: &Data<'_>, old_id: &str) -> bool {
    let failed = |result: &str| matches!(result, "FAILED" | "false" | "FALSE");
    let results = [&data.new_order_result, &data.replace_result];
    let named = |id: &Id<'_>| !matches!(id.text().trim(), "" | "0");
    results.iter().any(|result| failed(result))
        && results
            .iter()
            .all(|result| result.is_empty() || failed(result))
        && !data.new_order_id.as_ref().is_some_and(named)
        && data.new_order_response.is_none()
        && data.id().is_ok_and(|id| id.is_none())
        && data
            .cancel_order_id
            .as_ref()
            .is_none_or(|id| !named(id) || id.text() == old_id)
}
fn present_unknown(mut error: VenueError, note: Option<&str>) -> VenueError {
    if error.venue_message.is_none() {
        error.venue_message = Some(error.message.clone().into_boxed_str().into());
    }
    error.message = match note {
        Some(note) => format!("{UNKNOWN_WORDS}. {note}"),
        None => UNKNOWN_WORDS.into(),
    };
    error.outcome = Some(Outcome::Unknown);
    error.presents = true;
    error
}
/// One signed Query Order read of a moved order's TP/SL.
fn reprove(symbol: &str, id: &str, placed: bool) -> Step {
    Step {
        receipts: Vec::new(),
        method: Method::Get,
        path: ORDER,
        params: Params::new().str("symbol", symbol).str("orderId", id),
        call: Call::Reprove {
            id: id.into(),
            placed,
        },
        role: None,
    }
}
/// Refused before any request was sent.
fn not_sent(message: impl Into<String>) -> VenueError {
    VenueError::new(message).outcome(Outcome::NotSent)
}
fn placement_id(data: &Data<'_>) -> Result<String, VenueError> {
    data.accepted()?;
    data.id()
        .map_err(unknown)?
        .ok_or_else(|| unknown("BingX place response omitted the order id"))
}
fn validated_placement(response: Response<'_>) -> Result<String, VenueError> {
    let envelope: Envelope<'_> =
        parse_envelope(response.body).map_err(|e| unknown(e.to_string()))?;
    if envelope.code != 0 {
        return Err(unknown("BingX refused placement"));
    }
    placement_id(&envelope.data.unwrap_or_default())
}

/// One job takes every order of a cancel: it goes on after a refusal, and sends every
/// entry's cancel before the first leg's.
pub(crate) fn shared_cancel() -> CancelGroup {
    CancelGroup {
        key: 1,
        max: usize::MAX,
        one_symbol: false,
    }
}

impl Trading {
    /// Retirement has no Store authority: finish its metadata writes here.
    fn settle_retired(&mut self, cx: &mut Cx<'_, Pending>) {
        for command in self.retired_settings.drain(..) {
            cx.store.metadata_write_finished(command);
        }
    }

    /// Returns whether this observation newly fenced an open order's price moves
    /// on unknown attachments, so only an open-orders read can release it.
    pub fn observe_order(
        &mut self,
        order: &Order,
        native_kind: &str,
        position_side: &str,
        attached: Option<bool>,
        native_status: &str,
    ) -> bool {
        let attached = attached.or_else(|| {
            self.observed.get(&order.id).and_then(|known| {
                (matches!(native_kind, "LIMIT" | "MARKET")
                    && known.native_kind == native_kind
                    && known.position_side == position_side
                    && known.original.is_none()
                    && !self.unconfirmed_protection.contains(&order.id))
                .then_some(known.attached)
                .flatten()
            })
        });
        if let Some(parent) = order.parent_id.as_ref() {
            self.observe_protection_evidence(parent.clone(), true);
        }
        if attached == Some(true) {
            self.observe_protection_evidence(order.id.clone(), true);
        }
        if order.status != OrderStatus::Open {
            self.observe_terminal_order(&order.id);
            return false;
        }
        let newly_fenced = if attached.is_none() {
            self.note_attachment_seen(&order.id);
            self.observe_protection_evidence(order.id.clone(), false)
        } else {
            self.unconfirmed_protection.remove(&order.id);
            false
        };
        let attached = if attached == Some(true) || self.native_protection.contains(&order.id) {
            self.observe_protection_evidence(order.id.clone(), true);
            Some(true)
        } else {
            attached
        };
        self.observed.insert(
            order.id.clone(),
            Observation {
                order: order.clone(),
                native_kind: native_kind.into(),
                position_side: position_side.into(),
                attached,
                native_status: native_status.into(),
                original: None,
            },
        );
        newly_fenced
    }

    /// `id` showed TP/SL, or was still open without ruling them out.
    pub(crate) fn note_attachment_seen(&mut self, id: &str) {
        for run in self.jobs.values_mut() {
            run.job.attachment_seen |= run.job.amend_source.as_deref() == Some(id);
        }
    }

    /// Returns whether absent evidence newly fenced `id` on unknown attachments.
    pub(crate) fn observe_protection_evidence(&mut self, id: String, attached: bool) -> bool {
        for run in self.jobs.values_mut() {
            if run.job.amend_source.as_deref() == Some(id.as_str()) {
                run.job.attachment_unconfirmed = true;
                run.job.attachment_evidence = true;
                run.job.attachment_seen |= attached;
                run.job.attachment_cause.get_or_insert_with(|| {
                    if attached {
                        LINKED_DURING
                    } else {
                        UNKNOWN_DURING
                    }
                    .into()
                });
            }
        }
        if !attached {
            let protected = self.native_protection.contains(&id);
            return self.unconfirmed_protection.insert(id) && !protected;
        }
        if let Some(seen) = self.observed.get_mut(&id) {
            seen.attached = Some(true);
        }
        self.native_protection.insert(id);
        false
    }

    pub(crate) fn observe_terminal_order(&mut self, id: &str) {
        self.observed.remove(id);
        let mut pending = false;
        for run in self.jobs.values_mut() {
            if run.job.amend_source.as_deref() == Some(id) {
                run.job.amend_source_terminal = true;
                pending = true;
            }
        }
        if !pending {
            self.unconfirmed_protection.remove(id);
        }
    }

    pub(crate) fn observe_original(&mut self, id: &str, original: Option<protection::Original>) {
        if let Some(seen) = self.observed.get_mut(id) {
            seen.original = original;
        }
    }

    pub fn retain_open_orders(&mut self, store: &safe_cex_engine::Store) {
        self.observed.retain(|id, _| {
            store
                .order(id)
                .is_some_and(|o| o.status == OrderStatus::Open)
        });
    }

    pub fn command(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        credentials: Option<&Credentials>,
        command: Command,
        on_entry: impl FnOnce(&mut Cx<'_, Pending>),
    ) -> bool {
        self.settle_retired(cx);
        if !matches!(
            &command,
            Command::PlaceOrders { .. }
                | Command::CancelOrders { .. }
                | Command::AmendOrder { .. }
                | Command::CancelSymbolOrders { .. }
                | Command::SetLeverage { .. }
                | Command::SetMarginType { .. }
                | Command::SetPositionMode { .. }
        ) {
            return false;
        }
        // A cascade, or an unidentified entry's open-orders check, signs reads.
        let cascades = matches!(&command, Command::CancelOrders { ids, .. }
            if cascade::any_linked(cx.store, &self.links, ids)
                || !cascade::unidentified(cx, &self.links, ids).is_empty());
        // A price move may re-read the replaced order's TP/SL (TEAL-510).
        let reads = cascades || matches!(&command, Command::AmendOrder { price: Some(_), .. });
        let needs_mode = self.needs_mode(cx, &command);
        let reads = reads || needs_mode || matches!(&command, Command::SetLeverage { .. });
        let Some(entry) = Entry::begin(cx, credentials, reads) else {
            return true;
        };
        if let Some(credentials) = credentials.filter(|_| needs_mode) {
            on_entry(cx);
            self.await_mode(cx, credentials, entry, command);
            return true;
        }
        self.run_command(cx, credentials, entry, command, on_entry)
    }

    /// Plans a command whose position mode, where it needs one, is known.
    fn run_command(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        credentials: Option<&Credentials>,
        entry: Entry,
        command: Command,
        on_entry: impl FnOnce(&mut Cx<'_, Pending>),
    ) -> bool {
        let (id, result) = match command {
            Command::PlaceOrders { command, orders } => {
                (command, self.place(cx, &orders).map_err(VenueError::from))
            }
            Command::CancelOrders { command, ids } => (
                command,
                self.cancel_orders(cx, &ids).map_err(VenueError::from),
            ),
            Command::AmendOrder {
                command,
                id,
                price,
                amount,
            } => (command, self.amend(cx, &id, price, amount)),
            Command::CancelSymbolOrders { command, symbol } => (
                command,
                self.cancel_all(cx, &symbol).map_err(VenueError::from),
            ),
            Command::SetLeverage {
                command,
                symbol,
                leverage,
                side,
            } => (
                command,
                self.leverage(cx, &symbol, leverage, side)
                    .map_err(VenueError::from),
            ),
            Command::SetMarginType {
                command,
                symbol,
                isolated,
            } => (
                command,
                self.margin(cx, &symbol, isolated).map_err(VenueError::from),
            ),
            Command::SetPositionMode {
                command,
                hedged,
                symbol: _,
            } => {
                let plan = if cx.store.positions().iter().any(|p| p.contracts > 0.0)
                    || cx
                        .store
                        .orders()
                        .iter()
                        .any(|o| o.status == OrderStatus::Open)
                {
                    Err(
                        "Close positions and cancel open orders before switching position mode"
                            .into(),
                    )
                } else {
                    Ok(one(
                        Method::Post,
                        crate::paths::POSITION_MODE,
                        Params::new()
                            .str("dualSidePosition", if hedged { "true" } else { "false" }),
                        Call::Mode { hedged },
                    ))
                };
                (command, plan)
            }
            _ => return false,
        };
        if credentials.is_none() {
            let error = not_sent("BingX trading requires an API key and secret");
            entry.reject(cx, error.kind(ErrorKind::AuthInvalid));
            return true;
        }
        if self.jobs.contains_key(&id) {
            entry.reject(cx, not_sent("Command id is already in progress"));
            return true;
        }
        match result {
            Ok(job) => {
                if job
                    .guard
                    .as_ref()
                    .is_some_and(|guard| guard.needs_reference(cx.store, &self.references, cx.now))
                {
                    on_entry(cx);
                    self.read_reference(cx, entry, id, job);
                } else if let Some(need) = job.band.as_ref().and_then(|b| b.need(self, cx.now)) {
                    on_entry(cx);
                    self.read_band(cx, entry, id, job, need, 0);
                } else {
                    self.admit_job(cx, credentials, entry, id, job, on_entry);
                }
            }
            Err(error) => {
                on_entry(cx);
                entry.reject(
                    cx,
                    error
                        .outcome(Outcome::NotSent)
                        .kind(ErrorKind::InvalidInput),
                );
            }
        }
        true
    }

    fn admit_job(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        credentials: Option<&Credentials>,
        entry: Entry,
        id: CommandId,
        job: Job,
        on_entry: impl FnOnce(&mut Cx<'_, Pending>),
    ) {
        let count = job.steps.len();
        let writes = Journals::new(&job.steps);
        let admitted = if job.continue_on_error {
            entry.admit_independent(cx, count).map(|plan| (plan, None))
        } else {
            entry
                // A repeated leverage change completes despite the refusal it answers;
                // `advance` still fails any job holding an error.
                .admit_serial(cx, count, job.leverage.is_some())
                .map(|(plan, slot)| (plan, Some(slot)))
        };
        if let Some((plan, next)) = admitted {
            on_entry(cx);
            for step in &job.steps {
                if let Call::Replace { old_id } = &step.call
                    && let Some(order) = cx.store.order(old_id)
                {
                    self.links.retain_entry(order);
                }
            }
            if job.replaces_cancelled.is_some()
                && let Some(guard) = &job.guard
            {
                *self
                    .moves
                    .entry(cascade::move_key(&guard.order.symbol))
                    .or_default() += 1;
            }
            self.retain_open_orders(cx.store);
            self.jobs.insert(
                id,
                Run {
                    #[cfg(test)]
                    refusals: self.refusals.clone(),
                    job,
                    writes,
                    plan,
                    next,
                    native_ids: Vec::new(),
                    error: None,
                },
            );
            self.advance(cx, credentials, id);
        }
    }

    fn advance(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        credentials: Option<&Credentials>,
        command: CommandId,
    ) {
        let Some(run) = self.jobs.get_mut(&command) else {
            return;
        };
        let attachment_unconfirmed = run
            .job
            .source_in_doubt(&self.native_protection, &self.unconfirmed_protection)
            && run.job.moved_protection != Some(MovedProtection::Kept);
        run.job.attachment_unconfirmed |=
            attachment_unconfirmed && (run.job.cancelled || !run.native_ids.is_empty());
        if run.error.is_some() && !run.job.continue_on_error && !run.job.continue_after_refusal {
            let plan = run.plan.clone();
            let error = run
                .error
                .clone()
                .unwrap_or_else(|| unknown("BingX write failed"));
            let error = run.failure(error);
            let _ = cx.fail_plan(&plan, error);
            return;
        }
        let reproving = matches!(
            run.job.steps.front().map(|step| &step.call),
            Some(Call::Reprove { .. })
        );
        if attachment_unconfirmed && !run.job.cancelled && !run.job.steps.is_empty() && !reproving {
            let error = not_sent(
                "BingX order protection became linked or unconfirmed during amendment; pending replacement withheld. Check the order and protection.",
            );
            let error = run.failure(error);
            let _ = cx.fail_plan(&run.plan, error);
            return;
        }
        if let Some(step) = run.job.steps.pop_front() {
            if let (
                Call::Cancel {
                    link: Some(link), ..
                },
                Some(cascade),
            ) = (&step.call, run.job.cascade.as_mut())
            {
                cascade.sent(*link);
            }
            let write = run.writes.begin(&step);
            let plan = run.plan.clone();
            let next = match run.next.take() {
                Some(slot) => Ok(slot),
                None => cx
                    .plan_slots(&plan)
                    .and_then(|slots| slots.into_iter().next().ok_or(Error::State)),
            };
            let slot = match next {
                Ok(slot) => slot,
                Err(error) => {
                    let error = error.venue_error().outcome(Outcome::NotSent);
                    if run.put_back_unsent(cx.store, &step.call, &error) {
                        run.writes.record_failure(write, &step.call, error);
                        return self.advance(cx, credentials, command);
                    }
                    let error = run.never_sent(&step.call, error);
                    let error = run.refuse(write, step, error);
                    let _ = cx.fail_plan(&plan, error);
                    return;
                }
            };
            let intent = match &step.call {
                Call::Place => Some(Intent::Place),
                Call::Leverage { .. } | Call::Margin { .. } | Call::Mode { .. } => {
                    Some(Intent::Setting)
                }
                _ => None,
            };
            #[cfg(test)]
            let refused = (intent == Some(Intent::Place))
                .then(|| run.refusals.lock().unwrap().legs.pop_front())
                .flatten();
            #[cfg(not(test))]
            let refused = None;
            let issued = match intent {
                _ if let Some(reason) = refused => Err(reason),
                Some(intent) => cx.plan_leg_context_with_intent(&plan, &slot, intent),
                None => cx.plan_leg_context(&plan, &slot),
            };
            let context = match issued {
                Ok(context) => context,
                Err(error) => {
                    let error = error.venue_error().outcome(Outcome::NotSent);
                    if run.put_back_unsent(cx.store, &step.call, &error) {
                        run.writes.record_failure(write, &step.call, error);
                        run.next = Some(slot);
                        return self.advance(cx, credentials, command);
                    }
                    let error = run.never_sent(&step.call, error);
                    let error = run.refuse(write, step, error);
                    let _ = cx.fail_plan(&plan, error);
                    return;
                }
            };
            if matches!(
                &step.call,
                Call::Leverage { .. } | Call::Margin { .. } | Call::Mode { .. }
            ) {
                let scope = match &step.call {
                    Call::Leverage { symbol, .. } | Call::Margin { symbol, .. } => {
                        Some(symbol.as_str())
                    }
                    _ => None,
                };
                if let Err(error) = cx.store.metadata_write_started(command, scope) {
                    let error = error.outcome(Outcome::NotSent);
                    run.writes.record_failure(write, &step.call, error.clone());
                    let error = run.failure(error);
                    let _ = cx.fail_plan(&plan, error);
                    return;
                }
            }
            let mut words = run
                .job
                .unknown_words()
                .unwrap_or_else(|| UNKNOWN_WORDS.into());
            // An engine-sealed failure shows these words: they carry the cascade's report.
            if let Some(detail) = run.sealed_detail() {
                words = format!("{words} {detail}");
            }
            if reproving {
                words = run
                    .job
                    .replaced_unconfirmed(Some("the BingX re-read did not answer"));
            }
            if matches!(step.call, Call::ReadMode)
                && let Some(refusal) = run.job.mode_refusal()
            {
                words = refusal.message;
            }
            if cx.independent_write_plan_active(&context) {
                words = UNKNOWN_WORDS.into();
            }
            let _ = cx.present_plan_failure(&plan, words);
            let protective = run.job.guard.is_some() && matches!(step.call, Call::Cancel { .. });
            let replacement =
                run.job.guard.is_some() && run.job.cancelled && matches!(step.call, Call::Place);
            let banded = run.job.band.is_some()
                && matches!(step.call, Call::Cancel { .. } | Call::Replace { .. });
            let shape = diagnostics::capture(
                cx,
                &step,
                run.job.guard.as_ref(),
                &self.observed,
                &self.replacement_ids,
            );
            cx.command_progress(command, step.receipts);
            self.queue(
                cx,
                credentials,
                Request {
                    shape,
                    write,
                    command,
                    call: step.call,
                    plan,
                    slot,
                    context,
                    method: step.method,
                    path: step.path,
                    params: step.params,
                    protective,
                    replacement,
                    banded,
                },
            );
        } else {
            let plan = run.plan.clone();
            let refusal = run.cascade_refusal();
            if let Some(error) = run.error.clone().or(refusal).or_else(|| {
                run.job
                    .attachment_unconfirmed
                    .then(|| unknown("Attached protection is unconfirmed"))
            }) {
                let error = run.failure(error);
                let _ = cx.fail_plan(&plan, error);
                return;
            }
            let result = serde_json::to_string(&run.native_ids).unwrap_or_default();
            let _ = cx.done_plan(&plan, result);
        }
    }

    fn queue(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        credentials: Option<&Credentials>,
        request: Request,
    ) {
        let Some(credentials) = credentials else {
            let plan = request.plan.clone();
            let error = not_sent("BingX credentials unavailable").kind(ErrorKind::AuthInvalid);
            let error = if let Some(run) = self.jobs.get_mut(&request.command) {
                let error = run.never_sent(&request.call, error);
                run.writes
                    .record_failure(request.write, &request.call, error.clone());
                run.failure(error)
            } else {
                error
            };
            let _ = cx.fail_plan(&plan, error);
            return;
        };
        let recipe = crate::sign::dispatch::Http::new(
            credentials.primary.clone(),
            request.method,
            request.path,
            request.params.clone(),
        );
        let (url, _, body) = recipe.unsigned();
        let plan = request.plan.clone();
        if let Err((pending, error)) = cx.request_signed_managed(
            request.context.clone(),
            None,
            request.method,
            url,
            body,
            Box::new(recipe),
            Pending::Trade(request),
        ) {
            if let Some(request) = pending.into_trade() {
                self.on_sign_failed(cx, Some(credentials), request, error.venue_error());
            } else {
                let _ = cx.fail_plan(&plan, error.venue_error());
            }
        }
    }

    pub fn on_sign_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        credentials: Option<&Credentials>,
        request: Request,
        mut error: VenueError,
    ) {
        self.settle_retired(cx);
        cx.store.metadata_write_finished(request.command);
        let Some(run) = self
            .jobs
            .get_mut(&request.command)
            .filter(|run| run.plan.owner() == request.plan.owner())
        else {
            return;
        };
        // A lost confirmation read keeps the replaced order's TP/SL warning.
        if matches!(request.call, Call::Reprove { .. }) {
            // The engine's deadline text; hosts classify it the same way.
            let late = error.message.starts_with("Request timed out");
            run.job.attachment_cause.get_or_insert_with(|| {
                if late {
                    "the BingX re-read did not answer in time"
                } else {
                    "the BingX re-read failed"
                }
                .into()
            });
            let error = run.job.after_read.take().unwrap_or_else(|| {
                unknown(format!(
                    "BingX could not re-read the replaced order: {}",
                    error.message
                ))
            });
            let error = run.failure(error);
            let _ = cx.fail_plan(&request.plan, error);
            return;
        }
        // A lost mode re-read leaves BingX's refusal as the answer: nothing was set.
        if matches!(request.call, Call::ReadMode) {
            let error = run.failure(run.job.mode_refusal().unwrap_or(error));
            let _ = cx.fail_plan(&request.plan, error);
            return;
        }
        // A lost cascade read writes nothing: the entry cancel already settled. Where later calls
        // may go on, it is an unreadable answer: only that entry keeps its legs (TEAL-1361).
        if let Call::Read { link } = request.call {
            if cx.independent_write_plan_active(&request.context) {
                let lost = Response {
                    status: 0,
                    headers: "",
                    body: "",
                };
                return self.cascade_read(cx, credentials, request, link, lost);
            }
            let error = VenueError::new(format!(
                "BingX’s follow-up check after the cancel failed: {}",
                error.message
            ));
            run.abandon(&error);
            let error = run.failure(error);
            let _ = cx.fail_plan(&request.plan, error);
            return;
        }
        if let (
            Call::Cancel {
                link: Some(link), ..
            },
            Some(cascade),
            Some(Outcome::NotSent),
        ) = (&request.call, run.job.cascade.as_mut(), error.outcome)
        {
            cascade.not_sent(*link, "its cancel wasn’t sent");
        }
        let unclear = !matches!(error.outcome, Some(Outcome::NotSent | Outcome::Rejected));
        run.job.attachment_unconfirmed |= (run.job.cancelled || unclear)
            && run
                .job
                .source_in_doubt(&self.native_protection, &self.unconfirmed_protection);
        // The old order goes back only when its replacement certainly never left.
        if run.put_back_unsent(cx.store, &request.call, &error) {
            run.writes
                .record_failure(request.write, &request.call, error.clone());
            match Self::settle_call(cx, run, &request) {
                Ok(()) => return self.advance(cx, credentials, request.command),
                Err(reason) => error = reason.venue_error(),
            }
        }
        // A transport loss arrives here too; only a call never sent is certainly not live.
        let note = partial_failure_note(run, &request, error.outcome != Some(Outcome::NotSent));
        let unsent = run.unsent_after_cancel(&request.call, &error);
        let error = if unsent {
            run.never_sent(&request.call, error)
        } else if unclear && run.job.guard.is_none() {
            present_unknown(error, None)
        } else if run.job.cancelled {
            run.job.protection_error(error)
        } else if let Some(words) = run.job.unknown_words().filter(|_| unclear) {
            // A lost guarded cancel may have landed: the user checks protection first.
            let mut error = present_unknown(error, None);
            error.message = words;
            error
        } else {
            error
        };
        run.writes
            .record_failure(request.write, &request.call, error.clone());
        let _ = run.error.get_or_insert(error.clone());
        if run.job.continue_on_error
            && error.outcome == Some(Outcome::NotSent)
            && cx
                .finish_plan_failed_call(&request.plan, &request.slot, &request.context)
                .is_ok()
        {
            self.advance(cx, credentials, request.command);
            return;
        }
        if matches!(
            request.call,
            Call::Cancel {
                link: Some(cascade::Link::Leg(..)),
                ..
            }
        ) && cx.independent_write_plan_active(&request.context)
            && Self::settle_call(cx, run, &request).is_ok()
        {
            self.advance(cx, credentials, request.command);
            return;
        }
        run.abandon(&error);
        // `never_sent` already says what is gone.
        if let Some(note) = note.filter(|_| !unsent) {
            let error = run.failure(error);
            let _ = cx.fail_plan_noted(&request.plan, error, &note);
        } else {
            let error = run.failure(error);
            let _ = cx.fail_plan(&request.plan, error);
        }
    }

    fn journal_failure(&mut self, request: &Request, error: VenueError) -> VenueError {
        let Some(run) = self
            .jobs
            .get_mut(&request.command)
            .filter(|run| run.plan.owner() == request.plan.owner())
        else {
            return error;
        };
        run.writes
            .record_failure(request.write, &request.call, error.clone());
        run.failure(error)
    }

    /// A proven reply the engine refused to record fails like any other terminal.
    fn fail_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: &Request,
        status: u16,
        error: VenueError,
    ) {
        let error = self.journal_failure(request, error);
        match self
            .jobs
            .get(&request.command)
            .filter(|run| run.plan.owner() == request.plan.owner())
        {
            Some(run) => run.fail_reporting(cx, request, status, error),
            None => {
                let _ = cx.fail_plan(&request.plan, error);
            }
        }
    }
    pub fn on_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        credentials: Option<&Credentials>,
        request: Request,
        error: &str,
    ) {
        self.on_sign_failed(
            cx,
            credentials,
            request,
            unknown(error).kind(ErrorKind::Network),
        );
    }
    /// Returns the waiting command to wake, if the retired one held its mode read.
    pub(crate) fn retired(&mut self, retired: &HttpOwnerRetirement) -> Option<Preflight> {
        let commands = self
            .jobs
            .iter()
            .filter_map(|(command, run)| retired.matches_plan(&run.plan).then_some(*command))
            .collect::<Vec<_>>();
        for command in commands {
            if let Some(run) = self.jobs.remove(&command) {
                self.links.retired(&run);
                if run.job.amend_source_terminal
                    && let Some(source) = run.job.amend_source
                    && !self
                        .jobs
                        .values()
                        .any(|other| other.job.amend_source.as_deref() == Some(source.as_str()))
                {
                    self.unconfirmed_protection.remove(&source);
                }
            }
            self.retired_settings.push(command);
        }
        self.mode_owner_retired(retired)
    }

    pub(crate) fn unproven_evidence(
        &self,
        request: &Request,
        body: &str,
        proof: &mut safe_cex_engine::request_context::UnprovenEvidence,
    ) {
        evidence(body, proof);
        if let Some(run) = self
            .jobs
            .get(&request.command)
            .filter(|run| run.plan.owner() == request.plan.owner())
        {
            // The engine seals this terminal itself: it still names the cascade's legs.
            if !matches!(
                request.call,
                Call::Cancel {
                    link: Some(cascade::Link::Leg(..)),
                    ..
                }
            ) {
                run.sealed_evidence(proof);
            }
        }
    }

    /// BingX refused the cancel of a stop on its own with [`context::SYMBOL_NOT_EXIST`]. The
    /// engine then holds it for a read, and this error is what it reports if none proves the
    /// stop gone.
    fn doubted_stop(
        &self,
        cx: &mut Cx<'_, Pending>,
        request: &Request,
        status: u16,
        envelope: Option<&Envelope<'_>>,
    ) -> Option<VenueError> {
        let Call::Cancel {
            ids,
            absent_ok: true,
            stop: true,
            link: None,
            ..
        } = &request.call
        else {
            return None;
        };
        let ([id], Some(envelope)) = (ids.as_slice(), envelope) else {
            return None;
        };
        if envelope.code != context::SYMBOL_NOT_EXIST || !(200..300).contains(&status) {
            return None;
        }
        let native = Native {
            code: NativeCode::Int(envelope.code),
            message: &envelope.msg,
        };
        let said = format!("BingX {}: {}", envelope.code, envelope.msg);
        let fact = cx.classify_write(&request.context, &TABLE, Some(&native), said);
        let error = present_unknown(fact.ok()?.error().clone(), None);
        cx.cancel_doubted(request.command, id, error.clone())
            .then_some(error)
    }

    pub fn on_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        credentials: Option<&Credentials>,
        mut request: Request,
        response: Response<'_>,
        reads: ReadsRow,
        on_effects: impl FnOnce(&mut Cx<'_, Pending>, &Request),
    ) {
        self.settle_retired(cx);
        if !request.validate(cx) {
            return;
        }
        if let Call::Read { link } = request.call {
            return self.cascade_read(cx, credentials, request, link, response);
        }
        if matches!(request.call, Call::Reprove { .. }) {
            return self.reprove_read(cx, credentials, request, response, reads);
        }
        if matches!(request.call, Call::ReadMode) {
            return self.mode_reread(cx, credentials, request, response);
        }
        let envelope = parse_envelope(response.body);
        let data = envelope.as_ref().ok().and_then(|e| e.data.as_ref());
        let mut evidence = Vec::new();
        if let Some(data) = data {
            data.evidence_ids(&mut evidence);
        }
        let call = &request.call;
        let guarded = self
            .jobs
            .get(&request.command)
            .is_some_and(|r| r.job.guard.is_some());
        let rate_limited = guarded
            && (response.status == 429 || envelope.as_ref().is_ok_and(|e| e.code == 100410));
        let consistent_symbol = self
            .jobs
            .get(&request.command)
            .and_then(|r| r.job.guard.as_ref())
            .is_none_or(|g| data.is_none_or(|d| d.matches_symbol(&g.order.symbol)));
        let current_unfilled = self
            .jobs
            .get(&request.command)
            .and_then(|r| r.job.guard.as_ref())
            .is_none_or(|g| {
                // The cancel's final Claim required the row, so a missing one was dropped by
                // a later snapshot (EM6); as in `check_replacement`, only a present row contradicts.
                cx.store.order(&g.order.id).is_none_or(|o| {
                    let mut current = o.clone();
                    current.status = g.order.status;
                    current.last_update = g.order.last_update;
                    // Late linkage changes protection knowledge, not zero-fill cancel proof.
                    current.parent_id = g.order.parent_id.clone();
                    matches!(o.status, OrderStatus::Open | OrderStatus::Canceled)
                        && o.filled == 0.0
                        && current == g.order
                })
            });
        let cancel_proven = consistent_symbol
            && current_unfilled
            && match call {
                Call::Cancel { ids, .. } => data.is_some_and(|d| d.proves_cancel(ids)),
                _ => false,
            };
        let missing_cancel_proof = guarded
            && envelope.as_ref().is_ok_and(|e| e.code == 0)
            && matches!(call, Call::Cancel { .. })
            && !cancel_proven;
        let missing_order = ((200..300).contains(&response.status) || response.status == 400)
            && matches!(
                call,
                Call::Cancel { .. } | Call::Amend { .. } | Call::Replace { .. }
            )
            && envelope
                .as_ref()
                .is_ok_and(|e| context::missing_order(e.code, &e.msg));
        if missing_order {
            let _ = cx.present_plan_failure(&request.plan, MISSING_ORDER_WORDS);
        }
        let doubt = self.doubted_stop(cx, &request, response.status, envelope.as_ref().ok());
        let absent = doubt.is_some()
            || envelope
                .as_ref()
                .is_ok_and(|e| e.code == 80016 || missing_order)
                && !guarded
                && matches!(
                    call,
                    Call::Cancel {
                        absent_ok: true,
                        ..
                    }
                );
        // Only an unguarded limit move still uses cancelReplace.
        let canceled = !guarded
            && matches!(call, Call::Replace { .. })
            && data.is_some_and(|data| result_succeeded(&data.cancel_result));
        let venue_refused = envelope.as_ref().is_ok_and(|e| {
            e.code != 0
                && matches!(
                    TABLE.verdict(
                        &Native {
                            code: NativeCode::Int(e.code),
                            message: &e.msg,
                        },
                        Intent::Place,
                    ),
                    Verdict::Refused(_) | Verdict::RefusedCause(_) | Verdict::RefusedResend(_)
                )
        });
        let replace_reason = data
            .filter(|_| matches!(call, Call::Replace { .. }))
            .and_then(replace_reason);
        // BingX answered both halves: the original is cancelled and nothing replaced it. A
        // duplicate client ID may name an order that is live, so it proves no such thing.
        let declined = canceled
            && (200..300).contains(&response.status)
            && envelope.as_ref().is_ok_and(|e| {
                (e.code == 0 || venue_refused)
                    && !context::names_duplicate_client_id(&e.msg)
                    && !replace_reason
                        .as_deref()
                        .is_some_and(context::names_duplicate_client_id)
            })
            && match call {
                Call::Replace { old_id } => {
                    data.is_some_and(|data| replacement_declined(data, old_id))
                }
                _ => false,
            };
        let decoded = envelope
            .as_ref()
            .map_err(|e| unknown(format!("Invalid BingX trading response: {e}")))
            .and_then(|e| {
                if e.code != 0 && !absent {
                    return Err(unknown(if missing_order {
                        MISSING_ORDER_WORDS.into()
                    } else {
                        format!("BingX {}: {}", e.code, e.msg)
                    }));
                }
                decode(
                    &request.call,
                    e.data.as_ref().unwrap_or(&Data::default()),
                    absent,
                )
            });
        let decoded = if guarded && (rate_limited || missing_cancel_proof) {
            Err(unknown(if rate_limited {
                "BingX didn’t confirm this change. Check your open orders before trying again."
            } else {
                "BingX didn’t confirm this order’s cancellation. Check your open orders before trying again."
            }))
        } else {
            decoded
        };
        // A guarded replacement must prove a NEW order on the edited symbol.
        let unproven_replacement = self
            .jobs
            .get(&request.command)
            .and_then(|r| r.job.guard.as_ref())
            .filter(|guard| {
                matches!(call, Call::Place)
                    && decoded.as_ref().is_ok_and(|ids| {
                        !consistent_symbol
                            || ids.is_empty()
                            || ids.iter().any(|id| id == &guard.order.id)
                    })
            });
        let placement_unproven = unproven_replacement.is_some();
        let decoded = match unproven_replacement {
            Some(guard) => Err(unknown(format!(
                "BingX didn’t confirm a new {} order. Check your open orders before trying again.",
                guard.order.symbol
            ))),
            None => decoded,
        };
        let result = if let (true, Ok(ids)) = (
            envelope.as_ref().is_ok_and(|e| e.code == 0),
            decoded.as_ref(),
        ) {
            let ids = ids.clone();
            match cx.http_write_fact(
                &request.context,
                WriteFact::Accepted {
                    order_ids: ids.clone(),
                },
                None,
            ) {
                Ok(_) => Ok(ids),
                Err(error) => {
                    let error = error.venue_error().outcome(Outcome::Unknown);
                    self.fail_response(cx, &request, response.status, error);
                    return;
                }
            }
        } else {
            let mut message = decoded
                .as_ref()
                .err()
                .map(|error| error.message.clone())
                .unwrap_or_else(|| "BingX order is already absent".into());
            let partial_note = self
                .jobs
                .get(&request.command)
                .and_then(|run| partial_failure_note(run, &request, !venue_refused));
            if let Some(note) = &partial_note {
                message = format!("{note}: {message}");
            }
            if declined {
                message = envelope
                    .as_ref()
                    .ok()
                    .filter(|e| e.code != 0 && !e.msg.is_empty())
                    .map(|e| e.msg.to_string())
                    .or_else(|| replace_reason.clone())
                    .unwrap_or_default();
            }
            // Gateway codes (100xxx) and stale timestamps precede the backend's cancel;
            // any other refusal may follow it under STOP_ON_FAILURE (TEAL-32).
            let replace_may_have_cancelled = matches!(call, Call::Replace { .. })
                && !canceled
                && envelope.as_ref().is_ok_and(|e| {
                    e.code != 0 && !(100_000..101_000).contains(&e.code) && !missing_order
                })
                && !crate::sign::timestamp::refused(response.body);
            let replace_note = self
                .jobs
                .get(&request.command)
                .and_then(|run| run.job.replaces_order.as_ref())
                .filter(|_| matches!(call, Call::Replace { .. }))
                .and_then(|symbol| {
                    if canceled {
                        return Some(safe_cex_engine::error::order_gone_text(symbol, !declined));
                    }
                    replace_may_have_cancelled.then(|| {
                        format!(
                            "Your {symbol} order may have been cancelled without a replacement. Check your open orders before trying again."
                        )
                    })
                });
            if let Some(note) = &replace_note {
                message = safe_cex_engine::error::with_detail(note, &message);
            }
            let native = envelope.as_ref().ok().map(|e| Native {
                code: NativeCode::Int(e.code),
                message: replace_reason
                    .as_deref()
                    .filter(|_| e.code == 0 && e.msg.is_empty())
                    .unwrap_or(&e.msg),
            });
            let timestamp = crate::sign::timestamp::refused(response.body);
            let table = if declined {
                &context::DECLINED_TABLE
            } else if request.write > 0
                && !matches!(call, Call::Cancel { .. })
                && (timestamp || envelope.as_ref().is_ok_and(|e| e.code == 100001))
            {
                &protection::LATER_WRITE_AUTH
            } else if native
                .as_ref()
                .is_some_and(|n| context::names_duplicate_client_id(n.message))
            {
                &context::DUPLICATE_TABLE
            } else if timestamp {
                &context::TIMESTAMP_TABLE
            } else if missing_order || doubt.is_some() {
                &context::MISSING_ORDER_TABLE
            } else {
                &TABLE
            };
            let fact = match cx.classify_write(&request.context, table, native.as_ref(), message) {
                Ok(fact) => fact,
                Err(error) => {
                    let error = error.venue_error().outcome(Outcome::Unknown);
                    self.fail_response(cx, &request, response.status, error);
                    return;
                }
            };
            // A refusal that may follow the cancel is Unknown, so the orders are re-read.
            let fact = if declined {
                fact
            } else if rate_limited
                || missing_cancel_proof
                || data.is_some_and(Data::has_order_claim)
                || canceled
                || replace_may_have_cancelled
                || envelope.as_ref().is_ok_and(|e| e.code == 0)
                || (matches!(fact.verdict(), Verdict::Satisfied(_))
                    && (!absent || decoded.is_err()))
            {
                fact.unproven().with_order_ids(&evidence)
            } else if missing_order
                && partial_note.is_none()
                && !matches!(call, Call::Replace { .. })
            {
                fact.order_gone()
            } else {
                fact
            };
            let satisfied = matches!(fact.verdict(), Verdict::Satisfied(_));
            // STOP_ON_FAILURE may cancel before refusing the placement: native
            // leaves a refused cancelReplace without an outcome, and never resends it.
            let replace_refused = matches!(call, Call::Replace { .. })
                && matches!(
                    fact.verdict(),
                    Verdict::Refused(_) | Verdict::RefusedCause(_) | Verdict::RefusedResend(_)
                );
            let fact = if envelope.as_ref().is_ok_and(|e| e.code == 0) {
                // A code-0 reply that still failed did not prove its change (EM6, DZG).
                use safe_cex_engine::error::bingx_write_shape::Unconfirmed;
                let reason = match call {
                    _ if missing_cancel_proof => Unconfirmed::CancelUnproven,
                    _ if placement_unproven => Unconfirmed::PlacementUnproven,
                    Call::Cancel { .. } => Unconfirmed::CancelAck,
                    Call::Amend { .. } => Unconfirmed::AmendAck,
                    Call::Replace { .. } => Unconfirmed::ReplaceAck,
                    Call::Place => Unconfirmed::PlaceAck,
                    _ => Unconfirmed::NotApplicable,
                };
                fact.with_bingx_write_shape(request.shape.map(|shape| shape.unconfirmed(reason)))
            } else if fact.error().kind == Some(ErrorKind::InvalidInput)
                || envelope.as_ref().is_ok_and(|e| e.code == 109400)
            {
                fact.with_bingx_write_shape(request.shape)
            } else {
                fact
            };
            let error = fact.error().clone();
            let grant = match cx.http_write_fact(
                &request.context,
                WriteFact::Failed {
                    fact,
                    known_effects: canceled || replace_refused,
                },
                None,
            ) {
                Ok(grant) => grant,
                Err(error) => {
                    let error = error.venue_error().outcome(Outcome::Unknown);
                    self.fail_response(cx, &request, response.status, error);
                    return;
                }
            };
            if let Some(grant) = grant {
                match cx.plan_resend_context(&request.plan, &request.slot, &request.context, grant)
                {
                    Ok(context) => {
                        request.context = context;
                        if timestamp {
                            crate::sign::timestamp::note_resend(cx);
                        }
                        self.queue(cx, credentials, request);
                    }
                    Err(error) => {
                        self.fail_response(cx, &request, response.status, error.venue_error());
                    }
                }
                return;
            }
            if satisfied {
                Ok(Vec::new())
            } else {
                let mut error = error;
                if declined && let Some(run) = self.jobs.get_mut(&request.command) {
                    run.job.replace_reported = replace_note.clone();
                }
                if error.outcome == Some(Outcome::Unknown) && !guarded {
                    let note = self
                        .jobs
                        .get(&request.command)
                        .and_then(|run| partial_failure_note(run, &request, true));
                    error = present_unknown(error, note.as_deref());
                    // What the venue reported about the original outranks the generic text.
                    if let Some(note) = replace_note {
                        if let Some(run) = self.jobs.get_mut(&request.command) {
                            run.job.replace_reported = Some(note.clone());
                        }
                        error.message = note;
                    }
                }
                Err(error)
            }
        };
        cx.store.metadata_write_finished(request.command);
        if absent
            && result.is_ok()
            && let Call::Cancel { ids, .. } = &request.call
        {
            for id in ids {
                cx.cancel_found_gone(request.command, id, None);
            }
        }
        if let Err(error) = &result
            && envelope
                .as_ref()
                .is_ok_and(|e| position_mode::refused_for_mode(e.code, &e.msg))
        {
            self.doubt_mode();
            if self.reread_mode(cx, credentials, &request, error) {
                return;
            }
        }
        if !absent
            && (result.is_ok() || canceled)
            && cx.validate_http_write_effects(&request.context).is_ok()
        {
            apply(self, cx, &request.call, canceled);
            if let Ok(ids) = &result
                && (matches!(request.call, Call::Replace { .. })
                    || (matches!(request.call, Call::Place)
                        && self
                            .jobs
                            .get(&request.command)
                            .is_some_and(|run| run.job.replaces_cancelled.is_some())))
            {
                diagnostics::remember(&mut self.replacement_ids, ids);
            }
            on_effects(cx, &request);
        }
        let facts =
            cascade::LegFacts::gather(request.command, &self.jobs, &self.links, &self.moves);
        let Some(run) = self
            .jobs
            .get_mut(&request.command)
            .filter(|run| run.plan.owner() == request.plan.owner())
        else {
            let _ = cx.finish_plan_call(&request.plan, &request.slot, &request.context);
            return;
        };
        if guarded
            && cancel_proven
            && (canceled || (matches!(call, Call::Cancel { .. }) && result.is_ok()))
        {
            run.job.cancelled = true;
        }
        run.job.attachment_unconfirmed |= run
            .job
            .source_in_doubt(&self.native_protection, &self.unconfirmed_protection)
            && (run.job.cancelled
                || canceled
                || result.as_ref().is_ok_and(|ids| !ids.is_empty())
                || result
                    .as_ref()
                    .is_err_and(|error| error.outcome == Some(Outcome::Unknown)));
        if absent {
            // Seen only when the command fails over another order: a success waits for
            // each gone order's own status (TEAL-1262).
            let gone = doubt.unwrap_or_else(|| closed_unconfirmed("", GONE_ORDER_TEXT, false));
            run.writes.settle(&request, &Err(gone), canceled);
        } else {
            run.writes.settle(&request, &result, canceled);
        }
        let uncertain = result
            .as_ref()
            .is_err_and(|error| error.outcome == Some(Outcome::Unknown));
        if let (
            Call::Cancel {
                ids, link: None, ..
            },
            Ok(_),
        ) = (&request.call, &result)
            // A symbol-wide cancel takes the legs with it; a protective edit's
            // cancel is not an entry cancel.
            && request.path == ORDER
            && run.job.guard.is_none()
            && let Some(note) = cascade::missed_link(
                cx.store,
                &self.links,
                response.body,
                ids,
                absent,
                &run.job.unidentified,
            )
        {
            match note {
                cascade::Missed::Revealed(note) => run.job.missed.push(note),
                // Its symbol's one open-orders read follows every cancel.
                cascade::Missed::Unidentified => match run.job.cascade.as_mut() {
                    Some(cascade) => run.job.steps.extend(cascade.probe(&ids[0], &facts)),
                    None => run.job.missed.push(cascade::unreported(&ids[0])),
                },
            }
        }
        // A rejected key or a rate limit would answer every later cancel the same way.
        let halts = uncertain
            || matches!(call, Call::Cancel { .. })
                && (run.job.continue_on_error || run.job.continue_after_refusal)
                && result.as_ref().is_err_and(stops_the_rest);
        if !halts
            && result.is_err()
            && let Call::Cancel { ids, .. } = &request.call
            && let [id] = ids.as_slice()
        {
            run.hold_legs(id, HELD_LEG);
        }
        if absent
            && let Call::Cancel { ids, symbol, .. } = &request.call
            && let [id] = ids.as_slice()
        {
            run.job.gone_entries.insert(id.clone(), symbol.clone());
        }
        let mut leg_refused = false;
        let mut reading = false;
        if let (
            Call::Cancel {
                link: Some(link), ..
            },
            Some(cascade),
        ) = (&request.call, run.job.cascade.as_mut())
        {
            match *link {
                cascade::Link::Entry(index) => {
                    let follow = cascade.after_entry_cancel(index, response.body, &result, &facts);
                    run.job.steps.extend(cascade.deferred());
                    reading = cascade.reading(index);
                    if reading {
                        run.queue_entry_read(index, follow);
                    } else {
                        for (offset, step) in follow.into_iter().enumerate() {
                            run.job.steps.insert(offset, step);
                        }
                    }
                }
                cascade::Link::Leg(index, kind) => {
                    cascade.after_leg_cancel(index, kind, &result);
                    // A refused leg cancel is named in the cascade's terminal detail.
                    leg_refused = result.is_err() && !halts;
                }
                // A probe is a read, never a cancel.
                cascade::Link::Probe(_) => {}
            }
        }
        if absent
            && !reading
            && let Call::Cancel { ids, .. } = &request.call
            && let [id] = ids.as_slice()
        {
            // No read of its row follows, so nothing proves how it ended.
            run.gone_entry_read(id, response.body);
        }
        if let (Call::Place, Ok([id])) = (&request.call, result.as_deref()) {
            self.links.remember_on(
                id,
                request.params.text_value("clientOrderId"),
                request.params.text_value("symbol"),
            );
            if run.job.replaces_cancelled.is_some()
                && let Some(guard) = &run.job.guard
            {
                self.links.rekey(&guard.order.id, id);
            }
        }
        if let (Call::Replace { old_id }, Ok([id])) = (&request.call, result.as_deref()) {
            let restriction = request.params.text_value("cancelRestrictions");
            let restricted = restriction == Some("ONLY_NEW") || restriction == Some("ONLY_PENDING");
            if self.links.replace(old_id, id, restricted) {
                self.unconfirmed_protection.insert(id.clone());
                run.job.attachment_unconfirmed = true;
                run.job.attachment_evidence = true;
                run.job
                    .attachment_cause
                    .get_or_insert_with(|| "its link to its TP/SL orders is unknown".into());
            }
        }
        // The stream drops a replaced order's row before our reply, which proves
        // nothing about its TP/SL; one signed read of that order settles it. A
        // cancel-then-place move (closing limit or stop) loses it the same way (F8G).
        let replaced = match &request.call {
            Call::Replace { old_id } => Some(old_id),
            Call::Place if run.job.cancelled => run.job.amend_source.as_ref(),
            _ => None,
        };
        if let (Some(old_id), Ok([new_id])) = (replaced, result.as_deref())
            && run.job.attachment_unconfirmed
            && run.error.is_none()
            && run.job.steps.is_empty()
            && let Some(symbol) = request.params.text_value("symbol")
        {
            if self.native_protection.contains(old_id) {
                if run.job.moves_limit() {
                    run.job.steps.push_back(reprove(symbol, new_id, true));
                }
            } else if !run.job.attachment_evidence {
                run.job.steps.push_back(reprove(symbol, old_id, false));
            }
        }
        // A definite refusal of the replacement puts the original back, once (one that never
        // left does so in `put_back_unsent`); an unclear one may be resting, so nothing is added.
        let refusal = result.as_ref().err().filter(|error| {
            matches!(request.call, Call::Place)
                && run.job.cancelled
                && run.job.restoring.is_none()
                // A bare put-back cannot restore a link that was seen.
                && !run.job.attachment_evidence
                && error.outcome == Some(Outcome::Rejected)
                && error.kind != Some(ErrorKind::RateLimited)
        });
        if let Some(error) = refusal
            && let Some(symbol) = request.params.text_value("symbol")
            && let Some(id) = &run.job.amend_source
            && let Some(step) = run.job.restore.take()
        {
            run.job.restoring = Some(error.message.clone());
            // The stream drops the cancelled row before this refusal, which proves nothing:
            // read that order first, and put it back only if it carried no TP/SL.
            if run.job.attachment_unconfirmed {
                let read = reprove(symbol, id, false);
                run.job.after_read = Some(run.job.protection_error(error.clone()));
                run.job.restore = Some(step);
                run.job.steps.push_front(read);
            } else {
                run.job.steps.push_front(step);
            }
        } else {
            match result {
                Ok(ids) => {
                    if let Some(refusal) = run.job.restoring.take() {
                        run.job.restored = true;
                        let words = run.job.put_back_words(false);
                        let error = VenueError {
                            protection: Some(safe_cex_engine::error::Protection::Restored),
                            presents: true,
                            ..match &run.job.unsent {
                                Some(reason) => VenueError {
                                    message: words,
                                    ..reason.clone()
                                },
                                None => VenueError::new(format!("{words}: {refusal}"))
                                    .kind(ErrorKind::Rejected)
                                    .outcome(Outcome::Rejected),
                            }
                        };
                        if run.job.steps.is_empty() {
                            run.error = Some(error);
                        } else {
                            run.job.after_read = Some(error);
                        }
                    }
                    run.native_ids.extend(ids)
                }
                Err(_) if leg_refused => {}
                Err(mut error) => {
                    if let Some(refusal) = run.job.restoring.take() {
                        error.message =
                            format!("{refusal}; putting it back failed too: {}", error.message);
                    }
                    let error = if run.job.cancelled {
                        run.job.protection_error(error)
                    } else {
                        error
                    };
                    if halts {
                        run.abandon(&error);
                    }
                    if guarded || halts || run.error.is_none() {
                        run.error = Some(error);
                    }
                    if guarded || halts {
                        run.job.steps.clear();
                    }
                }
            }
        }
        // An ordered write continues only from this call's accepted DATA.
        if halts {
            let error = run.failure(run.error.clone().unwrap_or_else(|| unknown(UNKNOWN_WORDS)));
            if cx.fail_plan(&request.plan, error.clone()).is_ok() && uncertain {
                run.emit_native_unknown(cx, request.command, response.status, &error);
            }
            return;
        }
        if let Err(reason) = Self::settle_call(cx, run, &request) {
            let mut reason = reason.venue_error();
            // After the cancel that call was the replacement: the old order takes its place.
            if run.job.restoring.is_none()
                && run.owes_placement()
                && let Some(step) = run.job.steps.front()
            {
                // Its own row, so the put-back is never reported as the replacement.
                let write = run.writes.begin(step);
                run.writes.record_failure(write, &step.call, reason.clone());
            }
            if run.owes_placement() && run.put_back_unsent(cx.store, &Call::Place, &reason) {
                match Self::settle_call(cx, run, &request) {
                    Ok(()) => return self.advance(cx, credentials, request.command),
                    Err(second) => reason = second.venue_error(),
                }
            }
            let error = run.unsettled(reason, "BingX write settlement refused");
            let error = run.failure(error);
            run.fail_reporting(cx, &request, response.status, error);
            return;
        }
        self.advance(cx, credentials, request.command);
    }

    /// Continue a serial Plan with its next call, or finish this one.
    fn settle_call(
        cx: &mut Cx<'_, Pending>,
        run: &mut Run,
        request: &Request,
    ) -> Result<(), Error> {
        #[cfg(test)]
        if run.job.cancelled
            && let Some(reason) = run.refusals.lock().unwrap().calls.pop_front()
        {
            return Err(reason);
        }
        run.bound_entry_read(cx, request);
        if !run.job.continue_on_error
            && (run.error.is_none()
                || run.job.continue_after_refusal
                || cx.independent_write_plan_active(&request.context))
            && !run.job.steps.is_empty()
        {
            cx.continue_serial_plan(
                &request.plan,
                &request.slot,
                &request.context,
                run.job.next_call(),
            )
            .map(|slot| run.next = Some(slot))
            .inspect(|()| {
                // The cascade's bound is not for the orders the trader named.
                let next = run.job.steps.front().map(|step| &step.call);
                if let Some(Call::Cancel { link, .. }) = next
                    && !matches!(link, Some(cascade::Link::Leg(..)))
                {
                    cx.end_independent_writes(&request.context);
                }
            })
        } else {
            cx.finish_plan_call(&request.plan, &request.slot, &request.context)
        }
    }

    /// Clears the replacement's TP/SL warning only when the replaced order's own row proves it
    /// carried none, or the new order's row shows both; any other reply keeps the warning.
    fn reprove_read(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        credentials: Option<&Credentials>,
        request: Request,
        response: Response<'_>,
        reads: ReadsRow,
    ) {
        let Call::Reprove { id, placed } = &request.call else {
            return;
        };
        let placed = *placed;
        #[derive(Deserialize)]
        struct Reply<'a> {
            code: i64,
            #[serde(borrow)]
            data: Option<Nested<'a>>,
        }
        #[derive(Deserialize)]
        struct Nested<'a> {
            #[serde(borrow)]
            order: &'a serde_json::value::RawValue,
        }
        let reply = serde_json::from_str::<Reply<'_>>(response.body).ok();
        let row = reply
            .as_ref()
            .filter(|reply| (200..300).contains(&response.status) && reply.code == 0)
            .and_then(|reply| reply.data.as_ref())
            .map_or(RowProtection::Unclear, |data| {
                reads(data.order.get(), id, cx)
            });
        if placed && matches!(row, RowProtection::Attached { .. }) {
            self.observe_protection_evidence(id.clone(), true);
        }
        let cause = match &reply {
            // Classes, never the bare status: host health patterns read 429/502/503.
            _ if response.status == 429 => "BingX asked the re-read to slow down".into(),
            _ if response.status >= 500 => "BingX failed the re-read on its side".into(),
            _ if !(200..300).contains(&response.status) => "BingX rejected the re-read".into(),
            Some(reply) if reply.code != 0 => {
                format!("BingX refused the re-read with code {}", reply.code)
            }
            Some(_) => "the BingX re-read did not show the order free of TP/SL".into(),
            None => "the BingX re-read was unreadable".into(),
        };
        let Some(run) = self
            .jobs
            .get_mut(&request.command)
            .filter(|run| run.plan.owner() == request.plan.owner())
        else {
            let _ = cx.finish_plan_call(&request.plan, &request.slot, &request.context);
            return;
        };
        let linked = self.native_protection.contains(id);
        // TP/SL orders of their own may outlive the move: a row without TP/SL says nothing of them.
        let separate = [Some(id.as_str()), run.job.amend_source.as_deref()]
            .into_iter()
            .flatten()
            .any(|entry| {
                self.links.may_have_legs(entry)
                    || cx.store.orders().iter().any(|order| {
                        !matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled)
                            && order.parent_id.as_deref() == Some(entry)
                    })
            });
        match row {
            RowProtection::Free { shown } if placed => {
                if shown && !linked && !separate {
                    run.job.moved_protection = Some(MovedProtection::Gone);
                }
            }
            RowProtection::Attached { stop, take } if placed => {
                if stop && take {
                    run.job.moved_protection = Some(MovedProtection::Kept);
                    run.job.attachment_unconfirmed = false;
                } else {
                    // Which legs the old order had is not known, so one may be missing.
                    let leg = if stop { "stop loss" } else { "take profit" };
                    run.job.attachment_cause =
                        Some(format!("BingX shows only a {leg} on the new order"));
                }
            }
            RowProtection::Unclear if placed => {}
            RowProtection::Free { .. } => {
                if !run.job.attachment_evidence && !linked {
                    run.job.attachment_reproved = true;
                    run.job.attachment_unconfirmed = false;
                    if run.job.restoring.is_some()
                        && let Some(step) = run.job.restore.take()
                    {
                        run.job.after_read = None;
                        run.job.steps.push_front(step);
                    }
                }
            }
            RowProtection::Attached { .. } | RowProtection::Unclear => {
                run.job.attachment_cause.get_or_insert(cause);
                if matches!(row, RowProtection::Attached { .. })
                    && run.job.moves_limit()
                    && let [new_id] = run.native_ids.as_slice()
                    && let Some(symbol) = request.params.text_value("symbol")
                {
                    run.job.steps.push_back(reprove(symbol, new_id, true));
                }
            }
        }
        if let Some(error) = run.job.after_read.take() {
            run.error = Some(error);
        }
        if let Err(reason) = Self::settle_call(cx, run, &request) {
            let error = run.unsettled(reason.venue_error(), "BingX follow-up settlement refused");
            let error = run.failure(error);
            let _ = cx.fail_plan(&request.plan, error);
            return;
        }
        self.advance(cx, credentials, request.command);
    }

    /// A cascade read writes nothing: it only decides which legs follow (TEAL-179).
    fn cascade_read(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        credentials: Option<&Credentials>,
        request: Request,
        link: cascade::Link,
        response: Response<'_>,
    ) {
        let facts =
            cascade::LegFacts::gather(request.command, &self.jobs, &self.links, &self.moves);
        let Some(run) = self
            .jobs
            .get_mut(&request.command)
            .filter(|run| run.plan.owner() == request.plan.owner())
        else {
            let _ = cx.finish_plan_call(&request.plan, &request.slot, &request.context);
            return;
        };
        if let Some(cascade) = run.job.cascade.as_ref()
            && let Some(id) = cascade.entry_id(link).map(str::to_owned)
        {
            let ok = (200..300).contains(&response.status);
            if ok && let Some(end) = order_end(response.body, &id) {
                // Read here already: the gone entry's cancel needs no second read.
                cx.cancel_found_gone(request.command, &id, Some(end));
            }
            run.gone_entry_read(&id, if ok { response.body } else { "" });
        }
        if let Some(cascade) = run.job.cascade.as_mut() {
            let follow = cascade.after_read(link, response.status, response.body, &facts);
            let deferred = cascade.deferred();
            if !follow.is_empty()
                && let Err(error) = run.take_bound(cx, &request)
            {
                let error = run.failure(error.venue_error());
                let _ = cx.fail_plan(&request.plan, error);
                return;
            }
            for (offset, step) in follow.into_iter().enumerate() {
                run.job.steps.insert(offset, step);
            }
            run.job.steps.extend(deferred);
        }
        if Self::settle_call(cx, run, &request).is_err() {
            let cause = VenueError::new("BingX follow-up settlement refused");
            run.abandon(&cause);
            let error = run.failure(cause);
            run.fail_reporting(cx, &request, response.status, error);
            return;
        }
        self.advance(cx, credentials, request.command);
    }

    fn place(&self, cx: &Cx<'_, Pending>, orders: &[PlaceOrderOpts]) -> Result<Job, String> {
        if orders.iter().any(|order| {
            order.bybit_bbo.is_some() || order.bybit_slippage_tolerance_ticks.is_some()
        }) {
            return Err("Bybit BBO and TickSize controls are not supported by BingX".into());
        }
        let mut seen = HashSet::new();
        for o in orders {
            if let Some(id) = &o.client_order_id {
                // A caller ID shaped as a bracket link would cascade to foreign legs.
                // Normalised as links are read, so padding or case can't slip one in.
                if cascade::reserved(&id.trim().to_ascii_lowercase()) {
                    return Err(cascade::RESERVED_TEXT.into());
                }
                if !(1..=40).contains(&id.chars().count()) || id.chars().any(|c| c.is_uppercase()) {
                    return Err(
                        "BingX client order id requires 1–40 characters with no uppercase letters"
                            .into(),
                    );
                }
                if !matches!(o.kind, OrderType::Limit | OrderType::Market)
                    || o.stop_loss.is_some()
                    || o.take_profit.is_some()
                    || (o.trigger_price.is_some() && !o.redundant_protective_trigger())
                    || o.close == Some(true)
                {
                    return Err("Client order id requires one plain LIMIT or MARKET order".into());
                }
                if !seen.insert(id) {
                    return Err("Duplicate client order id in batch".into());
                }
            }
        }
        let mut job = Job {
            continue_after_refusal: true,
            ..Job::default()
        };
        for o in orders {
            let mut steps = self.format(cx, o)?;
            if o.has_attached_legs() {
                // The legs already carry theirs; the rest are this order's entry lots.
                for step in &mut steps {
                    step.role.get_or_insert(LegRole::Entry);
                }
            }
            if orders.len() == 1 && (o.stop_loss.is_some() || o.take_profit.is_some()) {
                let lots = steps.len()
                    - usize::from(o.stop_loss.is_some())
                    - usize::from(o.take_profit.is_some());
                job.entry_with_brackets = Some((o.symbol.clone(), lots));
            }
            job.steps.extend(steps);
        }
        Ok(job)
    }

    pub fn min_order_value(&self, id: &str) -> f64 {
        self.min_order_value.get(id).copied().unwrap_or(0.0)
    }

    pub fn set_min_order_value(&mut self, id: &str, value: f64) {
        self.min_order_value.insert(id.to_owned(), value);
    }

    fn format(&self, cx: &Cx<'_, Pending>, o: &PlaceOrderOpts) -> Result<Vec<Step>, String> {
        let market = cx
            .store
            .market(&o.symbol)
            .ok_or_else(|| format!("Market {} not found", o.symbol))?;
        position_mode::takes_orders(market, cx.store.hedged())?;
        if [o.trigger_type, o.tp_trigger_type, o.sl_trigger_type]
            .contains(&Some(StopTriggerType::IndexPrice))
        {
            return Err("BingX supports mark-price and last-price triggers".into());
        }
        if (o.trigger_price.is_some() && !o.redundant_protective_trigger())
            || o.kind == OrderType::Conditional
        {
            return Err("BingX does not support this conditional order shape".into());
        }
        if !o.amount.is_finite() || o.amount < 0.0 {
            return Err("Order quantity must be finite and nonnegative".into());
        }
        let amount = num::adjust(o.amount, market.precision.amount);
        if !amount.is_finite() {
            return Err("Normalized order quantity must be finite".into());
        }
        let stop = matches!(o.kind, OrderType::StopLoss | OrderType::TakeProfit);
        let full = stop && (o.close == Some(true) || amount == 0.0);
        // `close` only reduces, as the engine reads it; a hedged one must name the held side.
        let reducing = o.reduce_only == Some(true) || o.close == Some(true);
        let closing = stop || o.kind == OrderType::TrailingStopLoss || reducing;
        let pside = position_side(cx.store.hedged(), o.side, closing);
        let opposite = if o.side == OrderSide::Sell {
            PositionSide::Long
        } else {
            PositionSide::Short
        };
        let position = cx.store.positions().iter().find(|p| {
            p.symbol == o.symbol
                && p.side == opposite
                && p.contracts.is_finite()
                && p.contracts > 0.0
        });
        let base = || {
            Params::new()
                .str("symbol", &market.id)
                .str("side", side(o.side))
                .str("positionSide", pside)
        };
        if o.kind == OrderType::TrailingStopLoss {
            if o.stop_loss.is_some() || o.take_profit.is_some() {
                return Err("Trailing stop cannot carry attached brackets".into());
            }
            let pos = position.ok_or("Trailing stop requires an opposite-side position")?;
            let ticker = cx
                .store
                .ticker(&o.symbol)
                .filter(|t| t.last.is_finite() && t.last > 0.0)
                .ok_or("Trailing stop requires a valid last price")?;
            let target = positive(o.price, "Trailing stop price")?;
            let distance = num::adjust((ticker.last - target).abs(), market.precision.price);
            let rate = num::round_half_up(distance / ticker.last * 10_000.0) / 10_000.0;
            if rate <= 0.0 || rate > 1.0 {
                return Err(
                    "Trailing callback rate must be greater than zero and at most one".into(),
                );
            }
            return Ok(vec![place_step(
                base()
                    .str("type", "TRAILING_STOP_MARKET")
                    .num("quantity", pos.contracts)
                    .num("priceRate", rate)
                    .str("priceProtect", "true"),
            )]);
        }
        if full && position.is_none() {
            return Err("Full-position stop requires an opposite-side position".into());
        }
        // A close stays out, as below: dust left by a partial close must still be closable.
        if !full && (amount <= 0.0 || (!closing && amount < market.limits.amount.min)) {
            return Err("Order quantity is below the market minimum".into());
        }
        let price = if o.kind != OrderType::Market {
            Some(num::adjust(
                positive(o.price, "Order price")?,
                market.precision.price,
            ))
        } else {
            None
        };
        if price.is_some_and(|p| !p.is_finite() || p <= 0.0) {
            return Err("Order price rounds to zero".into());
        }
        // Closes stay out: nothing says the venue holds a reduce to this, and a stuck close is worse.
        let min_value = self.min_order_value(&market.id);
        let reference = price.or_else(|| cx.store.ticker(&o.symbol).map(|t| t.last));
        if !closing && reference.is_some_and(|p| p > 0.0 && amount * p < min_value) {
            return Err(format!(
                "Order value is below the BingX minimum of {min_value} USDT"
            ));
        }
        let kind = match o.kind {
            OrderType::Market => "MARKET",
            OrderType::Limit => "LIMIT",
            OrderType::StopLoss if position.is_some() => "STOP_MARKET",
            OrderType::TakeProfit if position.is_some() => "TAKE_PROFIT_MARKET",
            _ => "TRIGGER_MARKET",
        };
        let mut params = base().str("type", kind);
        if let Some(p) = price {
            params = params.num(if stop { "stopPrice" } else { "price" }, p);
        }
        if stop {
            params = params.str("workingType", working(o));
        }
        if o.kind == OrderType::Limit {
            params = params.str(
                "timeInForce",
                tif(o.time_in_force.unwrap_or(TimeInForce::GoodTillCancel)),
            );
        }
        if full {
            params = params.str("closePosition", "true");
        } else if !cx.store.hedged() && (kind == "TRIGGER_MARKET" || reducing) {
            params = params.boolean("reduceOnly", true);
        }
        let size = if full {
            position.expect("checked position").contracts
        } else {
            amount
        };
        let lots = if full {
            vec![size]
        } else {
            split(size, market.limits.amount.max, market.precision.amount)?
        };
        if !full && !closing && lots.iter().any(|lot| *lot < market.limits.amount.min) {
            return Err("Split order lot is below the market minimum".into());
        }
        if o.client_order_id.is_some() && lots.len() != 1 {
            return Err("Client order id requires exactly one native order".into());
        }
        // A single-lot entry shares its client ID stem with its legs, so its
        // cancel can find them from any client (TEAL-179). Split entries stay unlinked.
        let legs: Vec<_> = [
            (OrderType::StopLoss, o.stop_loss),
            (OrderType::TakeProfit, o.take_profit),
        ]
        .into_iter()
        .filter_map(|(kind, trigger)| trigger.map(|_| kind))
        .collect();
        let stem = (!legs.is_empty()
            && lots.len() == 1
            && matches!(o.kind, OrderType::Limit | OrderType::Market))
        .then(|| cascade::bracket_stem(cx))
        .transpose()?;
        let mut out = Vec::new();
        for &lot in &lots {
            let mut p = params.clone().num("quantity", lot);
            let mut receipts = Vec::new();
            if matches!(o.kind, OrderType::Limit | OrderType::Market) {
                let id = match (&o.client_order_id, &stem) {
                    (Some(id), _) => id.clone(),
                    (None, Some(stem)) => cascade::entry_id(stem, &legs),
                    (None, None) => generated_id(cx)?,
                };
                p = p.str("clientOrderId", &id);
                receipts.push(OrderIdentityReceipt {
                    symbol: o.symbol.clone(),
                    kind: OrderIdentityKind::ClientOrderId,
                    identity: id,
                });
            }
            let mut step = place_step(p);
            step.receipts = receipts;
            out.push(step);
        }
        for (kind, trigger) in [
            (OrderType::StopLoss, o.stop_loss),
            (OrderType::TakeProfit, o.take_profit),
        ] {
            let Some(trigger) = trigger else { continue };
            if stop || full || o.reduce_only == Some(true) {
                return Err("Attached brackets require a plain entry order".into());
            }
            let trigger = num::adjust(
                positive(Some(trigger), "Bracket trigger")?,
                market.precision.price,
            );
            if !trigger.is_finite() || trigger <= 0.0 {
                return Err("Bracket trigger rounds to zero".into());
            }
            let source = match kind {
                OrderType::StopLoss => o.sl_trigger_type,
                OrderType::TakeProfit => o.tp_trigger_type,
                _ => unreachable!("bracket leg kind"),
            }
            .or(o.trigger_type)
            .unwrap_or(StopTriggerType::MarkPrice);
            let mut bracket = Params::new()
                .str("symbol", &market.id)
                .str(
                    "positionSide",
                    position_side(cx.store.hedged(), o.side.opposite(), true),
                )
                .str("side", side(o.side.opposite()))
                .str("type", "TRIGGER_MARKET")
                .num("stopPrice", trigger)
                .str("workingType", working_type(source)?)
                .str("timeInForce", "GTC");
            if !cx.store.hedged() {
                bracket = bracket.boolean("reduceOnly", true);
            }
            let mut bracket = bracket.num("quantity", amount);
            let mut receipts = Vec::new();
            if let Some(stem) = &stem {
                let id = cascade::leg_id(stem, kind);
                bracket = bracket.str("clientOrderId", &id);
                receipts.push(OrderIdentityReceipt {
                    symbol: o.symbol.clone(),
                    kind: OrderIdentityKind::ClientOrderId,
                    identity: id,
                });
            }
            let mut leg = place_step(bracket);
            leg.receipts = receipts;
            leg.role = Some(LegRole::of_kind(kind));
            out.push(leg);
        }
        Ok(out)
    }

    fn cancel(&self, cx: &Cx<'_, Pending>, ids: &[String]) -> Result<Job, String> {
        let mut job = Job {
            continue_on_error: true,
            ..Job::default()
        };
        for id in ids {
            let o = cx
                .store
                .order(id)
                .ok_or_else(|| format!("Order {id} not found"))?;
            let market = cx.store.market(&o.symbol).ok_or("Order market not found")?;
            job.steps.push_back(Step {
                receipts: Vec::new(),
                method: Method::Delete,
                path: ORDER,
                params: Params::new().str("symbol", &market.id).str("orderId", id),
                call: Call::Cancel {
                    ids: vec![id.clone()],
                    symbol: o.symbol.clone(),
                    absent_ok: true,
                    stop: matches!(
                        o.kind,
                        OrderType::StopLoss | OrderType::TakeProfit | OrderType::TrailingStopLoss
                    ),
                    link: None,
                },
                role: None,
            });
        }
        Ok(job)
    }
    /// What a linked entry and its legs share in their client IDs.
    pub(crate) fn bracket_stem(&self, order: &Order) -> Option<String> {
        self.links.stem(order)
    }
    /// A user's cancel: an unfilled linked entry also takes its legs (TEAL-179).
    fn cancel_orders(&self, cx: &Cx<'_, Pending>, ids: &[String]) -> Result<Job, String> {
        let mut job = self.cancel(cx, ids)?;
        let unidentified = cascade::unidentified(cx, &self.links, ids);
        cascade::attach(cx, &self.links, &mut job, ids, &unidentified);
        job.unidentified = unidentified;
        // A named leg waits for its own entry's answer, so the calls go one after another.
        let leg = |order: &Order| matches!(order.kind, OrderType::StopLoss | OrderType::TakeProfit);
        let orders: Vec<&Order> = ids.iter().filter_map(|id| cx.store.order(id)).collect();
        let stems: Vec<_> = (orders.iter())
            .filter_map(|order| self.links.stem(order))
            .collect();
        for entry in orders.iter().filter(|order| !leg(order)) {
            let Some(stem) = self.links.stem(entry) else {
                continue;
            };
            // A stop no saved link names may be the entry's.
            let unknown = |leg: &Order| {
                self.links.unlinked(leg) && leg.symbol == entry.symbol && leg.side != entry.side
            };
            let legs = orders.iter().filter(|order| {
                leg(order) && (self.links.stem(order).as_ref() == Some(&stem) || unknown(order))
            });
            job.named_legs
                .extend(legs.map(|leg| (entry.id.clone(), leg.id.clone())));
        }
        if !job.named_legs.is_empty() || (1..stems.len()).any(|at| stems[..at].contains(&stems[at]))
        {
            job.continue_on_error = false;
            job.continue_after_refusal = true;
        }
        Ok(job)
    }
    fn cancel_all(&self, cx: &Cx<'_, Pending>, symbol: &str) -> Result<Job, String> {
        let market = cx.store.market(symbol).ok_or("Market not found")?;
        let ids = cx
            .store
            .orders()
            .iter()
            .filter(|o| o.symbol == symbol && o.status == OrderStatus::Open)
            .map(|o| o.id.clone())
            .collect();
        Ok(one(
            Method::Delete,
            CANCEL_ALL,
            Params::new().str("symbol", &market.id),
            Call::Cancel {
                ids,
                symbol: symbol.into(),
                absent_ok: false,
                stop: false,
                link: None,
            },
        ))
    }

    fn amend(
        &self,
        cx: &Cx<'_, Pending>,
        id: &str,
        price: Option<f64>,
        amount: Option<f64>,
    ) -> Result<Job, VenueError> {
        if price.is_some() == amount.is_some() {
            return Err("Amend requires exactly one price or amount change".into());
        }
        let o = cx.store.order(id).ok_or("Order not found")?;
        let meta = self
            .observed
            .get(id)
            .ok_or("Order has not been reconciled")?;
        if meta.order != *o
            || o.status != OrderStatus::Open
            || o.filled != 0.0
            || o.remaining != o.amount
            || !["BOTH", "LONG", "SHORT"].contains(&meta.position_side.as_str())
            || !["NEW", "OPEN", "PENDING", "WORKING"].contains(&meta.native_status.as_str())
        {
            return Err("Amend requires an exactly reconciled unfilled order".into());
        }
        let market = cx.store.market(&o.symbol).ok_or("Market not found")?;
        if price.is_some() && position_mode::contradicts(&meta.position_side, cx.store.hedged()) {
            return Err("BingX’s position mode doesn’t match this order; order unchanged. Refresh open orders, then try again".into());
        }
        // Every price move cancels first, so refuse here what the new order would be refused for.
        if price.is_some() {
            position_mode::takes_orders(market, cx.store.hedged())?;
        }
        if price.is_some() && (self.native_protection.contains(id) || o.parent_id.is_some()) {
            return Err("BingX cannot safely replace an order with native linked protection; order unchanged".into());
        }
        if price.is_some() && (meta.attached.is_none() || self.unconfirmed_protection.contains(id))
        {
            return Err("BingX order protection is unconfirmed; refresh open orders, then retry changing its price".into());
        }
        if matches!(o.kind, OrderType::StopLoss | OrderType::TakeProfit) {
            if amount.is_some() {
                return Err(
                    "BingX changes only the trigger price of a stop-loss or take-profit order"
                        .into(),
                );
            }
            // STOP, TAKE_PROFIT and TRIGGER_LIMIT carry a limit price beside the
            // trigger and are only ever placed on BingX itself; a drag cannot say
            // which price it means, so they stay where they are (TEALSTREET-NEXT-EJ9).
            if !matches!(
                meta.native_kind.as_str(),
                "STOP_MARKET" | "TAKE_PROFIT_MARKET" | "TRIGGER_MARKET"
            ) {
                return Err(
                    "BingX can't move a limit stop-loss or take-profit order. Cancel it and place it again."
                        .into(),
                );
            }
            let next = num::adjust(positive(price, "Trigger price")?, market.precision.price);
            if !next.is_finite() || next <= 0.0 || next == o.price {
                return Err("Trigger price must change after rounding".into());
            }
            // TRIGGER_MARKET (attached brackets) has no native direction; the
            // mapped kind is its SL/TP side relative to mark.
            let kind = match meta.native_kind.as_str() {
                "STOP_MARKET" => OrderType::StopLoss,
                "TAKE_PROFIT_MARKET" => OrderType::TakeProfit,
                _ => o.kind,
            };
            let source = o
                .trigger_type
                .ok_or("Trigger amendment requires a reconciled trigger price source")?;
            working_type(source)?;
            let opts = PlaceOrderOpts {
                symbol: o.symbol.clone(),
                kind,
                side: o.side,
                amount: o.amount,
                price: Some(next),
                trigger_price: None,
                stop_loss: None,
                take_profit: None,
                reduce_only: Some(o.reduce_only),
                close: o.close,
                client_order_id: None,
                time_in_force: None,
                trigger_type: o.trigger_type,
                tp_trigger_type: o.trigger_type,
                sl_trigger_type: o.trigger_type,
                stp_mode: None,
                max_slippage_pct: None,
                bybit_bbo: None,
                bybit_slippage_tolerance_ticks: None,
                implied_volatility: None,
                attached_stop_scope: None,
                replaces_order_id: None,
            };
            let mut replacement = self.format(cx, &opts)?;
            for step in &mut replacement {
                let params =
                    std::mem::take(&mut step.params).str("positionSide", &meta.position_side);
                // Like TS, a moved bracket takes the type placement picks today,
                // but a reduce-only bracket stays reduce-only whatever that type.
                step.params = if meta.native_kind == "TRIGGER_MARKET" {
                    if o.reduce_only && !cx.store.hedged() && o.close != Some(true) {
                        params.boolean("reduceOnly", true)
                    } else {
                        params
                    }
                } else {
                    params.str("type", &meta.native_kind)
                };
            }
            let guard = protection::Guard {
                order: o.clone(),
                trigger: Some(next),
                kind,
                source: Some(source),
                closing: o.reduce_only
                    || o.close == Some(true)
                    || matches!(
                        (meta.position_side.as_str(), o.side),
                        ("LONG", OrderSide::Sell) | ("SHORT", OrderSide::Buy)
                    ),
            };
            // Validate the original before reading; the full guard still gates admission
            // after the requested reference arrives and every destructive final Claim.
            let mut initial = guard.clone();
            if guard.needs_reference(cx.store, &self.references, cx.now) {
                initial.trigger = None;
            }
            initial.check(cx.store, &self.references, cx.now)?;
            // Cancel, confirm it by its terminal status, then place; on any doubt the
            // edit ends Unknown and nothing is resent or put back (#3828). Only a placement
            // refused (TEALSTREET-NEXT-EK1) or never sent puts the original back, once.
            let original = meta
                .original
                .as_ref()
                .filter(|v| v.matches(o, &meta.native_kind, &meta.position_side));
            let replayed = original.is_some();
            if let Some(original) = original {
                let opposite = if o.side == OrderSide::Sell {
                    PositionSide::Long
                } else {
                    PositionSide::Short
                };
                let held = cx
                    .store
                    .positions()
                    .iter()
                    .find(|p| p.symbol == o.symbol && p.side == opposite)
                    .map(|p| p.contracts);
                let params = original.params(held).ok_or(
                    "Exact native protection parameters are unavailable; stop not changed",
                )?;
                if replacement.len() != 1 {
                    return Err(
                        "Cannot split an exact native protective edit; stop not changed".into(),
                    );
                }
                replacement[0].params = params.num("stopPrice", next);
            }
            // Only a one-order replacement can be put back whole; one part of a split
            // would protect less than the original.
            let mut restore_change = None;
            let restore = match replacement.as_slice() {
                [step] => Some(Step {
                    receipts: step.receipts.clone(),
                    method: step.method,
                    path: step.path,
                    params: {
                        if !replayed {
                            let sent = step.params.number_value("quantity").filter(|sent| {
                                o.close != Some(true)
                                    && o.amount > 0.0
                                    && (sent - o.amount).abs() > o.amount * 1e-9
                            });
                            restore_change = Some(sent.map_or_else(String::new, |sent| {
                                format!(" with size {sent} instead of {}", o.amount)
                            }));
                        }
                        // A move takes today's placement type; a put-back keeps its own.
                        let params = step.params.clone().str("type", &meta.native_kind);
                        params.num("stopPrice", o.price)
                    },
                    call: Call::Place,
                    role: step.role,
                }),
                _ => None,
            };
            let mut job = self.cancel(cx, &[id.into()])?;
            job.amend_source = Some(id.into());
            job.guard = Some(guard);
            job.continue_on_error = false;
            job.replaces_cancelled = Some((opts.symbol.clone(), opts.side, opts.kind));
            job.restore = restore;
            job.restore_change = restore_change;
            if let Some(Step {
                call: Call::Cancel { absent_ok, .. },
                ..
            }) = job.steps.front_mut()
            {
                *absent_ok = false;
            }
            job.steps.extend(replacement);
            return Ok(job);
        }
        if o.kind != OrderType::Limit
            || meta.native_kind != "LIMIT"
            || o.close == Some(true)
            || !matches!(
                o.time_in_force,
                Some(TimeInForce::GoodTillCancel | TimeInForce::PostOnly)
            )
        {
            return Err("BingX amends only an open GTC or PostOnly LIMIT order".into());
        }
        // As legacy: a size change keeps the order and its TP/SL; a price move replaces the
        // order, and BingX's cancel-replace cannot carry attached TP/SL across.
        let protected =
            meta.attached == Some(true) || o.stop_loss.is_some() || o.take_profit.is_some();
        if amount.is_some() && price.is_some() {
            return Err("BingX changes a limit order's size or its price, not both at once".into());
        }
        if amount.is_none() && protected {
            return Err("BingX cannot move this limit order's price without dropping its TP/SL. Cancel it and place it again at the new price with its TP/SL, or change its size instead".into());
        }
        let base = Params::new().str("symbol", &market.id);
        if let Some(amount) = amount {
            let quantity =
                num::adjust(positive(Some(amount), "Quantity")?, market.precision.amount);
            if !quantity.is_finite()
                || quantity <= 0.0
                || quantity < market.limits.amount.min
                || quantity > market.limits.amount.max
                || quantity == o.amount
            {
                return Err("Amended quantity must change and remain within market limits".into());
            }
            return Ok(one(
                Method::Post,
                AMEND,
                base.str("orderId", id).num("quantity", quantity),
                Call::Amend {
                    id: id.into(),
                    symbol: o.symbol.clone(),
                    quantity,
                    step: market.precision.amount,
                },
            ));
        }
        let price = num::adjust(positive(price, "Price")?, market.precision.price);
        if !price.is_finite() || price <= 0.0 || price == o.price {
            return Err("Replacement price must change after rounding".into());
        }
        // Both paths cancel before placing and neither puts the original back.
        let band = band::BandCheck {
            order: o.clone(),
            market_id: market.id.clone(),
            price,
        };
        let identity = generated_id(cx)?;
        let mut order = base
            .str("side", side(o.side))
            .str("positionSide", &meta.position_side)
            .str("type", "LIMIT")
            .num("quantity", o.amount)
            .num("price", price)
            .str("timeInForce", tif(o.time_in_force.expect("checked TIF")))
            .str("clientOrderId", &identity);
        if !cx.store.hedged() && o.reduce_only {
            order = order.boolean("reduceOnly", true);
        }
        // With no put-back, a closing limit's replacement keeps its native identity
        // flags, or the edit is refused before anything is cancelled.
        if o.reduce_only
            && let Some(original) = meta
                .original
                .as_ref()
                .filter(|v| v.matches(o, &meta.native_kind, &meta.position_side))
        {
            order = original.native_flags(order).ok_or(
                "Native order flags cannot be carried to the replacement; order not changed",
            )?;
        }
        let receipts = vec![OrderIdentityReceipt {
            symbol: o.symbol.clone(),
            kind: OrderIdentityKind::ClientOrderId,
            identity,
        }];
        if o.reduce_only {
            // A closing limit is protection: cancel, confirm it by its terminal
            // status, then place; on any doubt it ends Unknown with no put-back.
            let guard = protection::Guard {
                order: o.clone(),
                trigger: None,
                kind: o.kind,
                source: None,
                closing: true,
            };
            guard.check(cx.store, &self.references, cx.now)?;
            let band = band.gate(self, cx.store, cx.now)?;
            let mut job = self.cancel(cx, &[id.into()])?;
            job.amend_source = Some(id.into());
            job.guard = Some(guard);
            job.band = Some(band);
            job.continue_on_error = false;
            if let Some(Step {
                call: Call::Cancel { absent_ok, .. },
                ..
            }) = job.steps.front_mut()
            {
                *absent_ok = false;
            }
            job.steps.push_back(Step {
                receipts,
                method: Method::Post,
                path: ORDER,
                params: order,
                call: Call::Place,
                role: None,
            });
            return Ok(job);
        }
        // BingX documents no mode that keeps the original when the new order fails
        // (STOP_ON_FAILURE stops only on a failed cancel), so refuse what it would refuse.
        if o.amount < market.limits.amount.min || o.amount > market.limits.amount.max {
            return Err("Order quantity is outside the market limits; order not changed".into());
        }
        let min_value = self.min_order_value(&market.id);
        if o.amount * price < min_value {
            return Err(format!(
                "Order value is below the BingX minimum of {min_value} USDT; order not changed"
            )
            .into());
        }
        let band = band.gate(self, cx.store, cx.now)?;
        let mut params = order.str("cancelReplaceMode", "STOP_ON_FAILURE");
        // As legacy: a WORKING or OPEN order may still be PENDING at the venue.
        params = match meta.native_status.as_ref() {
            "PENDING" => params.str("cancelRestrictions", "ONLY_PENDING"),
            "NEW" => params.str("cancelRestrictions", "ONLY_NEW"),
            _ => params,
        };
        if let Some(client) = o.client_order_id.as_deref().filter(|id| !id.is_empty()) {
            params = params.str("cancelClientOrderId", client);
        } else {
            params = params.integer(
                "cancelOrderId",
                id.parse().map_err(|_| "Order id is not a numeric int64")?,
            );
        }
        let mut job = one(
            Method::Post,
            REPLACE,
            params,
            Call::Replace {
                old_id: o.id.clone(),
            },
        );
        job.steps.front_mut().unwrap().receipts = receipts;
        job.amend_source = Some(id.into());
        job.replaces_order = Some(o.symbol.clone());
        job.band = Some(band);
        Ok(job)
    }
    fn leverage(
        &self,
        cx: &Cx<'_, Pending>,
        symbol: &str,
        input: f64,
        side: Option<PositionSide>,
    ) -> Result<Job, String> {
        let market = cx.store.market(symbol).ok_or("Market not found")?;
        let input = positive(Some(input), "Leverage")?;
        if !market.limits.leverage.min.is_finite()
            || !market.limits.leverage.max.is_finite()
            || market.limits.leverage.min > market.limits.leverage.max
        {
            return Err("Market leverage limits are invalid".into());
        }
        let leverage = input.clamp(market.limits.leverage.min, market.limits.leverage.max);
        let step = |side| Step {
            receipts: Vec::new(),
            method: Method::Post,
            path: crate::paths::LEVERAGE,
            params: Params::new()
                .str("symbol", &market.id)
                .str(
                    "side",
                    match side {
                        Some(PositionSide::Long) => "LONG",
                        Some(PositionSide::Short) => "SHORT",
                        None => "BOTH",
                    },
                )
                .num("leverage", leverage),
            call: Call::Leverage {
                symbol: symbol.into(),
                leverage,
                side,
            },
            role: None,
        };
        let mut job = Job {
            leverage: Some(position_mode::LeverageChange::new(symbol, input, side)),
            ..Job::default()
        };
        if cx.store.hedged() && side.is_none() {
            job.sets_both_hedged_sides = true;
            job.steps.push_back(step(Some(PositionSide::Long)));
            job.steps.push_back(step(Some(PositionSide::Short)));
        } else {
            job.steps
                .push_back(step(if cx.store.hedged() { side } else { None }));
        }
        Ok(job)
    }
    fn margin(&self, cx: &Cx<'_, Pending>, symbol: &str, isolated: bool) -> Result<Job, String> {
        let market = cx.store.market(symbol).ok_or("Market not found")?;
        Ok(one(
            Method::Post,
            "/openApi/swap/v2/trade/marginType",
            Params::new()
                .str("symbol", &market.id)
                .str("marginType", if isolated { "ISOLATED" } else { "CROSSED" }),
            Call::Margin {
                symbol: symbol.into(),
                isolated,
            },
        ))
    }
}
fn one(method: Method, path: &'static str, params: Params, call: Call) -> Job {
    Job {
        steps: VecDeque::from([Step {
            receipts: Vec::new(),
            method,
            path,
            params,
            call,
            role: None,
        }]),
        ..Job::default()
    }
}
fn place_step(params: Params) -> Step {
    Step {
        receipts: Vec::new(),
        method: Method::Post,
        path: ORDER,
        params,
        call: Call::Place,
        role: None,
    }
}
fn positive(value: Option<f64>, field: &str) -> Result<f64, String> {
    value
        .filter(|n| n.is_finite() && *n > 0.0)
        .ok_or_else(|| format!("{field} must be finite and greater than zero"))
}
fn generated_id(cx: &Cx<'_, Pending>) -> Result<String, String> {
    Ok(format!(
        "ts{}",
        safe_cex_crypto::uuid::uuid_with_entropy(|bytes| cx.fill_entropy(bytes))?
            .to_ascii_lowercase()
    ))
}
fn side(side: OrderSide) -> &'static str {
    if side == OrderSide::Buy {
        "BUY"
    } else {
        "SELL"
    }
}
fn position_side(hedged: bool, side: OrderSide, closing: bool) -> &'static str {
    if !hedged {
        "BOTH"
    } else {
        match (side, closing) {
            (OrderSide::Buy, false) | (OrderSide::Sell, true) => "LONG",
            _ => "SHORT",
        }
    }
}
fn tif(value: TimeInForce) -> &'static str {
    match value {
        TimeInForce::GoodTillCancel => "GTC",
        TimeInForce::ImmediateOrCancel => "IOC",
        TimeInForce::FillOrKill => "FOK",
        TimeInForce::PostOnly => "PostOnly",
    }
}
fn working(o: &PlaceOrderOpts) -> &'static str {
    match o.kind {
        OrderType::TakeProfit => {
            if o.tp_trigger_type.or(o.trigger_type) == Some(StopTriggerType::MarkPrice) {
                "MARK_PRICE"
            } else {
                "CONTRACT_PRICE"
            }
        }
        _ => {
            if o.sl_trigger_type.or(o.trigger_type) == Some(StopTriggerType::LastPrice) {
                "CONTRACT_PRICE"
            } else {
                "MARK_PRICE"
            }
        }
    }
}
fn working_type(source: StopTriggerType) -> Result<&'static str, String> {
    match source {
        StopTriggerType::MarkPrice => Ok("MARK_PRICE"),
        StopTriggerType::LastPrice => Ok("CONTRACT_PRICE"),
        StopTriggerType::IndexPrice => {
            Err("BingX supports mark-price and last-price triggers".into())
        }
    }
}
fn split(amount: f64, max: f64, step: f64) -> Result<Vec<f64>, String> {
    if max <= 0.0 || max.is_nan() {
        return Err("Invalid market maximum quantity".into());
    }
    if amount <= max {
        return Ok(vec![amount]);
    }
    // Legacy TS: bingx.exchange.ts:1544-1564. Round equal lots and the native
    // remainder independently; do not redistribute their rounding difference.
    let lots = (amount / max).ceil();
    if lots > 10_000.0 {
        return Err("Order would require too many lots".into());
    }
    let rest = num::adjust(amount % max, step);
    let size = num::adjust((amount - rest) / lots, step);
    if !size.is_finite() || size <= 0.0 {
        return Err("Split order rounds to zero".into());
    }
    let mut result = vec![size; lots as usize];
    if rest > 0.0 {
        result.push(rest);
    }
    Ok(result)
}

fn decode(call: &Call, data: &Data<'_>, absent: bool) -> Result<Vec<String>, VenueError> {
    match call {
        Call::Place => Ok(vec![placement_id(data)?]),
        Call::Cancel { ids, .. } => {
            data.canceled()?;
            if !absent
                && let Some(id) = data.id().map_err(unknown)?
                && ids.len() == 1
                && id != ids[0]
            {
                return Err(unknown(
                    "BingX cancellation acknowledgement identifies another order",
                ));
            }
            if data
                .failed
                .as_ref()
                .is_some_and(|failed| !failed.is_empty())
            {
                return Err(unknown(
                    "BingX cancel response reports failed cancellations",
                ));
            }
            Ok(Vec::new())
        }
        Call::Amend {
            id,
            symbol,
            quantity,
            step,
        } => {
            data.accepted()?;
            if data.id().map_err(unknown)?.as_deref() != Some(id)
                || data.symbol.replace('-', "") != *symbol
                || data
                    .quantity
                    .as_ref()
                    .map(|v| num::adjust(v.value(), *step))
                    != Some(*quantity)
            {
                return Err(unknown(
                    "BingX amendment acknowledgement does not confirm order, symbol and quantity",
                ));
            }
            Ok(vec![id.clone()])
        }
        Call::Replace { old_id } => {
            if !result_succeeded(&data.cancel_result) {
                return Err(unknown("BingX replacement did not confirm cancellation"));
            }
            if !result_succeeded(&data.new_order_result) && !result_succeeded(&data.replace_result)
            {
                return Err(unknown("BingX replacement did not confirm placement"));
            }
            let nested = if let Some(order) = &data.new_order_response {
                order.accepted()?;
                order.id().map_err(unknown)?
            } else {
                None
            };
            let id = matching_id(
                nested
                    .into_iter()
                    .chain(data.new_order_id.as_ref().map(Id::text)),
            )
            .map_err(unknown)?
            .filter(|id| id != old_id)
            .ok_or_else(|| unknown("BingX replacement response omitted a fresh order id"))?;
            Ok(vec![id])
        }
        Call::Leverage { .. }
        | Call::Margin { .. }
        | Call::Mode { .. }
        | Call::Read { .. }
        | Call::ReadMode
        | Call::Reprove { .. } => Ok(Vec::new()),
    }
}
fn apply(trading: &mut Trading, cx: &mut Cx<'_, Pending>, call: &Call, canceled: bool) {
    match call {
        Call::Place => {}
        Call::Cancel { ids, .. } => {
            for id in ids {
                if cx
                    .store
                    .order(id)
                    .is_some_and(|o| o.status != OrderStatus::Closed)
                {
                    cx.store.set_order_status(id, OrderStatus::Canceled);
                }
                trading.observed.remove(id);
            }
        }
        Call::Amend { id, .. } => {
            trading.observed.remove(id);
        }
        Call::Replace { old_id } if canceled => {
            if cx
                .store
                .order(old_id)
                .is_some_and(|o| o.status != OrderStatus::Closed)
            {
                cx.store.set_order_status(old_id, OrderStatus::Canceled);
            }
            trading.observed.remove(old_id);
        }
        Call::Replace { .. } | Call::Read { .. } | Call::ReadMode | Call::Reprove { .. } => {}
        Call::Leverage {
            symbol,
            leverage,
            side,
        } => {
            cx.store.update_setting(symbol, |s| match side {
                Some(PositionSide::Long) => {
                    s.leverage = *leverage;
                    s.buy_leverage = Some(*leverage);
                }
                Some(PositionSide::Short) => s.sell_leverage = Some(*leverage),
                None => {
                    s.leverage = *leverage;
                    s.buy_leverage = Some(*leverage);
                    s.sell_leverage = Some(*leverage);
                }
            });
            cx.store.update_positions(|p| {
                if p.symbol == *symbol && side.is_none_or(|side| p.side == side) {
                    p.leverage = *leverage;
                }
            });
            cx.hold_setting(SettingKey::Leverage(symbol.clone()));
        }
        Call::Margin { symbol, isolated } => {
            cx.store.update_setting(symbol, |s| {
                s.margin_type = Some(if *isolated {
                    MarginType::Isolated
                } else {
                    MarginType::Cross
                })
            });
            cx.hold_setting(SettingKey::MarginType(symbol.clone()));
        }
        Call::Mode { hedged } => {
            trading.mode_writes += 1;
            trading.learn_mode(cx, *hedged);
        }
    }
}

pub(crate) fn evidence(
    body: &str,
    evidence: &mut safe_cex_engine::request_context::UnprovenEvidence,
) {
    if let Ok(envelope) = parse_envelope(body)
        && let Some(data) = envelope.data
    {
        let mut ids = Vec::new();
        data.evidence_ids(&mut ids);
        for id in ids {
            evidence.order_id(&id);
        }
    }
}

// Rule 5 (Sam, 2026-11-20): display wording only; outcome and no-retry checks stay.
impl Trading {
    pub(crate) fn independent_cleanup_expired(
        &self,
        owner: safe_cex_engine::request_context::Owner,
        error: VenueError,
    ) -> VenueError {
        let safe_cex_engine::request_context::Owner::Command { id, .. } = owner else {
            return error;
        };
        let Some(run) = self.jobs.get(&id).filter(|run| run.plan.owner() == owner) else {
            return error;
        };
        run.failure(error)
    }
}

#[cfg(test)]
mod reply_tests {
    #[test]
    fn a_cancel_all_with_a_null_failed_list_reads() {
        let data: super::Data<'_> = serde_json::from_str(r#"{"failed":null}"#).unwrap();
        assert!(data.failed.is_none());
    }
}
