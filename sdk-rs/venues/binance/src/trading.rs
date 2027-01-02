//! Order entry. Each command becomes a job of sequential steps; a step's
//! requests go out together and the next step starts when they all answer.
//! Stops, take-profits and trailing stops use the Algo Order API. USD-M and
//! COIN-M limit amends modify in place; every other amend cancels, then replaces.
use crate::account::{PmOrderSource, venue_error};
use crate::sign::Query;
use crate::wire::{BatchItem, PlacedOrder};
use crate::{BinanceFutures, Pending};
use safe_cex_engine::Level;
use safe_cex_engine::bracket_link::{self, Layout, Note};
use safe_cex_engine::cancel_split::{
    CancelGroup, HELD_LEG, PART_FILLED_LEG, kept_leg, rows_by_order,
};
use safe_cex_engine::classify::{
    CodeTable, Intent, Key, Native, NativeCode, Row, Verdict, WriteFact,
};
use safe_cex_engine::credential_selection::CredentialRole;
use safe_cex_engine::error::{GONE_ORDER_TEXT, already_filled, closed_unconfirmed};
use safe_cex_engine::gone_order::OrderEnd;
use safe_cex_engine::json::{ArrayAt, ArraySplitter, ItemCheck};
use safe_cex_engine::log::code;
use safe_cex_engine::model::{
    CancelOrderRef, Order, OrderIdentityKind, OrderIdentityReceipt, OrderSide, OrderStatus,
    OrderType, PlaceOrderOpts, PositionSide, StopTriggerType, TimeInForce,
};
use safe_cex_engine::request_context::{
    Context, Operation, Owner, Policy, RejectionReports, RetryPolicy, UnprovenEvidence,
};
use safe_cex_engine::setting_holds::SettingKey;
use safe_cex_engine::text::JoinWith;
use safe_cex_engine::write_plan::{
    AppliedEffect, Element, ElementOutcome, ElementOutcomes, ElementResult, LegRole, WritePlan,
};
use safe_cex_engine::{
    Command, CommandId, Cx, ErrorKind, MAX_PLANNED_ORDERS, Method, Outcome, RequestId, Response,
    Store, TimerId, VenueError, num, too_many_orders,
};
use serde::Deserialize;
use serde_json::value::RawValue;
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ops::Range;

mod linked;

const BROKER_PREFIX: &str = "x-s3vFFRQp";
/// Errors callers handle themselves; they are not shown to the user.
const SILENT_CODES: [i64; 4] = [-2011, -2013, -4059, -5022];
const UNKNOWN_ORDER: i64 = -2011;
const NO_SUCH_ORDER: i64 = -2013;
const INVALID_ORDER_STATUS: i64 = -4000;
/// USD-M Existing_Pending_Modification: an earlier modify of this order has not finished.
const PENDING_MODIFICATION: i64 = -5043;
const UNKNOWN_TEXT: &str =
    "We couldn’t confirm this change. Check your open orders before trying again.";
/// USD-M and COIN-M client IDs run to 36 characters, PM's to 32; a bracket link
/// uses all of them (TEAL-19). Plain generated IDs are at most 31, so never carry it.
const LINK: Layout = Layout { len: 36 };
const PM_LINK: Layout = Layout { len: 32 };
/// Each write leg takes at most two 20 s attempts (one re-signed resend).
const WRITE_BOUND_MS: f64 = 40_000.0;
/// A Spot order in a Binance order list (OCO, OTO, OTOCO) cannot be moved alone.
const LINKED_AMEND: &str = "This order was not changed. It is linked to another order on Binance, and moving it would cancel both. To move it, cancel both orders and place them again";

/// Binance refuses a request stamped more than 1 s ahead of its clock, so an
/// accepted read's reader is at most that far ahead; the rest is margin.
const CLOCK_TOLERANCE_MS: f64 = 5_000.0;
/// PM applies an acknowledged algo cancel about 1.1 s later (seen live, TEAL-187),
/// so a still-NEW read-back is read again this often, at most this many times.
const PM_SETTLE_MS: f64 = 500.0;
const PM_SETTLE_READS: u8 = 8;
const TOO_MANY_BRACKETS: &str = "Too many orders with a stop-loss or take-profit in one placement on Binance. Place them in smaller groups.";

pub(crate) fn terminal_failure_text(error: &VenueError) -> String {
    if error.outcome == Some(Outcome::Unknown)
        && !error.message.contains("Check your open orders")
        && !error
            .message
            .contains("outcome of this order change is unknown")
        && !error.message.contains("This order change wasn’t confirmed")
    {
        format!("{}. {UNKNOWN_TEXT}", error.message)
    } else {
        error.message.clone()
    }
}

/// A user's own algo order, named in a cascade's failure.
fn order_name(kind: OrderType) -> &'static str {
    match kind {
        OrderType::StopLoss => "stop-loss",
        OrderType::TakeProfit => "take-profit",
        _ => "order",
    }
}

fn stop_name(kind: OrderType) -> &'static str {
    if kind == OrderType::TakeProfit {
        "take profit"
    } else {
        "stop"
    }
}

fn is_stop_kind(kind: OrderType) -> bool {
    matches!(
        kind,
        OrderType::StopLoss | OrderType::TakeProfit | OrderType::TrailingStopLoss
    )
}

const MARGIN_TYPE_ALREADY_SET: i64 = -4046;
const POSITION_MODE_ALREADY_SET: i64 = -4059;
const POST_ONLY_REJECTED: i64 = -5022;
/// REDUCE_ONLY_REJECT: nothing on the order's side to reduce.
const REDUCE_ONLY_REJECT: i64 = -2022;
/// With an open order on its side this reduce-only order would be larger than the position.
const REDUCE_ONLY_CONFLICT: i64 = -4118;
/// A closePosition stop or take profit already rests in this direction.
const WHOLE_STOP_EXISTS: i64 = -4130;
/// A closePosition stop or take profit with no open position to close.
const NO_OPEN_POSITION: i64 = -4509;

pub struct Request {
    command: CommandId,
    context: Context,
    call: Call,
    resend: Resend,
    pub(super) telemetry_request: Option<RequestId>,
}

#[derive(Clone, Copy)]
struct NativeUnknown {
    request_id: RequestId,
    status: u16,
}

/// What a signature-rejected write needs to be re-signed and sent once more.
struct Resend {
    method: Method,
    url: String,
    query: Query,
    elements: Range<usize>,
}

/// What a response means for its job.
#[derive(Clone)]
enum Call {
    /// Portfolio margin answers with our client id, which is the order's id.
    PlaceOne {
        client_id: Option<String>,
    },
    PlaceBatch {
        expected: usize,
    },
    PlaceAlgo {
        client_id: Option<String>,
    },
    /// Regular orders by id, or a whole symbol's regular or algo orders;
    /// these rows are marked canceled once the venue accepts.
    Cancel {
        ids: Vec<String>,
        proof: Option<CancelProof>,
    },
    VerifyPmAlgo {
        target: CancelTarget,
        /// Earlier reads that found the cancel not yet applied.
        attempt: u8,
    },
    /// Spot's PERCENT_PRICE reference, read unsigned before an amend's cancel.
    BandReference(BandCheck),
    /// The live best bid and ask, read unsigned before a post-only modify.
    BookQuote(QuoteCheck),
    /// A Spot order's own row before an edit: whether Binance linked it (TEAL-1561).
    ListCheck(CancelTarget),
    /// The list of a cancelled Spot order: which open orders ended with it.
    ListMembers {
        symbol: String,
        candidates: Vec<linked::Partner>,
    },
    /// A cancelled linked entry's own row: its fill and creation time (TEAL-19).
    CascadeEntry(usize),
    /// One possible leg of that entry, read by its linked client algo ID.
    CascadeLeg(usize, OrderType),
    /// USD-M/COIN-M `PUT order`: a refusal leaves the original order resting.
    Modify {
        target: CancelTarget,
        post_only: bool,
    },
    Leverage {
        symbol: String,
        leverage: f64,
    },
    MarginType {
        symbol: String,
        isolated: bool,
    },
    PositionMode {
        hedged: bool,
    },
}

/// Borrow native facts only. Wrong or duplicate known fields invalidate a row;
/// the caller's intended identity is never a substitute for a native echo.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UnprovenOrder<'a> {
    code: Option<i64>,
    #[serde(borrow)]
    msg: Option<Cow<'a, str>>,
    order_id: Option<u64>,
    algo_id: Option<u64>,
    #[serde(borrow)]
    client_order_id: Option<Cow<'a, str>>,
    client_algo_id: Option<Cow<'a, str>>,
}

impl<'a> UnprovenOrder<'a> {
    fn parse(body: &'a str) -> Option<Self> {
        // Derive also accepts positional sequences. Native placement facts
        // require an object, never an array interpreted as struct fields.
        if !body
            .trim_start_matches([' ', '\t', '\r', '\n'])
            .starts_with('{')
        {
            return None;
        }
        serde_json::from_str(body).ok()
    }

    fn capture_diagnostics(&self, evidence: &mut UnprovenEvidence) {
        if let Some(code) = self.code {
            evidence.venue_code(&code.to_string());
        }
        if let Some(message) = self.msg.as_deref() {
            evidence.venue_message(message);
        }
    }
}

/// A reduce-only order sent alone in one-way mode, for when Binance refuses it over the resting ones.
struct Closing {
    symbol: String,
    side: OrderSide,
    /// A market close of the whole position.
    whole: bool,
    /// Its closing limits were cancelled and it was sent once more.
    again: bool,
}

/// The refused whole close, held while the limits that reserve the position are cancelled.
struct CloseAgain {
    context: Context,
    grant: safe_cex_engine::request_context::ResendGrant,
    call: Call,
    resend: Resend,
}

struct Planned {
    receipts: Vec<OrderIdentityReceipt>,
    method: Method,
    path: &'static str,
    query: Query,
    call: Call,
    /// Reporting only: each reported row's part in a split bracket (AGT-214).
    roles: Vec<Option<LegRole>>,
}

#[derive(Clone)]
struct ModifyIntent {
    target: CancelTarget,
    post_only: bool,
    price: f64,
    quantity: f64,
    epoch: u64,
}

pub struct ModifyRead {
    command: CommandId,
    intent: ModifyIntent,
    orders_revision: u64,
}

#[derive(Default)]
struct Job {
    context: Option<Context>,
    steps: VecDeque<Vec<Planned>>,
    outstanding: usize,
    /// Run every step even after a failure (cancel-all's two families).
    continue_on_error: bool,
    ids: Vec<String>,
    /// Native failure controls planning only; execution facts live in the engine.
    stop: bool,
    /// What a failed batch cancel's answer proves of each order it named.
    batch_cancel: Vec<BatchEnd>,
    /// Each entry with a stop-loss or take-profit of its own that the same cancel names, as
    /// the store had them when it was planned: a fill takes the entry's row away.
    named_legs: Vec<(String, String)>,
    /// Entries of those that Binance called gone, and how each ended once that is known.
    gone_entries: Vec<(CancelTarget, Option<OrderEnd>)>,
    planning_error: Option<VenueError>,
    closing: Option<Closing>,
    close_again: Option<CloseAgain>,
    amendment: Option<Amendment>,
    /// The order a native modify is moving.
    modifying: Option<ModifyIntent>,
    /// An amend's cancel landed and this stop's replacement is next: any refusal
    /// now leaves the position without it.
    replacing_stop: Option<(String, OrderSide, OrderType)>,
    /// The same for any other order: a refusal now leaves it gone.
    replacing_order: Option<String>,
    /// A stop replacement's definite refusal can restore its captured original once.
    restore: Option<(PlaceOrderOpts, Option<&'static str>, Option<NativeTrailing>)>,
    /// Putting it back is under way; the replacement's refusal.
    restoring: Option<(i64, String)>,
    /// A placement's whole-position stops to cancel, by order id: each is owed a put-back
    /// from the moment its cancel lands until its replacement is confirmed (TEAL-1346).
    replaces: HashMap<String, PutBack>,
    /// The old stop a placement's landed cancel removed; None again once it is replaced.
    replaced: Option<Replaced>,
    /// PM keeps its one whole-position stop and refuses the second: the order id that
    /// stays in force, by the refused placement's client id.
    beside: HashMap<String, String>,
    report: Option<PlacementReport>,
    /// Linked unfilled entries whose legs follow their cancellation (TEAL-19).
    cascade: Vec<Cascade>,
    /// A cascaded leg cancel's name, by algo id; also the user's own algo cancels
    /// in a command that covers a linked entry, so a failure names what it left.
    leg_names: HashMap<String, String>,
    /// Each leg cancel the cascade itself planned, by algo id: its entry and kind.
    leg_cancels: HashMap<String, (usize, OrderType)>,
    /// Legs a cascade could not resolve, named for the terminal.
    cascade_notes: Vec<Note>,
    pending_cascade: Option<String>,
    native_unknown: Option<NativeUnknown>,
    /// A PM algo cancel's acknowledgement while its readback is pending.
    pm_cancel_ack: Option<NativeUnknown>,
    engine_unknown: bool,
    independent: bool,
    /// A PM leg's cancel is still settling: the next step waits for this timer.
    waiting: Option<TimerId>,
}

/// One order of a batch cancel that failed over some order. Binance's refusal rows name
/// no order, so a refusal is this order's only when every other row is accounted for.
#[derive(Clone, Copy, PartialEq)]
enum BatchEnd {
    Cancelled,
    /// Not open, by an answer that doesn't say whether it filled.
    Gone,
    Refused,
    Unknown,
}

/// An entry cancelled with zero fill takes its standalone TP/SL legs with it.
/// What a cancelled linked entry's own row says about its legs (TEAL-19).
enum EntryReadBack {
    /// Its client ID carries no link: nothing to cascade.
    Unlinked,
    /// Cancelled with zero fill: Binance's ID, its stem, legs, side and position
    /// side, and whether it is past the window in which a leg could still be in flight.
    Unfilled {
        native: u64,
        client: String,
        stem: String,
        legs: &'static [OrderType],
        sides: (String, String),
        settled: bool,
    },
    /// Ended partly filled: its fill for the store; its legs stay.
    Filled(CancelAck, &'static [OrderType]),
    /// Still open with a fill, as after a `-2011` cancel: its fill is kept, its legs stay.
    Open(CancelAck, &'static [OrderType]),
}

struct Cascade {
    entry: String,
    /// Its client ID, where known: PM names the entry by it, the others by Binance's ID.
    client: Option<String>,
    symbol: String,
    /// Binance's order ID, keying its fill evidence; PM learns it from the read-back.
    native: Option<u64>,
    /// Its client ID shows the link; a rowless stand-in's only Binance's row does.
    linked: bool,
    /// The legs its link names, once known.
    legs: &'static [OrderType],
    /// Algo ids this command cancels anyway.
    cancelling: Vec<String>,
    /// From the entry's read-back: its link stem, side and position side, and
    /// whether it is past the window in which a leg could still be in flight.
    stem: String,
    side: String,
    position_side: String,
    settled: bool,
    /// Legs the cascade cancelled.
    cut: Vec<OrderType>,
    /// The largest cumulative fill a source proven to be about the entry reported
    /// while this command ran; earlier reports are in the retained record.
    seen_fill: f64,
    /// Why the entry may have filled without a proven report of it.
    doubt: Option<Doubt>,
    /// Evidence the entry may have filled: it cancels no more legs, and says so once.
    fenced: Option<FillEvidence>,
}

/// Why a cascade treats its entry as possibly filled (TEAL-178).
#[derive(Clone, Copy, PartialEq)]
enum FillEvidence {
    /// A source proven to be about this entry reported a fill.
    Fill,
    Doubt(Doubt),
}

/// A fill this entry may have had that no proven report shows.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Doubt {
    /// The private stream was down as the command planned.
    Down,
    /// The private stream dropped, so a fill may have gone unreported.
    Lapse,
    /// A private order update, or a row naming the entry, could not be read.
    Unreadable,
    /// A report's fill figures contradict each other or its status.
    Contradictory,
    /// A fill was reported under the entry's client ID but not its Binance ID.
    Unmatched,
    /// The retained record let a report about this order go to stay bounded.
    Forgotten,
}

/// How a fill report's identity relates to a cascade's entry.
#[derive(PartialEq)]
enum EntryMatch {
    /// Its Binance ID and symbol are the entry's.
    Proven,
    /// Only its client ID is the entry's: the entry's Binance ID is not known yet.
    Ambiguous,
}

/// What one report says about an order's execution: its cumulative fill, as
/// `Ok`, or why it proves nothing (TEAL-178). `status` is the order status the
/// report names, `last` its last fill and `size` the order's size, where it has them.
pub(crate) fn execution(
    status: Option<&str>,
    cumulative: &str,
    last: Option<&str>,
    size: Option<&str>,
) -> Result<f64, Doubt> {
    let quantity = |text: &str| {
        text.parse::<f64>()
            .ok()
            .filter(|value| value.is_finite() && *value >= 0.0)
    };
    let filled = quantity(cumulative).ok_or(Doubt::Unreadable)?;
    if let Some(last) = last
        && quantity(last).ok_or(Doubt::Unreadable)? > filled
    {
        return Err(Doubt::Contradictory);
    }
    let over = size.and_then(quantity).is_some_and(|size| filled > size);
    let filled_without_fill =
        filled == 0.0 && matches!(status, Some("PARTIALLY_FILLED" | "FILLED"));
    if over || filled_without_fill {
        return Err(Doubt::Contradictory);
    }
    Ok(filled)
}

/// An order report read only for its identity and what it says about the
/// order's execution, so a report that fails its full decode still counts
/// (TEAL-178). REST names, with the private stream's short names as aliases;
/// any value type reads.
#[derive(Deserialize, Default)]
#[serde(default)]
pub(crate) struct ExecutionReport<'a> {
    #[serde(rename = "orderId", alias = "i", borrow)]
    order_id: Option<&'a RawValue>,
    #[serde(alias = "s", borrow)]
    symbol: Option<&'a RawValue>,
    #[serde(rename = "clientOrderId", alias = "c", borrow)]
    client_order_id: Option<&'a RawValue>,
    #[serde(alias = "X", borrow)]
    status: Option<&'a RawValue>,
    #[serde(rename = "executedQty", alias = "z", borrow)]
    executed_qty: Option<&'a RawValue>,
    /// A trade's own fill: the stream's `l`, a fill-history row's `qty`.
    #[serde(rename = "l", alias = "qty", borrow)]
    last_qty: Option<&'a RawValue>,
}

impl ExecutionReport<'_> {
    fn text(raw: Option<&RawValue>) -> Option<String> {
        serde_json::from_str::<String>(raw?.get()).ok()
    }

    fn native(&self) -> Option<u64> {
        let raw = self.order_id?.get();
        raw.parse()
            .ok()
            .or_else(|| serde_json::from_str::<String>(raw).ok()?.parse().ok())
            .filter(|native| *native > 0)
    }

    /// The symbol a report that names no order still shows, where readable.
    pub(crate) fn symbol(text: &str) -> Option<String> {
        let report = serde_json::from_str::<ExecutionReport>(text).ok()?;
        Self::text(report.symbol).filter(|symbol| !symbol.is_empty())
    }

    /// Its symbol, Binance ID and client ID, when it names an order at all.
    fn identity(&self) -> Option<(String, Option<u64>, Option<String>)> {
        let symbol = Self::text(self.symbol).filter(|symbol| !symbol.is_empty())?;
        let native = self.native();
        let client = Self::text(self.client_order_id).filter(|client| !client.is_empty());
        (native.is_some() || client.is_some()).then_some((symbol, native, client))
    }

    /// Its cumulative fill; a figure that is missing or not text is unreadable.
    fn execution(&self) -> Result<f64, Doubt> {
        let cumulative = Self::text(self.executed_qty).ok_or(Doubt::Unreadable)?;
        let last = match self.last_qty {
            Some(raw) => Some(Self::text(Some(raw)).ok_or(Doubt::Unreadable)?),
            None => None,
        };
        let status = Self::text(self.status);
        execution(status.as_deref(), &cumulative, last.as_deref(), None)
    }

    /// A trade report's own fill: a trade that fills nothing contradicts itself.
    fn trade(&self) -> Result<f64, Doubt> {
        let last = Self::text(self.last_qty).ok_or(Doubt::Unreadable)?;
        match execution(None, &last, None, None)? {
            0.0 => Err(Doubt::Contradictory),
            filled => Ok(filled),
        }
    }
}

/// Distinct orders whose reports are retained past their command.
const REPORTED_FILLS: usize = 4_096;

/// What reports said about one order, whichever source sent them.
#[derive(Default)]
struct Reported {
    filled: f64,
    doubt: Option<Doubt>,
    client: Option<String>,
}

/// Binance IDs sort before client IDs, so a full record lets the lowest Binance ID go first.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ReportKey {
    Native(u64),
    /// A report naming only a client ID.
    Client(String),
}

/// Whether a held row or running cascade still names an order: its symbol,
/// retained key and client ID.
pub(crate) type Held = Box<dyn Fn(&str, &ReportKey, Option<&str>) -> bool>;

/// Every fill or doubt a source reported for an order that may be a linked
/// entry, before that source's own checks, kept across commands (TEAL-178). It
/// is bounded; a report it lets go for an order still held turns into doubt for
/// that order alone, never into proof of no fill.
#[derive(Default)]
pub(crate) struct ReportedFills {
    symbols: HashMap<String, BTreeMap<ReportKey, Reported>>,
    len: usize,
    /// Per symbol, orders a held row or running cascade named when their
    /// report was let go, with their client ID. Each stays until a report names
    /// it again or nothing holds it; pruned once past `REPORTED_FILLS` and twice
    /// its size after the last prune.
    forgotten: HashMap<String, BTreeMap<ReportKey, Option<String>>>,
    forgotten_len: usize,
    forgotten_bound: usize,
}

impl ReportedFills {
    /// Retains one report. Past the bound it first lets go of reports for orders
    /// nothing `held` names any more, since no cascade can act on those.
    fn record(
        &mut self,
        symbol: &str,
        native: Option<u64>,
        client: Option<&str>,
        report: Result<f64, Doubt>,
        held: impl FnOnce() -> Held,
    ) {
        let key = match (native, client) {
            (Some(native), _) => ReportKey::Native(native),
            (None, Some(client)) => ReportKey::Client(client.to_owned()),
            (None, None) => return,
        };
        // A retained report speaks for its order again.
        if let Some(orders) = self.forgotten.get_mut(symbol)
            && orders.remove(&key).is_some()
        {
            self.forgotten_len -= 1;
            if orders.is_empty() {
                self.forgotten.remove(symbol);
            }
        }
        let orders = self.symbols.entry(symbol.to_owned()).or_default();
        let reported = match orders.entry(key) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                self.len += 1;
                entry.insert(Reported::default())
            }
        };
        match report {
            Ok(filled) => reported.filled = reported.filled.max(filled),
            Err(doubt) => {
                reported.doubt.get_or_insert(doubt);
            }
        }
        if reported.client.is_none() {
            reported.client = client.map(str::to_owned);
        }
        if self.len > REPORTED_FILLS {
            self.shed(&held());
        }
    }

    /// Drops reports for orders nothing holds, then, while still full, lets the
    /// lowest Binance ID of the fullest symbol go as doubt for that order.
    fn shed(&mut self, held: &impl Fn(&str, &ReportKey, Option<&str>) -> bool) {
        for (symbol, orders) in &mut self.symbols {
            orders.retain(|key, reported| held(symbol, key, reported.client.as_deref()));
        }
        self.symbols.retain(|_, orders| !orders.is_empty());
        self.len = self.symbols.values().map(BTreeMap::len).sum();
        while self.len > REPORTED_FILLS {
            let Some(symbol) = self
                .symbols
                .iter()
                .max_by_key(|(_, orders)| orders.len())
                .map(|(symbol, _)| symbol.clone())
            else {
                break;
            };
            let Some(orders) = self.symbols.get_mut(&symbol) else {
                break;
            };
            let Some((key, reported)) = orders.pop_first() else {
                break;
            };
            if orders.is_empty() {
                self.symbols.remove(&symbol);
            }
            self.len -= 1;
            if self
                .forgotten
                .entry(symbol)
                .or_default()
                .insert(key, reported.client)
                .is_none()
            {
                self.forgotten_len += 1;
            }
        }
        if self.forgotten_len > self.forgotten_bound.max(REPORTED_FILLS) {
            for (symbol, orders) in &mut self.forgotten {
                orders.retain(|key, client| held(symbol, key, client.as_deref()));
            }
            self.forgotten.retain(|_, orders| !orders.is_empty());
            self.forgotten_len = self.forgotten.values().map(BTreeMap::len).sum();
            self.forgotten_bound = 2 * self.forgotten_len;
        }
    }

    /// What retained reports say about an entry, by its Binance ID where known.
    fn evidence(
        &self,
        symbol: &str,
        native: Option<u64>,
        client: Option<&str>,
    ) -> Option<FillEvidence> {
        let orders = self.symbols.get(symbol);
        let forgotten = self.forgotten.get(symbol);
        let get = |key: &ReportKey| orders.and_then(|orders| orders.get(key));
        let client_key = client.map(|client| ReportKey::Client(client.to_owned()));
        let mut doubt = client_key
            .as_ref()
            .and_then(get)
            .and_then(|reported| reported.doubt);
        if client_key
            .as_ref()
            .is_some_and(|key| forgotten.is_some_and(|orders| orders.contains_key(key)))
        {
            doubt = doubt.or(Some(Doubt::Forgotten));
        }
        match native {
            Some(native) => {
                let key = ReportKey::Native(native);
                match get(&key) {
                    Some(reported) if reported.filled > 0.0 => return Some(FillEvidence::Fill),
                    Some(reported) => doubt = doubt.or(reported.doubt),
                    None if forgotten.is_some_and(|orders| orders.contains_key(&key)) => {
                        doubt = doubt.or(Some(Doubt::Forgotten));
                    }
                    None => {}
                }
            }
            None => {
                // Without its Binance ID, a report under its client ID can't be tied to it.
                let unmatched = client.is_some()
                    && orders.is_some_and(|orders| {
                        orders.iter().any(|(key, reported)| {
                            matches!(key, ReportKey::Native(_))
                                && reported.client.as_deref() == client
                        })
                    });
                if unmatched {
                    doubt = doubt.or(Some(Doubt::Unmatched));
                }
                // Nor can a Binance ID let go whose client ID is the entry's or unknown.
                let forgot = forgotten.is_some_and(|orders| {
                    orders.iter().any(|(key, forgotten)| {
                        matches!(key, ReportKey::Native(_))
                            && (forgotten.is_none() || forgotten.as_deref() == client)
                    })
                });
                if forgot {
                    doubt = doubt.or(Some(Doubt::Forgotten));
                }
            }
        }
        doubt.map(FillEvidence::Doubt)
    }
}

impl Cascade {
    fn unconfirmed(&self, reason: &str) -> String {
        // Known only by Binance's ID, it may be a plain order rather than an entry.
        let (order, bracket) = if self.linked {
            ("entry", "")
        } else {
            ("order", "if it was a bracket entry, ")
        };
        format!(
            "Binance couldn’t confirm {order} {} was cancelled unfilled ({reason}), so {bracket}any stop-loss or take-profit placed with it may still be open. Cancel them if you no longer want them",
            self.entry
        )
    }

    fn leg_unknown(&self, kind: OrderType, reason: &str) -> String {
        format!(
            "Binance couldn’t confirm the {} of cancelled entry {} was cancelled ({reason}), so it may still be open. Check your open orders and cancel it if it’s still there",
            bracket_link::leg_name(kind),
            self.entry
        )
    }

    /// What a possible fill means for the entry's legs: those not yet cancelled
    /// stay; any the cascade already cancelled leave the filled part unprotected.
    fn fence_note(&self, evidence: FillEvidence) -> Note {
        let names = |kinds: Vec<OrderType>| -> String {
            kinds
                .into_iter()
                .map(bracket_link::leg_name)
                .collect::<Vec<_>>()
                .join(" and ")
        };
        let kept: Vec<OrderType> = self
            .legs
            .iter()
            .copied()
            .filter(|kind| !self.cut.contains(kind))
            .collect();
        let may_have = |doubt: Doubt| -> String {
            let entry = &self.entry;
            match doubt {
                Doubt::Down => format!(
                    "Binance’s order stream was down during the cancel, so entry {entry} may have filled"
                ),
                Doubt::Lapse => format!(
                    "Binance’s order stream dropped during the cancel, so entry {entry} may have filled"
                ),
                Doubt::Unreadable => format!(
                    "Binance sent a report about entry {entry} that couldn’t be read, so it may have filled"
                ),
                Doubt::Contradictory => format!(
                    "Binance sent a report about entry {entry} whose fill figures contradict each other, so it may have filled"
                ),
                Doubt::Unmatched => format!(
                    "Binance reported a fill under entry {entry}’s client ID that couldn’t be tied to the entry, so it may have filled"
                ),
                Doubt::Forgotten => format!(
                    "This session no longer holds every report Binance sent about entry {entry}, so it may have filled"
                ),
            }
        };
        if self.cut.is_empty() {
            let stay = if kept.len() > 1 { "stay" } else { "stays" };
            return Note::Open(match evidence {
                FillEvidence::Fill => format!(
                    "Binance reports a fill for entry {}, so its {} {stay} open for the filled part",
                    self.entry,
                    names(kept)
                ),
                // Unconfirmed, so it keeps NX's persistent wording.
                FillEvidence::Doubt(doubt) => format!(
                    "{} {}. Its {} {stay} open",
                    safe_cex_engine::error::UNCONFIRMED_ORDER,
                    may_have(doubt),
                    names(kept)
                ),
            });
        }
        let (were, them) = if self.cut.len() > 1 {
            ("were", "them")
        } else {
            ("was", "it")
        };
        let kept = if kept.is_empty() {
            String::new()
        } else {
            format!(", so its {} was kept", names(kept))
        };
        let filled = match evidence {
            FillEvidence::Fill => format!("Entry {} filled during the cancel", self.entry),
            FillEvidence::Doubt(doubt) => may_have(doubt),
        };
        Note::Unprotected {
            entry: self.entry.clone(),
            text: format!(
                "{} {filled}{kept}, but its {} {were} already cancelled, so that position may be unprotected. Place {them} again if you still want {them}",
                safe_cex_engine::error::UNCONFIRMED_ORDER,
                names(self.cut.clone())
            ),
        }
    }
}

/// How much of the order its own row reports filled.
fn row_fill(body: &str) -> Option<f64> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Row {
        executed_qty: String,
    }
    serde_json::from_str::<Row>(body)
        .ok()?
        .executed_qty
        .parse()
        .ok()
}

/// A leg whose cancel Binance never confirmed, named as possibly still open.
fn unconfirmed_leg(name: &str, reason: Option<&str>) -> String {
    let reason = reason.map_or(String::new(), |reason| format!(" ({reason})"));
    format!(
        "Binance couldn’t confirm the {name} was cancelled{reason}, so it may still be open. Check your open orders and cancel it if it’s still there"
    )
}

/// A failure's message with the cascade's detail after it, one period between.
fn with_cascade_detail(message: &str, detail: &str) -> String {
    format!("{}. {detail}", message.trim_end_matches('.'))
}

struct PlacementReport {
    journal: WritePlan,
    next: usize,
    failure: Option<VenueError>,
    /// The orders a cancel names, in the order it sends them. A cascade's own leg has no row.
    cancels: Vec<String>,
    /// The same orders as the command names them.
    named: Vec<String>,
    /// What each leg an entry that may have filled kept says for the failure.
    held: Vec<String>,
}

impl PlacementReport {
    fn new(steps: &VecDeque<Vec<Planned>>) -> Self {
        let elements = steps
            .iter()
            .flatten()
            .flat_map(|planned| {
                (0..reporting_count(&planned.call)).map(|index| {
                    let client_order_id = planned
                        .receipts
                        .get(index)
                        .map(|receipt| receipt.identity.clone());
                    (client_order_id, planned.roles.get(index).copied().flatten())
                })
            })
            .enumerate()
            .map(|(index, (client_order_id, role))| Element {
                index,
                client_order_id,
                role,
            })
            .collect();
        Self {
            journal: WritePlan::new(elements),
            next: 0,
            failure: None,
            cancels: Vec::new(),
            named: Vec::new(),
            held: Vec::new(),
        }
    }

    fn of_cancel(steps: &VecDeque<Vec<Planned>>, orders: &[Order]) -> Self {
        let ids = steps.iter().flatten().filter_map(|step| match &step.call {
            Call::Cancel { ids, .. } => Some(ids),
            _ => None,
        });
        Self {
            cancels: ids.flatten().cloned().collect(),
            named: orders.iter().map(|order| order.id.clone()).collect(),
            ..Self::new(steps)
        }
    }

    fn cancel_row(&self, id: &str) -> Option<usize> {
        self.cancels.iter().position(|own| own == id)
    }

    /// A cancel's rows by the orders it names: a stop on the order endpoint goes out before
    /// the algo stops named ahead of it.
    fn rows(&self) -> Vec<ElementOutcome> {
        let rows = self.journal.outcomes();
        if self.cancels.is_empty() {
            return rows;
        }
        let ids = self.cancels.iter().cloned().map(Some);
        rows_by_order(&self.named, ids.zip(rows))
    }

    /// `error` with the row of each order. What a cancel left open beside its named orders
    /// gets a row after theirs when one of them failed too.
    fn attach(&self, mut error: VenueError, beside: Option<String>) -> VenueError {
        let mut rows = self.rows();
        let failed = |row: &ElementOutcome| !matches!(row.result, ElementResult::Applied { .. });
        if !self.cancels.is_empty()
            && let Some(text) = beside
            && rows.iter().any(failed)
        {
            let own = VenueError {
                presents: true,
                ..VenueError::new(text)
            };
            rows.push(ElementOutcome {
                element: Element {
                    index: rows.len(),
                    client_order_id: None,
                    role: None,
                },
                result: ElementResult::Unknown {
                    error: Box::new(own),
                },
            });
        }
        error.elements = Some(Box::new(ElementOutcomes(rows)));
        error
    }

    fn begin(&mut self, call: &Call) -> Range<usize> {
        let start = match call {
            Call::Cancel { ids, .. } if !self.cancels.is_empty() => {
                let Some(row) = ids.first().and_then(|id| self.cancel_row(id)) else {
                    return 0..0;
                };
                row
            }
            _ => self.next,
        };
        let elements = start..start + reporting_count(call);
        self.next = elements.end;
        for index in elements.clone() {
            self.journal
                .record(
                    index,
                    ElementResult::Unknown {
                        error: Box::new(VenueError::new(UNKNOWN_TEXT).outcome(Outcome::Unknown)),
                    },
                )
                .expect("reporting indexes are assigned from the prepared steps");
        }
        elements
    }

    fn record(
        &mut self,
        elements: Range<usize>,
        rows: Vec<ElementResult>,
        error: Option<VenueError>,
    ) {
        // A cascade's own leg has no row: the cascade's text names it.
        if let Some(error) = error.filter(|_| self.cancels.is_empty() || !elements.is_empty()) {
            self.failure.get_or_insert(error);
        }
        for (index, row) in elements.zip(rows) {
            self.journal
                .record(index, row)
                .expect("response belongs to its prepared reporting indexes");
        }
    }
}

fn reporting_count(call: &Call) -> usize {
    match call {
        Call::PlaceBatch { expected } => *expected,
        Call::Cancel {
            proof: Some(CancelProof::Batch(targets)),
            ..
        } => targets.len(),
        Call::VerifyPmAlgo { .. }
        | Call::BandReference(_)
        | Call::BookQuote(_)
        | Call::ListCheck(_)
        | Call::ListMembers { .. }
        | Call::CascadeEntry(_)
        | Call::CascadeLeg(..) => 0,
        _ => 1,
    }
}

fn cancelled_row(id: &str) -> ElementResult {
    ElementResult::Applied {
        effect: AppliedEffect::Cancel,
        target_order_id: Some(id.to_owned()),
        position_key: None,
    }
}

fn gone_row() -> ElementResult {
    ElementResult::Unknown {
        error: Box::new(closed_unconfirmed("", GONE_ORDER_TEXT, false)),
    }
}

fn batch_cancel_row(id: &str, end: BatchEnd, error: &VenueError) -> ElementResult {
    let error = |outcome| Box::new(error.clone().outcome(outcome));
    match end {
        BatchEnd::Cancelled => cancelled_row(id),
        BatchEnd::Gone => gone_row(),
        BatchEnd::Refused => ElementResult::NotSent {
            error: Some(error(Outcome::Rejected)),
        },
        BatchEnd::Unknown => ElementResult::Unknown {
            error: error(Outcome::Unknown),
        },
    }
}

impl Job {
    /// Every leg the cascade left unresolved, and every cascade call this job
    /// still owes, by name; bounded to the terminal's text budget.
    fn cascade_detail(&self, first: Vec<Note>) -> Option<String> {
        let mut notes = first;
        notes.extend(self.cascade_notes.iter().cloned());
        notes.extend(self.pending_cascade.iter().cloned().map(Note::Open));
        notes.extend(
            self.steps
                .iter()
                .flatten()
                .filter_map(|planned| self.unsent_note(&planned.call))
                .map(Note::Open),
        );
        if notes.is_empty() {
            return None;
        }
        // The gravest warning leads, ahead of any run of notes about open orders.
        notes.sort_by_key(|note| !matches!(note, Note::Unprotected { .. }));
        let entries: Vec<&str> = self.cascade.iter().map(|c| c.entry.as_str()).collect();
        Some(bracket_link::bounded_notes("Binance", &entries, notes))
    }

    /// What a cascade call this job owes but never completes leaves open, by name.
    fn unsent_note(&self, call: &Call) -> Option<String> {
        match call {
            Call::CascadeEntry(index) => Some(self.cascade[*index].unconfirmed("not checked")),
            // A fenced entry's legs stay by design: its note already says so.
            Call::CascadeLeg(index, _) if self.cascade[*index].fenced.is_some() => None,
            Call::CascadeLeg(index, kind) => {
                Some(self.cascade[*index].leg_unknown(*kind, "not checked"))
            }
            Call::VerifyPmAlgo { target, .. } => self
                .leg_names
                .get(&target.id)
                .map(|name| unconfirmed_leg(name, None)),
            Call::Cancel { ids, .. } => ids.first().and_then(|id| self.leg_names.get(id)).map(|name| {
                format!(
                    "Binance didn’t cancel the {name}, so it may still be open. Check your open orders and cancel it if it’s still there"
                )
            }),
            _ => None,
        }
    }

    /// A cascade leg cancel's display name, when `call` is one.
    fn leg_name(&self, call: &Call) -> Option<String> {
        match call {
            Call::Cancel { ids, .. } if ids.len() == 1 => self.leg_names.get(&ids[0]).cloned(),
            _ => None,
        }
    }

    /// The cascade entry and leg kind of a leg cancel the cascade planned.
    fn cascade_leg(&self, call: &Call) -> Option<(usize, OrderType)> {
        match call {
            Call::Cancel { ids, .. } if ids.len() == 1 => self.leg_cancels.get(&ids[0]).copied(),
            _ => None,
        }
    }

    /// Entry `index` may have filled: it cancels no more legs, and says so once.
    fn fence(&mut self, index: usize, evidence: FillEvidence) {
        let cascade = &mut self.cascade[index];
        if cascade.fenced.is_none() {
            cascade.fenced = Some(evidence);
            let note = cascade.fence_note(evidence);
            self.cascade_notes.push(note);
        }
    }

    /// An entry that may have filled keeps its stop: its named legs still to be cancelled
    /// are not, and each says so. False when it has none left.
    fn hold_legs(&mut self, entry: &str, why: &str) -> bool {
        let mut held = Vec::new();
        for step in &self.steps {
            if let [planned] = step.as_slice()
                && let Call::Cancel { ids, .. } = &planned.call
                && let [id] = ids.as_slice()
                && self
                    .named_legs
                    .iter()
                    .any(|(own, leg)| own == entry && leg == id)
            {
                held.push(id.clone());
            }
        }
        self.steps.retain(|step| {
            !step.iter().any(|planned| match &planned.call {
                Call::Cancel { ids, .. } => ids.iter().any(|id| held.contains(id)),
                Call::VerifyPmAlgo { target, .. } => held.contains(&target.id),
                _ => false,
            })
        });
        let Some(report) = &mut self.report else {
            return !held.is_empty();
        };
        for id in &held {
            let error = VenueError::new(why).outcome(Outcome::NotSent);
            let row = ElementResult::NotSent {
                error: Some(Box::new(error)),
            };
            if let Some(at) = report.cancel_row(id) {
                report.record(at..at + 1, vec![row], None);
            }
            report.held.push(kept_leg(id, why));
        }
        !held.is_empty()
    }

    /// The gone entry whose named leg `ids` cancels, with its cascade.
    fn gone_entry_of(&self, ids: &[String]) -> Option<(usize, String)> {
        let [id] = ids else { return None };
        let (entry, _) = self.named_legs.iter().find(|(entry, leg)| {
            leg == id && self.gone_entries.iter().any(|(gone, _)| gone.id == *entry)
        })?;
        let index = self.cascade.iter().position(|c| c.entry == *entry)?;
        Some((index, entry.clone()))
    }

    /// Binance called `target` gone. Its named legs wait for its own row, which is read
    /// before any of them is cancelled (TEAL-1361).
    fn entry_gone(&mut self, target: &CancelTarget, end: Option<OrderEnd>) {
        if !self.named_legs.iter().any(|(entry, _)| *entry == target.id) {
            return;
        }
        self.gone_entries.push((target.clone(), end));
        let read = self.steps.iter().position(|step| {
            matches!(step.as_slice(), [Planned { call: Call::CascadeEntry(index), .. }]
                if self.cascade[*index].entry == target.id)
        });
        let leg = |step: &Vec<Planned>| {
            let proof = step.first().map(|planned| &planned.call);
            matches!(
                proof,
                Some(Call::Cancel {
                    proof: Some(CancelProof::Algo(_) | CancelProof::Strategy(_)),
                    ..
                })
            )
        };
        let first_leg = self.steps.iter().position(leg);
        match (end, read, first_leg) {
            (None, Some(read), Some(at)) => {
                let read = self.steps.remove(read).expect("found above");
                self.steps.insert(at, read);
            }
            // Filled, or already partly filled before the cancel: no read could free them.
            _ => {
                self.hold_legs(&target.id, HELD_LEG);
            }
        }
    }

    /// The rows and the failure say how each gone entry that kept a leg ended.
    fn report_gone_entries(&mut self) {
        let Some(report) = &mut self.report else {
            return;
        };
        for (target, end) in &self.gone_entries {
            let error = match end {
                Some(OrderEnd::Cancelled) => None,
                Some(OrderEnd::Filled(amount)) => Some(already_filled(&target.symbol, *amount)),
                _ => Some(closed_unconfirmed(&target.symbol, GONE_ORDER_TEXT, false)),
            };
            let row = match &error {
                None => cancelled_row(&target.id),
                Some(error) if error.outcome == Some(Outcome::Unknown) => ElementResult::Unknown {
                    error: Box::new(error.clone()),
                },
                Some(error) => ElementResult::NotSent {
                    error: Some(Box::new(error.clone())),
                },
            };
            if let Some(at) = report.cancel_row(&target.id) {
                report.record(at..at + 1, vec![row], None);
            }
            if let Some(error) = error.filter(|_| !report.held.is_empty()) {
                report.failure.get_or_insert(error);
            }
        }
        if report.held.is_empty() {
            return;
        }
        let held = std::mem::take(&mut report.held).join(" ");
        report.failure = Some(match report.failure.take() {
            Some(mut error) => {
                error.message = format!("{}. {held}", error.message.trim_end_matches('.'));
                error
            }
            None => VenueError::new(held),
        });
    }

    /// The cascade entry a queued leg read or leg cancel acts for.
    fn cascade_of(&self, call: &Call) -> Option<usize> {
        match call {
            Call::CascadeLeg(index, _) => Some(*index),
            _ => self.cascade_leg(call).map(|(index, _)| index),
        }
    }

    /// What a failed replacement cost, once its cancel has landed.
    fn gone_text(&self, unknown: bool) -> Option<String> {
        if let Some((symbol, side, kind)) = &self.replacing_stop {
            let text = if self.replaced.as_ref().is_some_and(|old| old.closed) {
                safe_cex_engine::error::stop_closed_text
            } else {
                safe_cex_engine::error::stop_gone_text
            };
            return Some(text(symbol, *side, *kind, unknown));
        }
        self.replacing_order
            .as_deref()
            .filter(|_| self.ids.is_empty())
            .map(|symbol| safe_cex_engine::error::order_gone_text(symbol, unknown))
    }

    /// What a whole close leaves that stopped after its refusal: the position, at least.
    /// `call` is the answered request, or None when the next one was never sent.
    fn still_open_text(&self, call: Option<&Call>, refused: bool) -> Option<String> {
        let closing = self.closing.as_ref()?;
        let symbol = &closing.symbol;
        let happened = match (call, closing.again) {
            (_, true) if !refused => {
                return Some(format!(
                    "Your {symbol} position may still be open. Its closing limits were cancelled, but we couldn’t confirm the close. Check your position"
                ));
            }
            (None, true) => "Its closing limits were cancelled, but the close was not sent again",
            (_, true) => "Its closing limits were cancelled, but the close was refused again",
            (_, false) if self.close_again.is_none() => return None,
            (Some(Call::Cancel { .. }), false) if refused => {
                "Binance didn’t cancel the closing limit that reserves it, so the close was not sent again"
            }
            _ => {
                "We couldn’t confirm that its closing limits were cancelled, so the close was not sent again. Check your open orders"
            }
        };
        Some(format!("Your {symbol} position is still open. {happened}"))
    }

    /// What a failed cancel of a stop being replaced leaves: its replacement was not sent.
    fn cancel_failed_text(&self, call: &Call, refused: bool) -> Option<String> {
        let Call::Cancel { ids, .. } = call else {
            return None;
        };
        let [id] = ids.as_slice() else {
            return None;
        };
        let old = &self.replaces.get(id)?.original;
        let (symbol, what, price) = (&old.symbol, stop_name(old.kind), old.price.unwrap_or(0.0));
        Some(if refused {
            format!(
                "Your old {symbol} {what} at {price} is still there, and the new one was not sent"
            )
        } else {
            format!(
                "Your old {symbol} {what} at {price} may have been cancelled, and the new one was not sent. Check your open orders before adding protection."
            )
        })
    }

    /// A cancel for a replacement landed: from here the position is owed its old stop.
    fn owe_put_back(&mut self, id: &str, closed: bool) {
        let Some(PutBack {
            original,
            position_side,
        }) = self.replaces.remove(id)
        else {
            return;
        };
        self.replacing_stop = Some((original.symbol.clone(), original.side, original.kind));
        self.replaced = Some(Replaced {
            price: original.price.unwrap_or(0.0),
            closed,
            rows: 0..0,
        });
        self.restore = (!closed).then_some((original, position_side, None));
    }

    /// Raise the root to Unknown. Neither the PM cancel ack nor its readback
    /// failed natively, so the ack becomes the native telemetry source.
    fn inherit_pm_cancel_uncertainty(&mut self, cx: &mut Cx<'_, Pending>) {
        if let Some(root) = &self.context
            && cx.inherit_http_uncertainty(root).is_ok()
            && let Some(ack) = self.pm_cancel_ack.take()
        {
            self.native_unknown.get_or_insert(ack);
        }
    }

    /// The native companion for an Unknown seal the engine holds no source for.
    fn native_unknown_event(&self, command: CommandId) -> Option<safe_cex_engine::LogEvent> {
        let source = self.native_unknown.filter(|_| !self.engine_unknown)?;
        Some(crate::unknown_outcome::native(
            command,
            source.request_id,
            Some(source.status),
            &self.ids,
        ))
    }
}

/// A trailing stop's native callback rate (percent) and activation price.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct NativeTrailing {
    pub(crate) rate: f64,
    pub(crate) activate_price: Option<String>,
}

/// A stop as it rests, so that a refused replacement can put it back.
struct PutBack {
    original: PlaceOrderOpts,
    position_side: Option<&'static str>,
}

struct Replaced {
    price: f64,
    /// Its cancel found it already closed: there is nothing to put back.
    closed: bool,
    /// The refused replacement's reported rows, reworded once the put-back is settled.
    rows: Range<usize>,
}

struct Amendment {
    id: String,
    target_total: f64,
    replacement: PlaceOrderOpts,
    /// The order as it stands, with its own trigger and size.
    original: PlaceOrderOpts,
    position_side: Option<&'static str>,
    /// A trailing stop's native parameters, captured before the cancel: what its put-back
    /// restores, whatever a later snapshot says.
    trailing: Option<NativeTrailing>,
    /// The band and reference that approved a limit's price, held to the final wire tick.
    band: Option<(PriceBand, f64)>,
}

#[derive(Clone)]
pub(crate) struct CancelTarget {
    pub(crate) id: String,
    pub(crate) symbol: String,
    pub(crate) native: Option<u64>,
}

#[derive(Clone)]
enum CancelProof {
    One(CancelTarget),
    Algo(CancelTarget),
    Strategy(CancelTarget),
    Batch(Vec<CancelTarget>),
    SpotAll {
        symbol: String,
        targets: Vec<CancelTarget>,
    },
    CoinAll(Vec<CancelTarget>),
    SymbolAll {
        targets: Vec<CancelTarget>,
        strategy: bool,
    },
}

#[derive(Default)]
pub struct TradingState {
    /// MIN_NOTIONAL (Spot: NOTIONAL) by symbol. Market limits carry no value minimum.
    pub(crate) min_notional: HashMap<String, f64>,
    /// Futures LOT_SIZE minQty by symbol: market limits merge it with MARKET_LOT_SIZE,
    /// which binds market orders only.
    pub(crate) lot_minimum: HashMap<String, f64>,
    /// PERCENT_PRICE or PERCENT_PRICE_BY_SIDE by symbol, checked before a cancel-replace.
    pub(crate) price_band: HashMap<String, PriceBand>,
    jobs: HashMap<CommandId, Job>,
    mutation_epoch: u64,
    uncertain_modifies: VecDeque<(CommandId, ModifyIntent)>,
    pub(crate) gone: crate::gone_order::GoneTargets,
    /// Fills reported for linked orders, kept past their command (TEAL-178).
    reported_fills: ReportedFills,
    /// While an amendment plans its replacement: the original row's hedge side.
    amended_position_side: Option<&'static str>,
    /// While an amend's replacement or a put-back is planned: it cancels no other
    /// whole-position stop, so Binance decides whether there is room for it.
    keeps_whole_stops: bool,
    /// A trailing put-back's native parameters, restored rather than recomputed.
    restoring_trailing: Option<NativeTrailing>,
    #[cfg(test)]
    id_generator: Option<fn() -> Result<String, String>>,
}

/// Multipliers of the reference price that bound a limit, as (down, up) per side.
/// A `None` leaves that side open: USD-M bounds a buy from above and a sell from below.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PriceBand {
    buy: (Option<f64>, Option<f64>),
    sell: (Option<f64>, Option<f64>),
    /// Spot's `avgPriceMins`: the average its null reference falls back to (0: last price).
    window: Option<u32>,
}

impl PriceBand {
    /// `price` on `tick`, moved to the furthest tick inside the band if rounding left it;
    /// None when no tick fits inside the band at all.
    fn clamp(&self, side: OrderSide, reference: f64, price: f64, tick: f64) -> Option<f64> {
        let (down, up) = if side == OrderSide::Buy {
            self.buy
        } else {
            self.sell
        };
        let ceiling = up.map(|up| inward_tick(reference, up, tick, true));
        let floor = down.map(|down| inward_tick(reference, down, tick, false));
        if let (Some(ceiling), Some(floor)) = (ceiling, floor)
            && floor > ceiling
        {
            return None;
        }
        let price = num::adjust(price, tick);
        let price = ceiling.map_or(price, |ceiling| price.min(ceiling));
        Some(floor.map_or(price, |floor| price.max(floor)))
    }

    /// Spot prefers PERCENT_PRICE_BY_SIDE, the filter Binance now publishes on every symbol.
    pub(crate) fn from_filters(filters: &[crate::wire::Filter<'_>], spot: bool) -> Option<Self> {
        let multiplier = |text: &Option<Cow<'_, str>>| {
            text.as_deref()
                .map(num::parse)
                .filter(|value| value.is_finite() && *value > 0.0)
        };
        let filter = |kind: &str| filters.iter().find(|f| f.filter_type == kind);
        let window = |f: &crate::wire::Filter<'_>| {
            f.avg_price_mins
                .filter(|mins| {
                    spot && mins.fract() == 0.0 && (0.0..=u32::MAX as f64).contains(mins)
                })
                .map(|mins| mins as u32)
        };
        if spot && let Some(f) = filter("PERCENT_PRICE_BY_SIDE") {
            return Some(Self {
                window: window(f),
                buy: (
                    multiplier(&f.bid_multiplier_down),
                    multiplier(&f.bid_multiplier_up),
                ),
                sell: (
                    multiplier(&f.ask_multiplier_down),
                    multiplier(&f.ask_multiplier_up),
                ),
            });
        }
        let f = filter("PERCENT_PRICE")?;
        let (down, up) = (multiplier(&f.multiplier_down), multiplier(&f.multiplier_up));
        Some(if spot {
            Self {
                buy: (down, up),
                sell: (down, up),
                window: window(f),
            }
        } else {
            Self {
                buy: (None, up),
                sell: (down, None),
                window: None,
            }
        })
    }
}

/// A replacement price to hold against a band once its reference is known.
#[derive(Clone)]
pub(crate) struct BandCheck {
    symbol: String,
    side: OrderSide,
    price: f64,
    tick: f64,
    band: PriceBand,
    source: BandSource,
}

/// A post-only modify's new price, held against the live book before it is sent.
#[derive(Clone)]
pub(crate) struct QuoteCheck {
    symbol: String,
    side: OrderSide,
    price: f64,
}

/// Which Spot price the band follows: its reference price, or, when that is absent,
/// the `avgPriceMins` average (the last price when that is 0).
#[derive(Clone, Copy, PartialEq)]
enum BandSource {
    Reference,
    Average(u32),
    Last,
}

impl BandCheck {
    /// The refusal for a price outside the band, or None inside it.
    fn breach(&self, reference: f64, reference_name: &str) -> Option<String> {
        let (side, (down, up)) = if self.side == OrderSide::Buy {
            ("buy", self.band.buy)
        } else {
            ("sell", self.band.sell)
        };
        let (tick, price) = (self.tick, self.price);
        let (bound, limit, multiplier) =
            [("most", up), ("least", down)]
                .into_iter()
                .find_map(|(bound, multiplier)| {
                    let multiplier = multiplier?;
                    let limit = inward_tick(reference, multiplier, tick, bound == "most");
                    let outside = if bound == "most" {
                        price > limit
                    } else {
                        price < limit
                    };
                    outside.then_some((bound, limit, multiplier))
                })?;
        Some(format!(
            "Your {} order was not changed: Binance accepts a {side} limit at {bound} {} right now ({reference_name} {} × {}), so its replacement at {} would be refused after the cancel",
            self.symbol,
            number(limit),
            number(reference),
            number(multiplier),
            number(price),
        ))
    }
}

/// The furthest whole tick at or inside `reference × multiplier`. Binance compares in
/// decimal, so this does too: every input's shortest digits are exact venue decimals.
fn inward_tick(reference: f64, multiplier: f64, tick: f64, most: bool) -> f64 {
    exact_inward_tick(reference, multiplier, tick, most).unwrap_or_else(|| {
        let ticks = reference * multiplier / tick;
        num::adjust(if most { ticks.floor() } else { ticks.ceil() } * tick, tick)
    })
}

fn exact_inward_tick(reference: f64, multiplier: f64, tick: f64, most: bool) -> Option<f64> {
    fn decimal(value: f64) -> Option<(i128, u32)> {
        if !value.is_finite() || value <= 0.0 {
            return None;
        }
        let text = value.to_string();
        let (whole, fraction) = text.split_once('.').unwrap_or((&text, ""));
        Some((
            format!("{whole}{fraction}").parse().ok()?,
            fraction.len().try_into().ok()?,
        ))
    }
    let rescale =
        |(digits, from): (i128, u32), to: u32| digits.checked_mul(10i128.checked_pow(to - from)?);
    let (r, rs) = decimal(reference)?;
    let (m, ms) = decimal(multiplier)?;
    let tick = decimal(tick)?;
    let limit = (r.checked_mul(m)?, rs + ms);
    let scale = limit.1.max(tick.1);
    let (limit, tick) = (rescale(limit, scale)?, rescale(tick, scale)?);
    let ticks = if most {
        limit.div_euclid(tick)
    } else {
        -(-limit).div_euclid(tick)
    };
    let digits = format!(
        "{:0>width$}",
        ticks.checked_mul(tick)?,
        width = scale as usize + 1
    );
    let (whole, fraction) = digits.split_at(digits.len() - scale as usize);
    format!("{whole}.{fraction}0").parse().ok()
}

/// Request parameters in order, rendered as a query or as a batch JSON object, and
/// (reporting only, never sent) the order's part in a split bracket (AGT-214).
#[derive(Clone, Default)]
struct Params(Vec<(&'static str, String)>, Option<LegRole>);

impl Params {
    fn set(&mut self, name: &'static str, value: impl Into<String>) {
        self.0.push((name, value.into()));
    }

    fn replace(&mut self, name: &'static str, value: String) {
        match self.0.iter_mut().find(|(n, _)| *n == name) {
            Some((_, v)) => *v = value,
            None => self.set(name, value),
        }
    }

    fn get(&self, name: &str) -> Option<String> {
        self.0
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, v)| v.clone())
    }

    fn query(&self) -> Query {
        self.0
            .iter()
            .fold(Query::new(), |query, (name, value)| query.str(name, value))
    }

    fn json(&self) -> String {
        let fields: Vec<String> = self
            .0
            .iter()
            .map(|(name, value)| {
                format!(
                    "\"{name}\":{}",
                    serde_json::to_string(value).unwrap_or_default()
                )
            })
            .collect();
        format!("{{{}}}", fields.join_with(","))
    }
}

fn side_text(side: OrderSide) -> &'static str {
    match side {
        OrderSide::Buy => "BUY",
        OrderSide::Sell => "SELL",
    }
}

fn type_text(kind: OrderType) -> &'static str {
    match kind {
        OrderType::Limit => "LIMIT",
        OrderType::Market => "MARKET",
        OrderType::StopLoss => "STOP_MARKET",
        OrderType::TakeProfit => "TAKE_PROFIT_MARKET",
        OrderType::TrailingStopLoss => "TRAILING_STOP_MARKET",
        // Sent only by format_conditional, which chooses the native type.
        OrderType::Conditional => "STOP_MARKET",
    }
}

fn tif_text(tif: TimeInForce) -> &'static str {
    match tif {
        TimeInForce::GoodTillCancel => "GTC",
        TimeInForce::ImmediateOrCancel => "IOC",
        TimeInForce::FillOrKill => "FOK",
        TimeInForce::PostOnly => "GTX",
    }
}

/// A row read or streamed from the venue's algo endpoints, carried on the row itself.
fn native_algo(order: &Order) -> bool {
    order.extra.as_ref().is_some_and(|extra| extra.native_algo)
}

fn is_algo(kind: OrderType) -> bool {
    matches!(
        kind,
        OrderType::StopLoss
            | OrderType::TakeProfit
            | OrderType::TrailingStopLoss
            | OrderType::Conditional
    )
}

fn generated_id_with(uuid: impl FnOnce() -> Result<String, String>) -> Result<String, String> {
    let id =
        uuid().map_err(|error| format!("Binance client order ID generation failed: {error}"))?;
    Ok(format!("{BROKER_PREFIX}{id}"))
}

/// USD-M's documented client order ID charset.
fn valid_client_order_id(id: &str) -> bool {
    (1..=36).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b':' | b'/' | b'_' | b'-'))
}

fn number(value: f64) -> String {
    num::format(value)
}

impl BinanceFutures {
    fn generated_id(&self, cx: &Cx<'_, Pending>) -> Result<String, String> {
        #[cfg(test)]
        if let Some(generator) = self.trading.id_generator {
            return generated_id_with(generator);
        }
        generated_id_with(|| {
            safe_cex_crypto::uuid::uuid_with_entropy(|bytes| cx.fill_entropy(bytes))
        })
    }

    /// This profile's bracket link layout; Spot and Options place no linked legs.
    fn link(&self) -> Option<Layout> {
        if self.is_spot() || self.is_options() {
            None
        } else if self.options.portfolio_margin {
            Some(PM_LINK)
        } else {
            Some(LINK)
        }
    }

    fn client_id(&self, cx: &Cx<'_, Pending>, input: &Option<String>) -> Result<String, String> {
        match input {
            Some(id) => Ok(id.clone()),
            None => self.generated_id(cx),
        }
    }

    pub(crate) fn on_trade_command(&mut self, cx: &mut Cx<'_, Pending>, command: Command) {
        // Every refusal before admission is the command's own typed terminal.
        let operation = if matches!(
            command,
            Command::FetchStpMode { .. }
                | Command::FetchAccount { .. }
                | Command::FetchOrderBook { .. }
                | Command::FetchLeverage { .. }
        ) {
            Operation::Read
        } else {
            Operation::Mutation
        };
        if operation == Operation::Mutation {
            self.trading.mutation_epoch = self.trading.mutation_epoch.saturating_add(1);
        }
        if matches!(
            command,
            Command::FetchStpMode { .. }
                | Command::AmendOrderWithSymbol { .. }
                | Command::SetStpMode { .. }
                | Command::FetchAccount { .. }
                | Command::FetchOrderBook { .. }
        ) {
            cx.refuse_command(
                operation,
                not_sent("This Binance command is not supported").kind(ErrorKind::Unsupported),
            );
            return;
        }
        if (self.is_spot() || self.is_options())
            && matches!(
                command,
                Command::SetLeverage { .. }
                    | Command::FetchLeverage { .. }
                    | Command::SetMarginType { .. }
                    | Command::SetPositionMode { .. }
            )
        {
            cx.refuse_command(
                operation,
                not_sent("Binance Spot does not support derivative settings")
                    .kind(ErrorKind::Unsupported),
            );
            return;
        }
        // A Spot amend cancels first, which ends the whole list: the other side would be
        // gone with nothing placed for it (TEAL-1285).
        if let Command::AmendOrder { id, .. } = &command
            && self.is_linked(id)
        {
            cx.refuse_command(
                operation,
                not_sent(LINKED_AMEND).kind(ErrorKind::Unsupported),
            );
            return;
        }
        if let Some(message) = self.partner_kept(cx.store, &command) {
            cx.refuse_command(operation, not_sent(message).kind(ErrorKind::Unsupported));
            return;
        }
        // A limit-execution stop would be re-placed as a market stop at its limit price.
        if let Command::AmendOrder { id, .. } = &command
            && self.account.limit_stops.contains(id)
        {
            cx.refuse_command(
                operation,
                not_sent("Binance stop-limit orders cannot be amended; cancel and place a new one")
                    .kind(ErrorKind::Unsupported),
            );
            return;
        }
        // Frame-fed and REST-only engines own no stream: frames reach a frame-fed
        // store directly, and a REST-only cascade rests on Binance's read-back.
        let lapsed = cx.private_feed_policy().streaming()
            && !cx.frame_fed()
            && !self.connection_ref(crate::Channel::Private).open;
        let (id, plan) = match command {
            Command::PlaceOrders { command, orders } => (command, self.plan_place(cx, &orders)),
            Command::CancelOrders { command, ids } => {
                let orders = ids
                    .iter()
                    .map(|id| {
                        // A row a snapshot dropped may still rest: its last row names its symbol.
                        cx.store
                            .order(id)
                            .or_else(|| cx.store.lost_order(id))
                            .cloned()
                            .ok_or_else(|| {
                                format!("Order {id} not found; cancellation requires its symbol")
                            })
                    })
                    .collect::<Result<Vec<Order>, String>>();
                let plan = orders.map(|orders| {
                    self.with_cascade(self.reported_cancel(&orders), &orders, &[], lapsed)
                });
                (command, plan)
            }
            Command::CancelOrdersWithSymbols {
                command,
                orders,
                own_orders,
            } => {
                // A rowless own order's stand-in has no client ID: its read-back decides.
                let mut stand_ins = Vec::new();
                let orders = orders
                    .iter()
                    .map(|named| {
                        match cx
                            .store
                            .order(&named.id)
                            .or_else(|| cx.store.lost_order(&named.id))
                        {
                            Some(order) => Ok(order.clone()),
                            None if own_orders => {
                                stand_ins.push(named.id.clone());
                                self.cancel_stand_in(cx, named)
                            }
                            // An unproven symbol's -2011 would read as cancelled (TEAL-23).
                            None => Err(format!(
                                "Order {} not found; cancellation requires its row",
                                named.id
                            )),
                        }
                    })
                    .collect::<Result<Vec<Order>, String>>();
                let plan = orders.map(|orders| {
                    self.with_cascade(self.reported_cancel(&orders), &orders, &stand_ins, lapsed)
                });
                (command, plan)
            }
            Command::AmendOrder {
                command,
                id,
                price,
                amount,
            } => (command, self.plan_amend(cx, &id, price, amount)),
            Command::CancelSymbolOrders { command, symbol } => {
                let (algo, regular): (Vec<&Order>, Vec<&Order>) = cx
                    .store
                    .orders()
                    .iter()
                    .filter(|o| o.symbol == symbol)
                    .partition(|o| self.order_uses_strategy(o));
                let algo_rows: Vec<Order> = algo.iter().map(|order| (*order).clone()).collect();
                let ids = |orders: Vec<&Order>| orders.iter().map(|o| o.id.clone()).collect();
                let mut step = vec![
                    Planned {
                        receipts: Vec::new(),
                        method: Method::Delete,
                        path: self.paths.cancel_all,
                        query: Query::new().str("symbol", &symbol),
                        call: Call::Cancel {
                            proof: Some(CancelProof::SymbolAll {
                                targets: regular
                                    .iter()
                                    .map(|order| self.cancel_target(order))
                                    .collect(),
                                strategy: false,
                            }),
                            ids: ids(regular),
                        },
                        roles: Vec::new(),
                    },
                    Planned {
                        receipts: Vec::new(),
                        method: Method::Delete,
                        path: self.paths.cancel_all_conditional,
                        query: Query::new().str("symbol", &symbol),
                        call: Call::Cancel {
                            proof: Some(CancelProof::SymbolAll {
                                targets: algo
                                    .iter()
                                    .map(|order| self.cancel_target(order))
                                    .collect(),
                                strategy: true,
                            }),
                            ids: ids(algo),
                        },
                        roles: Vec::new(),
                    },
                ];
                if self.is_spot() || self.is_inverse() || self.is_options() {
                    step.truncate(1);
                    if let Call::Cancel { ids, proof } = &mut step[0].call {
                        *proof = Some(if self.is_spot() {
                            CancelProof::SpotAll {
                                symbol: symbol.clone(),
                                targets: cx
                                    .store
                                    .orders()
                                    .iter()
                                    .filter(|order| order.symbol == symbol)
                                    .map(|order| self.cancel_target(order))
                                    .collect(),
                            }
                        } else {
                            CancelProof::CoinAll(
                                cx.store
                                    .orders()
                                    .iter()
                                    .filter(|order| order.symbol == symbol)
                                    .filter(|order| !self.order_uses_strategy(order))
                                    .map(|order| self.cancel_target(order))
                                    .collect(),
                            )
                        });
                        *ids = cx
                            .store
                            .orders()
                            .iter()
                            .filter(|o| o.symbol == symbol)
                            .filter(|o| !self.order_uses_strategy(o))
                            .map(|o| o.id.clone())
                            .collect();
                    }
                }
                // COIN-M has no cancel-all for algo orders: each goes by its algoId.
                if self.is_inverse() {
                    step.extend(self.algo_cancels(&algo_rows));
                }
                let job = Job {
                    steps: VecDeque::from([step]),
                    continue_on_error: true,
                    ..Job::default()
                };
                (command, Ok(job))
            }
            Command::SetLeverage {
                command,
                symbol,
                leverage,
                side: _,
            } => (command, self.plan_leverage(cx, symbol, leverage)),
            Command::SetMarginType {
                command,
                symbol,
                isolated,
            } => {
                let query = Query::new()
                    .str("symbol", &symbol)
                    .str("marginType", if isolated { "ISOLATED" } else { "CROSSED" });
                let call = Call::MarginType { symbol, isolated };
                let plan = match self.paths.margin_type {
                    Some(path) => Ok(single(Method::Post, path, query, call)),
                    None => Err("Portfolio margin accounts are cross margin only".to_owned()),
                };
                (command, plan)
            }
            Command::SetPositionMode {
                command,
                hedged,
                symbol: _,
            } => {
                let plan = if cx.store.positions().iter().any(|p| p.contracts > 0.0) {
                    Err("Please close all positions before switching position mode".to_owned())
                } else {
                    let query =
                        Query::new().str("dualSidePosition", if hedged { "true" } else { "false" });
                    let call = Call::PositionMode { hedged };
                    Ok(single(Method::Post, self.paths.position_mode, query, call))
                };
                (command, plan)
            }
            _ => return,
        };
        if !self.credentials.has_primary() {
            let error = not_sent("Binance trading needs an API key").kind(ErrorKind::AuthInvalid);
            cx.refuse_command(operation, error);
            return;
        }
        let plan = plan.and_then(|job| {
            // Reserve no partial prefix for a predictably oversized plan. The
            // root also occupies one of the engine's bounded context slots.
            let count: usize = job.steps.iter().map(Vec::len).sum();
            match too_many_orders("Binance", MAX_PLANNED_ORDERS, count) {
                Some(reason) => Err(reason),
                None => Ok(job),
            }
        });
        match plan {
            Ok(mut job) => {
                let count: usize = job.steps.iter().map(Vec::len).sum();
                let operation = if count == 0 && job.amendment.is_none() {
                    Operation::Read
                } else {
                    Operation::Mutation
                };
                let credential = (operation == Operation::Mutation).then(|| {
                    let (selection, credentials) = self
                        .credentials
                        .select(CredentialRole::Mutation)
                        .expect("checked above");
                    selection.credential(credentials.credential.clone())
                });
                job.context = Some(
                    match cx.admit_http_command(Policy {
                        operation,
                        credential,
                        timeout_ms: 120_000,
                        pacing: None,
                        retry: RetryPolicy::Never,
                    }) {
                        Ok(context) => context,
                        Err(_) => return, // Engine owns initial admission rejection.
                    },
                );
                self.trading.jobs.insert(id, job);
                self.advance(cx, id);
            }
            Err(message) => {
                cx.command_error(id, message.clone());
                cx.refuse_command(operation, not_sent(message).kind(ErrorKind::InvalidInput));
            }
        }
    }

    /// A PM algo cancel's settle wait ended: its job reads the order again.
    pub(crate) fn on_trading_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) -> bool {
        let Some((&command, job)) = self
            .trading
            .jobs
            .iter_mut()
            .find(|(_, job)| job.waiting == Some(timer))
        else {
            return false;
        };
        job.waiting = None;
        self.advance(cx, command);
        true
    }

    /// Send the job's next step, or finish it.
    fn advance(&mut self, cx: &mut Cx<'_, Pending>, command: CommandId) {
        let Some(job) = self.trading.jobs.get_mut(&command) else {
            return;
        };
        let stop = (job.stop || job.planning_error.is_some()) && !job.continue_on_error;
        let step = if stop { None } else { job.steps.pop_front() };
        if step.is_none()
            && !stop
            && let Some(again) = job.close_again.take()
        {
            job.outstanding = 1;
            if let Some(closing) = &mut job.closing {
                closing.again = true;
            }
            self.resend_trade(
                cx,
                command,
                &again.context,
                again.grant,
                again.call,
                again.resend,
            );
            return;
        }
        if step.is_none()
            && !stop
            && let Some(mut amendment) = job.amendment.take()
        {
            let Some(order) = cx.store.order(&amendment.id) else {
                if let Some(job) = self.trading.jobs.get_mut(&command) {
                    job.planning_error =
                        Some("Order disappeared during cancellation; replacement fenced".into());
                }
                self.advance(cx, command);
                return;
            };
            let filled = order.filled;
            let full_close =
                amendment.target_total == 0.0 && amendment.replacement.close == Some(true);
            if order.status == OrderStatus::Closed
                || (!full_close && filled >= amendment.target_total)
            {
                self.advance(cx, command);
                return;
            }
            if let Some(job) = self.trading.jobs.get_mut(&command) {
                let replacement = &amendment.replacement;
                job.replacing_stop = is_stop_kind(replacement.kind).then(|| {
                    (
                        replacement.symbol.clone(),
                        replacement.side,
                        replacement.kind,
                    )
                });
                job.replacing_order =
                    (!is_stop_kind(replacement.kind)).then(|| replacement.symbol.clone());
                if is_stop_kind(replacement.kind) {
                    let mut original = amendment.original.clone();
                    original.amount = if full_close {
                        0.0
                    } else {
                        (original.amount - filled).max(0.0)
                    };
                    job.restore = Some((
                        original,
                        amendment.position_side,
                        amendment.trailing.clone(),
                    ));
                }
            }
            amendment.replacement.amount = if full_close {
                0.0
            } else {
                amendment.target_total - filled
            };
            self.trading.amended_position_side = amendment.position_side;
            // A tick-size refresh since the check re-rounds the price; keep it in the band.
            if let (Some((band, reference)), Some(price), Some(market)) = (
                amendment.band,
                amendment.replacement.price,
                cx.store.market(&amendment.replacement.symbol),
            ) {
                let side = amendment.replacement.side;
                match band.clamp(side, reference, price, market.precision.price) {
                    Some(price) => amendment.replacement.price = Some(price),
                    None => {
                        self.trading.amended_position_side = None;
                        if let Some(job) = self.trading.jobs.get_mut(&command) {
                            let detail = "no price on its new tick size fits Binance's price band";
                            job.planning_error = Some(match job.gone_text(false) {
                                Some(gone) => VenueError::new(safe_cex_engine::error::with_detail(
                                    &gone, detail,
                                )),
                                None => VenueError::new(detail),
                            });
                        }
                        self.advance(cx, command);
                        return;
                    }
                }
            }
            self.trading.keeps_whole_stops = true;
            let plan = self.plan_place(cx, std::slice::from_ref(&amendment.replacement));
            self.trading.keeps_whole_stops = false;
            self.trading.amended_position_side = None;
            if let Some(job) = self.trading.jobs.get_mut(&command) {
                match plan {
                    Ok(plan) => job.steps.extend(plan.steps),
                    Err(error) => {
                        job.planning_error = Some(match job.gone_text(false) {
                            Some(gone) => VenueError::new(safe_cex_engine::error::with_detail(
                                &gone,
                                &error.to_string(),
                            )),
                            None => error.into(),
                        });
                    }
                }
            }
            self.advance(cx, command);
            return;
        }
        let Some(step) = step.filter(|step| !step.is_empty()) else {
            self.finish_cascade(cx.store, command);
            let mut job = self.trading.jobs.remove(&command).expect("present");
            job.report_gone_entries();
            if job.engine_unknown || job.native_unknown.is_some() {
                self.queue_modify_reconciliation(command, job.modifying.take());
            }
            let unknown_event = job.native_unknown_event(command);
            let context = job.context.clone().expect("managed job has an authority");
            let error = job.planning_error.clone().or_else(|| {
                job.report
                    .as_ref()
                    .and_then(|report| report.failure.clone())
            });
            // A cascade's unresolved legs end the command by name (TEAL-19).
            let detail = job.cascade_detail(Vec::new());
            let beside = detail.clone();
            let error = match (error, detail) {
                (error, None) => error,
                (Some(mut error), Some(detail)) => {
                    error.message = with_cascade_detail(&error.message, &detail);
                    error.presents = true;
                    Some(error)
                }
                (None, Some(detail)) => Some(VenueError {
                    presents: true,
                    ..VenueError::new(detail)
                }),
            };
            let completed = match error {
                Some(error) => {
                    let error = job.report.as_ref().map_or_else(
                        || error.clone(),
                        |report| report.attach(error.clone(), beside),
                    );
                    cx.fail_context(&context, error)
                }
                None => cx.done_context(
                    &context,
                    serde_json::to_string(&job.ids).unwrap_or_default(),
                ),
            };
            // Wait for all siblings: engine-owned uncertainty seals through the
            // hook, while native-only uncertainty publishes its companion here.
            if completed.is_ok()
                && let Some(event) = unknown_event
            {
                cx.event(event.level, event.code, event.message, event.fields);
            }
            return;
        };
        let (gone, cascaded) = match step.as_slice() {
            [planned] => {
                let gone = match &planned.call {
                    Call::Cancel { ids, .. } => job.gone_entry_of(ids),
                    _ => None,
                };
                (gone, job.cascade_of(&planned.call))
            }
            _ => (None, None),
        };
        // The user's own cancel of a gone entry's leg waits for the same evidence.
        if let Some((index, entry)) = gone
            && self.cascade_fenced(cx.store, command, index)
        {
            if let Some(job) = self.trading.jobs.get_mut(&command) {
                job.steps.push_front(step);
                let cancelled = (job.gone_entries.iter())
                    .any(|(gone, end)| gone.id == entry && *end == Some(OrderEnd::Cancelled));
                let part = cancelled && job.cascade[index].fenced == Some(FillEvidence::Fill);
                job.hold_legs(&entry, if part { PART_FILLED_LEG } else { HELD_LEG });
            }
            self.advance(cx, command);
            return;
        }
        // A fill seen for an entry keeps its legs: its queued leg reads and cancels
        // are dropped, a PM cancel's proof with them (TEAL-19).
        if let [planned] = step.as_slice()
            && let Some(index) = cascaded
            && self.cascade_fenced(cx.store, command, index)
        {
            if let Call::Cancel { ids, .. } = &planned.call
                && let Some(job) = self.trading.jobs.get_mut(&command)
            {
                job.steps.retain(|step| {
                    !step.iter().any(|planned| {
                        matches!(&planned.call, Call::VerifyPmAlgo { target, .. } if ids.contains(&target.id))
                    })
                });
            }
            self.advance(cx, command);
            return;
        }
        let job = self.trading.jobs.get_mut(&command).expect("present");
        job.outstanding = step.len();
        let root = job.context.clone().expect("managed job has an authority");
        // The cascade's bound is not for the orders the trader named.
        let named = |planned: &Planned| match &planned.call {
            Call::Cancel { ids, .. } => !ids.iter().any(|id| job.leg_cancels.contains_key(id)),
            _ => false,
        };
        if job.independent && step.iter().all(named) {
            job.independent = !cx.end_independent_writes(&root);
        }
        // A placement's conflicting-order cancel is a cancel leg; an
        // amendment's cancel stays part of the amend.
        let amending = job.amendment.is_some();
        // A step this loop has popped is no longer queued: a failure before it is
        // sent still names what it leaves open (TEAL-19).
        let unsent: Vec<Note> = step
            .iter()
            .filter_map(|planned| job.unsent_note(&planned.call))
            .map(Note::Open)
            .collect();
        let note_unsent = |trading: &mut TradingState| {
            if let Some(job) = trading.jobs.get_mut(&command) {
                job.cascade_notes.extend(unsent.iter().cloned());
            }
        };
        for planned in step {
            if let Call::BandReference(check) = planned.call {
                self.send_band_reference(cx, command, &root, check);
                continue;
            }
            if let Call::BookQuote(check) = planned.call {
                self.send_book_quote(cx, command, &root, check);
                continue;
            }
            let verifying_pm_cancel = matches!(planned.call, Call::VerifyPmAlgo { .. });
            let list_read = matches!(planned.call, Call::ListCheck(_) | Call::ListMembers { .. });
            // A cascade read writes nothing; only its answer decides the legs.
            let reading = verifying_pm_cancel
                || list_read
                || matches!(planned.call, Call::CascadeEntry(_) | Call::CascadeLeg(..));
            if verifying_pm_cancel && root.deadline() <= cx.now + 20_000.0 {
                self.inherit_pm_cancel_uncertainty(cx, command);
                note_unsent(&mut self.trading);
                self.fail_job(cx, command, &root, VenueError::new("Binance PM algo cancellation could not be confirmed within the command bound; check Open Orders before re-placing"), None);
                return;
            }
            let (selection, credentials) = self
                .credentials
                .select(CredentialRole::Mutation)
                .expect("checked before planning");
            let credentials = credentials.clone();
            let context = cx.http_leg_context(
                &root,
                Policy {
                    operation: if reading {
                        Operation::Read
                    } else {
                        Operation::Mutation
                    },
                    credential: Some(selection.credential(credentials.credential.clone())),
                    timeout_ms: if list_read {
                        linked::LIST_READ_MS
                    } else {
                        20_000
                    },
                    pacing: None,
                    // A -1022 signature rejection is re-signed and sent once more.
                    retry: if reading {
                        RetryPolicy::Never
                    } else {
                        RetryPolicy::DefinitiveRefusal
                    },
                },
            );
            let context = context.and_then(|context| {
                if matches!(planned.call, Call::Cancel { .. }) && !amending {
                    cx.http_write_leg_intent(&context, Intent::Cancel)?;
                }
                Ok(context)
            });
            let Ok(context) = context else {
                if let Call::ListMembers { symbol, candidates } = &planned.call {
                    self.list_members_readback(cx, command, symbol, candidates, Err("not sent"));
                    continue;
                }
                if verifying_pm_cancel {
                    self.inherit_pm_cancel_uncertainty(cx, command);
                }
                note_unsent(&mut self.trading);
                self.fail_job(
                    cx,
                    command,
                    &root,
                    VenueError::new("Binance HTTP lifecycle refused the next leg"),
                    None,
                );
                return;
            };
            if matches!(
                planned.call,
                Call::CascadeEntry(_) | Call::CascadeLeg(..) | Call::VerifyPmAlgo { .. }
            ) {
                let job = self.trading.jobs.get_mut(&command).expect("present");
                job.pending_cascade = job.unsent_note(&planned.call);
            }
            cx.command_progress(command, planned.receipts);
            // A put-back is no order the caller asked for, nor is the cancel of a limit that
            // reserves the position: neither has a reported row.
            let elements = self
                .trading
                .jobs
                .get_mut(&command)
                .filter(|job| job.restoring.is_none() && job.close_again.is_none())
                .and_then(|job| job.report.as_mut())
                .map_or(0..0, |report| report.begin(&planned.call));
            let resend = Resend {
                method: planned.method,
                url: format!("{}{}", self.urls.account_rest, planned.path),
                query: planned.query,
                elements,
            };
            let elements = resend.elements.clone();
            let members = match &planned.call {
                Call::ListMembers { symbol, candidates } => {
                    Some((symbol.clone(), candidates.clone()))
                }
                _ => None,
            };
            if !self.send_trade(cx, command, context, planned.call, resend, credentials) {
                if let Some((symbol, candidates)) = members {
                    self.list_members_readback(cx, command, &symbol, &candidates, Err("not sent"));
                    continue;
                }
                if verifying_pm_cancel {
                    self.inherit_pm_cancel_uncertainty(cx, command);
                }
                note_unsent(&mut self.trading);
                self.fail_job(
                    cx,
                    command,
                    &root,
                    not_sent("Binance HTTP lifecycle refused the next leg"),
                    Some(elements),
                );
                return;
            }
        }
    }

    fn inherit_pm_cancel_uncertainty(&mut self, cx: &mut Cx<'_, Pending>, command: CommandId) {
        if let Some(job) = self.trading.jobs.get_mut(&command) {
            job.inherit_pm_cancel_uncertainty(cx);
        }
    }

    /// End a job early: seal its root and publish any native Unknown companion.
    fn fail_job(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        root: &Context,
        error: VenueError,
        unsent: Option<Range<usize>>,
    ) {
        let event = self
            .trading
            .jobs
            .get(&command)
            .and_then(|job| job.native_unknown_event(command));
        let error = self.take_trade_failure(cx, command, error, unsent);
        if cx.fail_context(root, error).is_ok()
            && let Some(event) = event
        {
            cx.event(event.level, event.code, event.message, event.fields);
        }
    }

    pub(crate) fn take_trade_failure(
        &mut self,
        cx: &Cx<'_, Pending>,
        command: CommandId,
        mut error: VenueError,
        unsent: Option<Range<usize>>,
    ) -> VenueError {
        self.finish_cascade(cx.store, command);
        let mut job = self.trading.jobs.remove(&command);
        if let Some(job) = &mut job {
            job.report_gone_entries();
        }
        // The old order is already cancelled: "not sent" alone would hide that.
        if let Some(gone) = job
            .as_ref()
            .and_then(|job| job.gone_text(error.outcome == Some(Outcome::Unknown)))
        {
            error.message = safe_cex_engine::error::with_detail(&gone, &error.message);
            error.presents = true;
            if error.outcome != Some(Outcome::Unknown) {
                error.outcome = None;
                error.protection = job
                    .as_ref()
                    .is_some_and(|job| job.replacing_stop.is_some())
                    .then_some(safe_cex_engine::error::Protection::Unprotected);
            }
        }
        if let Some(open) = job
            .as_ref()
            .and_then(|job| job.still_open_text(None, error.outcome != Some(Outcome::Unknown)))
        {
            error.message = safe_cex_engine::error::with_detail(&open, &error.message);
            error.presents = true;
        }
        let detail = job.as_ref().and_then(|job| job.cascade_detail(Vec::new()));
        if let Some(detail) = &detail {
            error.message = with_cascade_detail(&error.message, detail);
            error.presents = true;
        }
        let Some(mut report) = job.and_then(|job| job.report) else {
            return error;
        };
        if let Some(elements) = unsent {
            let rows = vec![
                ElementResult::NotSent {
                    error: Some(Box::new(error.clone()))
                };
                elements.len()
            ];
            report.record(elements, rows, Some(error.clone()));
        }
        report.attach(error, detail)
    }

    /// Sign and send one write leg; false when the engine refuses it.
    fn send_trade(
        &self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        context: Context,
        call: Call,
        resend: Resend,
        credentials: crate::sign::Credentials,
    ) -> bool {
        cx.request_signed_managed(
            context.clone(),
            None,
            resend.method,
            resend.url.clone(),
            None,
            Box::new(self.signed_recipe(credentials, resend.query.clone())),
            Pending::Trade(Request {
                command,
                context,
                call,
                resend,
                telemetry_request: None,
            }),
        )
        .is_ok()
    }

    pub(crate) fn capture_unproven_trade(
        &self,
        request: &Request,
        response: Response<'_>,
        evidence: &mut UnprovenEvidence,
    ) {
        // The engine seals this terminal itself: it still names every leg the
        // cascade left unresolved or unchecked, the one in flight first (TEAL-19).
        if let Some(job) = self.trading.jobs.get(&request.command) {
            let mut first: Vec<Note> = job
                .leg_name(&request.call)
                .map(|name| Note::Open(unconfirmed_leg(&name, None)))
                .into_iter()
                .collect();
            // No store here: the command's record and native fill evidence decide.
            first.extend(
                job.cascade
                    .iter()
                    .filter(|c| c.fenced.is_none() && !c.cut.is_empty())
                    .filter_map(|c| {
                        self.entry_fill_evidence(None, c)
                            .map(|evidence| c.fence_note(evidence))
                    }),
            );
            if job.independent {
                first.sort_by_key(|note| !matches!(note, Note::Unprotected { .. }));
                if !first.is_empty() {
                    let entries: Vec<&str> = job.cascade.iter().map(|c| c.entry.as_str()).collect();
                    evidence.note(&bracket_link::bounded_notes("Binance", &entries, first));
                }
            } else if let Some(detail) = job.cascade_detail(first) {
                evidence.note(&detail);
            }
            // It also names a stop this command cancelled, or may have, for a new one, and a
            // position that a whole close left.
            if let Some(text) = job
                .gone_text(true)
                .or_else(|| job.cancel_failed_text(&request.call, false))
                .or_else(|| job.still_open_text(Some(&request.call), false))
            {
                evidence.note(&text);
            }
        }
        if let Some(report) = self
            .trading
            .jobs
            .get(&request.command)
            .filter(|job| {
                job.context
                    .as_ref()
                    .is_some_and(|context| context.owner() == request.context.owner())
            })
            .and_then(|job| job.report.as_ref())
        {
            evidence.write_plan(&WritePlan::from(report.rows()));
        }
        if let Call::PlaceBatch { .. } = &request.call {
            // A batch-wide native refusal has an object envelope. Preserve its
            // bounded diagnostics, but a non-array can never supply batch IDs.
            if let Some(row) = UnprovenOrder::parse(response.body) {
                row.capture_diagnostics(evidence);
                return;
            }
            // Validate every row and the complete envelope before emitting a
            // prefix. Keep at most one row, never an intermediate result Vec.
            let mut validator = ArraySplitter::new(ArrayAt::Root);
            validator.feed(response.body.as_bytes(), |_| {});
            if !validator.finished() {
                return;
            }
            drop(validator);
            let mut rows = ArraySplitter::with_item_check(ArrayAt::Root, ItemCheck::Venue);
            rows.feed(response.body.as_bytes(), |row| {
                self.capture_unproven_trade_row(request, row, evidence);
            });
        } else {
            self.capture_unproven_trade_row(request, response.body, evidence);
        }
    }

    fn capture_unproven_trade_row(
        &self,
        request: &Request,
        body: &str,
        evidence: &mut UnprovenEvidence,
    ) {
        if self.is_options() {
            if matches!(request.call, Call::PlaceOne { .. })
                && let Some(id) = crate::options::placed_id(body)
            {
                evidence.order_id(&id.to_string());
            }
            return;
        }
        let Some(row) = UnprovenOrder::parse(body) else {
            return;
        };
        row.capture_diagnostics(evidence);
        // A refusal carrying an ID is contradictory native placement proof.
        if row.code.is_some() {
            return;
        }
        let positive = |id: Option<u64>| id.filter(|id| *id > 0);
        let futures = !self.is_spot() && !self.options.portfolio_margin;
        match &request.call {
            Call::PlaceOne { client_id: None } | Call::PlaceBatch { .. } if futures => {
                if let Some(id) = positive(row.order_id) {
                    evidence.order_id(&id.to_string());
                }
            }
            Call::PlaceAlgo { client_id: None } if futures => {
                if let Some(id) = positive(row.algo_id) {
                    evidence.order_id(&id.to_string());
                }
            }
            Call::PlaceOne {
                client_id: Some(expected),
            } if (self.is_spot() || self.options.portfolio_margin)
                && positive(row.order_id).is_some()
                && row.client_order_id.as_deref() == Some(expected.as_str()) =>
            {
                evidence.order_id(row.client_order_id.as_deref().expect("matched native echo"));
            }
            Call::PlaceAlgo {
                client_id: Some(expected),
            } if self.options.portfolio_margin
                && positive(row.algo_id).is_some()
                && row.client_algo_id.as_deref() == Some(expected.as_str()) =>
            {
                evidence.order_id(row.client_algo_id.as_deref().expect("matched native echo"));
            }
            _ => {}
        }
    }

    pub(crate) fn discard_unproven_trade(&mut self, owner: Owner) {
        let Owner::Command { id, .. } = owner else {
            return;
        };
        if self.trading.jobs.get(&id).is_some_and(|job| {
            job.context
                .as_ref()
                .is_some_and(|context| context.owner() == owner)
        }) && let Some(job) = self.trading.jobs.remove(&id)
        {
            self.queue_modify_reconciliation(id, job.modifying);
        }
    }

    pub(crate) fn on_trade_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        response: Result<Response<'_>, &str>,
    ) {
        self.on_trade_result(cx, request, response, None);
    }
    pub(crate) fn on_trade_sign_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        error: VenueError,
    ) {
        self.on_trade_result(cx, request, Err(&error.message), Some(error.clone()));
    }
    fn on_trade_result(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        response: Result<Response<'_>, &str>,
        local_error: Option<VenueError>,
    ) {
        if local_error.as_ref().is_some_and(|error| {
            matches!(error.outcome, Some(Outcome::NotSent | Outcome::Rejected))
        }) && let Some(job) = self.trading.jobs.get_mut(&request.command)
        {
            job.modifying = None;
        }
        if let Call::VerifyPmAlgo { target, attempt } = &request.call {
            return self.pm_cancel_readback(cx, &request, target.clone(), *attempt, response);
        }
        if let Call::BandReference(check) = &request.call {
            return self.band_readback(cx, request.command, check.clone(), response);
        }
        if let Call::BookQuote(check) = &request.call {
            return self.quote_readback(cx, request.command, check.clone(), response);
        }
        if let Call::ListCheck(target) = &request.call {
            return self.list_check_readback(cx, request.command, target, response);
        }
        if let Call::ListMembers { symbol, candidates } = &request.call {
            return self.list_members_readback(cx, request.command, symbol, candidates, response);
        }
        if matches!(request.call, Call::CascadeEntry(_) | Call::CascadeLeg(..)) {
            return self.cascade_response(cx, &request, response);
        }
        let leg = self
            .trading
            .jobs
            .get(&request.command)
            .and_then(|job| job.leg_name(&request.call));
        let cascade_leg = self
            .trading
            .jobs
            .get(&request.command)
            .and_then(|job| job.cascade_leg(&request.call));
        let Request {
            command,
            context,
            call,
            resend,
            telemetry_request,
        } = request;
        let native_response = response.is_ok();
        let batch_http_success = response
            .as_ref()
            .is_ok_and(|response| (200..300).contains(&response.status));
        let telemetry_status = response.as_ref().ok().map(|response| response.status);
        let resend_call = call.clone();
        let reporting_call = call.clone();
        let stopped = self.trading.jobs.get(&command).is_some_and(|job| job.stop);

        let mut reports = Vec::new();
        let mut batch_reports = false;
        let mut continue_after_item_refusal = false;
        // A rate response cannot prove the write was refused, even when its
        // body carries a normally definitive signature error.
        let mut unproven = response
            .as_ref()
            .is_ok_and(|response| response.status == 429);
        let outcome = match response {
            Ok(response) => match venue_error(&response) {
                Some((code, message)) => Err((code, algo_only_refusal(code, message))),
                None => Ok(response.body),
            },
            Err(error) => Err((0, error.to_owned())),
        };
        let mut ids = Vec::new();
        // Native IDs on an ambiguous batch are reconciliation evidence only;
        // never feed them into accepted placement planning or caller bindings.
        let mut evidence_ids = Vec::new();
        let mut reported_rows = Vec::new();
        let mut known_cancel_effects = false;
        // Not open, by an answer that doesn't say whether it filled (TEAL-1262).
        let mut found_gone = false;
        let mut restore_planned = false;
        // A modify answer that moved the order, or one that proves it ended instead.
        let mut modified = None;
        let mut ended = None;
        let modify_symbol = match &call {
            Call::Modify { target, .. } => Some(target.symbol.clone()),
            _ => None,
        };
        // Options have no order stream: a list read out while an order was placed may lack it.
        if self.is_options()
            && matches!(call, Call::PlaceOne { .. })
            && (unproven || !matches!(outcome, Err((code, _)) if code != 0))
        {
            self.fence_order_snapshots(cx);
        }
        let error = match (call, outcome) {
            (Call::PlaceOne { .. }, Ok(body)) if self.is_options() => {
                if let Some(id) = crate::options::placed_id(body) {
                    ids.push(id.to_string());
                    None
                } else {
                    Some((
                        0,
                        "Binance Options placement response has no valid native order ID".into(),
                    ))
                }
            }
            (
                Call::PlaceOne {
                    client_id: Some(id),
                },
                Ok(body),
            ) if self.is_spot() => match serde_json::from_str::<PlacedOrder>(body) {
                Ok(placed) if placed.order_id.is_some() => {
                    // Spot keys the order by this client id; the placer claims
                    // its native id (AGT-196). Native only.
                    #[cfg(not(target_arch = "wasm32"))]
                    if let (Some(native), Some(symbol)) = (placed.order_id, &placed.symbol) {
                        cx.placement_native_id(command, symbol, &id, &native.to_string());
                    }
                    ids.push(id);
                    None
                }
                _ => Some((
                    0,
                    "Binance Spot placement response has no native order ID".into(),
                )),
            },
            (
                Call::PlaceOne {
                    client_id: Some(id),
                },
                Ok(_body),
            )
            | (
                Call::PlaceAlgo {
                    client_id: Some(id),
                },
                Ok(_body),
            ) => {
                // Portfolio margin keys the order by this client id; the placer
                // claims its native order or algo id (AGT-196). An ack without
                // one claims nothing. Native only.
                #[cfg(not(target_arch = "wasm32"))]
                if let Ok(placed) = serde_json::from_str::<PlacedOrder>(_body)
                    && let (Some(native), Some(symbol)) =
                        (placed.order_id.or(placed.algo_id), &placed.symbol)
                {
                    cx.placement_native_id(command, symbol, &id, &native.to_string());
                }
                ids.push(id);
                None
            }
            (Call::PlaceOne { .. }, Ok(body)) | (Call::PlaceAlgo { .. }, Ok(body)) => {
                match serde_json::from_str::<PlacedOrder>(body) {
                    Ok(placed) => match placed.order_id.or(placed.algo_id) {
                        Some(id) => {
                            ids.push(id.to_string());
                            None
                        }
                        None => Some((
                            0,
                            "Binance placement response has no native order ID".into(),
                        )),
                    },
                    Err(error) => Some((0, error.to_string())),
                }
            }
            (Call::PlaceBatch { expected }, Ok(body)) => {
                let mut rejection = None;
                batch_reports = true;
                if let Ok(rows) = serde_json::from_str::<Vec<&RawValue>>(body) {
                    if rows.len() != expected {
                        unproven = true;
                        for row in rows {
                            if let Ok(item) = serde_json::from_str::<BatchItem>(row.get())
                                && let (Some(id), None) = (item.order_id, item.code)
                                && id > 0
                            {
                                evidence_ids.push(id.to_string());
                            }
                        }
                        rejection = Some((
                            0,
                            "Binance batch response count does not match the request".into(),
                        ));
                    } else if let Ok(items) = serde_json::from_str::<Vec<BatchItem>>(body) {
                        continue_after_item_refusal = batch_http_success;
                        for item in items {
                            match (item.order_id, item.code) {
                                (Some(id), None) => {
                                    ids.push(id.to_string());
                                    reported_rows.push(ElementResult::Placed {
                                        order_ids: vec![id.to_string()],
                                    });
                                }
                                (_, code) => {
                                    let code = code.unwrap_or(0);
                                    unproven |= item_unknown(code);
                                    let message = item
                                        .msg
                                        .as_deref()
                                        .unwrap_or("Binance batch order rejected");
                                    let mut detail = if code == REDUCE_ONLY_REJECT {
                                        VenueError::reduce_only_refused(message)
                                    } else if code == POST_ONLY_REJECTED {
                                        VenueError::post_only_refused(message, message)
                                    } else {
                                        VenueError::new(message).venue_message(message)
                                    }
                                    .venue_code(code.to_string());
                                    detail.kind = BINANCE
                                        .verdict(
                                            &Native {
                                                code: NativeCode::Int(code),
                                                message,
                                            },
                                            Intent::Place,
                                        )
                                        .kind();
                                    let row = if item_unknown(code) {
                                        detail.outcome = Some(Outcome::Unknown);
                                        detail.message = terminal_failure_text(&detail);
                                        ElementResult::Unknown {
                                            error: Box::new(detail),
                                        }
                                    } else {
                                        detail.outcome = Some(Outcome::Rejected);
                                        ElementResult::NotSent {
                                            error: Some(Box::new(detail)),
                                        }
                                    };
                                    reported_rows.push(row);
                                    rejection.get_or_insert((
                                        code,
                                        algo_only_refusal(
                                            code,
                                            item.msg
                                                .as_deref()
                                                .unwrap_or("Binance batch order rejected")
                                                .to_owned(),
                                        ),
                                    ));
                                    if code != POST_ONLY_REJECTED {
                                        let msg =
                                            item.msg.as_deref().unwrap_or("batch order rejected");
                                        reports.push(msg.to_owned());
                                    }
                                }
                            }
                        }
                    } else {
                        unproven = true;
                        rejection = Some((0, "Binance’s batch reply couldn’t be read".into()));
                    }
                } else {
                    unproven = true;
                    rejection = Some((0, "Binance’s batch reply couldn’t be read".into()));
                }
                rejection
            }
            (
                Call::Cancel {
                    ids: canceled,
                    proof,
                },
                Ok(body),
            ) => match proof {
                Some(proof) => self.confirm_cancel(
                    cx,
                    command,
                    proof,
                    body,
                    &mut known_cancel_effects,
                    &mut unproven,
                    &mut found_gone,
                ),
                None => {
                    self.mark_canceled(cx, &canceled);
                    None
                }
            },
            // Absence on the owning endpoint settles a cancel, including a linked
            // algo leg that ended between its read and cancel.
            (
                Call::Cancel {
                    ids: canceled,
                    proof,
                },
                Err((code @ (UNKNOWN_ORDER | NO_SUCH_ORDER), _)),
            ) if !unproven
                && (code == UNKNOWN_ORDER || matches!(proof, Some(CancelProof::Algo(_)))) =>
            {
                if matches!(proof, Some(CancelProof::Strategy(_))) {
                    unproven = true;
                    Some((
                        UNKNOWN_ORDER,
                        "Binance algo cancellation could not be confirmed; check Open Orders before re-placing".into(),
                    ))
                } else if self
                    .trading
                    .jobs
                    .get(&command)
                    .is_some_and(|job| job.amendment.is_some())
                {
                    Some((
                        UNKNOWN_ORDER,
                        "Binance order was already filled or cancelled; check Open Orders".into(),
                    ))
                } else {
                    if let Some(proof) = &proof {
                        self.note_unknown_cancel_proof(cx, proof);
                    }
                    // A cascade's own leg is no order the caller named.
                    if let Some(CancelProof::One(target) | CancelProof::Algo(target)) = &proof
                        && leg.is_none()
                    {
                        let algo = matches!(proof, Some(CancelProof::Algo(_)));
                        self.cancel_found_gone(cx, command, target, algo, None);
                        found_gone = true;
                    }
                    match proof {
                        Some(CancelProof::One(target)) => {
                            self.mark_captured_canceled(cx, &[target], false);
                        }
                        Some(CancelProof::Algo(target) | CancelProof::Strategy(target)) => {
                            self.mark_captured_canceled(cx, &[target], true);
                        }
                        Some(CancelProof::SymbolAll { targets, strategy }) => {
                            self.mark_captured_canceled(cx, &targets, strategy);
                        }
                        Some(CancelProof::Batch(targets) | CancelProof::CoinAll(targets))
                        | Some(CancelProof::SpotAll { targets, .. }) => {
                            self.mark_captured_canceled(cx, &targets, false);
                        }
                        None => self.mark_canceled(cx, &canceled),
                    }
                    None
                }
            }
            (Call::Leverage { symbol, leverage }, Ok(_)) => {
                cx.store.update_setting(&symbol, |s| s.leverage = leverage);
                cx.store.update_positions(|p| {
                    if p.symbol == symbol {
                        p.leverage = leverage;
                    }
                });
                cx.hold_setting(SettingKey::Leverage(symbol));
                None
            }
            (Call::MarginType { symbol, isolated }, Ok(_))
            | (Call::MarginType { symbol, isolated }, Err((MARGIN_TYPE_ALREADY_SET, _))) => {
                let margin = if isolated {
                    safe_cex_engine::model::MarginType::Isolated
                } else {
                    safe_cex_engine::model::MarginType::Cross
                };
                cx.store
                    .update_setting(&symbol, |s| s.margin_type = Some(margin));
                cx.hold_setting(SettingKey::MarginType(symbol));
                None
            }
            // Binance's dualSidePosition is account-wide: the store's hedge flag.
            (Call::PositionMode { hedged }, Ok(_)) => {
                cx.store.set_hedged(hedged);
                cx.hold_setting(SettingKey::Hedged);
                None
            }
            (Call::PositionMode { hedged }, Err((POSITION_MODE_ALREADY_SET, _))) if !unproven => {
                cx.store.set_hedged(hedged);
                cx.hold_setting(SettingKey::Hedged);
                None
            }
            (Call::Modify { target, post_only }, Ok(body)) => {
                match self.apply_modify_answer(cx, &target, post_only, body, None) {
                    Some(Ok(())) => {
                        modified = Some(target.id);
                        None
                    }
                    Some(Err(error)) => {
                        ended = Some(error);
                        None
                    }
                    None => Some((0, "Binance’s modify reply couldn’t be read".into())),
                }
            }
            // The order already has this price and size.
            (Call::Modify { target, .. }, Err((code, _)))
                if !unproven && code == self.same_order_code() =>
            {
                modified = Some(target.id);
                None
            }
            // Binance cancels a post-only order whose new price would execute at once.
            (
                Call::Modify {
                    target,
                    post_only: true,
                },
                Err((POST_ONLY_REJECTED, _)),
            ) if !unproven => {
                ended = Some(
                    post_only_cancelled(&target.symbol).venue_code(POST_ONLY_REJECTED.to_string()),
                );
                self.schedule_orders_refresh(cx);
                None
            }
            (
                Call::VerifyPmAlgo { .. }
                | Call::BandReference(_)
                | Call::BookQuote(_)
                | Call::ListCheck(_)
                | Call::ListMembers { .. }
                | Call::CascadeEntry(_)
                | Call::CascadeLeg(..),
                _,
            ) => {
                unreachable!("reads handled before write facts")
            }
            (_, Err(error)) => Some(error),
        };
        let conflict =
            !unproven && matches!(&error, Some((code, _)) if *code == REDUCE_ONLY_CONFLICT);
        let mut native_fact = None;
        let mut leg_note = None;
        if let Some((code, message)) = error {
            if !batch_reports && !SILENT_CODES.contains(&code) {
                reports.push(message.clone());
            }
            if native_response {
                // Code 0 is no native code: a non-JSON HTTP error or an
                // unproven acknowledgement. The engine classifies both.
                let native = (code != 0).then_some(Native {
                    code: NativeCode::Int(code),
                    message: &message,
                });
                // The classifier decides first: only a proven refusal left nothing on the venue.
                let Ok(verdict) = cx
                    .classify_write(&context, &BINANCE, native.as_ref(), &message)
                    .map(|fact| fact.verdict())
                else {
                    return;
                };
                unproven |= verdict.kind() == Some(ErrorKind::RateLimited);
                // A signature refusal is as proven as any; once the cancel landed it is not resent.
                let refused = !unproven
                    && matches!(
                        verdict,
                        Verdict::Refused(_) | Verdict::RefusedCause(_) | Verdict::RefusedResend(_)
                    );
                continue_after_item_refusal &= refused;
                let detail = refusal_text(code, &message);
                // The cancel landed, so the leg's words lead with what the user lost.
                let lost = if ids.is_empty() {
                    let rows = resend.elements.clone();
                    self.replacement_failed(cx, command, (code, &message), refused, rows)
                } else {
                    None
                };
                known_cancel_effects |= lost.is_some();
                restore_planned = lost.as_ref().is_some_and(|(_, planned)| *planned);
                let gone = lost.is_some();
                let told = if let Some((told, _)) = lost {
                    told
                } else if let Some(kept) = self
                    .trading
                    .jobs
                    .get(&command)
                    .and_then(|job| job.cancel_failed_text(&reporting_call, refused))
                {
                    safe_cex_engine::error::with_detail(&kept, &detail)
                } else if let Some(open) = self
                    .trading
                    .jobs
                    .get(&command)
                    .and_then(|job| job.still_open_text(Some(&reporting_call), refused))
                {
                    let named = conflict
                        .then(|| self.reserved_text(cx.store, command))
                        .flatten();
                    let told = safe_cex_engine::error::with_detail(
                        &open,
                        named.as_ref().unwrap_or(&detail),
                    );
                    // Shown instead of the first refusal, which the journal holds too.
                    let mut shown = VenueError::new(told.clone()).outcome(if refused {
                        Outcome::Rejected
                    } else {
                        Outcome::Unknown
                    });
                    shown.presents = true;
                    shown.kind = refused.then_some(ErrorKind::Rejected);
                    if code != 0 {
                        shown = shown.venue_code(code.to_string());
                    }
                    if let Some(job) = self.trading.jobs.get_mut(&command) {
                        job.planning_error = Some(shown);
                    }
                    told
                } else if conflict && let Some(reserved) = self.reserved_text(cx.store, command) {
                    reserved
                } else if refused && code == WHOLE_STOP_EXISTS {
                    self.schedule_orders_refresh(cx);
                    self.whole_stop_exists_text(cx.store, command, &reporting_call)
                } else {
                    match &modify_symbol {
                        Some(symbol) if refused => self.modify_refusal_text(symbol, code, &detail),
                        None if refused && code == POST_ONLY_REJECTED => {
                            safe_cex_engine::error::post_only_refused_text(&detail)
                        }
                        _ => detail,
                    }
                };
                // Binance says the order can no longer change: read what it became.
                if modify_symbol.is_some()
                    && refused
                    && matches!(code, UNKNOWN_ORDER | NO_SUCH_ORDER | INVALID_ORDER_STATUS)
                {
                    self.schedule_orders_refresh(cx);
                }
                // A cascaded leg's refusal names the leg it left open (TEAL-19).
                let told = match &leg {
                    Some(name) => {
                        let told = told.trim_end_matches('.');
                        let note = if refused {
                            format!(
                                "Binance didn’t cancel the {name}, so it may still be open: {told}"
                            )
                        } else {
                            unconfirmed_leg(name, Some(told))
                        };
                        leg_note = Some(Note::Open(note.clone()));
                        note
                    }
                    None => told,
                };
                let Ok(mut fact) = cx.classify_write(&context, &BINANCE, native.as_ref(), &told)
                else {
                    return;
                };
                if matches!(code, UNKNOWN_ORDER | NO_SUCH_ORDER) && !gone {
                    fact = fact.order_gone();
                }
                native_fact = Some(if unproven { fact.unproven() } else { fact });
            } else if let Some((told, planned)) = {
                // Refused here, before it was sent: nothing reached Binance.
                let unsent = local_error.as_ref().is_some_and(|error| {
                    matches!(error.outcome, Some(Outcome::NotSent | Outcome::Rejected))
                });
                let rows = resend.elements.clone();
                self.replacement_failed(cx, command, (code, &message), unsent, rows)
            } {
                restore_planned = planned;
                if !planned && let Some(job) = self.trading.jobs.get_mut(&command) {
                    job.planning_error.get_or_insert(VenueError {
                        presents: true,
                        ..VenueError::new(told).outcome(Outcome::Unknown)
                    });
                }
            } else if let Some(job) = self.trading.jobs.get_mut(&command)
                && let Some(open) = job.still_open_text(Some(&reporting_call), false)
            {
                job.planning_error.get_or_insert(VenueError {
                    presents: true,
                    ..VenueError::new(open).outcome(Outcome::Unknown)
                });
            } else if let Some(name) = &leg {
                leg_note = Some(Note::Open(unconfirmed_leg(
                    name,
                    Some(message.trim_end_matches('.')),
                )));
            }
            if let Some(job) = self.trading.jobs.get_mut(&command)
                && !continue_after_item_refusal
                && !restore_planned
                && cascade_leg.is_none()
            {
                job.stop = true;
                if !native_response
                    || native_fact
                        .as_ref()
                        .is_some_and(|fact| matches!(fact.verdict(), Verdict::Unknown(_)))
                {
                    job.continue_on_error = false;
                }
            }
        }
        if native_response {
            let fact = match native_fact.clone() {
                Some(fact) => {
                    let evidence: Vec<_> = ids.iter().chain(&evidence_ids).cloned().collect();
                    WriteFact::Failed {
                        fact: if evidence.is_empty() {
                            fact
                        } else {
                            fact.with_order_ids(&evidence)
                        },
                        known_effects: known_cancel_effects,
                    }
                }
                None => WriteFact::Accepted {
                    order_ids: ids.clone(),
                },
            };
            let metadata = RejectionReports::new(reports).unwrap_or_default();
            let unknown = matches!(&fact, WriteFact::Failed { fact, .. }
                if fact.error().outcome == Some(Outcome::Unknown));
            let pm_cancel_acked = matches!(fact, WriteFact::Accepted { .. })
                && matches!(
                    reporting_call,
                    Call::Cancel {
                        proof: Some(CancelProof::Strategy(_)),
                        ..
                    }
                );
            let recorded = cx.http_write_fact(&context, fact.clone(), Some(metadata));
            let recorded = if matches!(
                recorded,
                Err(safe_cex_engine::request_context::Error::Capacity)
            ) {
                cx.http_write_fact(&context, fact, Some(RejectionReports::default()))
            } else {
                recorded
            };
            let cancels = (conflict && !stopped)
                .then(|| self.reserving_cancels(cx.store, command))
                .flatten();
            match recorded {
                Err(_) => return,
                // The closing limits go first, and the engine's one resend of this refusal follows.
                Ok(Some(grant)) if cancels.is_some() => {
                    let (cancels, notice) = cancels.expect("checked above");
                    cx.notice(Level::Info, code::ORDERS_REPLACED, notice);
                    let job = self.trading.jobs.get_mut(&command).expect("just planned");
                    job.stop = false;
                    job.outstanding = 0;
                    job.steps.extend(cancels);
                    job.close_again = Some(CloseAgain {
                        context,
                        grant,
                        call: resend_call,
                        resend,
                    });
                    self.advance(cx, command);
                    return;
                }
                // One re-signed resend of a definitive signature refusal; the
                // journal refuses a second, which then fails as recorded.
                // A job already stopping, or ended, never sends again.
                Ok(Some(grant))
                    if !continue_after_item_refusal
                        && !conflict
                        && may_resend(stopped, self.trading.jobs.contains_key(&command)) =>
                {
                    // Undo the stop this refusal just set: the leg is resent, not failed.
                    if let Some(job) = self.trading.jobs.get_mut(&command) {
                        job.stop = stopped;
                    }
                    self.resend_trade(cx, command, &context, grant, resend_call, resend);
                    return;
                }
                Ok(_) => {}
            }
            if unknown
                && let (Some(request), Some(status)) = (telemetry_request, telemetry_status)
                && let Some(job) = self.trading.jobs.get_mut(&command).filter(|job| {
                    job.context
                        .as_ref()
                        .is_some_and(|root| root.owner() == context.owner())
                })
            {
                job.native_unknown.get_or_insert(NativeUnknown {
                    request_id: request,
                    status,
                });
            }
            if pm_cancel_acked
                && let (Some(request), Some(status)) = (telemetry_request, telemetry_status)
                && let Some(job) = self.trading.jobs.get_mut(&command).filter(|job| {
                    job.context
                        .as_ref()
                        .is_some_and(|root| root.owner() == context.owner())
                })
            {
                job.pm_cancel_ack = Some(NativeUnknown {
                    request_id: request,
                    status,
                });
            }
        }
        let Some(job) = self.trading.jobs.get_mut(&command) else {
            return;
        };
        // A definitive signature refusal can be re-signed above; only its final
        // outcome leaves a warning about a leg that may still be open.
        job.cascade_notes.extend(leg_note);
        if !native_response
            && telemetry_request.is_some()
            && job
                .context
                .as_ref()
                .is_some_and(|root| root.owner() == context.owner())
        {
            job.engine_unknown = true;
        }
        if native_response
            && native_fact.is_none()
            && let Call::Cancel { ids: canceled, .. } = &reporting_call
            && let [id] = canceled.as_slice()
        {
            job.owe_put_back(id, found_gone);
        }
        if !ids.is_empty()
            && let Some((code, refusal)) = job.restoring.take()
        {
            let what = job
                .replacing_stop
                .as_ref()
                .map_or("order", |(_, _, kind)| stop_name(*kind));
            let symbol = job
                .replacing_stop
                .as_ref()
                .map_or("", |(symbol, _, _)| symbol.as_str());
            let restored = |text: String| VenueError {
                kind: Some(safe_cex_engine::error::ErrorKind::Rejected),
                outcome: Some(safe_cex_engine::error::Outcome::Rejected),
                protection: Some(safe_cex_engine::error::Protection::Restored),
                ..VenueError::new(text)
            };
            job.planning_error = Some(match &job.replaced {
                Some(old) => {
                    let error = restored(format!(
                        "Your new {symbol} {what} was refused, so your old {what} at {} was put back: {refusal}",
                        old.price
                    ));
                    if code == 0 {
                        error
                    } else {
                        error.venue_code(code.to_string())
                    }
                }
                None => restored(format!(
                    "Your {symbol} {what} is unchanged: its replacement was refused, so the old {what} was put back as a new order: {refusal}"
                )),
            });
        } else if !ids.is_empty() && job.replaced.as_ref().is_some_and(|old| old.rows.is_empty()) {
            // The new stop is confirmed: nothing is owed any more.
            job.replaced = None;
            job.replacing_stop = None;
            job.restore = None;
        }
        if let Some(report) = &mut job.report {
            let error = native_fact
                .as_ref()
                .map(|fact| fact.error().clone())
                .or_else(|| {
                    (!native_response).then(|| {
                        local_error.unwrap_or_else(|| {
                            VenueError::new(UNKNOWN_TEXT).outcome(Outcome::Unknown)
                        })
                    })
                });
            if reported_rows.is_empty() {
                let row = match &error {
                    Some(error)
                        if error.outcome == Some(Outcome::Rejected)
                            || error.outcome == Some(Outcome::NotSent) =>
                    {
                        ElementResult::NotSent {
                            error: Some(Box::new(error.clone())),
                        }
                    }
                    Some(error) => ElementResult::Unknown {
                        error: Box::new(error.clone()),
                    },
                    // Seen only when the command failed over another order.
                    None if found_gone => gone_row(),
                    None => match &reporting_call {
                        Call::Cancel {
                            ids,
                            proof: Some(CancelProof::Batch(_)),
                        } => {
                            reported_rows = ids.iter().map(|id| cancelled_row(id)).collect();
                            cancelled_row("")
                        }
                        // Its own read decides whether it is gone.
                        Call::Cancel {
                            proof: Some(CancelProof::Strategy(_)),
                            ..
                        } => ElementResult::Unknown {
                            error: Box::new(
                                VenueError::new(UNKNOWN_TEXT).outcome(Outcome::Unknown),
                            ),
                        },
                        Call::Cancel { ids, .. } => ElementResult::Applied {
                            effect: AppliedEffect::Cancel,
                            target_order_id: (ids.len() == 1).then(|| ids[0].clone()),
                            position_key: None,
                        },
                        _ => ElementResult::Placed {
                            order_ids: ids.clone(),
                        },
                    },
                };
                if let Call::Cancel { ids, .. } = &reporting_call
                    && !job.batch_cancel.is_empty()
                {
                    let error = error
                        .clone()
                        .unwrap_or_else(|| VenueError::new(UNKNOWN_TEXT));
                    let error = &error;
                    reported_rows = (ids.iter().zip(std::mem::take(&mut job.batch_cancel)))
                        .map(|(id, end)| batch_cancel_row(id, end, error))
                        .collect();
                }
                if reported_rows.is_empty() {
                    reported_rows = vec![row; resend.elements.len()];
                }
            }
            report.record(resend.elements, reported_rows, error);
            // The refused stop's row says what is in force now, not what was before the put-back.
            if let (Some(old), Some(error)) = (&job.replaced, &job.planning_error) {
                let row = if error.outcome == Some(Outcome::Unknown) {
                    ElementResult::Unknown {
                        error: Box::new(error.clone()),
                    }
                } else {
                    ElementResult::NotSent {
                        error: Some(Box::new(error.clone())),
                    }
                };
                report.record(old.rows.clone(), vec![row; old.rows.len()], None);
            }
        }
        if let Some(error) = ended {
            job.planning_error = Some(error);
        }
        // A fill seen after this leg was cancelled leaves the filled part unprotected.
        if let Some((index, kind)) = cascade_leg
            && native_response
            && native_fact.is_none()
        {
            job.cascade[index].cut.push(kind);
        }
        job.ids.extend(modified);
        job.ids.extend(ids);
        job.outstanding = job.outstanding.saturating_sub(1);
        if job.outstanding == 0 {
            self.advance(cx, command);
        }
    }

    /// An unsigned public read under the amend's root: Spot refuses signed parameters here.
    fn send_band_reference(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        root: &Context,
        check: BandCheck,
    ) {
        let path = match check.source {
            BandSource::Reference => "/api/v3/referencePrice",
            BandSource::Average(_) => "/api/v3/avgPrice",
            BandSource::Last => "/api/v3/ticker/price",
        };
        let url = format!("{}{path}?symbol={}", self.urls.rest, check.symbol);
        if !self.send_public_read(cx, command, root, url, Call::BandReference(check.clone())) {
            self.band_readback(cx, command, check, Err("not sent"));
        }
    }

    /// A post-only modify's live quote: `!bookTicker` is sampled every 5s, too old to
    /// say whether the new price would execute.
    fn send_book_quote(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        root: &Context,
        check: QuoteCheck,
    ) {
        let url = format!(
            "{}{}?symbol={}",
            self.urls.rest, self.paths.book_tickers, check.symbol
        );
        if !self.send_public_read(cx, command, root, url, Call::BookQuote(check.clone())) {
            self.quote_readback(cx, command, check, Err("not sent"));
        }
    }

    /// An unsigned public read under a command's root; false when it was not sent.
    fn send_public_read(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        root: &Context,
        url: String,
        call: Call,
    ) -> bool {
        let context = cx.http_leg_context(
            root,
            Policy {
                operation: Operation::Read,
                credential: None,
                timeout_ms: 10_000,
                pacing: None,
                retry: RetryPolicy::Never,
            },
        );
        let pending = |context: Context| {
            Pending::Trade(Request {
                command,
                context,
                call: call.clone(),
                resend: Resend {
                    method: Method::Get,
                    url: url.clone(),
                    query: Query::new(),
                    elements: 0..0,
                },
                telemetry_request: None,
            })
        };
        let sent = context.and_then(|context| {
            cx.request_managed(
                context.clone(),
                None,
                Method::Get,
                url.clone(),
                None,
                pending(context),
            )
            .map_err(|(_, error)| error)
        });
        sent.is_ok()
    }

    /// Refuse a post-only modify whose new price would execute, or whose quote is
    /// unreadable: Binance cancels such an order instead of moving it.
    fn quote_readback(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        check: QuoteCheck,
        response: Result<Response<'_>, &str>,
    ) {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Quote<'a> {
            #[serde(borrow)]
            symbol: Cow<'a, str>,
            #[serde(borrow)]
            bid_price: Cow<'a, str>,
            #[serde(borrow)]
            ask_price: Cow<'a, str>,
        }
        let positive = |text: &str| Some(num::parse(text)).filter(|v| v.is_finite() && *v > 0.0);
        // USD-M answers one object for a symbol; COIN-M a one-row array.
        let quote = match response {
            Ok(r) if (200..300).contains(&r.status) && venue_error(&r).is_none() => {
                let row = if self.is_inverse() {
                    serde_json::from_str::<Vec<Quote>>(r.body)
                        .ok()
                        .filter(|rows| rows.len() == 1)
                        .and_then(|rows| rows.into_iter().next())
                } else {
                    serde_json::from_str::<Quote>(r.body).ok()
                };
                row.filter(|q| q.symbol == check.symbol)
                    .and_then(|q| Some((positive(&q.bid_price)?, positive(&q.ask_price)?)))
            }
            _ => None,
        };
        let Some(job) = self.trading.jobs.get_mut(&command) else {
            return;
        };
        let unchanged = format!("Your {} order was not changed", check.symbol);
        let refusal = match quote {
            None => Some(format!(
                "{unchanged}: Binance's best bid and ask could not be read, so its post-only price could not be checked before the change. Try again shortly"
            )),
            Some((_, ask)) if check.side == OrderSide::Buy && check.price >= ask => Some(format!(
                "{unchanged}: as post-only, a buy at {} would fill against the best ask {} right now, and Binance would cancel it",
                number(check.price),
                number(ask)
            )),
            Some((bid, _)) if check.side == OrderSide::Sell && check.price <= bid => Some(format!(
                "{unchanged}: as post-only, a sell at {} would fill against the best bid {} right now, and Binance would cancel it",
                number(check.price),
                number(bid)
            )),
            Some(_) => None,
        };
        if let Some(message) = refusal {
            job.stop = true;
            job.planning_error = Some(not_sent(message));
        }
        job.outstanding = job.outstanding.saturating_sub(1);
        if job.outstanding == 0 {
            self.advance(cx, command);
        }
    }

    /// Hold the replacement to the band, or refuse the amend before its cancel.
    /// A missing or unreadable reference refuses too: the cancel would be blind.
    fn band_readback(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        check: BandCheck,
        response: Result<Response<'_>, &str>,
    ) {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Reference<'a> {
            #[serde(borrow)]
            symbol: Cow<'a, str>,
            // Required, though null: a missing field is not Binance saying "none".
            #[serde(borrow, deserialize_with = "Option::deserialize")]
            reference_price: Option<Cow<'a, str>>,
        }
        /// `avgPrice` names its window; `ticker/price` its symbol.
        #[derive(Deserialize)]
        struct Price<'a> {
            #[serde(default)]
            mins: Option<u32>,
            #[serde(borrow, default)]
            symbol: Option<Cow<'a, str>>,
            #[serde(borrow)]
            price: Cow<'a, str>,
        }
        let positive = |text: &str| Some(num::parse(text)).filter(|v| v.is_finite() && *v > 0.0);
        // Ok(Some): a reference. Ok(None): Spot has none, so its average applies.
        let reference: Result<Option<f64>, ()> = match response {
            // -2043: the symbol has never had a reference price set.
            Ok(r)
                if check.source == BandSource::Reference
                    && venue_error(&r).is_some_and(|(code, _)| code == -2043) =>
            {
                Ok(None)
            }
            // Only the documented objects count; derived structs would also take an array.
            Ok(r)
                if (200..300).contains(&r.status)
                    && venue_error(&r).is_none()
                    && r.body.trim_start().starts_with('{') =>
            {
                if check.source != BandSource::Reference {
                    // The average must be over the filter's own window; the last price
                    // must name this symbol.
                    serde_json::from_str::<Price>(r.body)
                        .ok()
                        .filter(|p| match check.source {
                            BandSource::Average(mins) => p.mins == Some(mins),
                            _ => p.symbol.as_deref() == Some(check.symbol.as_str()),
                        })
                        .and_then(|p| positive(&p.price))
                        .map(Some)
                        .ok_or(())
                } else {
                    match serde_json::from_str::<Reference>(r.body) {
                        Ok(b) if b.symbol == check.symbol => match b.reference_price.as_deref() {
                            None => Ok(None),
                            Some(text) => positive(text).map(Some).ok_or(()),
                        },
                        _ => Err(()),
                    }
                }
            }
            _ => Err(()),
        };
        let Some(job) = self.trading.jobs.get_mut(&command) else {
            return;
        };
        match reference {
            Ok(Some(reference)) => {
                let name = match check.source {
                    BandSource::Reference => "the reference price".to_owned(),
                    BandSource::Average(mins) => format!("the {mins}-minute average price"),
                    BandSource::Last => "the last price".to_owned(),
                };
                // The tick may have changed while the read was out; it must still fit.
                let fits = cx.store.market(&check.symbol).is_some_and(|market| {
                    check
                        .band
                        .clamp(check.side, reference, check.price, market.precision.price)
                        .is_some()
                });
                if let Some(message) = check.breach(reference, &name) {
                    job.stop = true;
                    job.planning_error = Some(not_sent(message));
                } else if !fits {
                    job.stop = true;
                    job.planning_error = Some(not_sent(format!(
                        "Your {} order was not changed: no price on its current tick size fits Binance's price band right now ({name} {})",
                        check.symbol,
                        number(reference),
                    )));
                } else if let Some(amendment) = job.amendment.as_mut() {
                    amendment.band = Some((check.band, reference));
                }
            }
            // Only a reference read can answer "none"; an unknown window can't be read.
            Ok(None) if check.band.window.is_some() => {
                let source = match check.band.window {
                    Some(0) => BandSource::Last,
                    Some(mins) => BandSource::Average(mins),
                    None => unreachable!(),
                };
                job.steps.push_front(vec![Planned {
                    receipts: Vec::new(),
                    method: Method::Get,
                    path: "",
                    query: Query::new(),
                    call: Call::BandReference(BandCheck { source, ..check }),
                    roles: Vec::new(),
                }]);
            }
            Ok(None) | Err(()) => {
                job.stop = true;
                job.planning_error = Some(not_sent(format!(
                    "Your {} order was not changed: Binance's reference price for its price band could not be read, so the replacement could not be checked before the cancel. Try again shortly",
                    check.symbol
                )));
            }
        }
        job.outstanding = job.outstanding.saturating_sub(1);
        if job.outstanding == 0 {
            self.advance(cx, command);
        }
    }

    fn pm_cancel_readback(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: &Request,
        target: CancelTarget,
        attempt: u8,
        response: Result<Response<'_>, &str>,
    ) {
        if let Some(job) = self.trading.jobs.get_mut(&request.command) {
            job.pending_cascade = None;
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Proof {
            algo_id: u64,
            client_algo_id: String,
            symbol: String,
            algo_status: String,
            actual_order_id: String,
            actual_price: String,
            trigger_time: u64,
        }
        // Live, the read right after the ack has also answered -2013 for our own algo.
        let not_yet_queryable = response
            .as_ref()
            .ok()
            .and_then(venue_error)
            .is_some_and(|(code, _)| code == NO_SUCH_ORDER);
        let proof = response
            .ok()
            .filter(|r| (200..300).contains(&r.status) && venue_error(r).is_none())
            .filter(|r| r.body.trim_start().starts_with('{'))
            .and_then(|r| serde_json::from_str::<Proof>(r.body).ok());
        // A filled or rebound target can never be proven cancelled, so it is not read again.
        let current = self.cancel_target_is_current(cx, &target, true)
            && cx
                .store
                .order(&target.id)
                .is_none_or(|order| order.filled == 0.0 && order.status != OrderStatus::Closed);
        let target_id = target.id.clone();
        // Execution requires a triggered child: all three never-triggered fields prove zero fills.
        // https://developers.binance.com/en/docs/catalog/advanced-trading-derivatives-trading-portfolio-margin/api/rest-api/trade#query-current-um-open-algo-order-user_data
        let untriggered = |p: &Proof| {
            p.algo_id > 0
                && target.native == Some(p.algo_id)
                && p.client_algo_id == target.id
                && p.symbol == target.symbol
                && p.actual_order_id.is_empty()
                && p.trigger_time == 0
                && p.actual_price
                    .parse::<f64>()
                    .is_ok_and(|price| price == 0.0)
        };
        // A triggered NEW is never read again: no later answer can prove zero fills.
        let settling = current
            && (not_yet_queryable
                || proof
                    .as_ref()
                    .is_some_and(|p| p.algo_status == "NEW" && untriggered(p)));
        let valid = current
            && proof
                .as_ref()
                .is_some_and(|p| p.algo_status == "CANCELED" && untriggered(p));
        // Only the same read is repeated; the cancel itself is never resent.
        if !valid
            && settling
            && attempt < PM_SETTLE_READS
            && let Some(job) = self.trading.jobs.get_mut(&request.command)
        {
            let native = target.native.expect("matched native").to_string();
            job.steps.push_front(vec![Planned {
                receipts: Vec::new(),
                method: Method::Get,
                path: crate::paths::PM_ALGO_QUERY,
                query: Query::new().str("algoId", &native),
                call: Call::VerifyPmAlgo {
                    target,
                    attempt: attempt + 1,
                },
                roles: Vec::new(),
            }]);
            job.outstanding = job.outstanding.saturating_sub(1);
            if job.outstanding == 0 {
                job.waiting = Some(cx.set_timer(PM_SETTLE_MS));
            }
            return;
        }
        if valid {
            self.mark_captured_canceled(cx, &[target], true);
        }
        let Some(job) = self.trading.jobs.get_mut(&request.command) else {
            return;
        };
        if !valid && let Some(name) = job.leg_names.get(&target_id) {
            let note = Note::Open(unconfirmed_leg(name, None));
            job.cascade_notes.push(note);
        }
        if valid {
            job.pm_cancel_ack = None;
            if let Some(report) = &mut job.report
                && let Some(row) = report.cancel_row(&target_id)
            {
                report.record(row..row + 1, vec![cancelled_row(&target_id)], None);
            }
        } else {
            job.inherit_pm_cancel_uncertainty(cx);
            job.stop = true;
            job.planning_error = Some(VenueError {
                outcome: Some(Outcome::Unknown),
                ..VenueError::new(
                    "Binance PM algo cancellation could not be confirmed; check Open Orders before re-placing",
                )
            });
        }
        job.outstanding = job.outstanding.saturating_sub(1);
        if job.outstanding == 0 {
            self.advance(cx, request.command);
        }
    }

    /// The cancelled entry's own row decides its legs: only a cancel with zero
    /// fill takes them, and any read that cannot prove that leaves them open by
    /// name. Legs come from Binance, so a lagging store never hides one. Any fill
    /// seen for the entry outranks a read reporting none (TEAL-19).
    fn cascade_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: &Request,
        response: Result<Response<'_>, &str>,
    ) {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct EntryRow {
            #[serde(deserialize_with = "crate::options::native_id")]
            order_id: u64,
            symbol: String,
            status: String,
            /// Read only to store a fill.
            #[serde(default)]
            orig_qty: Option<String>,
            executed_qty: String,
            client_order_id: String,
            side: String,
            position_side: String,
            time: f64,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct LegRow {
            algo_id: u64,
            client_algo_id: String,
            symbol: String,
            side: String,
            position_side: String,
            reduce_only: bool,
            algo_status: String,
        }
        enum LegRead {
            Live(String, u64),
            /// Binance's own row reports the leg ended; its store row ends with it.
            Ended(CancelTarget, OrderStatus),
            Resolved,
        }
        let protocol_now = cx.protocol_now();
        let pm = self.options.portfolio_margin;
        let link_layout = self.link().expect("only linked profiles cascade");
        let (leg_read, conditional_order) = if pm {
            (crate::paths::PM_ALGO_QUERY, self.paths.conditional_order)
        } else {
            (self.paths.conditional_order, self.paths.conditional_order)
        };
        let mut bind = None;
        let mut ended = None;
        let mut fill = None;
        let mut open_fill = None;
        let mut leg_missing = false;
        // Held apart while its answer is decided, so the retained fill evidence can be read.
        let Some(mut job) = self.trading.jobs.remove(&request.command) else {
            return;
        };
        job.pending_cascade = None;
        let body = match response {
            Err(error) => Err((0, error.to_owned())),
            Ok(response) => match venue_error(&response) {
                Some(error) => Err(error),
                None => Ok(response.body),
            },
        };
        let mut follow = Vec::new();
        if let (Call::CascadeEntry(_), Ok(body)) = (&request.call, &body) {
            // Its execution, before any check below may refuse the row.
            let _ = self.report_undecoded(cx.store, body, false);
        }
        match request.call {
            Call::CascadeEntry(index) => {
                // Read here already: the gone entry's cancel needs no second read.
                let entry = &job.cascade[index];
                let read = CancelTarget {
                    id: entry.entry.clone(),
                    symbol: entry.symbol.clone(),
                    native: self.entry_native(entry),
                };
                let end = body.as_ref().ok().and_then(|b| self.order_end(b, &read));
                if let Some(end) = end {
                    cx.cancel_found_gone(request.command, &read.id, Some(end));
                }
                let mut gone = job.gone_entries.iter_mut();
                if let Some((_, known)) = gone.find(|(gone, _)| gone.id == read.id) {
                    *known = known.or(end);
                    // Only an entry cancelled with nothing filled lets its named legs go.
                    let filled = body.as_ref().ok().and_then(|body| row_fill(body));
                    match (end, filled) {
                        (Some(OrderEnd::Cancelled), Some(0.0)) => {}
                        (Some(OrderEnd::Cancelled), Some(filled)) if filled > 0.0 => {
                            job.hold_legs(&read.id, PART_FILLED_LEG);
                        }
                        _ => {
                            job.hold_legs(&read.id, HELD_LEG);
                        }
                    }
                }
                let cascade = &job.cascade[index];
                let decided = body.map_err(|(_, message)| message).and_then(|body| {
                    let row = serde_json::from_str::<EntryRow>(body)
                        .map_err(|_| "unreadable order row".to_owned())?;
                    // PM keys its orders by our client ID, the others by Binance's.
                    let own = if pm {
                        row.client_order_id == cascade.entry && row.order_id > 0
                    } else {
                        cascade.entry.parse() == Ok(row.order_id)
                    };
                    if !own || row.symbol != cascade.symbol {
                        return Err("foreign order row".into());
                    }
                    let Some(link) = link_layout.entry(Some(&row.client_order_id)) else {
                        return Ok(EntryReadBack::Unlinked);
                    };
                    // Only an exact zero proves the entry unfilled.
                    let filled = row
                        .executed_qty
                        .parse::<f64>()
                        .ok()
                        .filter(|n| n.is_finite() && *n >= 0.0)
                        .ok_or("unreadable fill size")?;
                    if filled > 0.0 {
                        // A partly filled entry keeps its legs for the filled part. Its
                        // fill reaches the store, which may never have seen it, whether
                        // or not the row shows the entry ended.
                        let ack = CancelAck {
                            order_id: row.order_id,
                            symbol: row.symbol,
                            status: row.status,
                            orig_qty: row.orig_qty.ok_or("unreadable order size")?,
                            executed_qty: row.executed_qty,
                            client_order_id: None,
                            orig_client_order_id: None,
                            order_list_id: None,
                        };
                        cancel_quantities(&ack).ok_or("unreadable fill size")?;
                        return Ok(if canceled_status(&ack.status) {
                            EntryReadBack::Filled(ack, link.legs)
                        } else {
                            EntryReadBack::Open(ack, link.legs)
                        });
                    }
                    match row.status.as_str() {
                        "CANCELED" => {
                            let window = bracket_link::in_flight_ms(
                                link.writes,
                                WRITE_BOUND_MS,
                                CLOCK_TOLERANCE_MS,
                            );
                            Ok(EntryReadBack::Unfilled {
                                native: row.order_id,
                                client: row.client_order_id.clone(),
                                stem: link.stem.to_owned(),
                                legs: link.legs,
                                sides: (row.side, row.position_side),
                                settled: protocol_now - row.time > window,
                            })
                        }
                        status => Err(format!("its status is {status}")),
                    }
                });
                let target = CancelTarget {
                    id: cascade.entry.clone(),
                    symbol: cascade.symbol.clone(),
                    native: None,
                };
                match decided {
                    Ok(EntryReadBack::Unfilled {
                        native,
                        client,
                        stem,
                        legs,
                        sides: (side, position_side),
                        settled,
                    }) => {
                        let cascade = &mut job.cascade[index];
                        cascade.native = Some(native);
                        cascade.client.get_or_insert(client);
                        cascade.linked = true;
                        cascade.legs = legs;
                        cascade.stem = stem;
                        cascade.side = side;
                        cascade.position_side = position_side;
                        cascade.settled = settled;
                        if let Some(evidence) =
                            self.entry_fill_evidence(Some(cx.store), &job.cascade[index])
                        {
                            // A fill already seen outranks a read-back reporting none.
                            job.fence(index, evidence);
                        } else if cx
                            .plan_independent_writes(&request.context, 120, 120_000)
                            .is_ok()
                        {
                            job.independent = true;
                            let cascade = &job.cascade[index];
                            for &kind in legs {
                                follow.push(Planned {
                                    receipts: Vec::new(),
                                    method: Method::Get,
                                    path: leg_read,
                                    query: Query::new().str(
                                        "clientAlgoId",
                                        &format!(
                                            "{}{}",
                                            cascade.stem,
                                            bracket_link::leg_mark(kind)
                                        ),
                                    ),
                                    call: Call::CascadeLeg(index, kind),
                                    roles: Vec::new(),
                                });
                            }
                        } else {
                            for &kind in legs {
                                let name = format!(
                                    "{} of cancelled entry {}",
                                    order_name(kind),
                                    job.cascade[index].entry
                                );
                                job.cascade_notes.push(Note::Open(unconfirmed_leg(
                                    &name,
                                    Some("cleanup could not be admitted"),
                                )));
                            }
                            job.planning_error =
                                Some(VenueError::new("Binance cleanup could not be admitted"));
                        }
                    }
                    Ok(EntryReadBack::Unlinked) => {}
                    Ok(EntryReadBack::Filled(ack, legs)) => {
                        let names: Vec<&str> = legs
                            .iter()
                            .map(|kind| bracket_link::leg_name(*kind))
                            .collect();
                        let whole = cancel_quantities(&ack)
                            .is_some_and(|(amount, filled)| amount > 0.0 && filled >= amount);
                        job.cascade_notes.push(Note::Open(format!(
                            "Binance reports entry {} was {} ({}) before it was cancelled, so its {} {} open for the filled part",
                            cascade.entry,
                            if whole { "filled" } else { "partly filled" },
                            ack.executed_qty,
                            names.join(" and "),
                            if names.len() > 1 { "stay" } else { "stays" },
                        )));
                        let cascade = &mut job.cascade[index];
                        cascade.legs = legs;
                        cascade.fenced = Some(FillEvidence::Fill);
                        fill = Some((
                            CancelTarget {
                                native: Some(ack.order_id),
                                ..target
                            },
                            ack,
                        ));
                    }
                    Ok(EntryReadBack::Open(ack, legs)) => {
                        let names: Vec<&str> = legs
                            .iter()
                            .map(|kind| bracket_link::leg_name(*kind))
                            .collect();
                        job.cascade_notes.push(Note::Open(format!(
                            "Binance reports entry {} is {} with {} filled after its cancel, so it may still be open, and its {} {} open for the filled part. Check your open orders",
                            cascade.entry,
                            ack.status,
                            ack.executed_qty,
                            names.join(" and "),
                            if names.len() > 1 { "stay" } else { "stays" },
                        )));
                        let cascade = &mut job.cascade[index];
                        cascade.legs = legs;
                        cascade.fenced = Some(FillEvidence::Fill);
                        open_fill = Some((
                            CancelTarget {
                                native: Some(ack.order_id),
                                ..target
                            },
                            ack,
                        ));
                    }
                    Err(reason) => {
                        let note = Note::Open(cascade.unconfirmed(&reason));
                        job.cascade_notes.push(note);
                    }
                }
            }
            // A fenced entry's legs stay by design: its note already says so.
            Call::CascadeLeg(index, _) if job.cascade[index].fenced.is_some() => {}
            Call::CascadeLeg(index, _)
                if let Some(evidence) =
                    self.entry_fill_evidence(Some(cx.store), &job.cascade[index]) =>
            {
                job.fence(index, evidence);
            }
            Call::CascadeLeg(index, kind) => {
                let cascade = &job.cascade[index];
                let expected = format!("{}{}", cascade.stem, bracket_link::leg_mark(kind));
                leg_missing = matches!(body, Err((UNKNOWN_ORDER | NO_SUCH_ORDER, _)));
                let live = match body {
                    // The entry names this leg, so absence on a recent entry may be a
                    // placement still in flight; on an older one it was never placed.
                    // Without Binance's ID no held row is ended; the orders snapshot decides it.
                    Err((UNKNOWN_ORDER | NO_SUCH_ORDER, _)) if cascade.settled => {
                        Ok(LegRead::Resolved)
                    }
                    Err((UNKNOWN_ORDER | NO_SUCH_ORDER, _)) => {
                        Err("Binance has no record of it yet".to_owned())
                    }
                    Err((_, message)) => Err(message),
                    Ok(body) => match serde_json::from_str::<LegRow>(body) {
                        Ok(row)
                            if row.algo_id > 0
                                && row.client_algo_id.len() == link_layout.len
                                && row.client_algo_id == expected
                                && row.symbol == cascade.symbol
                                // Hedge mode closes through the entry's own position side.
                                && (row.reduce_only
                                    || (matches!(row.position_side.as_str(), "LONG" | "SHORT")
                                        && row.position_side == cascade.position_side))
                                && matches!(row.side.as_str(), "BUY" | "SELL")
                                && row.side != cascade.side =>
                        {
                            // PM keys algos by our client algo ID, the others by Binance's.
                            let id = if pm {
                                row.client_algo_id
                            } else {
                                row.algo_id.to_string()
                            };
                            let target = |id| CancelTarget {
                                id,
                                symbol: row.symbol.clone(),
                                native: Some(row.algo_id),
                            };
                            match row.algo_status.as_str() {
                                "NEW" if cascade.cancelling.contains(&id) => Ok(LegRead::Resolved),
                                "NEW" => Ok(LegRead::Live(id, row.algo_id)),
                                // Ended with no live child, mapped as the private stream maps
                                // it: a FINISHED leg's order has completed.
                                "CANCELED" | "EXPIRED" | "REJECTED" => {
                                    Ok(LegRead::Ended(target(id), OrderStatus::Canceled))
                                }
                                "FINISHED" => Ok(LegRead::Ended(target(id), OrderStatus::Closed)),
                                // A triggering or triggered leg may have a live child.
                                status => Err(format!("its status is {status}")),
                            }
                        }
                        Ok(_) => Err("its row doesn’t match the entry".to_owned()),
                        Err(_) => Err("unreadable algo row".to_owned()),
                    },
                };
                match live {
                    Ok(LegRead::Live(id, native)) => {
                        job.leg_names.insert(
                            id.clone(),
                            format!(
                                "{} leg {id} of cancelled entry {}",
                                bracket_link::leg_name(kind),
                                cascade.entry
                            ),
                        );
                        job.leg_cancels.insert(id.clone(), (index, kind));
                        let target = CancelTarget {
                            id,
                            symbol: cascade.symbol.clone(),
                            native: Some(native),
                        };
                        // PM's algo cancel only acknowledges; its own read proves it.
                        follow.push(Planned {
                            receipts: Vec::new(),
                            method: Method::Delete,
                            path: conditional_order,
                            query: Query::new().str("algoId", &native.to_string()),
                            call: Call::Cancel {
                                ids: vec![target.id.clone()],
                                proof: Some(if pm {
                                    CancelProof::Strategy(target.clone())
                                } else {
                                    CancelProof::Algo(target.clone())
                                }),
                            },
                            roles: Vec::new(),
                        });
                        if pm {
                            // Binance's own row binds the leg a lagging store may not hold yet.
                            bind = Some((target.symbol.clone(), target.id.clone(), native));
                            follow.push(Planned {
                                receipts: Vec::new(),
                                method: Method::Get,
                                path: crate::paths::PM_ALGO_QUERY,
                                query: Query::new().str("algoId", &native.to_string()),
                                call: Call::VerifyPmAlgo { target, attempt: 0 },
                                roles: Vec::new(),
                            });
                        }
                    }
                    Ok(LegRead::Ended(target, status)) => ended = Some((target, status)),
                    Ok(LegRead::Resolved) => {}
                    Err(reason) => {
                        let note = Note::Open(cascade.leg_unknown(kind, &reason));
                        job.cascade_notes.push(note);
                    }
                }
            }
            _ => unreachable!("only cascade reads"),
        }
        for next in follow.into_iter().rev() {
            job.steps.push_front(vec![next]);
        }
        job.outstanding = job.outstanding.saturating_sub(1);
        let done = job.outstanding == 0;
        self.trading.jobs.insert(request.command, job);
        if let Some((symbol, client, native)) = bind {
            self.bind_strategy_native(&symbol, &client, native);
        }
        // Reconciled as a confirmed cancel would be: only a held row bound to this native ends.
        if let Some((target, status)) = ended {
            self.mark_captured_ended(cx, &[target], true, status);
        }
        if let Some((target, ack)) = fill {
            self.apply_cancel_ack(cx, &target, &ack);
        }
        if let Some((target, ack)) = open_fill {
            self.apply_read_fill(cx, &target, &ack);
        }
        // Its row can't be tied to that answer, and a quiet account sends no event: read the list.
        if leg_missing {
            self.schedule_orders_refresh(cx);
        }
        if done {
            self.advance(cx, request.command);
        }
    }

    /// A read-back's fill for an entry Binance still reports open: kept in the
    /// store and with Binance's fill evidence, and its open orders read again.
    fn apply_read_fill(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        target: &CancelTarget,
        ack: &CancelAck,
    ) {
        let (amount, filled) = cancel_quantities(ack).expect("validated read-back quantities");
        self.report_answer(cx.store, ack);
        let now = cx.now;
        let inverse = self.is_inverse();
        if self.cancel_target_is_current(cx, target, false) {
            cx.store.update_order(&target.id, |order| {
                order.filled = order.filled.max(filled);
                order.remaining = (amount - order.filled).max(0.0);
                if inverse {
                    order
                        .extra
                        .get_or_insert_with(Default::default)
                        .remaining_native = Some(order.remaining);
                }
                order.last_update = now;
            });
        }
        self.observe_native_fill(&ack.symbol, ack.order_id, filled);
        self.schedule_orders_refresh(cx);
    }

    /// Binance's order ID for a cascade's entry, where this session knows it.
    fn entry_native(&self, cascade: &Cascade) -> Option<u64> {
        cascade.native.or_else(|| {
            if self.options.portfolio_margin {
                match self.pm_order_source(&cascade.symbol, &cascade.entry) {
                    Some(PmOrderSource::Regular(native)) => Some(native),
                    _ => self.spot_native_order_id(&cascade.symbol, &cascade.entry),
                }
            } else {
                cascade.entry.parse().ok()
            }
        })
    }

    /// The one place a cascade decides whether its entry may have filled: its
    /// row or lost copy, the fills every source reported for it, in this command or
    /// before, the session's native fill evidence, or doubt (TEAL-178).
    fn entry_fill_evidence(
        &self,
        store: Option<&Store>,
        cascade: &Cascade,
    ) -> Option<FillEvidence> {
        let stored = store.is_some_and(|store| {
            store
                .order(&cascade.entry)
                .into_iter()
                .chain(store.lost_order(&cascade.entry))
                .any(|order| order.filled != 0.0)
        });
        let native = self.entry_native(cascade);
        let retained = self.trading.reported_fills.evidence(
            &cascade.symbol,
            native,
            cascade.client.as_deref(),
        );
        let filled = stored
            || cascade.seen_fill > 0.0
            || retained == Some(FillEvidence::Fill)
            || native.is_some_and(|native| self.known_native_filled(&cascade.symbol, native) > 0.0);
        if filled {
            return Some(FillEvidence::Fill);
        }
        let retained = match retained {
            Some(FillEvidence::Doubt(doubt)) => Some(doubt),
            _ => None,
        };
        cascade.doubt.or(retained).map(FillEvidence::Doubt)
    }

    /// The client ID an order answer reports, where it names one.
    fn answer_client(ack: &CancelAck) -> Option<&str> {
        ack.client_order_id
            .as_deref()
            .or(ack.orig_client_order_id.as_deref())
    }

    /// An order answer's execution, reported before any check may refuse the answer.
    fn report_answer(&mut self, store: &Store, ack: &CancelAck) {
        if ack.order_id == 0 {
            return;
        }
        let report = execution(
            Some(&ack.status),
            &ack.executed_qty,
            None,
            Some(&ack.orig_qty),
        );
        self.report_execution(
            store,
            &ack.symbol,
            Some(ack.order_id),
            Self::answer_client(ack),
            report,
        );
    }

    /// Whether a report for `symbol`, Binance ID `native` and client ID `client`
    /// is about the cascade's entry. A known Binance ID decides alone, so another
    /// incarnation of its client ID is not the entry's.
    fn entry_match(
        &self,
        cascade: &Cascade,
        symbol: &str,
        native: Option<u64>,
        client: Option<&str>,
    ) -> Option<EntryMatch> {
        if cascade.symbol != symbol {
            return None;
        }
        match (self.entry_native(cascade), native) {
            (Some(own), Some(native)) => (own == native).then_some(EntryMatch::Proven),
            _ => (client.is_some() && client == cascade.client.as_deref())
                .then_some(EntryMatch::Ambiguous),
        }
    }

    /// The one way a report about an order's execution reaches the cascades
    /// (TEAL-178). Every source that can show one (order and trade frames,
    /// open-orders rows, cancel, modify and read-back answers, history reads)
    /// calls this before its own acceptance checks, which may discard the report.
    /// A possibly linked order's report is retained past its command; a running
    /// cascade counts a fill only when its Binance ID proves it the entry's.
    pub(crate) fn report_execution(
        &mut self,
        store: &Store,
        symbol: &str,
        native: Option<u64>,
        client: Option<&str>,
        report: Result<f64, Doubt>,
    ) {
        let report = match (report, native) {
            (Ok(0.0), _) => return,
            // A fill no Binance ID proves cannot be tied to any order.
            (Ok(_), None) => Err(Doubt::Unmatched),
            (report, _) => report,
        };
        let Some(link) = self.link() else {
            return;
        };
        if let Some(client) = self.retained_client(store, link, symbol, native, client, report) {
            let mut fills = std::mem::take(&mut self.trading.reported_fills);
            fills.record(symbol, native, client.as_deref(), report, || {
                self.holders(store)
            });
            self.trading.reported_fills = fills;
        }
        for (command, index, matched) in self.watching(symbol, native, client) {
            if let Some(job) = self.trading.jobs.get_mut(&command) {
                let cascade = &mut job.cascade[index];
                match (report, matched) {
                    (Ok(filled), EntryMatch::Proven) => {
                        cascade.seen_fill = cascade.seen_fill.max(filled);
                    }
                    (Ok(_), EntryMatch::Ambiguous) => {
                        cascade.doubt.get_or_insert(Doubt::Unmatched);
                    }
                    (Err(doubt), _) => {
                        cascade.doubt.get_or_insert(doubt);
                    }
                }
            }
        }
    }

    /// Whether a report is retained, and under which client ID: only an order
    /// that may be a linked entry's. A report's own client ID decides. Without
    /// one (every fill-history row), the order's held row or a running cascade
    /// must show it may be an entry, so other orders' fills never fill the
    /// record; doubt is kept unless a held row shows the order plain.
    fn retained_client(
        &self,
        store: &Store,
        link: Layout,
        symbol: &str,
        native: Option<u64>,
        client: Option<&str>,
        report: Result<f64, Doubt>,
    ) -> Option<Option<String>> {
        let linked = |client: &str| link.entry(Some(client)).is_some();
        if let Some(client) = client {
            return linked(client).then(|| Some(client.to_owned()));
        }
        let native = native?;
        let cascade = self.running_cascades().find_map(|(entry, own, client)| {
            (entry == symbol && own == Some(native)).then(|| client.map(str::to_owned))
        });
        if let Some(client) = cascade {
            return Some(client);
        }
        match self
            .held_rows(store, symbol)
            .find(|(own, _)| *own == Some(native))
        {
            Some((_, Some(client))) => linked(client).then(|| Some(client.to_owned())),
            Some((_, None)) => Some(None),
            None => report.is_err().then_some(None),
        }
    }

    /// Each running cascade's symbol, Binance ID where known, and client ID.
    fn running_cascades(&self) -> impl Iterator<Item = (&str, Option<u64>, Option<&str>)> {
        self.trading.jobs.values().flat_map(move |job| {
            job.cascade.iter().map(move |cascade| {
                (
                    cascade.symbol.as_str(),
                    self.entry_native(cascade),
                    cascade.client.as_deref(),
                )
            })
        })
    }

    /// The Binance ID and client ID of each order row or lost copy the store
    /// holds on `symbol`, algo rows aside.
    fn held_rows<'s>(
        &'s self,
        store: &'s Store,
        symbol: &'s str,
    ) -> impl Iterator<Item = (Option<u64>, Option<&'s str>)> + 's {
        store
            .orders()
            .iter()
            .chain(store.lost_orders())
            .filter(move |order| order.symbol == symbol && !native_algo(order))
            .map(|order| self.row_identity(order))
    }

    /// A held order row's Binance ID, where known, and client ID.
    fn row_identity<'o>(&self, order: &'o Order) -> (Option<u64>, Option<&'o str>) {
        let pm = self.options.portfolio_margin;
        let native = if pm {
            match self.pm_order_source(&order.symbol, &order.id) {
                Some(PmOrderSource::Regular(native)) => Some(native),
                _ => self.spot_native_order_id(&order.symbol, &order.id),
            }
        } else {
            order.id.parse().ok()
        };
        let client = order
            .client_order_id
            .as_deref()
            .or(pm.then_some(order.id.as_str()));
        (native, client)
    }

    /// Every order a held row or running cascade names, indexed once per shed.
    fn holders(&self, store: &Store) -> Held {
        let mut natives = HashSet::new();
        let mut clients = HashSet::new();
        let mut hold = |symbol: &str, native: Option<u64>, client: Option<&str>| {
            if let Some(native) = native {
                natives.insert((symbol.to_owned(), native));
            }
            if let Some(client) = client {
                clients.insert((symbol.to_owned(), client.to_owned()));
            }
        };
        for (symbol, native, client) in self.running_cascades() {
            hold(symbol, native, client);
        }
        for order in store.orders().iter().chain(store.lost_orders()) {
            if !native_algo(order) {
                let (native, client) = self.row_identity(order);
                hold(&order.symbol, native, client);
            }
        }
        Box::new(move |symbol, key, client| {
            let named = |id: &str| clients.contains(&(symbol.to_owned(), id.to_owned()));
            match key {
                ReportKey::Native(native) => {
                    natives.contains(&(symbol.to_owned(), *native)) || client.is_some_and(named)
                }
                ReportKey::Client(own) => named(own),
            }
        })
    }

    /// A report naming only its symbol could not be read: every running cascade
    /// may have missed its fill, and so may every order held on that symbol that
    /// may be a linked entry, past this command too.
    pub(crate) fn doubt_symbol(&mut self, store: &Store, symbol: &str, doubt: Doubt) {
        for job in self.trading.jobs.values_mut() {
            for cascade in job
                .cascade
                .iter_mut()
                .filter(|cascade| cascade.symbol == symbol)
            {
                cascade.doubt.get_or_insert(doubt);
            }
        }
        let Some(link) = self.link() else {
            return;
        };
        let held: Vec<(Option<u64>, Option<String>)> = self
            .held_rows(store, symbol)
            .filter(|(_, client)| client.is_none_or(|client| link.entry(Some(client)).is_some()))
            .map(|(native, client)| (native, client.map(str::to_owned)))
            .collect();
        for (native, client) in held {
            self.report_execution(store, symbol, native, client.as_deref(), Err(doubt));
        }
    }

    /// A report read for its execution alone, as when it fails its full decode:
    /// what it says about its order, unreadable with no Binance ID. False when it
    /// names no order. `trade`: it reports one trade's fill, not the order's total.
    pub(crate) fn report_undecoded(&mut self, store: &Store, text: &str, trade: bool) -> bool {
        let report = serde_json::from_str::<ExecutionReport>(text).unwrap_or_default();
        let Some((symbol, native, client)) = report.identity() else {
            return false;
        };
        let execution = match native {
            None => Err(Doubt::Unreadable),
            Some(_) if trade => report.trade(),
            Some(_) => report.execution(),
        };
        self.report_execution(store, &symbol, native, client.as_deref(), execution);
        true
    }

    /// The private stream dropped, its listen key expired, or a report naming no
    /// readable order arrived: every running cascade may have missed a fill, so
    /// its entry may have filled. Nothing ties it to any one order to retain.
    pub(crate) fn doubt_cascades(&mut self, doubt: Doubt) {
        for job in self.trading.jobs.values_mut() {
            for cascade in &mut job.cascade {
                cascade.doubt.get_or_insert(doubt);
            }
        }
    }

    /// Each running cascade a report's identity may be about, and how surely.
    fn watching(
        &self,
        symbol: &str,
        native: Option<u64>,
        client: Option<&str>,
    ) -> Vec<(CommandId, usize, EntryMatch)> {
        self.trading
            .jobs
            .iter()
            .flat_map(|(command, job)| {
                job.cascade
                    .iter()
                    .enumerate()
                    .filter_map(|(index, cascade)| {
                        self.entry_match(cascade, symbol, native, client)
                            .map(|matched| (*command, index, matched))
                    })
            })
            .collect()
    }

    /// Whether the cascade of `command`'s entry `index` is fenced, fencing it now
    /// when its entry may have filled since its last check.
    fn cascade_fenced(&mut self, store: &Store, command: CommandId, index: usize) -> bool {
        let Some(job) = self.trading.jobs.get(&command) else {
            return false;
        };
        if job.cascade[index].fenced.is_some() {
            return true;
        }
        let Some(evidence) = self.entry_fill_evidence(Some(store), &job.cascade[index]) else {
            return false;
        };
        if let Some(job) = self.trading.jobs.get_mut(&command) {
            job.fence(index, evidence);
        }
        true
    }

    /// The command is ending: an entry that may have filled after the cascade
    /// cancelled its legs is named, even when no later cascade call noticed it.
    fn finish_cascade(&mut self, store: &Store, command: CommandId) {
        let Some(job) = self.trading.jobs.get(&command) else {
            return;
        };
        let late: Vec<(usize, FillEvidence)> = job
            .cascade
            .iter()
            .enumerate()
            .filter(|(_, cascade)| cascade.fenced.is_none() && !cascade.cut.is_empty())
            .filter_map(|(index, cascade)| {
                self.entry_fill_evidence(Some(store), cascade)
                    .map(|evidence| (index, evidence))
            })
            .collect();
        if let Some(job) = self.trading.jobs.get_mut(&command) {
            for (index, evidence) in late {
                job.fence(index, evidence);
            }
        }
    }

    /// Plans the read-back of each linked entry a cancel covers with no fill
    /// known, after every cancel, and of each rowless stand-in, whose link only
    /// Binance knows (TEAL-19). Spot and Options place no linked legs.
    /// `lapsed`: the private stream is down as it plans, so a fill frame may be missed.
    fn with_cascade(
        &self,
        mut job: Job,
        orders: &[Order],
        stand_ins: &[String],
        lapsed: bool,
    ) -> Job {
        let Some(link) = self.link() else {
            return job;
        };
        let pm = self.options.portfolio_margin;
        let cancelling: Vec<String> = orders
            .iter()
            .filter(|order| self.order_uses_strategy(order))
            .map(|order| order.id.clone())
            .collect();
        for order in orders {
            let entry = link
                .entry(order.client_order_id.as_deref())
                .or_else(|| link.entry(Some(&order.id)).filter(|_| pm));
            if self.order_uses_strategy(order)
                || order.filled != 0.0
                || (entry.is_none() && !self.stand_in_may_be_linked(link, order, stand_ins))
                || job.cascade.iter().any(|c| c.entry == order.id)
            {
                continue;
            }
            let field = if pm { "origClientOrderId" } else { "orderId" };
            job.steps.push_back(vec![Planned {
                receipts: Vec::new(),
                method: Method::Get,
                path: self.paths.order,
                query: Query::new()
                    .str("symbol", &order.symbol)
                    .str(field, &order.id),
                call: Call::CascadeEntry(job.cascade.len()),
                roles: Vec::new(),
            }]);
            let client = if pm {
                Some(order.id.clone())
            } else {
                order.client_order_id.clone()
            };
            job.cascade.push(Cascade {
                entry: order.id.clone(),
                client,
                symbol: order.symbol.clone(),
                native: self.cancel_target(order).native,
                linked: entry.is_some(),
                legs: entry
                    .as_ref()
                    .map_or(&[] as &[OrderType], |entry| entry.legs),
                cancelling: cancelling.clone(),
                stem: entry.map_or_else(String::new, |entry| entry.stem.to_owned()),
                side: String::new(),
                position_side: String::new(),
                settled: false,
                cut: Vec::new(),
                seen_fill: 0.0,
                doubt: lapsed.then_some(Doubt::Down),
                fenced: None,
            });
        }
        // The user's own algo cancels in such a command are named if they fail, as
        // a linked entry's leg where its client ID shows which.
        if !job.cascade.is_empty() {
            for order in orders.iter().filter(|o| self.order_uses_strategy(o)) {
                let client = order.client_order_id.as_deref().unwrap_or(&order.id);
                let of = job.cascade.iter().find_map(|cascade| {
                    cascade
                        .legs
                        .iter()
                        .find(|&&kind| {
                            client == format!("{}{}", cascade.stem, bracket_link::leg_mark(kind))
                        })
                        .map(|&kind| (cascade, kind))
                });
                let name = match of {
                    Some((cascade, kind)) => format!(
                        "{} leg {} of entry {}",
                        bracket_link::leg_name(kind),
                        order.id,
                        cascade.entry
                    ),
                    None => format!("{} {}", order_name(order.kind), order.id),
                };
                job.leg_names.insert(order.id.clone(), name);
            }
        }
        job
    }

    /// A rowless stand-in's link: PM names it by our client ID, which shows the
    /// link itself; the others name it by Binance's ID, so only a read can tell.
    fn stand_in_may_be_linked(&self, link: Layout, order: &Order, stand_ins: &[String]) -> bool {
        stand_ins.contains(&order.id)
            && (!self.options.portfolio_margin || link.entry(Some(&order.id)).is_some())
    }

    fn queue_modify_reconciliation(&mut self, command: CommandId, intent: Option<ModifyIntent>) {
        if let Some(intent) = intent {
            if self.trading.uncertain_modifies.len() == 64 {
                self.trading.uncertain_modifies.pop_front();
            }
            self.trading.uncertain_modifies.push_back((command, intent));
        }
    }

    pub(crate) fn reconcile_modifies(&mut self, cx: &mut Cx<'_, Pending>) {
        while let Some((command, intent)) = self.trading.uncertain_modifies.pop_front() {
            let read = ModifyRead {
                command,
                intent,
                orders_revision: cx.store.orders_revision(),
            };
            if self.background_paused(cx.now) || !self.modify_read_current(cx, &read) {
                self.modify_read_outcome(cx, &read, false);
                continue;
            }
            let target = &read.intent.target;
            let query = Query::new().str("symbol", &target.symbol).str(
                "orderId",
                &target.native.expect("native modify").to_string(),
            );
            // Page writers need their own evidence for the original host command.
            // One independently owned GET, RetryPolicy::Never, at most 20 seconds.
            self.background_signed_read(
                cx,
                self.paths.order,
                query,
                None,
                Pending::ModifyRead(Box::new(read)),
            );
        }
    }

    fn modify_read_current(&self, cx: &Cx<'_, Pending>, read: &ModifyRead) -> bool {
        self.trading.mutation_epoch != u64::MAX
            && self.trading.mutation_epoch == read.intent.epoch
            && read.orders_revision != u64::MAX
            && cx.store.orders_revision() == read.orders_revision
            && self.cancel_target_is_current(cx, &read.intent.target, false)
    }

    pub(crate) fn modify_readback(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        read: ModifyRead,
        response: Result<Response<'_>, &str>,
    ) {
        let confirmed = response
            .ok()
            .filter(|response| {
                (200..300).contains(&response.status)
                    && venue_error(response).is_none()
                    && self.modify_read_current(cx, &read)
            })
            .is_some_and(|response| {
                self.apply_modify_answer(
                    cx,
                    &read.intent.target,
                    read.intent.post_only,
                    response.body,
                    Some((read.intent.price, read.intent.quantity)),
                )
                .is_some_and(|result| result.is_ok())
            });
        if confirmed {
            cx.order_command_reconciled(read.command, &read.intent.target.symbol);
        }
        self.modify_read_outcome(cx, &read, confirmed);
    }

    fn modify_read_outcome(&self, cx: &mut Cx<'_, Pending>, read: &ModifyRead, confirmed: bool) {
        let message = if confirmed {
            format!(
                "Binance confirmed your {} order has price {} and size {}",
                read.intent.target.symbol,
                number(read.intent.price),
                number(read.intent.quantity)
            )
        } else {
            UNKNOWN_TEXT.into()
        };
        cx.event(
            Level::Info,
            "order.amend_reconciled",
            message,
            vec![
                ("command", read.command.into()),
                ("orderId", read.intent.target.id.clone().into()),
                ("symbol", read.intent.target.symbol.clone().into()),
                (
                    "outcome",
                    if confirmed { "applied" } else { "unknown" }.into(),
                ),
                ("phase", "reconciliation".into()),
            ],
        );
    }

    /// Ok when a modify answer proves the order moved, Err with what ended it instead,
    /// None when the answer proves neither for this order.
    fn apply_modify_answer(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        target: &CancelTarget,
        post_only: bool,
        body: &str,
        expected: Option<(f64, f64)>,
    ) -> Option<Result<(), VenueError>> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Answer {
            #[serde(deserialize_with = "crate::options::native_id")]
            order_id: u64,
            symbol: String,
            status: String,
            price: String,
            orig_qty: String,
            executed_qty: String,
        }
        if !body.trim_start().starts_with('{') {
            return None;
        }
        let answer = serde_json::from_str::<Answer>(body).ok()?;
        let price = answer
            .price
            .parse::<f64>()
            .ok()
            .filter(|price| price.is_finite() && *price > 0.0);
        if let Some((expected_price, quantity)) = expected
            && (Some(answer.order_id) != target.native
                || answer.symbol != target.symbol
                || !matches!(
                    answer.status.as_str(),
                    "NEW" | "PARTIALLY_FILLED" | "FILLED"
                )
                || price != Some(expected_price)
                || answer.orig_qty.parse::<f64>().ok() != Some(quantity))
        {
            return None;
        }
        let ack = CancelAck {
            order_id: answer.order_id,
            symbol: answer.symbol,
            status: answer.status,
            orig_qty: answer.orig_qty,
            executed_qty: answer.executed_qty,
            client_order_id: None,
            orig_client_order_id: None,
            order_list_id: None,
        };
        // Its execution is its own order's, whether or not it is the target's answer.
        self.report_answer(cx.store, &ack);
        if ack.order_id == 0 || target.native != Some(ack.order_id) || ack.symbol != target.symbol {
            return None;
        }
        let (amount, filled) = cancel_quantities(&ack)?;
        let ended = match ack.status.as_str() {
            "NEW" | "PARTIALLY_FILLED" | "FILLED" => None,
            "CANCELED" => Some("was cancelled"),
            "EXPIRED" | "EXPIRED_IN_MATCH" => Some("expired"),
            "REJECTED" => Some("was rejected"),
            _ => return None,
        };
        if let Some(ended) = ended {
            self.apply_cancel_ack(cx, target, &ack);
            self.fence_order_snapshots(cx);
            // The book moved after the quote read: Binance cancels a GTX order that would execute.
            // A 200 answer carries no Binance code.
            if post_only && ack.status == "CANCELED" {
                return Some(Err(post_only_cancelled(&target.symbol)));
            }
            return Some(Err(VenueError {
                presents: true,
                ..VenueError::new(format!(
                    "Your {} order {ended} instead of moving",
                    target.symbol
                ))
            }));
        }
        let price = price?;
        let closed = ack.status == "FILLED" || filled >= amount;
        let mut final_filled = filled.max(self.known_native_filled(&ack.symbol, ack.order_id));
        if self.cancel_target_is_current(cx, target, false) {
            let now = cx.now;
            let inverse = self.is_inverse();
            cx.store.update_order(&target.id, |order| {
                order.price = price;
                order.amount = amount;
                order.filled = order.filled.max(final_filled);
                final_filled = order.filled;
                order.remaining = (amount - order.filled).max(0.0);
                if inverse {
                    order
                        .extra
                        .get_or_insert_with(Default::default)
                        .remaining_native = Some(order.remaining);
                }
                if closed {
                    order.status = OrderStatus::Closed;
                }
                order.last_update = now;
            });
        }
        if closed {
            self.observe_native_terminal(cx, &ack.symbol, ack.order_id, final_filled);
        }
        self.fence_order_snapshots(cx);
        Some(Ok(()))
    }

    /// SAME_ORDER: the modify asked for the price and size the order already has.
    fn same_order_code(&self) -> i64 {
        if self.is_inverse() { -4197 } else { -5027 }
    }

    /// What a refused modify tells the user; the order is still where it was.
    fn modify_refusal_text(&self, symbol: &str, code: i64, message: &str) -> String {
        let unchanged = format!("Your {symbol} order was not changed");
        let modify_limit = if self.is_inverse() { -4198 } else { -5026 };
        if code == modify_limit {
            format!(
                "{unchanged}: Binance allows each order fewer than 10,000 changes. Cancel it and place a new one."
            )
        } else if matches!(code, UNKNOWN_ORDER | NO_SUCH_ORDER) {
            format!("{unchanged}: it is no longer open")
        } else if code == PENDING_MODIFICATION && !self.is_inverse() {
            format!(
                "{unchanged}: another change to it is still pending. Check your open orders before trying again."
            )
        } else {
            safe_cex_engine::error::with_detail(&unchanged, message)
        }
    }

    /// Why Binance refused a second whole-position stop, naming the one it kept where known.
    fn whole_stop_exists_text(&self, store: &Store, command: CommandId, call: &Call) -> String {
        let kept = match call {
            Call::PlaceAlgo {
                client_id: Some(id),
            } => self
                .trading
                .jobs
                .get(&command)
                .and_then(|job| job.beside.get(id))
                .and_then(|id| store.order(id))
                .filter(|order| order.status == OrderStatus::Open),
            _ => None,
        };
        match kept {
            Some(order) => {
                let what = stop_name(order.kind);
                format!(
                    "Your old {} {what} at {} is still there: Binance allows one {what} for the whole position. Move the old one, or cancel it first.",
                    order.symbol, order.price
                )
            }
            None => "The new order was not placed: Binance allows one stop and one take profit for the whole position, and that one is already open. Check your open orders.".into(),
        }
    }

    /// A cancelled order's replacement failed: what the trader has now, and whether the old
    /// stop's put-back is planned. None when this command cancelled nothing for it.
    ///
    /// Only a proven refusal of a stop's replacement puts the old stop back, once; an
    /// unknown one may have landed, and a second protective order is never added.
    fn replacement_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        (code, message): (i64, &str),
        refused: bool,
        rows: Range<usize>,
    ) -> Option<(String, bool)> {
        let job = self.trading.jobs.get_mut(&command)?;
        let gone = job.gone_text(!refused)?;
        let restoring = job.restoring.clone();
        if restoring.is_none()
            && let Some(old) = &mut job.replaced
        {
            old.rows = rows;
        }
        let detail = refusal_text(code, message);
        // Either code settles it only once the old stop had its chance: believed too early,
        // it could leave an open position without one.
        let last = refused && (restoring.is_some() || job.restore.is_none());
        let settled = match (&job.replacing_stop, code) {
            // Nothing is left to protect, so nothing is missing.
            (Some((symbol, side, kind)), NO_OPEN_POSITION) if last => {
                let position = match side {
                    OrderSide::Sell => "long",
                    OrderSide::Buy => "short",
                };
                let what = stop_name(*kind);
                Some(format!(
                    "Your {symbol} {position} position is already closed, so its {what} was not replaced"
                ))
            }
            // Another one was placed meanwhile: it is in force, and no second is allowed.
            (Some((symbol, _, kind)), WHOLE_STOP_EXISTS) if last => {
                let what = stop_name(*kind);
                Some(format!(
                    "Your new {symbol} {what} was not placed: another {what} for the whole position is already open. Check your open orders."
                ))
            }
            _ => None,
        };
        if let Some(told) = settled {
            job.planning_error = Some(VenueError {
                presents: true,
                ..VenueError::new(told.clone())
                    .kind(ErrorKind::Rejected)
                    .outcome(Outcome::Rejected)
                    .venue_code(code.to_string())
            });
            self.schedule_orders_refresh(cx);
            return Some((told, false));
        }
        if !refused {
            let told = match &restoring {
                // The replacement was declined; only the put-back may have landed.
                Some((_, refusal)) => {
                    let declined = job.gone_text(false).unwrap_or_default();
                    safe_cex_engine::error::restore_unconfirmed_text(
                        &safe_cex_engine::error::with_detail(&declined, refusal),
                        &gone,
                        &detail,
                    )
                }
                None => safe_cex_engine::error::with_detail(&gone, &detail),
            };
            if restoring.is_some() || job.replaced.is_some() {
                // These words, and no protection claim.
                job.planning_error = Some(VenueError {
                    presents: true,
                    ..VenueError::new(told.clone()).outcome(Outcome::Unknown)
                });
            }
            return Some((told, false));
        }
        if let Some((_, refusal)) = restoring {
            let told = safe_cex_engine::error::with_detail(
                &gone,
                &format!("{refusal}; putting it back failed too: {detail}"),
            );
            self.fail_unprotected(command, &told);
            return Some((told, false));
        }
        let told = safe_cex_engine::error::with_detail(&gone, &detail);
        let planned = self.plan_restore(cx, command, &gone, code, message);
        Some((told, planned))
    }

    /// Plan putting a refused replacement's original back; true when it will be sent.
    fn plan_restore(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        gone: &str,
        code: i64,
        refusal: &str,
    ) -> bool {
        let Some((original, position_side, trailing)) = self
            .trading
            .jobs
            .get_mut(&command)
            .and_then(|job| job.restore.take())
        else {
            return false;
        };
        self.trading.amended_position_side = position_side;
        self.trading.restoring_trailing = trailing;
        self.trading.keeps_whole_stops = true;
        let plan = self.plan_place(cx, std::slice::from_ref(&original));
        self.trading.keeps_whole_stops = false;
        self.trading.amended_position_side = None;
        self.trading.restoring_trailing = None;
        let Some(job) = self.trading.jobs.get_mut(&command) else {
            return false;
        };
        match plan {
            Ok(plan) => {
                job.steps = plan.steps;
                job.restoring = Some((code, refusal.to_owned()));
                true
            }
            Err(error) => {
                let told = format!("{gone}: {refusal}; putting it back failed too: {error}");
                self.fail_unprotected(command, &told);
                false
            }
        }
    }

    /// The replacement and the old stop were both refused: say so as loudly as before.
    fn fail_unprotected(&mut self, command: CommandId, told: &str) {
        if let Some(job) = self.trading.jobs.get_mut(&command) {
            job.planning_error = Some(VenueError {
                protection: Some(safe_cex_engine::error::Protection::Unprotected),
                ..VenueError::new(told)
            });
        }
    }

    fn resend_trade(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        context: &Context,
        grant: safe_cex_engine::request_context::ResendGrant,
        call: Call,
        resend: Resend,
    ) {
        let elements = resend.elements.clone();
        let unsent_note = self
            .trading
            .jobs
            .get(&command)
            .and_then(|job| job.unsent_note(&call));
        let sent = self
            .credentials
            .select(CredentialRole::Mutation)
            .ok()
            .map(|(_, credentials)| credentials.clone())
            .and_then(|credentials| {
                let context = cx.http_resend_context(context, grant).ok()?;
                self.send_trade(cx, command, context, call, resend, credentials)
                    .then_some(())
            });
        if sent.is_none()
            && let Some(root) = self.trading.jobs.get_mut(&command).and_then(|job| {
                // The in-flight leg has left steps, so failure must name it here.
                job.cascade_notes.extend(unsent_note.map(Note::Open));
                job.context.clone()
            })
        {
            self.fail_job(
                cx,
                command,
                &root,
                not_sent("Binance HTTP lifecycle refused the signature resend"),
                Some(elements),
            );
        }
    }

    fn plan_place(
        &self,
        cx: &mut Cx<'_, Pending>,
        orders: &[PlaceOrderOpts],
    ) -> Result<Job, String> {
        if orders.iter().any(|order| order.stp_mode.is_some()) {
            return Err("Binance self-trade prevention controls are not supported".into());
        }
        check_client_order_ids(orders)?;
        for opts in orders {
            if let Some(id) = &opts.client_order_id {
                // A caller ID shaped as a bracket link would cascade to foreign legs (TEAL-19).
                if self.link().is_some_and(|link| link.reserved(id)) {
                    return Err(format!(
                        "Client order ID {id} is reserved for orders with a stop-loss or take-profit"
                    ));
                }
                if self.is_inverse() {
                    return Err("Binance COIN-M does not support caller client order IDs".into());
                }
                if self.options.portfolio_margin && id.len() > 32 {
                    return Err("Binance PM client order IDs must be at most 32 characters".into());
                }
                if self.is_spot()
                    && !id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                {
                    return Err(
                        "Binance Spot client order IDs must contain only letters, digits, _ or -"
                            .into(),
                    );
                }
            }
        }
        if orders
            .iter()
            .any(|o| o.bybit_bbo.is_some() || o.bybit_slippage_tolerance_ticks.is_some())
        {
            return Err("Bybit execution controls are supported only on Bybit".into());
        }
        let mut job = Job::default();
        let mut regular = Vec::new();
        let mut algo = Vec::new();
        // Binance allows one closePosition order per direction per symbol.
        let mut replaced: Vec<(usize, Order)> = Vec::new();
        let pm = self.options.portfolio_margin;
        let replaces_close_orders =
            !pm && !self.is_spot() && !self.is_options() && !self.trading.keeps_whole_stops;
        // A single-lot USD-M/COIN-M entry shares its client ID stem with its
        // legs, so its cancel can find them from any client (TEAL-19).
        let link = self.link();
        for opts in orders {
            let conflicts = if pm || replaces_close_orders {
                self.conflicting_close_orders(cx, opts)
            } else {
                Vec::new()
            };
            if replaces_close_orders {
                for existing in &conflicts {
                    // Refused before its cancel, the old stop never leaves the exchange.
                    if let Some(refused) = self.replacement_refused(cx, existing, opts) {
                        return Ok(Job {
                            planning_error: Some(refused),
                            ..Job::default()
                        });
                    }
                    if !replaced.iter().any(|(_, o)| o.id == existing.id) {
                        replaced.push((algo.len(), existing.clone()));
                    }
                }
            }
            let (mut r, mut a) = if self.is_options() {
                (self.format_option(cx, opts)?, Vec::new())
            } else if self.is_spot() {
                (self.format_spot(cx, opts)?, Vec::new())
            } else if self.is_inverse() {
                self.format_inverse(cx, opts, true)?
            } else {
                self.format_order(cx, opts)?
            };
            if opts.has_attached_legs() {
                // The legs already carry theirs; the rest are this order's entry lots.
                for params in r.iter_mut().chain(a.iter_mut()) {
                    params.1.get_or_insert(LegRole::Entry);
                }
                if let (Some(link), [entry]) = (link, r.as_mut_slice()) {
                    self.link_bracket(cx, link, entry, &mut a)?;
                }
            }
            if pm
                && let (Some(existing), Some(placed)) = (conflicts.first(), a.first())
                && let Some(client_id) = placed.get("clientAlgoId")
            {
                job.beside.insert(client_id, existing.id.clone());
            }
            regular.extend(r);
            algo.extend(a);
        }
        if !replaced.is_empty() {
            cx.notice(
                Level::Info,
                code::ORDERS_REPLACED,
                format!(
                    "Canceling {} existing closePosition order(s) before placing new one",
                    replaced.len()
                ),
            );
        }
        let lot_size = if self.paths.batch_orders.is_some() {
            5
        } else {
            1
        };
        if let Some(link) = link {
            let cancels: Vec<usize> = replaced.iter().map(|(at, _)| *at).collect();
            seal_bracket_links(link, &mut regular, &mut algo, &cancels, lot_size)?;
        }
        for lot in regular.chunks(lot_size) {
            let step = match (lot, self.paths.batch_orders) {
                ([only], _) => Planned {
                    receipts: identities(only),
                    method: Method::Post,
                    path: self.paths.order,
                    query: only.query(),
                    call: Call::PlaceOne {
                        client_id: (pm || self.is_spot())
                            .then(|| only.get("newClientOrderId"))
                            .flatten(),
                    },
                    roles: vec![only.1],
                },
                (_, Some(path)) => {
                    let batch: Vec<String> = lot.iter().map(Params::json).collect();
                    Planned {
                        receipts: lot.iter().flat_map(identities).collect(),
                        method: Method::Post,
                        path,
                        query: Query::new()
                            .str("batchOrders", &format!("[{}]", batch.join_with(","))),
                        call: Call::PlaceBatch {
                            expected: lot.len(),
                        },
                        roles: lot.iter().map(|params| params.1).collect(),
                    }
                }
                (_, None) => unreachable!("lots are single orders without a batch endpoint"),
            };
            job.steps.push_back(vec![step]);
        }
        for (index, params) in algo.into_iter().enumerate() {
            // Each old stop is cancelled right before its own replacement, so an earlier
            // refusal in this command leaves it in place.
            for (_, old) in replaced.iter().filter(|(at, _)| *at == index) {
                job.steps
                    .extend(self.plan_cancel(std::slice::from_ref(old)).steps);
                job.replaces.insert(
                    old.id.clone(),
                    PutBack {
                        original: standing(old, old.reduce_only),
                        position_side: self.order_position_side(&old.id),
                    },
                );
            }
            job.steps.push_back(vec![Planned {
                receipts: identities(&params),
                method: Method::Post,
                path: self.paths.conditional_order,
                query: params.query(),
                call: Call::PlaceAlgo {
                    client_id: pm.then(|| params.get("clientAlgoId")).flatten(),
                },
                roles: vec![params.1],
            }]);
        }
        job.report = Some(PlacementReport::new(&job.steps));
        job.closing = self.closing(cx, orders, &job.steps);
        Ok(job)
    }

    /// Only an order that goes out as one request: each refusal permits one resend.
    fn closing(
        &self,
        cx: &Cx<'_, Pending>,
        orders: &[PlaceOrderOpts],
        steps: &VecDeque<Vec<Planned>>,
    ) -> Option<Closing> {
        let [opts] = orders else {
            return None;
        };
        if opts.reduce_only != Some(true)
            || cx.store.hedged()
            || self.is_spot()
            || self.is_options()
            || steps.len() != 1
            || !matches!(
                steps[0].as_slice(),
                [Planned {
                    call: Call::PlaceOne { .. },
                    ..
                }]
            )
        {
            return None;
        }
        let held = match opts.side {
            OrderSide::Sell => PositionSide::Long,
            OrderSide::Buy => PositionSide::Short,
        };
        let size = cx.store.positions().iter().find_map(|p| {
            (p.symbol == opts.symbol && p.side == held && p.contracts > 0.0).then(|| {
                // COIN-M orders count contracts of a fixed USD value.
                match cx.store.market(&p.symbol) {
                    Some(market) if self.is_inverse() => {
                        p.notional.abs() / market.contract_size.unwrap_or(1.0)
                    }
                    _ => p.contracts,
                }
            })
        });
        Some(Closing {
            symbol: opts.symbol.clone(),
            side: opts.side,
            whole: opts.kind == OrderType::Market
                && size.is_some_and(|size| opts.amount >= size * (1.0 - 1e-9)),
            again: false,
        })
    }

    /// The open limits on the close's side, which count against the position with it. Never a
    /// stop or take profit. One that is not reduce-only may be there to open the other side.
    fn limits_beside(store: &Store, closing: &Closing) -> Vec<Order> {
        store
            .orders()
            .iter()
            .filter(|o| {
                o.symbol == closing.symbol
                    && o.side == closing.side
                    && o.kind == OrderType::Limit
                    && o.status == OrderStatus::Open
            })
            .cloned()
            .collect()
    }

    /// The cancels that free the position for a refused close of all of it, once, and their notice.
    fn reserving_cancels(
        &self,
        store: &Store,
        command: CommandId,
    ) -> Option<(VecDeque<Vec<Planned>>, String)> {
        let closing = self.trading.jobs.get(&command)?.closing.as_ref()?;
        if !closing.whole || closing.again {
            return None;
        }
        let mut limits = Self::limits_beside(store, closing);
        limits.retain(|o| o.reduce_only);
        let job = self.plan_cancel(&limits);
        if limits.is_empty()
            || job.planning_error.is_some()
            || too_many_orders("Binance", MAX_PLANNED_ORDERS, job.steps.len() + 2).is_some()
        {
            return None;
        }
        let notice = format!(
            "Binance refused to close your {} position, because {} closing limit order(s) reserve it. Canceling them, then closing again",
            closing.symbol,
            limits.len()
        );
        Some((job.steps, notice))
    }

    /// Names the limits that leave too little for the refused order.
    fn reserved_text(&self, store: &Store, command: CommandId) -> Option<String> {
        let closing = self.trading.jobs.get(&command)?.closing.as_ref()?;
        let limits = Self::limits_beside(store, closing);
        let named: Vec<String> = limits
            .iter()
            .map(|o| {
                let left = (o.amount - o.filled).max(0.0);
                let size = match store.market(&o.symbol) {
                    // COIN-M counts contracts of a fixed USD value.
                    Some(market) if self.is_inverse() => {
                        format!("${}", number(left * market.contract_size.unwrap_or(1.0)))
                    }
                    Some(market) => format!("{} {}", number(left), market.base),
                    None => number(left),
                };
                format!("{size} at {}", number(o.price))
            })
            .collect();
        let side = match closing.side {
            OrderSide::Sell => "sell",
            OrderSide::Buy => "buy",
        };
        let symbol = &closing.symbol;
        let (those, them) = match named.as_slice() {
            [] => return None,
            [one] => (format!("limit ({one})"), "that limit"),
            _ => (format!("limits ({})", named.join_with(", ")), "them"),
        };
        // A close of the whole position cancels closing limits only.
        let or = if !closing.whole && limits.iter().all(|o| o.reduce_only) {
            ", or close the whole position"
        } else {
            ""
        };
        Some(format!(
            "Your open {side} {those} and this order are together larger than your {symbol} position, so Binance refused this order. Cancel {them} first{or}."
        ))
    }

    /// Gives a single-lot entry and its legs one unsealed link stem; the write
    /// count is sealed once the whole placement's order is known.
    fn link_bracket(
        &self,
        cx: &Cx<'_, Pending>,
        link: Layout,
        entry: &mut Params,
        legs: &mut [Params],
    ) -> Result<(), String> {
        let kinds: Vec<OrderType> = legs
            .iter()
            .filter_map(|leg| match leg.1 {
                Some(LegRole::StopLoss) => Some(OrderType::StopLoss),
                Some(LegRole::TakeProfit) => Some(OrderType::TakeProfit),
                _ => None,
            })
            .collect();
        if kinds.is_empty() {
            return Ok(());
        }
        let mut random = String::new();
        let stem = loop {
            if let Some(stem) = link.unsealed_stem(BROKER_PREFIX, &random) {
                break stem;
            }
            random.push_str(&self.generated_id(cx)?[BROKER_PREFIX.len()..]);
        };
        entry.replace(
            "newClientOrderId",
            format!("{stem}{}", bracket_link::entry_mark(&kinds)),
        );
        for leg in legs {
            let kind = match leg.1 {
                Some(LegRole::StopLoss) => OrderType::StopLoss,
                Some(LegRole::TakeProfit) => OrderType::TakeProfit,
                _ => continue,
            };
            leg.replace(
                "clientAlgoId",
                format!("{stem}{}", bracket_link::leg_mark(kind)),
            );
        }
        Ok(())
    }

    /// Why a stop must not replace `existing`, when this can be known before its cancel.
    fn replacement_refused(
        &self,
        cx: &Cx<'_, Pending>,
        existing: &Order,
        opts: &PlaceOrderOpts,
    ) -> Option<VenueError> {
        let placed = Order {
            trigger_type: Some(if working_type(opts) == "MARK_PRICE" {
                StopTriggerType::MarkPrice
            } else {
                StopTriggerType::LastPrice
            }),
            ..existing.clone()
        };
        safe_cex_engine::protective_amend::replacement_refusal(
            cx.store,
            &placed,
            opts.price,
            cx.now,
            |_, _| false,
        )
        .map(|reason| safe_cex_engine::protective_amend::refused(Some(reason)))
    }

    fn conflicting_close_orders(&self, cx: &Cx<'_, Pending>, opts: &PlaceOrderOpts) -> Vec<Order> {
        if !matches!(opts.kind, OrderType::StopLoss | OrderType::TakeProfit) {
            return Vec::new();
        }
        let Some(market) = cx.store.market(&opts.symbol) else {
            return Vec::new();
        };
        let amount = num::adjust(opts.amount, market.precision.amount);
        if amount != 0.0 && (self.options.portfolio_margin || opts.close != Some(true)) {
            return Vec::new();
        }
        cx.store
            .orders()
            .iter()
            .filter(|o| {
                o.symbol == opts.symbol
                    && o.status == OrderStatus::Open
                    && o.close == Some(true)
                    && o.amount == 0.0
                    && o.kind == opts.kind
                    && o.side == opts.side
            })
            .cloned()
            .collect()
    }

    fn order_uses_strategy(&self, order: &Order) -> bool {
        if self.options.portfolio_margin
            && let Some(source) = self.pm_order_source(&order.symbol, &order.id)
        {
            return matches!(source, PmOrderSource::Strategy(_));
        }
        // COIN-M stops placed before the algo migration still live on the order endpoint.
        if self.is_inverse() {
            return native_algo(order);
        }
        is_algo(order.kind)
    }

    /// An order the store holds no row or kept copy of (AGT-394), cancelled by the id
    /// and symbol the caller named. Its limit stand-in goes to the order endpoint, by
    /// our client id on Spot and PM, else by Binance's order id; nothing is guessed.
    fn cancel_stand_in(
        &self,
        cx: &Cx<'_, Pending>,
        named: &CancelOrderRef,
    ) -> Result<Order, String> {
        let id = &named.id;
        if cx.store.market(&named.symbol).is_none() {
            return Err(format!(
                "Order {id} not found and market {} is unknown; cancellation requires its symbol",
                named.symbol
            ));
        }
        let valid = if self.is_spot() || self.options.portfolio_margin {
            valid_client_order_id(id)
        } else {
            id.parse::<u64>().is_ok_and(|native| native > 0)
        };
        if !valid {
            return Err(format!(
                "Order {id} not found and is no Binance order ID; cancellation requires its row"
            ));
        }
        Ok(named.limit_stand_in())
    }

    /// Which cancels one job holds: one symbol's plain orders on a futures market, then its
    /// stops and take-profits. It cancels every entry before a leg.
    pub(crate) fn shared_cancel(&self, order: &Order) -> CancelGroup {
        let leg = matches!(order.kind, OrderType::StopLoss | OrderType::TakeProfit);
        if self.is_options() || self.is_spot() || self.order_uses_strategy(order) && !leg {
            return CancelGroup::ALONE;
        }
        CancelGroup {
            key: 1,
            max: usize::MAX,
            one_symbol: true,
        }
    }

    /// What a linked entry's client ID shares with its stop-loss's and take-profit's.
    pub(crate) fn bracket_stem(&self, order: &Order) -> Option<String> {
        let link = self.link()?;
        let id = (order.client_order_id.as_ref())
            .or_else(|| self.account.algo_clients.get(&order.id))
            .unwrap_or(&order.id);
        (id.is_ascii() && link.reserved(id) && !link.unsealed(id))
            .then(|| id[..id.len() - 1].to_owned())
    }

    pub(crate) fn entry_gone(
        &mut self,
        command: CommandId,
        target: &CancelTarget,
        end: Option<OrderEnd>,
    ) {
        if let Some(job) = self.trading.jobs.get_mut(&command) {
            job.entry_gone(target, end);
        }
    }

    fn reported_cancel(&self, orders: &[Order]) -> Job {
        let mut job = self.plan_cancel(orders);
        let leg = |order: &Order| matches!(order.kind, OrderType::StopLoss | OrderType::TakeProfit);
        for entry in orders.iter().filter(|order| !leg(order)) {
            let Some(stem) = self.bracket_stem(entry) else {
                continue;
            };
            // A stop whose client ID this session never saw may be the entry's.
            let unknown = |leg: &Order| {
                !self.options.portfolio_margin
                    && leg.client_order_id.is_none()
                    && !self.account.algo_clients.contains_key(&leg.id)
                    && leg.symbol == entry.symbol
                    && leg.side != entry.side
            };
            let legs = orders.iter().filter(|order| leg(order));
            let legs =
                legs.filter(|leg| self.bracket_stem(leg).as_ref() == Some(&stem) || unknown(leg));
            job.named_legs
                .extend(legs.map(|leg| (entry.id.clone(), leg.id.clone())));
        }
        job.report = Some(PlacementReport::of_cancel(&job.steps, orders));
        job
    }

    fn plan_cancel(&self, orders: &[Order]) -> Job {
        let mut job = Job::default();
        if self.is_options() {
            for order in orders {
                job.steps.push_back(vec![Planned {
                    receipts: Vec::new(),
                    method: Method::Delete,
                    path: self.paths.order,
                    query: Query::new()
                        .str("symbol", &order.symbol)
                        .str("orderId", &order.id),
                    call: Call::Cancel {
                        ids: vec![order.id.clone()],
                        proof: Some(CancelProof::One(self.cancel_target(order))),
                    },
                    roles: Vec::new(),
                }]);
            }
            return job;
        }
        if self.options.portfolio_margin || self.is_spot() {
            // One at a time, by the client ids the orders were placed with.
            for order in orders {
                let (path, field) = if !self.is_spot() && self.order_uses_strategy(order) {
                    (self.paths.conditional_order, "algoId")
                } else {
                    (self.paths.order, "origClientOrderId")
                };
                let target = self.cancel_target(order);
                let strategy = !self.is_spot() && self.order_uses_strategy(order);
                let identity = if strategy {
                    let Some(native) = target.native else {
                        return Job {
                            planning_error: Some(not_sent(
                                "Binance PM algo native identity unavailable; refresh Open Orders before canceling",
                            )),
                            ..Job::default()
                        };
                    };
                    native.to_string()
                } else {
                    order.id.clone()
                };
                job.steps.push_back(vec![Planned {
                    receipts: Vec::new(),
                    method: Method::Delete,
                    path,
                    query: if strategy {
                        Query::new().str(field, &identity)
                    } else {
                        Query::new()
                            .str("symbol", &order.symbol)
                            .str(field, &identity)
                    },
                    call: Call::Cancel {
                        ids: vec![order.id.clone()],
                        proof: Some(if !self.is_spot() && self.order_uses_strategy(order) {
                            CancelProof::Strategy(self.cancel_target(order))
                        } else {
                            CancelProof::One(self.cancel_target(order))
                        }),
                    },
                    roles: Vec::new(),
                }]);
                if strategy {
                    job.steps.push_back(vec![Planned {
                        receipts: Vec::new(),
                        method: Method::Get,
                        path: crate::paths::PM_ALGO_QUERY,
                        query: Query::new().str("algoId", &identity),
                        call: Call::VerifyPmAlgo { target, attempt: 0 },
                        roles: Vec::new(),
                    }]);
                }
            }
            return job;
        }
        let mut by_symbol: Vec<(String, Vec<String>)> = Vec::new();
        for order in orders.iter().filter(|o| !self.order_uses_strategy(o)) {
            match by_symbol
                .iter_mut()
                .find(|(symbol, _)| *symbol == order.symbol)
            {
                Some((_, ids)) => ids.push(order.id.clone()),
                None => by_symbol.push((order.symbol.clone(), vec![order.id.clone()])),
            }
        }
        let batch = self.paths.batch_orders.expect("USD-M has a batch endpoint");
        for (symbol, ids) in by_symbol {
            if let [id] = ids.as_slice() {
                let query = Query::new().str("symbol", &symbol).str("orderId", id);
                job.steps.push_back(vec![Planned {
                    receipts: Vec::new(),
                    method: Method::Delete,
                    path: self.paths.order,
                    query,
                    call: Call::Cancel {
                        ids: ids.clone(),
                        proof: Some({
                            CancelProof::One(CancelTarget {
                                id: id.clone(),
                                symbol: symbol.clone(),
                                native: id.parse().ok(),
                            })
                        }),
                    },
                    roles: Vec::new(),
                }]);
                continue;
            }
            for lot in ids.chunks(10) {
                // LIST<LONG>: ids stay digits so no precision is lost.
                let query = Query::new()
                    .str("symbol", &symbol)
                    .str("orderIdList", &format!("[{}]", lot.join_with(",")));
                job.steps.push_back(vec![Planned {
                    receipts: Vec::new(),
                    method: Method::Delete,
                    path: batch,
                    query,
                    call: Call::Cancel {
                        ids: lot.to_vec(),
                        proof: Some({
                            CancelProof::Batch(
                                lot.iter()
                                    .map(|id| CancelTarget {
                                        id: id.clone(),
                                        symbol: symbol.clone(),
                                        native: id.parse().ok(),
                                    })
                                    .collect(),
                            )
                        }),
                    },
                    roles: Vec::new(),
                }]);
            }
        }
        let algo: Vec<Order> = orders
            .iter()
            .filter(|o| self.order_uses_strategy(o))
            .cloned()
            .collect();
        for cancel in self.algo_cancels(&algo) {
            job.steps.push_back(vec![cancel]);
        }
        job
    }

    fn algo_cancels(&self, orders: &[Order]) -> Vec<Planned> {
        orders
            .iter()
            .map(|order| Planned {
                receipts: Vec::new(),
                method: Method::Delete,
                path: self.paths.conditional_order,
                query: Query::new().str("algoId", &order.id),
                call: Call::Cancel {
                    ids: vec![order.id.clone()],
                    proof: Some(CancelProof::Algo(self.cancel_target(order))),
                },
                roles: Vec::new(),
            })
            .collect()
    }

    fn format_option(
        &self,
        cx: &Cx<'_, Pending>,
        opts: &PlaceOrderOpts,
    ) -> Result<Vec<Params>, String> {
        if opts.kind != OrderType::Limit
            || opts.implied_volatility.is_some()
            || opts.trigger_price.is_some()
            || opts.stop_loss.is_some()
            || opts.take_profit.is_some()
        {
            return Err("Binance Options requires a limit price and supports no trigger or implied-volatility order".into());
        }
        if let Some(id) = &opts.client_order_id
            && !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            return Err("Invalid Binance Options client order ID".into());
        }
        let market = cx
            .store
            .market(&opts.symbol)
            .ok_or_else(|| format!("Market {} not found", opts.symbol))?;
        let amount = num::adjust(opts.amount, market.precision.amount);
        if !amount.is_finite()
            || amount < market.limits.amount.min
            || amount <= 0.
            || amount > market.limits.amount.max
        {
            return Err("Binance Options quantity is outside its native lot bounds".into());
        }
        let price = positive_price(opts.price, market.precision.price)?;
        let post_only = opts.time_in_force == Some(TimeInForce::PostOnly);
        let mut params = Params::default();
        params.set("symbol", opts.symbol.clone());
        params.set("side", side_text(opts.side));
        params.set("type", "LIMIT");
        params.set("quantity", number(amount));
        params.set("price", number(price));
        params.set(
            "timeInForce",
            if post_only {
                "GTC"
            } else {
                tif_text(opts.time_in_force.unwrap_or(TimeInForce::GoodTillCancel))
            },
        );
        if post_only {
            params.set("postOnly", "true");
        }
        if opts.reduce_only == Some(true) {
            params.set("reduceOnly", "true");
        }
        params.set("clientOrderId", self.client_id(cx, &opts.client_order_id)?);
        Ok(vec![params])
    }

    fn format_spot(
        &self,
        cx: &Cx<'_, Pending>,
        opts: &PlaceOrderOpts,
    ) -> Result<Vec<Params>, String> {
        // Spot has no position to reduce, so the flags are dropped as in TS; a sell
        // beyond the balance fails at Binance.
        if matches!(
            opts.kind,
            OrderType::TrailingStopLoss | OrderType::Conditional
        ) {
            return Err("Binance Spot trailing/conditional placement requires unsupported native parameters".into());
        }
        let market = cx
            .store
            .market(&opts.symbol)
            .ok_or_else(|| format!("Market {} not found", opts.symbol))?;
        let amount = num::adjust(opts.amount, market.precision.amount);
        if !amount.is_finite() || amount <= 0.0 {
            return Err("Binance Spot orders require a positive explicit quantity".into());
        }
        let mut params = Params::default();
        params.set("symbol", opts.symbol.clone());
        params.set("side", side_text(opts.side));
        let kind = match opts.kind {
            OrderType::Limit if opts.time_in_force == Some(TimeInForce::PostOnly) => "LIMIT_MAKER",
            OrderType::Limit => "LIMIT",
            OrderType::Market => "MARKET",
            OrderType::StopLoss => "STOP_LOSS",
            OrderType::TakeProfit => "TAKE_PROFIT",
            _ => unreachable!(),
        };
        params.set("type", kind);
        if matches!(opts.kind, OrderType::Limit | OrderType::Market) && opts.trigger_price.is_some()
        {
            return Err("Binance Spot plain orders cannot carry triggerPrice".into());
        }
        if opts.kind == OrderType::Limit {
            params.set(
                "price",
                number(positive_price(opts.price, market.precision.price)?),
            );
            if kind != "LIMIT_MAKER" {
                params.set(
                    "timeInForce",
                    tif_text(opts.time_in_force.unwrap_or(TimeInForce::GoodTillCancel)),
                );
            }
        } else if matches!(opts.kind, OrderType::StopLoss | OrderType::TakeProfit) {
            params.set(
                "stopPrice",
                number(positive_price(
                    opts.trigger_price.or(opts.price),
                    market.precision.price,
                )?),
            );
        } else if opts.trigger_price.is_some() {
            return Err("Binance Spot plain orders cannot carry triggerPrice".into());
        }
        let mut out = sized_payloads(
            params,
            amount,
            market.limits.amount.max,
            market.precision.amount,
        )?;
        if opts.client_order_id.is_some() && out.len() != 1 {
            return Err("Client order ID requires one native order".into());
        }
        for p in &mut out {
            p.set(
                "newClientOrderId",
                self.client_id(cx, &opts.client_order_id)?,
            );
        }
        for (kind, trigger) in [
            ("STOP_LOSS", opts.stop_loss),
            ("TAKE_PROFIT", opts.take_profit),
        ] {
            if let Some(trigger) = trigger {
                let mut p = Params::default();
                p.set("symbol", opts.symbol.clone());
                p.set(
                    "side",
                    side_text(if opts.side == OrderSide::Buy {
                        OrderSide::Sell
                    } else {
                        OrderSide::Buy
                    }),
                );
                p.set("type", kind);
                p.set(
                    "stopPrice",
                    number(positive_price(Some(trigger), market.precision.price)?),
                );
                // Attached protection keeps the whole intent quantity, independent of entry lots.
                p.set("quantity", number(amount));
                p.set("newClientOrderId", self.generated_id(cx)?);
                p.1 = Some(if kind == "STOP_LOSS" {
                    LegRole::StopLoss
                } else {
                    LegRole::TakeProfit
                });
                out.push(p);
            }
        }
        Ok(out)
    }

    /// Regular payloads, and stop-type payloads for the algo endpoint: since the CM-UM
    /// integration /dapi/v1/order refuses stop types with -4120.
    fn format_inverse(
        &self,
        cx: &Cx<'_, Pending>,
        opts: &PlaceOrderOpts,
        split_lots: bool,
    ) -> Result<(Vec<Params>, Vec<Params>), String> {
        if opts.kind == OrderType::Conditional {
            return Err("Binance COIN-M conditional orders require a supported stop type".into());
        }
        if matches!(opts.kind, OrderType::Limit | OrderType::Market) && opts.trigger_price.is_some()
        {
            return Err("Binance COIN-M plain orders cannot carry triggerPrice".into());
        }
        if !opts.amount.is_finite() || opts.amount < 0.0 {
            return Err("Binance COIN-M quantity must be finite and nonnegative".into());
        }
        let market = cx
            .store
            .market(&opts.symbol)
            .ok_or_else(|| format!("Market {} not found", opts.symbol))?;
        let amount = num::adjust(opts.amount, market.precision.amount);
        if !amount.is_finite() || amount < 0.0 {
            return Err("Binance COIN-M quantity must be finite and nonnegative".into());
        }
        if opts.amount != 0.0 && amount == 0.0 && opts.close != Some(true) {
            return Err("Binance COIN-M nonzero quantity rounds to zero native contracts".into());
        }
        let stop = matches!(opts.kind, OrderType::StopLoss | OrderType::TakeProfit);
        let closing_side = if opts.side == OrderSide::Buy {
            PositionSide::Short
        } else {
            PositionSide::Long
        };
        let position = cx
            .store
            .positions()
            .iter()
            .find(|p| p.symbol == opts.symbol && p.side == closing_side && p.contracts > 0.0);
        let close = stop && (opts.close == Some(true) || amount == 0.0) && position.is_some();
        if !close && amount <= 0.0 {
            return Err(
                "Binance COIN-M orders require a quantity or an existing position for a full stop"
                    .into(),
            );
        }
        let mut p = Params::default();
        p.set("symbol", opts.symbol.clone());
        p.set(
            "positionSide",
            self.position_side(cx, opts.side, opts.kind, opts.reduce_only == Some(true)),
        );
        p.set("side", side_text(opts.side));
        p.set("type", type_text(opts.kind));
        if close {
            p.set("closePosition", "true");
        } else if !cx.store.hedged() && opts.reduce_only == Some(true) {
            p.set("reduceOnly", "true");
        }
        p.set("workingType", working_type(opts));
        if opts.kind == OrderType::Limit {
            p.set(
                "price",
                number(positive_price(opts.price, market.precision.price)?),
            );
            p.set(
                "timeInForce",
                tif_text(opts.time_in_force.unwrap_or(TimeInForce::GoodTillCancel)),
            );
        } else if stop {
            p.set(
                "stopPrice",
                number(positive_price(
                    opts.trigger_price.or(opts.price),
                    market.precision.price,
                )?),
            );
        } else if opts.kind == OrderType::TrailingStopLoss {
            // A put-back restores the captured native parameters: COIN-M ignores stopPrice
            // for trailing stops, so the row's price may be 0 and is never re-validated.
            match &self.trading.restoring_trailing {
                Some(native) => {
                    p.set("callbackRate", number(native.rate));
                    if let Some(activate) = &native.activate_price {
                        p.set("activationPrice", activate.clone());
                    }
                }
                None => {
                    let target = positive_price(opts.price, market.precision.price)?;
                    let last = cx.store.ticker(&opts.symbol).map_or(0.0, |t| t.last);
                    if !last.is_finite() || last <= 0.0 {
                        return Err("Binance COIN-M trailing orders require a valid ticker".into());
                    }
                    let rate = ((last - target).abs() * 1000.0 / last).round() / 10.0;
                    trailing_rate_in_range((last - target).abs(), rate, 10.0)?;
                    p.set("callbackRate", number(rate));
                    p.set("activationPrice", number(target));
                }
            }
        }
        let mut out = if close {
            vec![p]
        } else if split_lots {
            sized_payloads(p, amount, market.limits.amount.max, market.precision.amount)?
        } else {
            p.set("quantity", number(amount));
            vec![p]
        };
        for p in &mut out {
            p.set("newClientOrderId", self.generated_id(cx)?);
        }
        let (mut regular, mut algo) = if stop || opts.kind == OrderType::TrailingStopLoss {
            (Vec::new(), out.into_iter().map(coin_algo_params).collect())
        } else {
            (out, Vec::new())
        };
        for (kind, trigger) in [
            (OrderType::StopLoss, opts.stop_loss),
            (OrderType::TakeProfit, opts.take_profit),
        ] {
            if let Some(trigger) = trigger {
                let mut bracket = opts.clone();
                bracket.kind = kind;
                bracket.side = if opts.side == OrderSide::Buy {
                    OrderSide::Sell
                } else {
                    OrderSide::Buy
                };
                bracket.price = Some(trigger);
                bracket.trigger_price = None;
                bracket.stop_loss = None;
                bracket.take_profit = None;
                bracket.reduce_only = Some(true);
                bracket.close = Some(false);
                let (mut r, mut a) = self.format_inverse(cx, &bracket, false)?;
                for params in r.iter_mut().chain(a.iter_mut()) {
                    params.1 = Some(LegRole::of_kind(kind));
                }
                regular.extend(r);
                algo.extend(a);
            }
        }
        Ok((regular, algo))
    }

    /// USD-M and COIN-M modify LIMIT orders natively. Spot, Options and PM limits, and
    /// every stop, cancel and then place the replacement.
    fn plan_amend(
        &self,
        cx: &mut Cx<'_, Pending>,
        id: &str,
        price: Option<f64>,
        amount: Option<f64>,
    ) -> Result<Job, String> {
        if self.trading.jobs.values().any(|job| {
            job.modifying
                .as_ref()
                .is_some_and(|modify| modify.target.id == id)
                || job
                    .amendment
                    .as_ref()
                    .is_some_and(|amendment| amendment.id == id)
        }) {
            return Err("An amendment is already pending for this order".into());
        }
        let order = cx
            .store
            .order(id)
            .cloned()
            .ok_or_else(|| format!("Order {id} not found"))?;
        if order.status != OrderStatus::Open {
            return Err("Only an open order can be amended".into());
        }
        if self.native_modify() && order.kind == OrderType::Limit {
            return self.plan_modify(cx, &order, price, amount);
        }
        // Its put-back restores the native callback rate exactly, never one recomputed
        // from the current last price (or from a row price Binance may leave empty).
        let trailing = if order.kind == OrderType::TrailingStopLoss {
            Some(self.native_trailing(id).ok_or_else(|| {
                format!(
                    "Your {} trailing stop was not changed: its native callback rate is not known yet, so it could not be put back exactly; try again shortly",
                    order.symbol
                )
            })?)
        } else {
            None
        };
        if self.options.portfolio_margin
            && trailing
                .as_ref()
                .is_some_and(|native| !(0.1..=10.0).contains(&native.rate))
        {
            return Err("Your PM trailing stop was not changed: its original callback rate is outside the supported 0.1%-10% range, so it could not be put back exactly".into());
        }
        // A one-way trailing stop trails a whole position: its replacement and put-back
        // only reduce, even where an older order was placed without reduceOnly.
        let reduce_only = order.reduce_only || (trailing.is_some() && !cx.store.hedged());
        let original = standing(&order, reduce_only);
        let replacement = PlaceOrderOpts {
            amount: amount.unwrap_or(order.amount),
            price: Some(price.unwrap_or(order.price)),
            ..original.clone()
        };
        // A replacement below the value minimum would be refused after the old order is gone.
        let left = (replacement.amount - order.filled).max(0.0);
        let value = left * replacement.price.unwrap_or(0.0);
        let minimum = self
            .trading
            .min_notional
            .get(&order.symbol)
            .copied()
            .unwrap_or(0.0);
        if !order.reduce_only && value > 0.0 && value < minimum {
            return Err(format!(
                "Replacement worth {value} is below the {minimum} minimum; the order is unchanged"
            ));
        }
        let band = (order.kind == OrderType::Limit)
            .then(|| self.band_check(cx, &order, replacement.price))
            .flatten();
        let mut approved = None;
        if let Some(check) = &band
            && !self.is_spot()
        {
            let mark = cx.store.ticker(&order.symbol).map_or(0.0, |t| t.mark);
            if mark.is_finite() && mark > 0.0 {
                if let Some(message) = check.breach(mark, "the mark price") {
                    return Err(message);
                }
                approved = Some((check.band, mark));
            }
        }
        // The replacement carries the price the band approved: re-rounding it after a
        // tick-size refresh could send one the check never saw.
        let replacement = match &band {
            Some(check) => PlaceOrderOpts {
                price: Some(check.price),
                ..replacement
            },
            None => replacement,
        };
        // Validate before canceling; build the final payload after its cumulative fill is known.
        self.plan_place(cx, std::slice::from_ref(&replacement))?;
        let mut job = self.plan_cancel(std::slice::from_ref(&order));
        // Both reads go out together, before the cancel.
        let mut reads = Vec::from_iter(self.list_check(&order));
        // Spot's band moves with a reference only Binance holds: read it before the cancel.
        if let Some(check) = band.filter(|_| self.is_spot()) {
            reads.push(Planned {
                receipts: Vec::new(),
                method: Method::Get,
                path: "/api/v3/referencePrice",
                query: Query::new(),
                call: Call::BandReference(check),
                roles: Vec::new(),
            });
        }
        if !reads.is_empty() {
            job.steps.push_front(reads);
        }
        let step = cx
            .store
            .market(&order.symbol)
            .map_or(1.0, |market| market.precision.amount);
        let target_total = num::adjust(replacement.amount, step);
        job.amendment = Some(Amendment {
            id: id.to_owned(),
            target_total,
            replacement,
            original,
            position_side: self.order_position_side(id),
            trailing,
            band: approved,
        });
        Ok(job)
    }

    /// Binance refuses a limit outside PERCENT_PRICE, and a cancel-replace learns that
    /// only after the original is gone. PM holds it to the mark price; Spot reads its
    /// reference first. No band, market or positive price leaves the amend unchecked.
    fn band_check(
        &self,
        cx: &Cx<'_, Pending>,
        order: &Order,
        price: Option<f64>,
    ) -> Option<BandCheck> {
        let band = *self.trading.price_band.get(&order.symbol)?;
        let tick = cx.store.market(&order.symbol)?.precision.price;
        let price = positive_price(price, tick).ok()?;
        Some(BandCheck {
            symbol: order.symbol.clone(),
            side: order.side,
            price,
            tick,
            band,
            source: BandSource::Reference,
        })
    }

    /// Only USD-M and COIN-M are routed to `PUT order`.
    fn native_modify(&self) -> bool {
        !self.is_spot() && !self.is_options() && !self.options.portfolio_margin
    }

    /// One native modify: Binance keeps the original when the new price or size fails
    /// PRICE_FILTER, PERCENT_PRICE or LOT_SIZE, so a refusal never loses the order.
    fn plan_modify(
        &self,
        cx: &Cx<'_, Pending>,
        order: &Order,
        price: Option<f64>,
        amount: Option<f64>,
    ) -> Result<Job, String> {
        let unchanged = format!("Your {} order was not changed", order.symbol);
        let market = cx
            .store
            .market(&order.symbol)
            .ok_or_else(|| format!("Market {} not found", order.symbol))?;
        // Binance's quantity is the order's whole size, fills included. It cancels a
        // partly filled order modified to a quantity at or below what has filled.
        let quantity = num::adjust(amount.unwrap_or(order.amount), market.precision.amount);
        if !quantity.is_finite() || quantity <= 0.0 || quantity <= order.filled {
            return Err(if order.filled > 0.0 {
                format!(
                    "{unchanged}: its size must exceed the {} already filled",
                    number(order.filled)
                )
            } else {
                format!("{unchanged}: its size must be positive")
            });
        }
        let price = positive_price(Some(price.unwrap_or(order.price)), market.precision.price)
            .map_err(|_| format!("{unchanged}: its price must be positive"))?;
        let target = self.cancel_target(order);
        let native = target
            .native
            .ok_or_else(|| format!("{unchanged}: its Binance order id is not known"))?;
        let mut query = Query::new()
            .str("symbol", &order.symbol)
            .str("orderId", &native.to_string())
            .str("side", side_text(order.side))
            .str("quantity", &number(quantity))
            .str("price", &number(price));
        // USD-M skips the notional minimum for a reduce-only order only when asked;
        // COIN-M documents no such parameter, and hedge mode refuses it, as at placement.
        if order.reduce_only && !self.is_inverse() && !cx.store.hedged() {
            query = query.str("reduceOnly", "true");
        }
        let post_only = order.time_in_force == Some(TimeInForce::PostOnly);
        let mut job = single(
            Method::Put,
            self.paths.order,
            query,
            Call::Modify {
                target: target.clone(),
                post_only,
            },
        );
        // Binance cancels a GTX order whose modified price would execute, so the
        // modify waits for a live quote that shows it would rest.
        if post_only {
            job.steps.push_front(vec![Planned {
                receipts: Vec::new(),
                method: Method::Get,
                path: "",
                query: Query::new(),
                call: Call::BookQuote(QuoteCheck {
                    symbol: order.symbol.clone(),
                    side: order.side,
                    price,
                }),
                roles: Vec::new(),
            }]);
        }
        job.modifying = Some(ModifyIntent {
            target,
            post_only,
            price,
            quantity,
            epoch: self.trading.mutation_epoch,
        });
        Ok(job)
    }

    /// The native rate and activation price the last open-orders snapshot listed.
    fn native_trailing(&self, id: &str) -> Option<NativeTrailing> {
        self.account
            .trailing
            .get(id)
            .or_else(|| self.account.regular_trailing.get(id))
            .cloned()
    }

    fn plan_leverage(
        &self,
        cx: &Cx<'_, Pending>,
        symbol: String,
        input: f64,
    ) -> Result<Job, String> {
        let market = cx
            .store
            .market(&symbol)
            .ok_or_else(|| format!("Market {symbol} not found"))?;
        if self.account.leverage_brackets_unread {
            return Err("Binance leverage limits have not loaded yet; try again shortly".into());
        }
        let leverage = input
            .max(market.limits.leverage.min)
            .min(market.limits.leverage.max);
        if cx.store.setting(&symbol).map(|s| s.leverage) == Some(leverage) {
            return Ok(Job::default());
        }
        let query = Query::new()
            .str("symbol", &symbol)
            .str("leverage", &number(leverage));
        Ok(single(
            Method::Post,
            self.paths.leverage,
            query,
            Call::Leverage { symbol, leverage },
        ))
    }

    /// `BOTH` in one-way mode; in hedge mode the side of the position the order
    /// opens, or for reducing orders the side it closes.
    fn position_side(
        &self,
        cx: &Cx<'_, Pending>,
        side: OrderSide,
        kind: OrderType,
        reduce: bool,
    ) -> &'static str {
        if !cx.store.hedged() {
            return "BOTH";
        }
        if let Some(position_side) = self.trading.amended_position_side {
            return position_side;
        }
        // A conditional may open; only its reduce flag closes.
        let closes = (is_algo(kind) && kind != OrderType::Conditional) || reduce;
        match (side, closes) {
            (OrderSide::Buy, false) | (OrderSide::Sell, true) => "LONG",
            (OrderSide::Sell, false) | (OrderSide::Buy, true) => "SHORT",
        }
    }

    /// Payloads for one order: regular orders (split above the market's max
    /// size) and algo orders (the order itself if a stop, plus attached TP/SL).
    /// USD-M refuses conditionals on the order endpoint (-4120). STOP fires as the price
    /// moves toward the trigger on the order's side, TAKE_PROFIT the other way.
    fn format_conditional(
        &self,
        cx: &Cx<'_, Pending>,
        opts: &PlaceOrderOpts,
    ) -> Result<Params, String> {
        let market = cx
            .store
            .market(&opts.symbol)
            .ok_or_else(|| format!("Market {} not found", opts.symbol))?;
        let trigger = opts
            .trigger_price
            .filter(|trigger| *trigger > 0.0)
            .map(|trigger| num::adjust(trigger, market.precision.price))
            .ok_or_else(|| format!("Trigger price is required for {} conditionals", opts.symbol))?;
        let ticker = cx
            .store
            .ticker(&opts.symbol)
            .ok_or_else(|| format!("Ticker {} not found", opts.symbol))?;
        let reference = if working_type(opts) == "MARK_PRICE" {
            ticker.mark
        } else {
            ticker.last
        };
        let stop = match opts.side {
            OrderSide::Buy => trigger >= reference,
            OrderSide::Sell => trigger <= reference,
        };
        let limit = opts
            .price
            .filter(|price| *price > 0.0)
            .map(|price| num::adjust(price, market.precision.price));
        let amount = num::adjust(opts.amount, market.precision.amount);
        if amount <= 0.0 {
            return Err("Binance conditional orders require a positive quantity".into());
        }
        let mut params = Params::default();
        params.set("algoType", "CONDITIONAL");
        params.set("symbol", opts.symbol.clone());
        params.set(
            "positionSide",
            self.position_side(cx, opts.side, opts.kind, opts.reduce_only == Some(true)),
        );
        params.set("side", side_text(opts.side));
        params.set(
            "type",
            match (stop, limit.is_some()) {
                (true, false) => "STOP_MARKET",
                (true, true) => "STOP",
                (false, false) => "TAKE_PROFIT_MARKET",
                (false, true) => "TAKE_PROFIT",
            },
        );
        params.set("quantity", number(amount));
        params.set("triggerPrice", number(trigger));
        if let Some(limit) = limit {
            params.set("price", number(limit));
            let tif = opts.time_in_force.unwrap_or(TimeInForce::GoodTillCancel);
            params.set("timeInForce", tif_text(tif));
        }
        if !cx.store.hedged() && opts.reduce_only == Some(true) {
            params.set("reduceOnly", "true");
        }
        params.set("workingType", working_type(opts));
        params.set("clientAlgoId", self.generated_id(cx)?);
        Ok(params)
    }

    fn format_order(
        &self,
        cx: &Cx<'_, Pending>,
        opts: &PlaceOrderOpts,
    ) -> Result<(Vec<Params>, Vec<Params>), String> {
        let market = cx
            .store
            .market(&opts.symbol)
            .ok_or_else(|| format!("Market {} not found", opts.symbol))?;
        // AGT-115: these return before the leg loop below, so attached legs would be
        // dropped; refuse instead. Stop-type entries do place their legs after the entry.
        if matches!(
            opts.kind,
            OrderType::TrailingStopLoss | OrderType::Conditional
        ) && opts.stop_entry_with_attached_legs()
        {
            return Err(safe_cex_engine::model::stop_entry_legs_refusal("Binance"));
        }
        if opts.kind == OrderType::TrailingStopLoss {
            return Ok((Vec::new(), vec![self.format_trailing(cx, opts)?]));
        }
        if opts.kind == OrderType::Conditional {
            return Ok((Vec::new(), vec![self.format_conditional(cx, opts)?]));
        }
        let mut regular = Vec::new();
        let mut algo = Vec::new();
        let p_price = market.precision.price;
        let p_amount = market.precision.amount;
        let amount = num::adjust(opts.amount, p_amount);
        let price = opts
            .price
            .filter(|p| *p != 0.0 && opts.kind != OrderType::Market)
            .map(|p| num::adjust(p, p_price));
        let hedged = cx.store.hedged();
        let reduce_only = !hedged && opts.reduce_only == Some(true);
        let stop_or_tp = matches!(opts.kind, OrderType::StopLoss | OrderType::TakeProfit);
        let opposite = match opts.side {
            OrderSide::Buy => PositionSide::Short,
            OrderSide::Sell => PositionSide::Long,
        };
        let has_position = cx
            .store
            .positions()
            .iter()
            .any(|p| p.symbol == opts.symbol && p.side == opposite && p.contracts.abs() > 0.0);
        let wants_close = stop_or_tp
            && (amount == 0.0 || (!self.options.portfolio_margin && opts.close == Some(true)));
        let use_close = wants_close && has_position;
        let position_side =
            self.position_side(cx, opts.side, opts.kind, opts.reduce_only == Some(true));

        if stop_or_tp {
            if wants_close && !has_position && amount == 0.0 {
                return Err(
                    "Cannot place full stop order without existing position or specified amount"
                        .into(),
                );
            }
            let mut params = Params::default();
            params.set("algoType", "CONDITIONAL");
            params.set("symbol", opts.symbol.clone());
            params.set("positionSide", position_side);
            params.set("side", side_text(opts.side));
            params.set("type", type_text(opts.kind));
            if !use_close && amount != 0.0 {
                params.set("quantity", number(amount));
            }
            if let Some(price) = price {
                params.set("triggerPrice", number(price));
            }
            if use_close {
                params.set("closePosition", "true");
            } else if reduce_only {
                params.set("reduceOnly", "true");
            }
            params.set("workingType", working_type(opts));
            params.set("clientAlgoId", self.generated_id(cx)?);
            algo.push(params);
        } else {
            let mut params = Params::default();
            params.set("symbol", opts.symbol.clone());
            params.set("positionSide", position_side);
            params.set("side", side_text(opts.side));
            params.set("type", type_text(opts.kind));
            let quantity_at = params.0.len();
            if amount != 0.0 {
                params.set("quantity", number(amount));
            }
            if let Some(price) = price {
                params.set("price", number(price));
            }
            if opts.kind == OrderType::Limit {
                let tif = opts.time_in_force.unwrap_or(TimeInForce::GoodTillCancel);
                params.set("timeInForce", tif_text(tif));
            }
            if reduce_only {
                params.set("reduceOnly", "true");
            }
            if amount <= 0.0 {
                return Err("Binance order quantity rounds to zero".into());
            }
            if opts.kind == OrderType::Limit && price.is_none_or(|p| p <= 0.0) {
                return Err("Binance order price rounds to zero".into());
            }
            let payloads = sized_payloads_at(
                &params,
                quantity_at,
                amount,
                market.limits.amount.max,
                p_amount,
            )?;
            if opts.client_order_id.is_some() && payloads.len() > 1 {
                return Err(format!(
                    "Client order ID needs a single order; {} exceeds the maximum size",
                    opts.amount
                ));
            }
            for mut payload in payloads {
                let id = self.client_id(cx, &opts.client_order_id)?;
                payload.set("newClientOrderId", id);
                regular.push(payload);
            }
        }

        // Attached brackets: the position does not exist yet, so quantity +
        // reduceOnly rather than closePosition (reduceOnly is refused in hedge mode).
        let close_side = match opts.side {
            OrderSide::Buy => OrderSide::Sell,
            OrderSide::Sell => OrderSide::Buy,
        };
        for (kind, trigger) in [
            (OrderType::StopLoss, opts.stop_loss),
            (OrderType::TakeProfit, opts.take_profit),
        ] {
            let Some(trigger) = trigger.filter(|t| *t != 0.0) else {
                continue;
            };
            let mut params = Params::default();
            params.set("algoType", "CONDITIONAL");
            params.set("symbol", opts.symbol.clone());
            params.set(
                "positionSide",
                self.position_side(cx, close_side, kind, true),
            );
            params.set("side", side_text(close_side));
            params.set("type", type_text(kind));
            params.set("triggerPrice", number(num::adjust(trigger, p_price)));
            if amount != 0.0 {
                params.set("quantity", number(amount));
            }
            if !hedged {
                params.set("reduceOnly", "true");
            }
            let bracket = PlaceOrderOpts {
                kind,
                ..opts.clone()
            };
            params.set("workingType", working_type(&bracket));
            params.set("clientAlgoId", self.generated_id(cx)?);
            params.1 = Some(LegRole::of_kind(kind));
            algo.push(params);
        }
        Ok((regular, algo))
    }

    /// Trailing stops trail the whole position by the distance from last price.
    fn format_trailing(
        &self,
        cx: &Cx<'_, Pending>,
        opts: &PlaceOrderOpts,
    ) -> Result<Params, String> {
        let market = cx
            .store
            .market(&opts.symbol)
            .ok_or_else(|| format!("Market {} not found", opts.symbol))?;
        let ticker = cx
            .store
            .ticker(&opts.symbol)
            .ok_or_else(|| format!("Ticker {} not found", opts.symbol))?;
        let side = match opts.side {
            OrderSide::Buy => PositionSide::Short,
            OrderSide::Sell => PositionSide::Long,
        };
        let position = cx
            .store
            .positions()
            .iter()
            .find(|p| p.symbol == opts.symbol && p.side == side)
            .ok_or_else(|| format!("Position {} and side {side:?} not found", opts.symbol))?;
        let target = opts.price.unwrap_or(0.0);
        let distance = num::adjust(
            ticker.last.max(target) - ticker.last.min(target),
            market.precision.price,
        );
        let restored = self.trading.restoring_trailing.clone();
        let rate = match &restored {
            Some(native) => native.rate,
            None => {
                let rate = (distance * 100.0 / ticker.last * 10.0).round() / 10.0;
                trailing_rate_in_range(
                    distance,
                    rate,
                    if self.options.portfolio_margin {
                        10.0
                    } else {
                        20.0
                    },
                )?;
                rate
            }
        };
        let mut params = Params::default();
        params.set("algoType", "CONDITIONAL");
        params.set("symbol", opts.symbol.clone());
        params.set(
            "positionSide",
            self.position_side(cx, opts.side, opts.kind, opts.reduce_only == Some(true)),
        );
        params.set("side", side_text(opts.side));
        params.set("type", type_text(OrderType::TrailingStopLoss));
        params.set("quantity", number(position.contracts));
        params.set("callbackRate", number(rate));
        if let Some(activate) = restored.and_then(|native| native.activate_price) {
            params.set("activatePrice", activate);
        }
        // A one-way trailing stop without reduceOnly could reverse the position it trails:
        // it reduces unless the caller explicitly says otherwise.
        if opts.reduce_only != Some(false) && !cx.store.hedged() {
            params.set("reduceOnly", "true");
        }
        params.set("priceProtect", "TRUE");
        params.set("clientAlgoId", self.generated_id(cx)?);
        Ok(params)
    }
}

/// Since the CM-UM integration the order endpoints refuse stop types: "Order type not
/// supported for this endpoint. Please use the Algo Order API endpoints instead."
const ALGO_ONLY_TYPE: i64 = -4120;

/// The user's words for a native refusal. A reduce-only refusal reads as the
/// engine's one text on every venue; Binance's own words stay the venue message.
fn refusal_text(code: i64, message: &str) -> String {
    if code == REDUCE_ONLY_REJECT {
        safe_cex_engine::error::REDUCE_ONLY_REFUSED.into()
    } else {
        message.to_owned()
    }
}

fn algo_only_refusal(code: i64, message: String) -> String {
    if code != ALGO_ONLY_TYPE {
        return message;
    }
    format!(
        "Binance no longer accepts this stop type on its regular order endpoint, so nothing was placed: {message}"
    )
}

/// A trailing distance as Binance's callbackRate must sit in its documented range
/// (USD-M 0.1-20, COIN-M 0.1-10, portfolio margin conservatively 0.1-10): never clamped, which would
/// trail at a distance the user did not choose.
fn trailing_rate_in_range(distance: f64, rate: f64, max: f64) -> Result<(), String> {
    if rate.is_finite() && (0.1..=max).contains(&rate) {
        return Ok(());
    }
    Err(format!(
        "A trailing stop {distance} ({rate}%) from the last price is outside Binance's 0.1%-{max}% callback range; the order was not changed"
    ))
}

/// Binance native codes and documented statuses
/// (developers.binance.com/docs/derivatives/usds-margined-futures/error-code).
pub(crate) const BINANCE: CodeTable = CodeTable {
    rows: &[
        Row {
            key: Key::Int(-1000),
            verdict: Verdict::Unknown(None),
            only: None,
        },
        Row {
            key: Key::Int(-1007),
            verdict: Verdict::Unknown(Some(ErrorKind::Timeout)),
            only: None,
        },
        Row {
            key: Key::Int(-1001),
            verdict: Verdict::Unknown(Some(ErrorKind::VenueUnavailable)),
            only: None,
        },
        Row {
            key: Key::Int(-1006),
            verdict: Verdict::Unknown(Some(ErrorKind::VenueUnavailable)),
            only: None,
        },
        Row {
            key: Key::Int(-1008),
            verdict: Verdict::Refused(ErrorKind::VenueUnavailable),
            only: None,
        },
        Row {
            key: Key::Int(-1003),
            verdict: Verdict::Refused(ErrorKind::RateLimited),
            only: None,
        },
        Row {
            key: Key::Int(-1015),
            verdict: Verdict::Refused(ErrorKind::RateLimited),
            only: None,
        },
        // A rejected signature executed nothing: re-sign and send once more.
        Row {
            key: Key::Int(-1022),
            verdict: Verdict::RefusedResend(ErrorKind::AuthInvalid),
            only: None,
        },
        Row {
            key: Key::Int(-2008),
            verdict: Verdict::Refused(ErrorKind::AuthInvalid),
            only: None,
        },
        Row {
            key: Key::Int(-2014),
            verdict: Verdict::Refused(ErrorKind::AuthInvalid),
            only: None,
        },
        Row {
            key: Key::Int(-2015),
            verdict: Verdict::Refused(ErrorKind::AuthInvalid),
            only: None,
        },
        // INACTIVE_ACCOUNT: the futures account is not activated. A read refused
        // with it ends the start instead of polling the same refusal forever.
        Row {
            key: Key::Int(-4109),
            verdict: Verdict::Refused(ErrorKind::AuthPermission),
            only: None,
        },
        Row {
            key: Key::Int(-1002),
            verdict: Verdict::Refused(ErrorKind::AuthPermission),
            only: None,
        },
        // BALANCE_NOT_SUFFICIENT, MARGIN_NOT_SUFFICIEN, and MIN_LEVERAGE_RATIO
        // ("Leverage is smaller than permitted: insufficient margin balance.").
        Row {
            key: Key::Int(-2018),
            verdict: Verdict::Refused(ErrorKind::InsufficientBalance),
            only: None,
        },
        Row {
            key: Key::Int(-2019),
            verdict: Verdict::Refused(ErrorKind::InsufficientBalance),
            only: None,
        },
        Row {
            key: Key::Int(-2028),
            verdict: Verdict::Refused(ErrorKind::InsufficientBalance),
            only: None,
        },
        // Order rules the order itself broke: UNABLE_TO_FILL and
        // ORDER_WOULD_IMMEDIATELY_TRIGGER.
        Row {
            key: Key::Range(-2021, -2020),
            verdict: Verdict::Refused(ErrorKind::InvalidInput),
            only: None,
        },
        // REDUCE_ONLY_REJECT is the account's state, not the order's input: the
        // engine's one reduce-only refusal (`VenueError::reduce_only_refused`).
        Row {
            key: Key::Int(REDUCE_ONLY_REJECT),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        // Refused before execution over the closing orders already resting. The one resend it
        // permits is only used once those are cancelled, for a close of the whole position.
        Row {
            key: Key::Int(REDUCE_ONLY_CONFLICT),
            verdict: Verdict::RefusedResend(ErrorKind::Rejected),
            only: Some(Intent::Place),
        },
        // -5022 GTX_ORDER_REJECT: post-only placement would take liquidity.
        // https://developers.binance.com/docs/derivatives/usds-margined-futures/error-code
        Row {
            key: Key::Int(POST_ONLY_REJECTED),
            verdict: Verdict::RefusedCause(safe_cex_engine::ErrorCause::PostOnlyWouldTake),
            only: Some(Intent::Place),
        },
        // FOK_ORDER_REJECT and GTX_ORDER_REJECT (post-only): the book was against
        // the order this time, so a re-priced order may rest; a chaser retries them.
        Row {
            key: Key::Range(-5022, -5021),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Range(-1199, -1100),
            verdict: Verdict::Refused(ErrorKind::InvalidInput),
            only: None,
        },
        Row {
            key: Key::Int(ALGO_ONLY_TYPE),
            verdict: Verdict::Refused(ErrorKind::Unsupported),
            only: None,
        },
        Row {
            key: Key::Range(-4999, -4000),
            verdict: Verdict::Refused(ErrorKind::InvalidInput),
            only: None,
        },
    ],
    // Non-negative codes are success envelopes, never failure evidence.
    success: &[Key::Range(0, i64::MAX)],
    // Every other documented code is a pre-execution refusal.
    unlisted: Verdict::Refused(ErrorKind::Rejected),
    // "4XX return codes are used for malformed requests"; 418 is an IP auto-ban
    // and 429 a rate limit. 403 is the WAF, but a bare edge 403 may be another
    // block, so it is a plain refusal. 409 (partial cancel-replace) is not one.
    status: &[
        (400, Verdict::Refused(ErrorKind::InvalidInput)),
        (401, Verdict::Refused(ErrorKind::AuthInvalid)),
        (403, Verdict::Refused(ErrorKind::Rejected)),
        (418, Verdict::Refused(ErrorKind::RateLimited)),
        (429, Verdict::Refused(ErrorKind::RateLimited)),
    ],
};

/// Whether a native batch-item code leaves its write unproven. Code 0 is a
/// missing item code, which proves nothing.
fn item_unknown(code: i64) -> bool {
    let native = Native {
        code: NativeCode::Int(code),
        message: "",
    };
    let verdict = BINANCE.verdict(&native, Intent::Place);
    code == 0
        || matches!(verdict, Verdict::Unknown(_))
        || verdict.kind() == Some(ErrorKind::RateLimited)
}

#[cfg(test)]
#[test]
fn binance_code_table_satisfies_the_engine_invariants() {
    safe_cex_engine::classify::assert_table(&BINANCE);
}

/// Binance cancelled a post-only order whose modified price would have executed. The
/// cancel is a loss: no `PostOnlyWouldTake` cause, no TEAL-209 suffix, and the outcome
/// stays the engine's, which journals the modify as accepted with that effect.
fn post_only_cancelled(symbol: &str) -> VenueError {
    VenueError {
        presents: true,
        ..VenueError::new(format!(
            "Your {symbol} post-only order was cancelled: its new price would have filled immediately"
        ))
    }
    .kind(ErrorKind::Rejected)
}

/// Refused before any request was sent.
fn not_sent(message: impl Into<String>) -> VenueError {
    VenueError::new(message).outcome(Outcome::NotSent)
}

fn single(method: Method, path: &'static str, query: Query, call: Call) -> Job {
    Job {
        steps: VecDeque::from([vec![Planned {
            receipts: Vec::new(),
            method,
            path,
            query,
            call,
            roles: Vec::new(),
        }]]),
        ..Job::default()
    }
}

fn with_quantity(params: &Params, at: usize, quantity: f64) -> Params {
    let mut out = params.clone();
    match out.0.get_mut(at) {
        Some((name, value)) if *name == "quantity" => *value = number(quantity),
        _ => out.0.insert(at, ("quantity", number(quantity))),
    }
    out
}

/// The placement that would put `order` back as it rests.
fn standing(order: &Order, reduce_only: bool) -> PlaceOrderOpts {
    PlaceOrderOpts {
        symbol: order.symbol.clone(),
        kind: order.kind,
        side: order.side,
        amount: order.amount,
        price: Some(order.price),
        trigger_price: None,
        stop_loss: None,
        take_profit: None,
        reduce_only: Some(reduce_only),
        time_in_force: order.time_in_force,
        trigger_type: None,
        tp_trigger_type: (order.kind == OrderType::TakeProfit)
            .then_some(order.trigger_type)
            .flatten(),
        sl_trigger_type: (order.kind == OrderType::StopLoss)
            .then_some(order.trigger_type)
            .flatten(),
        client_order_id: None,
        max_slippage_pct: None,
        bybit_bbo: None,
        bybit_slippage_tolerance_ticks: None,
        implied_volatility: None,
        close: Some(order.close.unwrap_or(false)),
        stp_mode: None,
        attached_stop_scope: None,
        replaces_order_id: None,
    }
}

/// TPs trigger on last price unless asked for mark; SLs on mark unless asked for last.
fn working_type(opts: &PlaceOrderOpts) -> &'static str {
    match opts.kind {
        OrderType::TakeProfit => match opts.tp_trigger_type.or(opts.trigger_type) {
            Some(StopTriggerType::MarkPrice) => "MARK_PRICE",
            _ => "CONTRACT_PRICE",
        },
        _ => match opts.sl_trigger_type.or(opts.trigger_type) {
            Some(StopTriggerType::LastPrice) => "CONTRACT_PRICE",
            _ => "MARK_PRICE",
        },
    }
}

/// A caller's client order ID is honored verbatim on exactly one plain order,
/// or the whole batch is refused before anything is sent.
fn check_client_order_ids(orders: &[PlaceOrderOpts]) -> Result<(), String> {
    let mut seen = Vec::new();
    for opts in orders {
        let Some(id) = opts.client_order_id.as_deref() else {
            continue;
        };
        let plain = matches!(opts.kind, OrderType::Limit | OrderType::Market)
            && opts.trigger_price.is_none()
            && opts.stop_loss.is_none()
            && opts.take_profit.is_none();
        if !plain {
            return Err(format!(
                "Client order ID {id} can only be used on a plain limit or market order"
            ));
        }
        if !valid_client_order_id(id) {
            return Err(format!(
                "Client order ID {id} is not valid for Binance (1-36 of A-Z a-z 0-9 . : / _ -)"
            ));
        }
        if seen.contains(&id) {
            return Err(format!("Client order ID {id} is used twice in one batch"));
        }
        seen.push(id);
    }
    Ok(())
}

fn positive_price(value: Option<f64>, precision: f64) -> Result<f64, String> {
    let price = value.map(|v| num::adjust(v, precision)).unwrap_or(0.0);
    if !price.is_finite() || price <= 0.0 {
        return Err("Binance price/trigger must be finite and positive after rounding".into());
    }
    Ok(price)
}

/// A COIN-M stop as the algo endpoint names its fields.
/// Writes into each linked entry and its legs how many writes can follow the
/// entry's batch up to its last leg, so any client can bound how long a leg
/// Binance hasn't seen may still be in flight. A placement too long to count is
/// refused before any write, so no bracket loses its link silently.
fn seal_bracket_links(
    link: Layout,
    regular: &mut [Params],
    algo: &mut [Params],
    cancels: &[usize],
    lot_size: usize,
) -> Result<(), String> {
    let batches = regular.len().div_ceil(lot_size);
    for (row, entry) in regular.iter_mut().enumerate() {
        let Some(mut id) = entry
            .get("newClientOrderId")
            .filter(|id| id.len() == link.len && link.unsealed(id))
        else {
            continue;
        };
        let stem = id[..link.len - 1].to_owned();
        let leg_of = |params: &Params| {
            params
                .get("clientAlgoId")
                .is_some_and(|leg| leg.len() == link.len && leg.starts_with(&stem))
        };
        let writes = algo
            .iter()
            .rposition(leg_of)
            .map(|last| {
                // A replaced stop's cancel is a write too, sent just before its replacement.
                let cancelled = cancels.iter().filter(|at| **at <= last).count();
                batches - row / lot_size + last + cancelled
            })
            .ok_or(TOO_MANY_BRACKETS)?;
        link.seal(&mut id, writes).ok_or(TOO_MANY_BRACKETS)?;
        for leg in algo.iter_mut().filter(|leg| leg_of(leg)) {
            let mut leg_id = leg.get("clientAlgoId").expect("matched leg");
            link.seal(&mut leg_id, writes).ok_or(TOO_MANY_BRACKETS)?;
            leg.replace("clientAlgoId", leg_id);
        }
        entry.replace("newClientOrderId", id);
    }
    Ok(())
}

fn coin_algo_params(params: Params) -> Params {
    let mut out = Params::default();
    out.set("algoType", "CONDITIONAL");
    for (name, value) in params.0 {
        match name {
            "stopPrice" => out.set("triggerPrice", value),
            "activationPrice" => out.set("activatePrice", value),
            "newClientOrderId" => out.set("clientAlgoId", value),
            _ => out.set(name, value),
        }
    }
    out
}

fn sized_payloads(params: Params, amount: f64, max: f64, step: f64) -> Result<Vec<Params>, String> {
    let at = params.0.len();
    sized_payloads_at(&params, at, amount, max, step)
}

fn sized_payloads_at(
    params: &Params,
    at: usize,
    amount: f64,
    max: f64,
    step: f64,
) -> Result<Vec<Params>, String> {
    let max = if max.is_finite() && max > 0.0 {
        max
    } else {
        amount
    };
    if !max.is_finite() || max <= 0.0 {
        return Err("Binance quantity limit must permit a positive lot".into());
    }
    let lots = num::split_lots(amount, max, 0.0, step, 10_000)
        .ok_or("Binance order requires too many native lots")?;
    let out = lots
        .into_iter()
        .map(|quantity| with_quantity(params, at, quantity))
        .collect();
    Ok(out)
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct CancelAck {
    #[serde(deserialize_with = "crate::options::native_id")]
    order_id: u64,
    symbol: String,
    status: String,
    #[serde(alias = "quantity")]
    orig_qty: String,
    executed_qty: String,
    #[serde(default)]
    client_order_id: Option<String>,
    #[serde(default)]
    orig_client_order_id: Option<String>,
    /// Spot only: the order list it is in, or -1.
    #[serde(default)]
    order_list_id: Option<i64>,
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum CancelCode {
    Number(u16),
    Text(String),
}

impl CancelCode {
    fn success(&self) -> bool {
        match self {
            Self::Number(code) => *code == 200,
            Self::Text(code) => code == "200",
        }
    }
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum CancelRow {
    Order(CancelAck),
    Error { code: i64, msg: String },
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum SpotCancelReply {
    Order(CancelAck),
    List(CancelList),
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct CancelList {
    order_list_id: u64,
    symbol: String,
    list_status_type: String,
    list_order_status: String,
    orders: Vec<CancelListMember>,
    order_reports: Vec<CancelAck>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct CancelListMember {
    symbol: String,
    order_id: u64,
    client_order_id: String,
}

/// A cancelled list's reports, once every member has its own.
fn list_reports(list: CancelList, symbol: &str) -> Result<Vec<CancelAck>, ()> {
    let _ = list.order_list_id;
    if list.symbol != symbol
        || list.list_status_type != "ALL_DONE"
        || list.list_order_status != "ALL_DONE"
        || list.orders.is_empty()
        || list.orders.len() != list.order_reports.len()
    {
        return Err(());
    }
    let mut members = std::collections::HashSet::new();
    for member in &list.orders {
        if member.symbol != symbol
            || !members.insert(member.order_id)
            || !list.order_reports.iter().any(|ack| {
                ack.order_id == member.order_id
                    && (ack.orig_client_order_id.as_deref()
                        == Some(member.client_order_id.as_str())
                        || ack.client_order_id.as_deref() == Some(member.client_order_id.as_str()))
            })
        {
            return Err(());
        }
    }
    Ok(list.order_reports)
}

fn spot_cancel_rows(body: &str, symbol: &str) -> Result<Vec<CancelAck>, ()> {
    let rows = serde_json::from_str::<Vec<SpotCancelReply>>(body).map_err(|_| ())?;
    let mut flat = Vec::new();
    for row in rows {
        match row {
            SpotCancelReply::Order(ack) => flat.push(ack),
            SpotCancelReply::List(list) => {
                flat.extend(list_reports(list, symbol)?);
            }
        }
    }
    Ok(flat)
}

fn cancel_quantities(ack: &CancelAck) -> Option<(f64, f64)> {
    let amount = ack.orig_qty.parse::<f64>().ok()?;
    let filled = ack.executed_qty.parse::<f64>().ok()?;
    (amount.is_finite() && filled.is_finite() && amount >= 0.0 && filled >= 0.0 && filled <= amount)
        .then_some((amount, filled))
}

fn canceled_status(status: &str) -> bool {
    matches!(
        status,
        "CANCELED" | "CANCELLED" | "FILLED" | "EXPIRED" | "EXPIRED_IN_MATCH"
    )
}

fn mark_canceled_preserving_closed(cx: &mut Cx<'_, Pending>, ids: &[String]) {
    mark_ended_preserving_closed(cx, ids, OrderStatus::Canceled);
}

fn mark_ended_preserving_closed(cx: &mut Cx<'_, Pending>, ids: &[String], status: OrderStatus) {
    for id in ids {
        match cx.store.order(id) {
            Some(order) if order.status != OrderStatus::Closed => {
                cx.store.set_order_status(id, status);
            }
            Some(_) => {}
            // A lost row has no row to end: the venue's answer ends its kept copy.
            None => cx.store.forget_lost_orders(&[id.as_str()]),
        }
    }
}

impl BinanceFutures {
    fn mark_canceled(&mut self, cx: &mut Cx<'_, Pending>, ids: &[String]) {
        for id in ids {
            if let Some(order) = cx.store.order(id) {
                let symbol = order.symbol.clone();
                let filled = order.filled;
                let native_regular = !self.order_uses_strategy(order);
                let closed = order.status == OrderStatus::Closed;
                if !native_regular {
                    self.observe_strategy_terminal(cx, &symbol, id);
                } else {
                    let native = if self.is_spot() || self.options.portfolio_margin {
                        self.spot_native_order_id(&symbol, id)
                    } else {
                        id.parse().ok()
                    };
                    if let Some(native) = native {
                        if closed {
                            self.observe_native_terminal(cx, &symbol, native, filled);
                        } else {
                            self.observe_unquantified_cancel(cx, &symbol, native, filled);
                        }
                    }
                }
            }
        }
        mark_canceled_preserving_closed(cx, ids);
        self.fence_order_snapshots(cx);
    }

    fn cancel_target_is_current(
        &self,
        cx: &Cx<'_, Pending>,
        target: &CancelTarget,
        strategy: bool,
    ) -> bool {
        let Some(native) = target.native else {
            return false;
        };
        if self.options.portfolio_margin
            && let Some(current) = self.pm_owner_matches(
                &target.symbol,
                &target.id,
                if strategy {
                    PmOrderSource::Strategy(native)
                } else {
                    PmOrderSource::Regular(native)
                },
            )
        {
            return current && !self.client_order_row_is_foreign(cx, &target.symbol, &target.id);
        }
        let current = if self.options.portfolio_margin && strategy {
            self.pm_strategy_native_order_id(&target.symbol, &target.id)
        } else if self.is_spot() || self.options.portfolio_margin {
            self.spot_native_order_id(&target.symbol, &target.id)
        } else {
            target.id.parse().ok()
        };
        target.native.is_some()
            && current == target.native
            && !self.client_order_row_is_foreign(cx, &target.symbol, &target.id)
            && cx.store.order(&target.id).is_none_or(|order| {
                let algo = if self.is_inverse() {
                    native_algo(order)
                } else {
                    !self.is_spot() && is_algo(order.kind)
                };
                algo == strategy
            })
    }

    fn observe_captured_cancel(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        target: &CancelTarget,
        strategy: bool,
        current: bool,
    ) {
        let Some(native) = target.native else { return };
        if strategy {
            if self.options.portfolio_margin {
                self.observe_native_strategy_terminal(cx, &target.symbol, native);
            } else {
                self.observe_strategy_terminal(cx, &target.symbol, &target.id);
            }
        } else {
            let order = current.then(|| cx.store.order(&target.id)).flatten();
            let filled = self
                .known_native_filled(&target.symbol, native)
                .max(order.map_or(0.0, |order| order.filled));
            if order.is_some_and(|order| order.status == OrderStatus::Closed) {
                self.observe_native_terminal(cx, &target.symbol, native, filled);
            } else {
                self.observe_unquantified_cancel(cx, &target.symbol, native, filled);
            }
        }
    }

    fn note_unknown_cancel_proof(&mut self, cx: &mut Cx<'_, Pending>, proof: &CancelProof) {
        let (targets, strategy) = match proof {
            CancelProof::One(target) => (std::slice::from_ref(target), false),
            CancelProof::Algo(target) | CancelProof::Strategy(target) => {
                (std::slice::from_ref(target), true)
            }
            CancelProof::Batch(targets)
            | CancelProof::CoinAll(targets)
            | CancelProof::SpotAll { targets, .. } => (targets.as_slice(), false),
            CancelProof::SymbolAll { targets, strategy } => (targets.as_slice(), *strategy),
        };
        self.note_unknown_cancel_targets(cx, targets, strategy);
    }

    fn note_unknown_cancel_targets(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        targets: &[CancelTarget],
        strategy: bool,
    ) {
        let rows: Vec<_> = targets
            .iter()
            .filter_map(|target| {
                target
                    .native
                    .map(|native| (target.id.clone(), target.symbol.clone(), native, strategy))
            })
            .collect();
        self.note_unknown_cancels(cx, rows);
    }

    fn mark_captured_canceled(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        targets: &[CancelTarget],
        strategy: bool,
    ) {
        self.mark_captured_ended(cx, targets, strategy, OrderStatus::Canceled);
    }

    fn mark_captured_ended(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        targets: &[CancelTarget],
        strategy: bool,
        status: OrderStatus,
    ) {
        let mut unchanged = Vec::new();
        for target in targets {
            let current = self.cancel_target_is_current(cx, target, strategy);
            self.observe_captured_cancel(cx, target, strategy, current);
            if current {
                unchanged.push(target.id.clone());
            }
        }
        mark_ended_preserving_closed(cx, &unchanged, status);
        self.fence_order_snapshots(cx);
    }

    fn cancel_target(&self, order: &Order) -> CancelTarget {
        CancelTarget {
            id: order.id.clone(),
            symbol: order.symbol.clone(),
            native: if self.options.portfolio_margin && self.order_uses_strategy(order) {
                self.pm_strategy_native_order_id(&order.symbol, &order.id)
            } else if self.is_spot() || self.options.portfolio_margin {
                self.spot_native_order_id(&order.symbol, &order.id)
            } else {
                order.id.parse().ok()
            },
        }
    }

    fn valid_cancel_ack(&self, target: &CancelTarget, ack: &CancelAck) -> bool {
        ack.order_id > 0
            && ack.symbol == target.symbol
            && target.native.is_none_or(|native| native == ack.order_id)
            && (!(self.is_spot() || self.options.portfolio_margin)
                || ack.orig_client_order_id.as_deref() == Some(target.id.as_str())
                || ack.client_order_id.as_deref() == Some(target.id.as_str()))
            && canceled_status(&ack.status)
            && cancel_quantities(ack).is_some()
    }

    fn apply_cancel_ack(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        target: &CancelTarget,
        ack: &CancelAck,
    ) -> bool {
        let (amount, filled) = cancel_quantities(ack).expect("validated cancellation quantities");
        self.report_answer(cx.store, ack);
        let now = cx.now;
        let inverse = self.is_inverse();
        let mut final_filled = filled.max(self.known_native_filled(&ack.symbol, ack.order_id));
        let current = self.cancel_target_is_current(cx, target, false);
        if current {
            cx.store.update_order(&target.id, |order| {
                order.filled = order.filled.max(final_filled);
                final_filled = order.filled;
                order.remaining = (amount - order.filled).max(0.0);
                if inverse {
                    order
                        .extra
                        .get_or_insert_with(Default::default)
                        .remaining_native = Some(order.remaining);
                }
                if order.status != OrderStatus::Closed {
                    order.status =
                        if ack.status == "FILLED" || (amount > 0.0 && order.filled >= amount) {
                            OrderStatus::Closed
                        } else {
                            OrderStatus::Canceled
                        };
                }
                order.last_update = now;
            });
        }
        self.observe_native_terminal(cx, &ack.symbol, ack.order_id, final_filled);
        current
    }

    /// An accepted cancel whose own row says it filled cancelled nothing.
    fn cancel_ack_filled(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        target: &CancelTarget,
        ack: &CancelAck,
    ) -> bool {
        let filled = ack.status == "FILLED";
        if filled {
            // COIN-M and Options count contracts, so the message leaves the amounts out.
            let end = match cancel_quantities(ack) {
                Some((amount, filled)) if !self.is_inverse() && !self.is_options() => {
                    OrderEnd::filled(filled, amount)
                }
                _ => OrderEnd::Filled(None),
            };
            self.cancel_found_gone(cx, command, target, false, Some(end));
        }
        filled
    }

    fn remember_cancel_all_row(&mut self, cx: &mut Cx<'_, Pending>, target: &CancelTarget) {
        let current = self.cancel_target_is_current(cx, target, false);
        self.observe_captured_cancel(cx, target, false, current);
    }

    #[allow(clippy::too_many_arguments)]
    fn confirm_cancel(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        proof: CancelProof,
        body: &str,
        known_effects: &mut bool,
        unproven: &mut bool,
        found_gone: &mut bool,
    ) -> Option<(i64, String)> {
        let invalid = || {
            Some((
                0,
                "Binance didn’t confirm the requested cancellation".to_owned(),
            ))
        };
        match proof {
            CancelProof::One(target) => {
                let ack = if self.is_spot() {
                    self.spot_cancel_answer(cx, command, &target, body)
                } else {
                    serde_json::from_str::<CancelAck>(body).ok()
                };
                let Some(ack) = ack else {
                    let _ = self.report_undecoded(cx.store, body, false);
                    return invalid();
                };
                self.report_answer(cx.store, &ack);
                if !self.valid_cancel_ack(&target, &ack) {
                    return invalid();
                }
                // A lost order's stand-in has no row or captured native id: its validated
                // ack alone proves the cancel. A captured target the id since left is not.
                let stand_in = target.native.is_none() && cx.store.order(&target.id).is_none();
                if !self.apply_cancel_ack(cx, &target, &ack) && !stand_in {
                    return invalid();
                }
                *found_gone |= self.cancel_ack_filled(cx, command, &target, &ack);
            }
            CancelProof::Algo(target) => {
                #[derive(serde::Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Ack {
                    algo_id: u64,
                    code: CancelCode,
                }
                let Ok(ack) = serde_json::from_str::<Ack>(body) else {
                    return invalid();
                };
                if ack.algo_id == 0 || target.native != Some(ack.algo_id) || !ack.code.success() {
                    return invalid();
                }
                let current = self.cancel_target_is_current(cx, &target, true);
                self.mark_captured_canceled(cx, &[target], true);
                if !current {
                    return invalid();
                }
            }
            CancelProof::Strategy(_) => {
                #[derive(serde::Deserialize)]
                struct Ack {
                    complete: bool,
                }
                if !body.trim_start().starts_with('{')
                    || !serde_json::from_str::<Ack>(body).is_ok_and(|ack| ack.complete)
                {
                    return invalid();
                }
                // ACK only; the separately bounded targeted Read proves cancellation.
            }
            CancelProof::Batch(targets) => {
                let Ok(rows) = serde_json::from_str::<Vec<CancelRow>>(body) else {
                    for row in serde_json::from_str::<Vec<&RawValue>>(body).unwrap_or_default() {
                        let _ = self.report_undecoded(cx.store, row.get(), false);
                    }
                    return invalid();
                };
                let mismatched = rows.len() != targets.len();
                *unproven |= mismatched;
                let mut error = mismatched.then(|| {
                    (
                        0,
                        "Binance batch cancellation response count does not match request"
                            .to_owned(),
                    )
                });
                let mut seen = std::collections::HashSet::new();
                let mut unknown_rows = 0;
                let mut cancelled = std::collections::HashSet::new();
                let mut codes = std::collections::HashSet::new();
                for row in rows {
                    match row {
                        CancelRow::Order(ack) => {
                            self.report_answer(cx.store, &ack);
                            let Some(target) = targets
                                .iter()
                                .find(|target| target.native == Some(ack.order_id))
                            else {
                                *unproven = true;
                                error.get_or_insert_with(|| invalid().unwrap());
                                continue;
                            };
                            if !seen.insert(ack.order_id) || !self.valid_cancel_ack(target, &ack) {
                                *unproven = true;
                                error.get_or_insert_with(|| invalid().unwrap());
                                continue;
                            }
                            if self.apply_cancel_ack(cx, target, &ack) {
                                *known_effects = true;
                                if self.cancel_ack_filled(cx, command, target, &ack) {
                                    *found_gone = true;
                                } else {
                                    cancelled.insert(ack.order_id);
                                }
                            } else {
                                *unproven = true;
                                error.get_or_insert_with(|| invalid().unwrap());
                            }
                        }
                        // As for a single cancel: the order looks gone, and it must
                        // not stop the batches and algo cancels still to send.
                        CancelRow::Error { code, .. } if code == UNKNOWN_ORDER && !mismatched => {
                            unknown_rows += 1;
                        }
                        CancelRow::Error { code, msg } => {
                            *unproven |= item_unknown(code);
                            codes.insert(code);
                            error.get_or_insert((code, msg));
                        }
                    }
                }
                if seen.len() + unknown_rows != targets.len() && error.is_none() {
                    return invalid();
                }
                if error.is_some()
                    && let Some(job) = self.trading.jobs.get_mut(&command)
                {
                    let refused = !*unproven && unknown_rows == 0 && codes.len() == 1;
                    let end = |native: &u64| {
                        if cancelled.contains(native) {
                            BatchEnd::Cancelled
                        } else if refused && !seen.contains(native) {
                            BatchEnd::Refused
                        } else {
                            BatchEnd::Unknown
                        }
                    };
                    job.batch_cancel = (targets.iter())
                        .map(|target| target.native.as_ref().map_or(BatchEnd::Unknown, end))
                        .collect();
                }
                if error.is_none()
                    && *found_gone | (unknown_rows > 0)
                    && let Some(job) = self.trading.jobs.get_mut(&command)
                {
                    let end = |target: &CancelTarget| match target.native {
                        Some(native) if cancelled.contains(&native) => BatchEnd::Cancelled,
                        _ => BatchEnd::Gone,
                    };
                    job.batch_cancel = targets.iter().map(end).collect();
                }
                if error.is_none() && unknown_rows > 0 {
                    let gone: Vec<_> = targets
                        .into_iter()
                        .filter(|target| target.native.is_none_or(|native| !seen.contains(&native)))
                        .collect();
                    self.note_unknown_cancel_targets(cx, &gone, false);
                    for target in &gone {
                        self.cancel_found_gone(cx, command, target, false, None);
                    }
                    *found_gone = true;
                    self.mark_captured_canceled(cx, &gone, false);
                }
                return error;
            }
            CancelProof::SpotAll { symbol, targets } => {
                let Ok(rows) = spot_cancel_rows(body, &symbol) else {
                    return invalid();
                };
                let mut seen = std::collections::HashSet::new();
                for ack in &rows {
                    if targets.iter().any(|target| {
                        target.native == Some(ack.order_id) && !self.valid_cancel_ack(target, ack)
                    }) {
                        return invalid();
                    }
                    if ack.order_id == 0
                        || ack.symbol != symbol
                        || !canceled_status(&ack.status)
                        || cancel_quantities(ack).is_none()
                        || !seen.insert(ack.order_id)
                    {
                        return invalid();
                    }
                }
                for ack in &rows {
                    if let Some(target) = targets
                        .iter()
                        .find(|target| target.native == Some(ack.order_id))
                        && self.valid_cancel_ack(target, ack)
                    {
                        self.apply_cancel_ack(cx, target, ack);
                    }
                }
                let unchanged: Vec<String> = targets
                    .iter()
                    .filter(|target| self.cancel_target_is_current(cx, target, false))
                    .map(|target| target.id.clone())
                    .collect();
                for target in &targets {
                    if target.native.is_some_and(|native| !seen.contains(&native)) {
                        self.remember_cancel_all_row(cx, target);
                    }
                }
                mark_canceled_preserving_closed(cx, &unchanged);
                self.fence_order_snapshots(cx);
            }
            CancelProof::SymbolAll { targets, strategy } => {
                #[derive(serde::Deserialize)]
                struct Success {
                    code: CancelCode,
                }
                if !matches!(serde_json::from_str::<Success>(body), Ok(ack) if ack.code.success()) {
                    return invalid();
                }
                self.mark_captured_canceled(cx, &targets, strategy);
            }
            CancelProof::CoinAll(targets) => {
                #[derive(serde::Deserialize)]
                struct Success {
                    code: i64,
                }
                if !matches!(
                    serde_json::from_str::<Success>(body),
                    Ok(Success { code }) if code == 200 || (self.is_options() && code == 0)
                ) {
                    return invalid();
                }
                self.mark_captured_canceled(cx, &targets, false);
            }
        }
        None
    }
}

fn identities(params: &Params) -> Vec<OrderIdentityReceipt> {
    let Some(symbol) = params.get("symbol") else {
        return Vec::new();
    };
    [
        "newClientOrderId",
        "clientAlgoId",
        "newClientStrategyId",
        "clientOrderId",
    ]
    .into_iter()
    .filter_map(|key| {
        params.get(key).map(|identity| OrderIdentityReceipt {
            symbol: symbol.clone(),
            kind: OrderIdentityKind::ClientOrderId,
            identity,
        })
    })
    .collect()
}

// Rule 5 (Sam, 2026-11-20): display wording only; outcome and no-retry checks stay.
#[cfg(test)]
mod audit_tests {
    use super::generated_id_with;
    use crate::{BinanceFutures, Variant, market_from_wire, wire::SymbolInfo};
    use safe_cex_engine::model::{
        OrderSide, OrderType, PlaceOrderOpts, Position, PositionSide, Ticker,
    };
    use safe_cex_engine::{Action, Command, Engine, Event, Notice};
    use std::cell::Cell;

    thread_local! {
        static FAIL_AT: Cell<usize> = const { Cell::new(1) };
        static IDS: Cell<usize> = const { Cell::new(0) };
    }

    fn injected_uuid() -> Result<String, String> {
        let next = IDS.get() + 1;
        IDS.set(next);
        if next == FAIL_AT.get() {
            Err("entropy unavailable".into())
        } else {
            Ok(format!("fresh-{next}"))
        }
    }

    fn limit() -> PlaceOrderOpts {
        PlaceOrderOpts {
            symbol: "BTCUSDT".into(),
            kind: OrderType::Limit,
            side: OrderSide::Buy,
            amount: 2.0,
            price: Some(100.0),
            trigger_price: None,
            stop_loss: None,
            take_profit: None,
            reduce_only: None,
            time_in_force: None,
            trigger_type: None,
            tp_trigger_type: None,
            sl_trigger_type: None,
            client_order_id: None,
            max_slippage_pct: None,
            bybit_bbo: None,
            bybit_slippage_tolerance_ticks: None,
            implied_volatility: None,
            close: None,
            stp_mode: None,
            attached_stop_scope: None,
            replaces_order_id: None,
        }
    }

    fn engine(variant: Variant, fail_at: usize) -> Engine<BinanceFutures> {
        FAIL_AT.set(fail_at);
        IDS.set(0);
        let (mut venue, signer) =
            crate::test_config::keyed(variant, "api-key", "fixture-seed").build();
        venue.trading.id_generator = Some(injected_uuid);
        let mut engine = safe_cex_engine::test_support::seeded_engine(venue);
        engine.set_signer(Some(signer)).unwrap();
        let info: SymbolInfo<'_> = serde_json::from_str(r#"{"symbol":"BTCUSDT","status":"TRADING","baseAsset":"BTC","quoteAsset":"USDT","marginAsset":"USDT","contractType":"PERPETUAL","contractSize":100,"filters":[{"filterType":"PRICE_FILTER","tickSize":"0.1"},{"filterType":"LOT_SIZE","stepSize":"1","minQty":"1","maxQty":"100"},{"filterType":"MARKET_LOT_SIZE","stepSize":"1","minQty":"1","maxQty":"100"}]}"#).unwrap();
        engine
            .store_mut()
            .set_markets(vec![market_from_wire(&info, variant)]);
        engine.store_mut().set_tickers(vec![Ticker {
            id: "BTCUSDT".into(),
            symbol: "BTCUSDT".into(),
            last: 100.0,
            ..Ticker::default()
        }]);
        engine.store_mut().upsert_position(Position {
            id: "BTCUSDT".into(),
            symbol: "BTCUSDT".into(),
            side: PositionSide::Short,
            entry_price: 100.0,
            notional: 200.0,
            leverage: 1.0,
            margin_type: None,
            position_mode: None,
            unrealized_pnl: 0.0,
            realized_pnl: None,
            contracts: 2.0,
            liquidation_price: 0.0,
            margin_size: None,
            last_update: None,
        });
        engine
    }

    #[test]
    fn uuid_failures_on_every_native_order_family_reject_before_any_write() {
        for variant in [
            Variant::UsdM,
            Variant::PortfolioMargin,
            Variant::CoinM,
            Variant::Spot,
        ] {
            let mut cases = vec![(limit(), 1)];
            let mut bracketed = limit();
            bracketed.stop_loss = Some(90.0);
            bracketed.take_profit = Some(110.0);
            if variant == Variant::Spot {
                bracketed.kind = OrderType::Market;
            }
            cases.extend([(bracketed.clone(), 2), (bracketed, 3)]);
            for kind in [
                OrderType::StopLoss,
                OrderType::TakeProfit,
                OrderType::TrailingStopLoss,
            ] {
                if variant == Variant::Spot && kind == OrderType::TrailingStopLoss {
                    continue;
                }
                // A trailing stop needs a level inside the callback range: 1% from last.
                let price = if kind == OrderType::TrailingStopLoss {
                    101.0
                } else {
                    100.0
                };
                cases.push((
                    PlaceOrderOpts {
                        kind,
                        price: Some(price),
                        ..limit()
                    },
                    1,
                ));
            }
            for (order, fail_at) in cases {
                let kind = order.kind;
                let mut engine = engine(variant, fail_at);
                engine.handle(
                    1000.0,
                    Event::Command(Command::PlaceOrders {
                        command: 91,
                        orders: vec![order],
                    }),
                );
                let actions: Vec<_> = engine.drain_actions().collect();
                assert!(
                    !actions
                        .iter()
                        .any(|action| matches!(action, Action::Http(_))),
                    "{variant:?} {kind:?} fail_at={fail_at}"
                );
                assert!(actions.iter().any(|action| matches!(action, Action::Notice(Notice::CommandFailed { command: 91, error }) if error.message.contains("entropy unavailable") && error.outcome == Some(safe_cex_engine::Outcome::NotSent))), "{variant:?} {kind:?} fail_at={fail_at}: {actions:?}");
            }
        }
    }

    struct RefusingSigner;
    impl safe_cex_engine::signing::Signer for RefusingSigner {
        fn sign(
            &self,
            _: safe_cex_engine::signing::SignRequest,
        ) -> safe_cex_engine::signing::SignFuture {
            Box::pin(async { Err(safe_cex_engine::signing::SignError::Refused) })
        }
        fn immediate(&self) -> bool {
            true
        }
        fn sign_ready(
            &self,
            _: &safe_cex_engine::signing::SignRequest,
        ) -> Option<Result<safe_cex_engine::signing::SignResult, safe_cex_engine::signing::SignError>>
        {
            Some(Err(safe_cex_engine::signing::SignError::Refused))
        }
    }

    #[test]
    fn refused_signer_reports_not_sent_once_for_every_binance_family() {
        for variant in [
            Variant::UsdM,
            Variant::PortfolioMargin,
            Variant::CoinM,
            Variant::Spot,
        ] {
            let mut engine = engine(variant, usize::MAX);
            engine
                .set_signer(Some(std::sync::Arc::new(RefusingSigner)))
                .unwrap();
            engine.handle(
                1000.0,
                Event::Command(Command::PlaceOrders {
                    command: 92,
                    orders: vec![limit()],
                }),
            );
            let actions = safe_cex_engine::test_support::prepared_actions(&mut engine, 1000.);
            assert!(
                !actions
                    .iter()
                    .any(|action| matches!(action, Action::Http(_))),
                "{variant:?}"
            );
            let failures: Vec<_> = actions
                .iter()
                .filter_map(|action| match action {
                    Action::Notice(Notice::CommandFailed { command: 92, error }) => Some(error),
                    _ => None,
                })
                .collect();
            assert_eq!(failures.len(), 1, "{variant:?}: {actions:?}");
            assert_eq!(
                failures[0].outcome,
                Some(safe_cex_engine::Outcome::NotSent),
                "{variant:?}"
            );
            assert!(failures[0].message.to_lowercase().contains("sign"));
            assert_eq!(engine.drain_actions().count(), 0);
        }
    }

    struct HungSigner;
    impl safe_cex_engine::signing::Signer for HungSigner {
        fn sign(
            &self,
            _: safe_cex_engine::signing::SignRequest,
        ) -> safe_cex_engine::signing::SignFuture {
            Box::pin(std::future::pending())
        }
    }

    #[test]
    fn signing_failures_in_private_reads_never_become_successful_empty_history() {
        use safe_cex_engine::{ErrorKind, Outcome, Query};
        for variant in [Variant::UsdM, Variant::PortfolioMargin] {
            for hung in [false, true] {
                let mut commands = vec![Command::Query {
                    command: 94,
                    query: Query::OrderByClientId {
                        symbol: "BTCUSDT".into(),
                        client_order_id: "lookup".into(),
                    },
                }];
                if matches!(variant, Variant::UsdM | Variant::PortfolioMargin) {
                    commands.push(Command::FetchAccount { command: 94 });
                    commands.push(Command::Query {
                        command: 94,
                        query: Query::OrderHistory {
                            symbol: Some("BTCUSDT".into()),
                            from_ms: None,
                            to_ms: None,
                            limit: None,
                        },
                    });
                    commands.push(Command::Query {
                        command: 94,
                        query: Query::Fills {
                            symbol: Some("BTCUSDT".into()),
                            order_id: None,
                            from_ms: None,
                            to_ms: None,
                            limit: None,
                        },
                    });
                }
                for command in commands {
                    let mut engine = engine(variant, usize::MAX);
                    let signer: safe_cex_engine::signing::Provider = if hung {
                        std::sync::Arc::new(HungSigner)
                    } else {
                        std::sync::Arc::new(RefusingSigner)
                    };
                    engine.set_signer(Some(signer)).unwrap();
                    let label = format!("{variant:?} hung={hung} {command:?}");
                    engine.handle(1000.0, Event::Command(command));
                    let mut actions: Vec<_> = engine.drain_actions().collect();
                    let preparations: Vec<_> = actions
                        .iter()
                        .filter_map(|action| match action {
                            Action::ManagedHttp(action) => match action.as_ref() {
                                safe_cex_engine::request_context::HttpAction::Prepare {
                                    preparation,
                                    ..
                                } => Some(*preparation),
                                _ => None,
                            },
                            _ => None,
                        })
                        .collect();
                    for preparation in preparations {
                        engine.http_prepared(
                            1000.,
                            preparation,
                            safe_cex_engine::request_context::Prepared {
                                id: 1,
                                expires_at: None,
                            },
                        );
                    }
                    actions.extend(engine.drain_actions());
                    if hung {
                        let timers: Vec<_> = actions
                            .iter()
                            .filter_map(|a| match a {
                                Action::SetTimer { timer, .. } => Some(*timer),
                                _ => None,
                            })
                            .collect();
                        assert!(!timers.is_empty(), "{variant:?}");
                        for timer in timers {
                            engine.handle(100_000.0, Event::TimerFired { timer });
                        }
                        actions.extend(engine.drain_actions());
                    }
                    assert!(
                        !actions.iter().any(|a| matches!(
                            a,
                            Action::Http(_)
                                | Action::Notice(Notice::CommandDone { command: 94, .. })
                        )),
                        "{variant:?}: {actions:?}"
                    );
                    let failures: Vec<_> = actions
                        .iter()
                        .filter_map(|a| match a {
                            Action::Notice(Notice::CommandFailed { command: 94, error }) => {
                                Some(error)
                            }
                            _ => None,
                        })
                        .collect();
                    assert_eq!(failures.len(), 1, "{variant:?} hung={hung}: {actions:?}");
                    assert_eq!(
                        failures[0].outcome,
                        Some(Outcome::NotSent),
                        "{label}: {actions:?}"
                    );
                    assert_eq!(
                        failures[0].kind,
                        Some(if hung {
                            ErrorKind::Timeout
                        } else {
                            ErrorKind::InvalidInput
                        })
                    );
                }
            }
        }
    }

    struct FirstSignatureOnly {
        inner: safe_cex_engine::signing::Provider,
        calls: std::sync::atomic::AtomicUsize,
    }
    impl safe_cex_engine::signing::Signer for FirstSignatureOnly {
        fn sign(
            &self,
            _: safe_cex_engine::signing::SignRequest,
        ) -> safe_cex_engine::signing::SignFuture {
            unreachable!("immediate provider")
        }
        fn immediate(&self) -> bool {
            true
        }
        fn sign_ready(
            &self,
            request: &safe_cex_engine::signing::SignRequest,
        ) -> Option<Result<safe_cex_engine::signing::SignResult, safe_cex_engine::signing::SignError>>
        {
            if self
                .calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                == 0
            {
                self.inner.sign_ready(request)
            } else {
                Some(Err(safe_cex_engine::signing::SignError::Refused))
            }
        }
    }

    #[test]
    fn later_signer_refusal_cannot_label_an_earlier_dispatched_leg_not_sent() {
        for variant in [
            Variant::UsdM,
            Variant::PortfolioMargin,
            Variant::CoinM,
            Variant::Spot,
        ] {
            for accepted in [false, true] {
                let mut engine = engine(variant, usize::MAX);
                let signer = FirstSignatureOnly {
                    inner: engine.signer().unwrap(),
                    calls: std::sync::atomic::AtomicUsize::new(0),
                };
                engine
                    .set_signer(Some(std::sync::Arc::new(signer)))
                    .unwrap();
                engine.handle(
                    1000.0,
                    Event::Command(Command::PlaceOrders {
                        command: 93,
                        orders: vec![limit(); 6],
                    }),
                );
                let first: Vec<_> =
                    safe_cex_engine::test_support::prepared_actions(&mut engine, 1000.)
                        .into_iter()
                        .filter_map(|a| match a {
                            Action::Http(r) => Some(r),
                            _ => None,
                        })
                        .collect();
                assert_eq!(first.len(), 1, "{variant:?}");
                let request = &first[0];
                let body = if request.url.contains("batchOrders") {
                    r#"[{"orderId":1},{"orderId":2},{"orderId":3},{"orderId":4},{"orderId":5}]"#
                } else {
                    r#"{"orderId":1}"#
                };
                if accepted {
                    engine.handle(
                        1001.0,
                        Event::HttpResponse {
                            request: request.id,
                            response: safe_cex_engine::Response {
                                status: 200,
                                headers: "",
                                body,
                            },
                        },
                    );
                } else {
                    engine.handle(
                        1001.0,
                        Event::HttpFailed {
                            request: request.id,
                            error: "connection closed",
                        },
                    );
                }
                let actions = safe_cex_engine::test_support::prepared_actions(&mut engine, 1001.);
                assert!(
                    !actions.iter().any(|a| matches!(a, Action::Http(_))),
                    "{variant:?}"
                );
                let failures: Vec<_> = actions
                    .iter()
                    .filter_map(|a| match a {
                        Action::Notice(Notice::CommandFailed { command: 93, error }) => Some(error),
                        _ => None,
                    })
                    .collect();
                assert_eq!(
                    failures.len(),
                    1,
                    "{variant:?} accepted={accepted}: {actions:?}"
                );
                assert_eq!(
                    failures[0].outcome,
                    if accepted {
                        None
                    } else {
                        Some(safe_cex_engine::Outcome::Unknown)
                    },
                    "{variant:?} accepted={accepted}"
                );
                if accepted {
                    assert!(!failures[0].partial.as_ref().unwrap().order_ids.is_empty());
                }
            }
        }
    }

    #[test]
    fn unproven_native_job_discard_matches_only_the_sealed_owner_generation() {
        use safe_cex_engine::{Response, Venue};
        let mut engine = engine(Variant::UsdM, usize::MAX);
        engine.handle(
            1000.,
            Event::Command(Command::PlaceOrders {
                command: 98,
                orders: vec![limit(); 6],
            }),
        );
        let old = engine.venue().trading.jobs[&98].context.clone().unwrap();
        let actions = safe_cex_engine::test_support::prepared_actions(&mut engine, 1001.);
        let request = actions
            .iter()
            .find_map(|action| match action {
                Action::Http(http) => Some(http.id),
                _ => None,
            })
            .unwrap();
        engine.handle(
            1002.,
            Event::HttpResponse {
                request,
                response: Response {
                    status: 503,
                    headers: "",
                    body: "unproven",
                },
            },
        );
        let dropped = engine.venue().trading.jobs.is_empty();
        // The Unknown fences the symbol; a clean post-mark open-orders snapshot
        // releases it so the second placement exercises a new owner generation.
        for _ in 0..4 {
            let reads: Vec<_> = safe_cex_engine::test_support::prepared_actions(&mut engine, 1002.)
                .into_iter()
                .filter_map(|action| match action {
                    Action::Http(http)
                        if http.url.contains("openOrders")
                            || http.url.contains("openAlgoOrders") =>
                    {
                        Some(http.id)
                    }
                    _ => None,
                })
                .collect();
            if reads.is_empty() {
                break;
            }
            for request in reads {
                engine.handle(
                    1002.,
                    Event::HttpResponse {
                        request,
                        response: Response {
                            status: 200,
                            headers: "",
                            body: "[]",
                        },
                    },
                );
            }
        }
        engine.drain_actions().for_each(drop);
        engine.handle(
            1003.,
            Event::Command(Command::PlaceOrders {
                command: 98,
                orders: vec![limit()],
            }),
        );
        let current = engine.venue().trading.jobs[&98].context.clone().unwrap();
        assert_ne!(old.owner(), current.owner());
        let (mut native, _) = crate::test_config::Options::default().build();
        native.trading.jobs.insert(
            98,
            super::Job {
                context: Some(current.clone()),
                ..Default::default()
            },
        );
        native.discard_unproven_http_command(old.owner());
        assert!(
            native.trading.jobs.contains_key(&98),
            "old owner cannot drop current native plan"
        );
        native.discard_unproven_http_command(current.owner());
        let current_dropped = native.trading.jobs.is_empty();
        assert!(
            dropped,
            "central unproven seal must discard queued native work"
        );
        assert!(
            current_dropped,
            "matching generation must discard its native plan"
        );
    }

    #[test]
    fn entropy_failure_never_falls_back_to_the_shared_broker_prefix() {
        let result = generated_id_with(|| {
            safe_cex_crypto::uuid::uuid_with_entropy(|_| Err("entropy unavailable".into()))
        });
        assert_eq!(
            result,
            Err("Binance client order ID generation failed: entropy unavailable".into())
        );
    }
}

/// A granted signature resend goes out only for a live job that was not
/// already stopping before this refusal.
fn may_resend(stopped_before: bool, job_live: bool) -> bool {
    job_live && !stopped_before
}

#[cfg(test)]
mod resend_guard_tests {
    use super::*;
    use safe_cex_engine::{Action, Event, Notice, SocketId, Venue, book::Book};

    struct ResendRefusal(BinanceFutures);

    impl Venue for ResendRefusal {
        type Pending = Pending;
        fn capture_http_reconciliation(
            &self,
            pending: &Pending,
        ) -> Result<
            safe_cex_engine::request_context::ReconciliationData,
            safe_cex_engine::request_context::Error,
        > {
            self.0.capture_http_reconciliation(pending)
        }
        fn start(&mut self, _: &mut Cx<'_, Pending>) {}
        fn on_open(&mut self, _: &mut Cx<'_, Pending>, _: SocketId) {}
        fn on_message(&mut self, _: &mut Cx<'_, Pending>, _: SocketId, _: &str) {}
        fn on_close(&mut self, _: &mut Cx<'_, Pending>, _: SocketId, _: u16) {}
        fn on_timer(&mut self, _: &mut Cx<'_, Pending>, _: TimerId) {}
        fn on_request_failed(&mut self, _: &mut Cx<'_, Pending>, _: Pending, error: &str) {
            panic!("{error}");
        }
        fn on_sign_error(&mut self, _: &mut Cx<'_, Pending>, _: Pending, error: VenueError) {
            panic!("{error:?}");
        }
        fn book(&self, _: &str) -> Option<&Book> {
            None
        }
        fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
            Box::new(std::iter::empty())
        }

        fn on_command(&mut self, cx: &mut Cx<'_, Pending>, command: Command) {
            let Command::CancelOrders { command, .. } = command else {
                unreachable!()
            };
            let (selection, credentials) =
                self.0.credentials.select(CredentialRole::Mutation).unwrap();
            let policy = Policy {
                operation: Operation::Mutation,
                credential: Some(selection.credential(credentials.credential.clone())),
                timeout_ms: 20_000,
                pacing: None,
                retry: RetryPolicy::DefinitiveRefusal,
            };
            let root = cx.admit_http_command(policy).unwrap();
            let mut job = Job {
                context: Some(root),
                ..Job::default()
            };
            job.leg_names.insert(
                "201".into(),
                "stop-loss leg 201 of cancelled entry 77".into(),
            );
            job.leg_names.insert(
                "202".into(),
                "take-profit leg 202 of cancelled entry 77".into(),
            );
            for (id, algo) in [("77", false), ("201", true), ("202", true)] {
                let target = CancelTarget {
                    id: id.into(),
                    symbol: "BTCUSDT".into(),
                    native: id.parse().ok(),
                };
                job.steps.push_back(vec![Planned {
                    receipts: Vec::new(),
                    method: Method::Delete,
                    path: if algo {
                        "/fapi/v1/algoOrder"
                    } else {
                        "/fapi/v1/order"
                    },
                    query: Query::new().str(if algo { "algoId" } else { "orderId" }, id),
                    call: Call::Cancel {
                        ids: vec![id.into()],
                        proof: Some(if algo {
                            CancelProof::Algo(target)
                        } else {
                            CancelProof::One(target)
                        }),
                    },
                    roles: Vec::new(),
                }]);
            }
            self.0.trading.jobs.insert(command, job);
            self.0.advance(cx, command);
        }

        fn on_response(
            &mut self,
            cx: &mut Cx<'_, Pending>,
            pending: Pending,
            response: Response<'_>,
        ) {
            // The first signature refusal is proven, but credentials are no longer
            // available when its retry tries to select them.
            if response.status == 400 {
                self.0.credentials = Default::default();
            }
            let Pending::Trade(request) = pending else {
                unreachable!()
            };
            self.0.on_trade_response(cx, request, Ok(response));
        }
    }

    #[test]
    fn a_synchronously_refused_leg_resend_keeps_its_open_order_warning() {
        let (venue, signer) =
            crate::test_config::keyed(crate::Variant::UsdM, "api-key", "fixture-seed").build();
        let mut engine = safe_cex_engine::test_support::seeded_engine(ResendRefusal(venue));
        engine.set_signer(Some(signer)).unwrap();
        engine.start(1000.);
        engine.handle(
            1000.,
            Event::Command(Command::CancelOrders {
                command: 9,
                ids: vec!["201".into()],
            }),
        );
        let actions = safe_cex_engine::test_support::prepared_actions(&mut engine, 1000.);
        let requests: Vec<_> = actions
            .iter()
            .filter_map(|action| match action {
                Action::Http(request) => Some(request),
                _ => None,
            })
            .collect();
        assert_eq!(requests.len(), 1);
        engine.handle(1001., Event::HttpResponse { request: requests[0].id, response: Response {
            status: 200,
            headers: "",
            body: r#"{"symbol":"BTCUSDT","orderId":77,"origQty":"1","executedQty":"0","status":"CANCELED"}"#,
        }});
        let actions = safe_cex_engine::test_support::prepared_actions(&mut engine, 1001.);
        let requests: Vec<_> = actions
            .iter()
            .filter_map(|action| match action {
                Action::Http(request) => Some(request),
                _ => None,
            })
            .collect();
        assert_eq!(requests.len(), 1);
        engine.handle(
            1002.,
            Event::HttpResponse {
                request: requests[0].id,
                response: Response {
                    status: 400,
                    headers: "",
                    body: r#"{"code":-1022,"msg":"Signature for this request is not valid."}"#,
                },
            },
        );
        let actions: Vec<_> = engine.drain_actions().collect();
        let errors: Vec<_> = actions
            .iter()
            .filter_map(|action| match action {
                Action::Notice(Notice::CommandFailed { command: 9, error }) => Some(error),
                _ => None,
            })
            .collect();
        assert_eq!(errors.len(), 1, "{actions:?}");
        let text = errors[0].legacy_text();
        assert_eq!(errors[0].venue_code.as_deref(), Some("-1022"));
        assert!(
            text.contains("take-profit leg 202 of cancelled entry 77"),
            "{text}"
        );
        assert!(
            text.contains("Check your open orders and cancel it if it’s still there"),
            "{text}"
        );
        assert!(
            text.contains("stop-loss leg 201 of cancelled entry 77")
                && text.contains("may still be open"),
            "{text}"
        );
        assert!(
            !actions.iter().any(|action| matches!(
                action,
                Action::Http(safe_cex_engine::HttpRequest {
                    method: Method::Delete,
                    ..
                })
            )),
            "{actions:?}"
        );
    }

    #[test]
    fn a_stopping_or_ended_job_never_resends() {
        assert!(super::may_resend(false, true));
        assert!(
            !super::may_resend(true, true),
            "stopping before the refusal"
        );
        assert!(
            !super::may_resend(false, false),
            "the command already ended"
        );
    }
}

// Rule 5 (#3726): display decoration must preserve existing guidance and all typed error facts.
#[cfg(test)]
mod notification_display_tests {
    use super::*;

    fn display(error: &VenueError) -> VenueError {
        {
            let mut rendered = error.clone();
            rendered.message = terminal_failure_text(error);
            rendered
        }
    }

    #[test]
    fn already_guided_unknown_display_is_idempotent() {
        for message in [
            "We couldn’t confirm this change. Check your open orders before trying again.",
            "The exchange reply didn’t confirm this change. Check your open orders before trying again.",
            "The outcome of this order change is unknown. Check Open Orders",
            "Restoring the original wasn’t confirmed. Check your open orders before adding protection.",
        ] {
            let original = VenueError::new(message)
                .outcome(Outcome::Unknown)
                .kind(ErrorKind::RateLimited)
                .venue_code("429");
            let rendered = display(&original);
            assert_eq!(rendered.message, message);
            assert_eq!(display(&rendered).message, message);
            assert_eq!(rendered.outcome, original.outcome);
            assert_eq!(rendered.kind, original.kind);
            assert_eq!(rendered.venue_code, original.venue_code);
        }
    }

    #[test]
    fn unguided_unknown_gets_one_action_and_refusals_remain_unchanged() {
        let original = VenueError::new("No reply arrived").outcome(Outcome::Unknown);
        let rendered = display(&original);
        assert_eq!(
            rendered
                .message
                .matches("Check your open orders before trying again.")
                .count(),
            1
        );
        assert_eq!(display(&rendered).message, rendered.message);
        assert_eq!(rendered.outcome, original.outcome);
        for outcome in [None, Some(Outcome::NotSent), Some(Outcome::Rejected)] {
            let mut refusal = VenueError::new("Order declined")
                .kind(ErrorKind::Rejected)
                .venue_code("10001");
            refusal.outcome = outcome;
            let rendered = display(&refusal);
            assert_eq!(rendered.message, refusal.message);
            assert_eq!(rendered.outcome, refusal.outcome);
            assert_eq!(rendered.kind, refusal.kind);
            assert_eq!(rendered.venue_code, refusal.venue_code);
        }
    }
}

#[cfg(test)]
mod reported_fills_tests {
    use super::{Doubt, FillEvidence, Held, REPORTED_FILLS, ReportKey, ReportedFills, execution};
    use std::cell::Cell;
    use std::rc::Rc;

    /// Every order is still held by a row or a running cascade.
    fn held() -> Held {
        Box::new(|_, _, _| true)
    }

    fn forgotten() -> Option<FillEvidence> {
        Some(FillEvidence::Doubt(Doubt::Forgotten))
    }

    #[test]
    fn the_retained_fills_stay_bounded_and_keep_the_largest_report() {
        let mut fills = ReportedFills::default();
        fills.record("BTCUSDT", Some(77), Some("linked"), Ok(0.004), held);
        fills.record("BTCUSDT", Some(77), None, Ok(0.002), held);
        assert!(fills.evidence("BTCUSDT", Some(77), None) == Some(FillEvidence::Fill));
        // Its Binance ID unknown, a report under its client ID is not proof.
        assert!(
            fills.evidence("BTCUSDT", None, Some("linked"))
                == Some(FillEvidence::Doubt(Doubt::Unmatched))
        );
        assert!(fills.evidence("ETHUSDT", None, Some("linked")).is_none());
        for native in 1_000..1_000 + REPORTED_FILLS as u64 {
            fills.record("ETHUSDT", Some(native), None, Ok(1.0), held);
        }
        assert_eq!(fills.len, REPORTED_FILLS);
        let kept: usize = fills.symbols.values().map(|orders| orders.len()).sum();
        assert_eq!(kept, REPORTED_FILLS);
        // The fullest symbol's lowest Binance ID went, as doubt for that order alone.
        assert_eq!(fills.forgotten_len, 1);
        assert!(fills.evidence("ETHUSDT", Some(1_000), None) == forgotten());
        assert!(fills.evidence("BTCUSDT", Some(77), None) == Some(FillEvidence::Fill));
    }

    #[test]
    fn a_report_let_go_leaves_doubt_for_its_own_order_only() {
        let mut fills = ReportedFills::default();
        fills.record("BTCUSDT", Some(77), Some("linked"), Ok(0.004), held);
        for native in 1_000..1_000 + REPORTED_FILLS as u64 {
            fills.record("BTCUSDT", Some(native), None, Ok(1.0), held);
        }
        // 77's fill went first: it is doubt, never proof of none, under either ID.
        assert!(fills.evidence("BTCUSDT", Some(77), None) == forgotten());
        assert!(fills.evidence("BTCUSDT", None, Some("linked")) == forgotten());
        // No floor: an older or newer order nothing reported about stays clear.
        for native in [1, 76, 78, 900_000] {
            assert!(
                fills.evidence("BTCUSDT", Some(native), None).is_none(),
                "{native}"
            );
        }
        assert!(fills.evidence("BTCUSDT", Some(1_000), None) == Some(FillEvidence::Fill));
        assert!(fills.evidence("ETHUSDT", Some(77), None).is_none());
        // A report naming it again speaks for it; the others are no longer held.
        let only_77 = || -> Held { Box::new(|_, key, _| *key == ReportKey::Native(77)) };
        fills.record("BTCUSDT", Some(77), None, Ok(0.004), only_77);
        assert!(fills.evidence("BTCUSDT", Some(77), None) == Some(FillEvidence::Fill));
        assert_eq!(fills.len, 1);
        // A report naming only a client ID, let go, leaves that client ID in doubt.
        let mut fills = ReportedFills::default();
        for client in 0..=REPORTED_FILLS {
            let client = format!("linked-{client}");
            fills.record("BTCUSDT", None, Some(&client), Err(Doubt::Unreadable), held);
        }
        assert_eq!(fills.len, REPORTED_FILLS);
        assert!(fills.evidence("BTCUSDT", Some(5), Some("linked-0")) == forgotten());
        assert!(fills.evidence("BTCUSDT", None, Some("linked-0")) == forgotten());
        assert!(fills.evidence("BTCUSDT", Some(900_000), None).is_none());
        assert!(
            fills
                .evidence("BTCUSDT", Some(900_000), Some("plain-9"))
                .is_none()
        );
    }

    #[test]
    fn reports_for_orders_nothing_holds_go_without_doubt() {
        let mut fills = ReportedFills::default();
        let only_77 = || -> Held { Box::new(|_, key, _| *key == ReportKey::Native(77)) };
        fills.record("BTCUSDT", Some(77), Some("linked"), Ok(0.004), only_77);
        for native in 1_000..1_000 + 3 * REPORTED_FILLS as u64 {
            fills.record("BTCUSDT", Some(native), None, Ok(1.0), only_77);
            assert!(fills.len <= REPORTED_FILLS);
        }
        assert!(fills.evidence("BTCUSDT", Some(77), None) == Some(FillEvidence::Fill));
        assert_eq!(fills.forgotten_len, 0);
        assert!(fills.evidence("BTCUSDT", Some(1_000), None).is_none());
    }

    #[test]
    fn doubt_for_orders_let_go_is_pruned_to_those_still_held() {
        let mut fills = ReportedFills::default();
        // A store that holds 6,000 orders at most, as Binance's open-order limits bound it.
        let window = Rc::new(Cell::new(0_u64));
        let held = || -> Held {
            let window = Rc::clone(&window);
            Box::new(move |_, key, _| match key {
                ReportKey::Native(native) => *native + 6_000 > window.get(),
                ReportKey::Client(_) => false,
            })
        };
        for native in 0..20 * REPORTED_FILLS as u64 {
            window.set(native);
            fills.record("BTCUSDT", Some(native), None, Ok(1.0), held);
            assert!(fills.len <= REPORTED_FILLS);
            assert!(
                fills.forgotten_len <= 2 * 6_000 + REPORTED_FILLS,
                "{native}"
            );
        }
        assert!(fills.evidence("BTCUSDT", Some(0), None).is_none());
    }

    #[test]
    fn a_report_proves_a_fill_only_when_its_figures_agree() {
        assert_eq!(
            execution(Some("NEW"), "0", Some("0"), Some("0.010")),
            Ok(0.0)
        );
        assert_eq!(
            execution(
                Some("PARTIALLY_FILLED"),
                "0.004",
                Some("0.004"),
                Some("0.010")
            ),
            Ok(0.004)
        );
        assert_eq!(execution(Some("CANCELED"), "0", None, None), Ok(0.0));
        for (status, cumulative, last, size, doubt) in [
            (Some("FILLED"), "x", None, None, Doubt::Unreadable),
            (Some("NEW"), "-0.004", None, None, Doubt::Unreadable),
            (Some("NEW"), "NaN", None, None, Doubt::Unreadable),
            (Some("NEW"), "0", Some("x"), None, Doubt::Unreadable),
            (
                Some("PARTIALLY_FILLED"),
                "0",
                Some("0.004"),
                None,
                Doubt::Contradictory,
            ),
            (
                Some("FILLED"),
                "0",
                None,
                Some("0.010"),
                Doubt::Contradictory,
            ),
            (
                Some("PARTIALLY_FILLED"),
                "0",
                None,
                None,
                Doubt::Contradictory,
            ),
            (
                Some("CANCELED"),
                "0.020",
                None,
                Some("0.010"),
                Doubt::Contradictory,
            ),
        ] {
            assert_eq!(
                execution(status, cumulative, last, size),
                Err(doubt),
                "{status:?} {cumulative} {last:?} {size:?}"
            );
        }
    }
}

#[cfg(test)]
mod typed_refusal_tests {
    use super::*;
    #[test]
    fn typed_refusals_keep_unknown_statuses_and_codes_untyped() {
        use safe_cex_engine::classify::{self, Intent, Native, NativeCode, Released};
        for (code, cause) in [(-5022, "POST_ONLY_WOULD_TAKE")] {
            let native = Native {
                code: NativeCode::Int(code),
                message: "localized native text",
            };
            for status in [200, 400, 408, 429, 500, 503] {
                let response = safe_cex_engine::Response {
                    status,
                    headers: "",
                    body: "",
                };
                let fact = classify::fact(
                    &BINANCE,
                    Intent::Place,
                    Released::Response(&response),
                    Some(&native),
                    "unchanged text",
                );
                let wire = serde_json::to_value(fact.error()).unwrap();
                if matches!(status, 200 | 400) {
                    assert_eq!(wire["causeCode"], cause, "code {code}");
                    assert_eq!(wire["kind"], "rejected");
                    assert_eq!(wire["outcome"], "rejected");
                } else {
                    assert!(wire.get("causeCode").is_none());
                    assert_eq!(wire["outcome"], "unknown");
                }
                assert_eq!(wire["message"], "unchanged text");
            }
        }
        let native = Native {
            code: NativeCode::Int(99999999),
            message: "No position Post Only",
        };
        let response = safe_cex_engine::Response {
            status: 200,
            headers: "",
            body: "",
        };
        assert!(
            classify::fact(
                &BINANCE,
                Intent::Place,
                Released::Response(&response),
                Some(&native),
                "native"
            )
            .error()
            .cause_code
            .is_none()
        );
    }
}
