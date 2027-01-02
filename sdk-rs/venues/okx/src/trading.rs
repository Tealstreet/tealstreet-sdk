//! Each command is one Preflight and one streamed serial Plan: ordered,
//! non-retried writes, each call bounded on its own.
use crate::{Okx, Pending, sign, wire};
use safe_cex_engine::cancel_split::{
    CancelGroup, HELD_LEG, PART_FILLED_LEG, kept_leg, rows_by_order,
};
use safe_cex_engine::classify::{
    BatchItem, CodeTable, Intent, Key, Native, NativeCode, Released, Row, SatisfiedIntent, Verdict,
    WriteFact,
};
use safe_cex_engine::error::{ErrorCause, GONE_ORDER_TEXT, already_filled, closed_unconfirmed};
use safe_cex_engine::gone_order::OrderEnd;
use safe_cex_engine::log::Level;
use safe_cex_engine::model::*;
use safe_cex_engine::protective_amend::{attached_leg_refusal, fresh_reference};
use safe_cex_engine::request_context::plan::{SerialCall, SerialPolicy, Slot};
use safe_cex_engine::request_context::{
    Context, Credential, HttpOwnerRetirement, Operation, Plan, Policy, Preflight, PreflightPolicy,
    PreflightPurpose, ReconciliationData, RetryPolicy, WriteResult,
};
use safe_cex_engine::setting_holds::SettingKey;
use safe_cex_engine::text::JoinWith;
use safe_cex_engine::write_plan::{
    AppliedEffect, Element, ElementOutcome, ElementOutcomes, ElementResult, LegRole, WritePlan,
};
use safe_cex_engine::{
    Command, CommandId, CredentialSlot, Cx, ErrorKind, Method, Outcome, Response, VenueError, num,
};
use serde::Serialize;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};

pub(crate) const BROKER: &str = "4415b2ef965e42BC";

/// OKX takes `tag` as up to 16 case-sensitive alphanumerics, and the code also
/// prefixes a 32-character `clOrdId`; a broker code outside that never reaches the venue.
pub(crate) fn valid_broker_code(id: &str) -> bool {
    (1..=16).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric())
}
const UNKNOWN_OUTCOME_TEXT: &str =
    "We couldn’t confirm this change. Check your open orders before trying again.";
const UNKNOWN_LEVERAGE_TEXT: &str =
    "We couldn’t confirm this leverage change. Check your leverage before trying again.";
const UNKNOWN_MODE_TEXT: &str =
    "We couldn’t confirm this position mode change. Check your position mode before trying again.";

/// An `algoClOrdId` another live order still holds.
const ID_TAKEN: &str = "51068";
/// Every write is one call with its own 20 s bound; only a 50113 signature
/// refusal, which executed nothing, is re-signed and sent once more.
const SERIAL: SerialCall = SerialCall {
    auth: safe_cex_engine::request_context::plan::CallAuth::Preflight,
    operation: Operation::Mutation,
    timeout_ms: 20_000,
    attempts: 2,
    pacing: None,
};

/// OKX's native write codes. 51xxx are trading-rule refusals, and the listed
/// 50xxx are documented pre-processing refusals. Unavailable, timeout, busy and
/// system errors prove nothing, and an unlisted code is not proof of refusal.
pub(crate) const CODES: CodeTable = CodeTable {
    // Rows match first to last, so the exact codes below win over the 51xxx range.
    rows: &[
        // 51169: No position in this direction to reduce/close.
        // https://www.okx.com/docs-v5/en/#error-code-trade-class
        Row {
            key: Key::Int(51169),
            verdict: Verdict::RefusedCause(safe_cex_engine::ErrorCause::ReduceOnlyNoPosition),
            only: None,
        },
        // docs-v5: filled, canceled or absent. This proves Cancel only, not
        // which terminal state a later order frame or census will publish.
        Row {
            key: Key::Int(51400),
            verdict: Verdict::Satisfied(SatisfiedIntent::Cancel),
            only: Some(Intent::Cancel),
        },
        // Timed out or down, in the trading range: "does not mean that the request
        // was successful or failed".
        unknown(51149, ErrorKind::Timeout),
        unknown(51054, ErrorKind::Timeout),
        unknown(51412, ErrorKind::Timeout),
        unknown(51767, ErrorKind::VenueUnavailable),
        refused(51000, ErrorKind::InvalidInput),
        // Documented definite refusals (docs-v5 "Error Code"): nothing was placed.
        refused(50002, ErrorKind::InvalidInput),
        refused(50006, ErrorKind::InvalidInput),
        refused(50009, ErrorKind::AuthPermission),
        refused(50027, ErrorKind::AuthPermission),
        refused(54000, ErrorKind::Rejected),
        refused(59000, ErrorKind::Rejected),
        // Settings refusals (docs-v5 "Error Code", Account): the leverage or
        // account mode was left unchanged, e.g. 59669 while cross TP/SL orders rest.
        refused(59001, ErrorKind::Rejected),
        refused(59002, ErrorKind::Rejected),
        refused(59101, ErrorKind::Rejected),
        refused(59102, ErrorKind::InvalidInput),
        refused(59104, ErrorKind::InvalidInput),
        refused(59105, ErrorKind::InvalidInput),
        refused(59107, ErrorKind::Rejected),
        refused(59109, ErrorKind::InsufficientBalance),
        refused(59112, ErrorKind::Rejected),
        refused(59128, ErrorKind::InvalidInput),
        refused(59132, ErrorKind::Rejected),
        refused(59133, ErrorKind::InsufficientBalance),
        refused(59134, ErrorKind::Rejected),
        refused(59135, ErrorKind::Rejected),
        refused(59136, ErrorKind::Rejected),
        refused(59137, ErrorKind::Rejected),
        refused(59138, ErrorKind::Rejected),
        refused(59139, ErrorKind::Rejected),
        refused(59247, ErrorKind::InvalidInput),
        refused(59668, ErrorKind::Rejected),
        refused(59669, ErrorKind::Rejected),
        refused(59670, ErrorKind::Rejected),
        // Balance and margin refusals (place, amend, and account-wide).
        refused(51008, ErrorKind::InsufficientBalance),
        refused(51119, ErrorKind::InsufficientBalance),
        refused(51127, ErrorKind::InsufficientBalance),
        refused(51131, ErrorKind::InsufficientBalance),
        refused(51502, ErrorKind::InsufficientBalance),
        refused(59103, ErrorKind::InsufficientBalance),
        refused(59108, ErrorKind::InsufficientBalance),
        refused(59200, ErrorKind::InsufficientBalance),
        // Order rules the order itself broke: unknown instrument, price out of
        // its limit, size below the minimum or off the lot size, market order
        // value or amount over its cap.
        refused(51001, ErrorKind::InvalidInput),
        refused(51006, ErrorKind::InvalidInput),
        refused(51007, ErrorKind::InvalidInput),
        refused(51020, ErrorKind::InvalidInput),
        refused(51100, ErrorKind::InvalidInput),
        refused(51116, ErrorKind::InvalidInput),
        refused(51118, ErrorKind::InvalidInput),
        refused(51120, ErrorKind::InvalidInput),
        refused(51121, ErrorKind::InvalidInput),
        refused(51122, ErrorKind::InvalidInput),
        refused(51137, ErrorKind::InvalidInput),
        refused(51138, ErrorKind::InvalidInput),
        refused(51201, ErrorKind::InvalidInput),
        refused(51202, ErrorKind::InvalidInput),
        refused(51203, ErrorKind::InvalidInput),
        Row {
            key: Key::Range(51000, 51999),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        refused(50014, ErrorKind::InvalidInput),
        refused(50016, ErrorKind::InvalidInput),
        refused(50011, ErrorKind::RateLimited),
        refused(50061, ErrorKind::RateLimited),
        // The read side's documented key refusals (docs-v5 "Error Code", 501xx),
        // pinned equal by account::write_and_read_key_refusals_agree.
        refused(50101, ErrorKind::AuthInvalid),
        refused(50103, ErrorKind::AuthInvalid),
        refused(50104, ErrorKind::AuthInvalid),
        refused(50105, ErrorKind::AuthInvalid),
        refused(50111, ErrorKind::AuthInvalid),
        Row {
            key: Key::Int(50113),
            verdict: Verdict::RefusedResend(ErrorKind::AuthInvalid),
            only: None,
        },
        refused(50114, ErrorKind::AuthInvalid),
        refused(50119, ErrorKind::AuthInvalid),
        refused(50030, ErrorKind::AuthPermission),
        refused(50100, ErrorKind::AuthPermission),
        refused(50110, ErrorKind::AuthPermission),
        refused(50120, ErrorKind::AuthPermission),
    ],
    success: &[Key::Int(0)],
    unlisted: Verdict::Unknown(None),
    status: &[
        (401, Verdict::Refused(ErrorKind::AuthInvalid)),
        (403, Verdict::Refused(ErrorKind::AuthPermission)),
        (429, Verdict::Refused(ErrorKind::RateLimited)),
    ],
};
const fn unknown(code: i64, kind: ErrorKind) -> Row {
    Row {
        key: Key::Int(code),
        verdict: Verdict::Unknown(Some(kind)),
        only: None,
    }
}
const fn refused(code: i64, kind: ErrorKind) -> Row {
    Row {
        key: Key::Int(code),
        verdict: Verdict::Refused(kind),
        only: None,
    }
}
pub(crate) fn native<'a>(code: &'a str, message: &'a str) -> Native<'a> {
    Native {
        code: code.parse().map_or(NativeCode::Text(code), NativeCode::Int),
        message,
    }
}

/// One released Plan call, bound to its exact slot and leg.
pub struct Request {
    command: CommandId,
    slot: Slot,
    context: Context,
    path: &'static str,
}
struct Step {
    query: Option<String>,
    receipts: Vec<OrderIdentityReceipt>,
    path: &'static str,
    body: String,
    expected: usize,
    collect_ids: bool,
    write_index: Option<usize>,
    /// Reporting only: the row whose native acknowledgement is unproven.
    unknown_row: Option<usize>,
    /// An amend-algos call that cancels one leg of a two-leg algo; it settles
    /// as a cancellation of the named algo (AGT-98).
    leg_delete: bool,
    /// Reporting only: each receipt's part in a split bracket (AGT-214).
    roles: Vec<Option<LegRole>>,
    /// This step's part in an entry-cancel TP/SL cascade (TEAL-19).
    cascade: Option<CascadeStep>,
    /// Its own single row refused it with a 51xxx and named no order: the only
    /// reply that proves a placement created nothing.
    refused_by_row: bool,
}
/// The bracket-linked `algoClOrdId` a leg placement step would create.
fn placed_leg_link(step: &Step) -> Option<String> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Leg {
        algo_cl_ord_id: String,
    }
    if step.path != "/api/v5/trade/order-algo" || step.query.is_some() {
        return None;
    }
    let id = serde_json::from_str::<Leg>(&step.body).ok()?.algo_cl_ord_id;
    reserved_link_id(&id).then_some(id)
}
impl Step {
    /// A placement: a row naming an order says this write created it, while an
    /// amend or cancel row only echoes its target.
    fn creates(&self) -> bool {
        self.collect_ids
            && self.query.is_none()
            && matches!(
                self.path,
                "/api/v5/trade/batch-orders" | "/api/v5/trade/order-algo"
            )
    }
    fn cancels(&self) -> bool {
        self.leg_delete
            || matches!(
                self.path,
                "/api/v5/trade/cancel-batch-orders" | "/api/v5/trade/cancel-algos"
            )
    }
    /// The orders a cancel request names.
    fn requested(&self) -> Vec<Requested> {
        if self.leg_delete {
            serde_json::from_str(&self.body).map(|row| vec![row])
        } else {
            serde_json::from_str(&self.body)
        }
        .unwrap_or_default()
    }
}
#[derive(Default)]
pub struct TradingState {
    /// Reasons a test makes the engine refuse the next call, or that call's leg, with.
    #[cfg(test)]
    pub(crate) refused_calls: std::cell::RefCell<VecDeque<safe_cex_engine::request_context::Error>>,
    #[cfg(test)]
    pub(crate) refused_legs: std::cell::RefCell<VecDeque<safe_cex_engine::request_context::Error>>,
    jobs: HashMap<CommandId, Job>,
    pub acknowledged: HashMap<String, Acknowledged>,
    pub(crate) algo_orders: HashMap<String, ObservedAlgo>,
    /// Bracket links this client placed, by native id: an order update drops the
    /// acknowledgement, and may omit or change the client ID. Kept until the
    /// order is terminal, so no later placement evicts a live entry's (TEAL-19).
    links: HashMap<String, String>,
    /// Linked leg `algoClOrdId`s this client proved OKX never created: refused
    /// with a 51xxx, or never sent after the command stopped. Oldest first.
    absent_legs: VecDeque<String>,
    /// TP/SL orders OKX refused with 51023 for a position the store shows open, by position id (TEAL-1313).
    unmatched_stops: HashMap<String, UnmatchedStop>,
}
/// 51023: "Position doesn't exist". OKX keys a position by margin mode, so a wrong `tdMode` gets it too.
const NO_POSITION: &str = "51023";
/// How often OKX refused a TP/SL for one position since it last took one or the position last changed.
struct UnmatchedStop {
    held: Held,
    refusals: u32,
}
/// What makes a position the same one for `UnmatchedStop`.
#[derive(PartialEq)]
struct Held {
    side: PositionSide,
    margin_type: Option<MarginType>,
    entry_price: f64,
    /// OKX's own contract count: an inverse row's `contracts` follow the mark price.
    native_size: Option<f64>,
}
impl Held {
    fn of(cx: &Cx<'_, Pending>, position: &Position) -> Self {
        Self {
            side: position.side,
            margin_type: position.margin_type,
            entry_price: position.entry_price,
            native_size: cx.store.market(&position.symbol).and_then(|market| {
                num::native_position_size(
                    &num::NativeSizeInputs {
                        contracts: Some(position.contracts),
                        notional: Some(position.notional),
                        contracts_native: None,
                    },
                    &num::NativeSizeMarket {
                        contract_size: market.contract_size,
                        is_inverse: market.is_inverse,
                    },
                )
            }),
        }
    }
}
impl UnmatchedStop {
    /// From the second refusal every other stop names the other margin mode, never the same request for good.
    fn tries_other_mode(&self) -> bool {
        self.refusals >= 2 && self.refusals.is_multiple_of(2)
    }
}
/// The open position an order on `side` closes.
fn closed_position<'a>(
    cx: &'a Cx<'_, Pending>,
    symbol: &str,
    side: OrderSide,
) -> Option<&'a Position> {
    let closes = if side == OrderSide::Sell {
        PositionSide::Long
    } else {
        PositionSide::Short
    };
    cx.store
        .positions()
        .iter()
        .find(|p| p.symbol == symbol && p.side == closes && p.contracts > 0.0)
}
/// Past this an evicted leg reads as possibly in flight again, which fails closed.
const ABSENT_LEGS_KEPT: usize = 256;
const CONTRADICTED_PLACEMENT: &str =
    "OKX refused this order but named its ID. Check your open orders before trying again.";
impl TradingState {
    /// The instrument and algo family of a placed order whose row has not arrived.
    pub(crate) fn acknowledged_route(&self, id: &str) -> Option<(String, bool)> {
        let order = self.acknowledged.get(id)?;
        Some((order.inst_id.clone(), order.algo))
    }

    /// Every linked leg placement this ended job never created: the steps it left
    /// unsent, and its current one when that was refused or never sent.
    fn remember_absent_legs(&mut self, steps: &VecDeque<Step>, current_absent: bool) {
        let skip = usize::from(!current_absent);
        for id in steps.iter().skip(skip).filter_map(placed_leg_link) {
            if self.absent_legs.len() == ABSENT_LEGS_KEPT {
                self.absent_legs.pop_front();
            }
            self.absent_legs.push_back(id);
        }
    }
    /// Takes only the links, so it can run while a job is borrowed.
    fn remember_link(links: &mut HashMap<String, String>, id: &str, link: Option<&str>) {
        if let Some(link) = link {
            links.insert(id.to_owned(), link.to_owned());
        }
    }
    fn link(&self, id: &str) -> Option<&str> {
        self.links.get(id).map(String::as_str)
    }
    /// A terminal order needs no link: nothing can cancel it any more. Only a
    /// terminal stream row drops it; a read-back may itself be the conflicting one.
    pub(crate) fn forget_link(&mut self, id: &str) {
        self.links.remove(id);
    }
}
pub struct Acknowledged {
    pub(crate) symbol: String,
    inst_id: String,
    algo: bool,
    /// The full `clOrdId` of a bracket-linked entry, so its cancel reads it back
    /// and holds the read-back to this exact link (TEAL-19), or a split lot's
    /// unlinked marker, so its cancel warns (TEAL-185).
    link: Option<String>,
    /// What a bracket's entry and its own legs share (`leg_stem`).
    family: Option<String>,
    pub version: u64,
}
/// OKX's refusal of an edit whose target already ended: 51503 for an order, 51291
/// for an algo (TEALSTREET-NEXT-ENQ, F9N).
fn gone_code(path: &str, code: &str) -> bool {
    match path {
        "/api/v5/trade/amend-order" => code == "51503",
        "/api/v5/trade/amend-algos" => code == "51291",
        _ => false,
    }
}

struct Job {
    /// An amend that cancels a stop before placing its replacement.
    replacing_stop: Option<(String, OrderSide, OrderType)>,
    swap: Option<StopSwap>,
    lookup: Option<Box<AmendLookup>>,
    symbol_read: Option<Box<SymbolRead>>,
    /// Set at genuine entry; the Plan follows its admission.
    preflight: Option<Preflight>,
    plan: Option<Plan>,
    steps: VecDeque<Step>,
    writes: Option<WritePlan>,
    pending_write: Option<usize>,
    ids: Vec<String>,
    finish: Finish,
    optimistic: Vec<(String, OrderStatus)>,
    continue_cancel_errors: bool,
    /// Every settled cancel row across this job's batches (AGT-69).
    cancel_report: CancelReport,
    /// A step took effect, so a later rejection cannot mean nothing happened.
    effective: bool,
    /// Linked unfilled entries whose legs follow their cancellation (TEAL-19).
    cascade: Vec<Cascade>,
    /// Split brackets this cancel touches: their legs follow only every lot.
    brackets: Vec<Bracket>,
    /// Native ids of every regular order this command cancels, cascade read or not.
    cancelling_regular: Vec<String>,
    /// Gone entries' reads sent under the bound now held.
    bounded_reads: usize,
    /// Ids cancelled from a kept copy, whose row a snapshot dropped (TEAL-289).
    lost: Vec<String>,
    /// The order ids this plain cancel was asked for, leg suffixes kept.
    named: Vec<String>,
}
/// An entry cancelled with zero fill takes its standalone TP/SL legs with it.
struct Cascade {
    entry: String,
    inst_id: String,
    /// Native algo ids this command cancels anyway.
    cancelling: Vec<String>,
    /// The entry's full `clOrdId` as placed, from the store or the placement ack.
    /// Empty when the row had no client ID: the read-back alone decides.
    known: String,
    /// From the entry's read-back: its link stem and side, and whether it is
    /// past the window in which a leg placement could still be in flight.
    link: String,
    side: String,
    pos_side: String,
    settled: bool,
    /// Its read-back has been answered.
    read: bool,
}
/// A split bracket's lots share one stop-loss and one take-profit sized to the
/// whole amount, so its legs are cancelled only once every lot is confirmed
/// cancelled with zero fill. A live or filled lot keeps them (TEAL-185).
struct Bracket {
    /// The legs' stem.
    stem: String,
    /// Any lot's client ID: each sibling's differs only in its index.
    lot: String,
    total: usize,
    legs: &'static [OrderType],
    /// Lots confirmed cancelled with zero fill, by index (1-based).
    confirmed: Vec<bool>,
    /// A lot keeps the legs, or couldn't be confirmed: no leg is touched.
    stopped: bool,
    legs_read: bool,
    /// The first cancelled lot confirmed: its read-back carries the side and
    /// window the legs are checked against, and names them.
    cascade: Option<usize>,
}
impl Bracket {
    fn lot_id(&self, index: usize) -> String {
        with_lot_index(&self.lot, index)
    }
    fn lot_unknown(&self, entry: &str, index: usize, name: &str, reason: &str) -> String {
        format!(
            "OKX couldn’t confirm {name}, part {index} of {} of the same split entry as {entry}, was cancelled unfilled ({reason}), so the stop-loss or take-profit attached to them may still be open. Cancel them if you no longer want them",
            self.total
        )
    }
}
/// The bracket a split lot belongs to, added on first sight.
fn bracket_for(job: &mut Job, link: EntryLink, lot: String) -> usize {
    if let Some(found) = job.brackets.iter().position(|b| b.stem == link.stem) {
        return found;
    }
    let (_, total) = link.lot.expect("a split lot");
    job.brackets.push(Bracket {
        stem: link.stem,
        lot,
        total,
        legs: link.legs,
        confirmed: vec![false; total + 1],
        stopped: false,
        legs_read: false,
        cascade: None,
    });
    job.brackets.len() - 1
}
/// The next read a split bracket needs: a sibling lot not yet confirmed and not
/// read by its own entry step, or, once every lot is confirmed, its legs.
fn advance(job: &mut Job, cx: &Cx<'_, Pending>, b: usize) -> Vec<Step> {
    let bracket = &job.brackets[b];
    let Some(owner) = bracket
        .cascade
        .filter(|_| !bracket.stopped && !bracket.legs_read)
    else {
        return Vec::new();
    };
    let open: Vec<usize> = (1..=bracket.total)
        .filter(|lot| !bracket.confirmed[*lot])
        .collect();
    if open.is_empty() {
        job.brackets[b].legs_read = true;
        let legs = job.brackets[b].legs;
        return leg_reads(job, cx, owner, legs);
    }
    // A lot this command cancelled is decided by its own read-back.
    let pending = |id: &str| job.cascade.iter().any(|c| !c.read && c.known == id);
    let Some(lot) = open.into_iter().find(|lot| !pending(&bracket.lot_id(*lot))) else {
        return Vec::new();
    };
    let query = format!(
        "instId={}&clOrdId={}",
        safe_cex_engine::url::encode_component(&job.cascade[owner].inst_id),
        safe_cex_engine::url::encode_component(&bracket.lot_id(lot))
    );
    match step("/api/v5/trade/order", &(), 0, false) {
        Ok(mut read) => {
            read.query = Some(query);
            read.cascade = Some(CascadeStep::Lot(b, lot));
            vec![read]
        }
        Err(error) => {
            let name = format!("the order with client ID {}", bracket.lot_id(lot));
            let message = bracket.lot_unknown(&job.cascade[owner].entry, lot, &name, &error);
            job.cancel_report.unconfirmed.push(message);
            job.brackets[b].stopped = true;
            Vec::new()
        }
    }
}
/// Reads each leg a confirmed-cancelled entry names, by its linked `algoClOrdId`,
/// skipping a leg this command already cancels.
fn leg_reads(
    job: &mut Job,
    cx: &Cx<'_, Pending>,
    index: usize,
    legs: &'static [OrderType],
) -> Vec<Step> {
    let mut reads = Vec::new();
    let cascade = &job.cascade[index];
    for &kind in legs {
        let expected = format!("{}{}", cascade.link, leg_mark(kind));
        if cx.store.orders().iter().any(|o| {
            o.client_order_id.as_deref() == Some(expected.as_str())
                && cascade.cancelling.iter().any(|c| c == native_id(&o.id))
        }) {
            continue;
        }
        let mut read = match step("/api/v5/trade/order-algo", &(), 0, false) {
            Ok(read) => read,
            Err(error) => {
                job.cancel_report
                    .unconfirmed
                    .push(cascade.leg_unknown(kind, &error));
                continue;
            }
        };
        read.query = Some(format!(
            "algoClOrdId={}",
            safe_cex_engine::url::encode_component(&expected)
        ));
        read.cascade = Some(CascadeStep::Leg(index, kind));
        reads.push(read);
    }
    reads
}
/// Each cascade call, resolved from OKX itself so a lagging store never hides a leg.
#[derive(Clone, Copy)]
enum CascadeStep {
    /// The cancelled entry's own row: its link and its fill.
    Entry(usize),
    /// One possible leg, read by its linked `algoClOrdId`.
    Leg(usize, OrderType),
    /// A split bracket's sibling lot this command didn't cancel, by its index.
    Lot(usize, usize),
    /// The cancel of one live leg.
    Cancel(usize, OrderType),
    /// An entry OKX answered 51400 for, by its place in `cancelling_regular`, read before
    /// the cancels of its own named legs (TEAL-1361).
    Gone(usize),
}
impl Cascade {
    /// Known as a bracket: placed with a link, or an ID-less entry whose
    /// read-back revealed one.
    fn bracket(&self) -> bool {
        !self.known.is_empty() || !self.link.is_empty()
    }
    fn unconfirmed(&self, reason: &str) -> String {
        format!(
            "OKX couldn’t confirm entry {} was cancelled unfilled ({reason}), so any stop-loss or take-profit attached to it may still be open. Cancel them if you no longer want them",
            self.entry
        )
    }
    fn leg_unknown(&self, kind: OrderType, reason: &str) -> String {
        format!(
            "OKX couldn’t confirm the {} of cancelled entry {} was cancelled ({reason}), so it may still be open. Check your open orders and cancel it if it’s still there",
            leg_name(kind),
            self.entry
        )
    }
}
/// Terminal text is budgeted (about 4 KB): past that, every linked entry this
/// cancel covered is named compactly instead, so none drops off the end.
const NOTE_BUDGET: usize = 3_500;
/// Without a cascade or an unlinked lot the detail is the plain cancel report.
fn bounded_notes(cascade: &[Cascade], unlinked: &[String], notes: Vec<String>) -> String {
    let mut detailed = String::new();
    for note in &notes {
        // A whole sentence brings its own full stop.
        if !detailed.is_empty() {
            detailed.push_str(if detailed.ends_with('.') { " " } else { ". " });
        }
        detailed.push_str(note);
    }
    let cascade: Vec<&str> = cascade
        .iter()
        .filter(|c| c.bracket())
        .map(|c| c.entry.as_str())
        .chain(unlinked.iter().map(String::as_str))
        .collect();
    if detailed.len() <= NOTE_BUDGET || cascade.is_empty() {
        return detailed;
    }
    let mut text = "OKX couldn’t confirm every order this cancel covered was cancelled, \
        including the stop-loss and take-profit of its entries. Check your open orders, \
        including the stop-loss and take-profit of entries"
        .to_owned();
    let mut listed = 0;
    for entry in &cascade {
        if text.len() + entry.len() + 24 > NOTE_BUDGET {
            break;
        }
        text.push_str(if listed == 0 { " " } else { ", " });
        text.push_str(entry);
        listed += 1;
    }
    if listed < cascade.len() {
        text.push_str(&format!(" and {} more", cascade.len() - listed));
    }
    text
}
/// What every cascade call this job still owes leaves unknown, by name.
fn cascade_notes(job: &Job) -> Vec<String> {
    job.steps
        .iter()
        .filter_map(|step| step.cascade)
        // An ID-less entry not yet read back is no known bracket: nothing to name.
        .filter(|step| match *step {
            CascadeStep::Entry(index)
            | CascadeStep::Leg(index, _)
            | CascadeStep::Cancel(index, _) => job.cascade[index].bracket(),
            CascadeStep::Lot(..) => true,
            // Its legs' cancels still wait behind it, and each has its own row.
            CascadeStep::Gone(_) => false,
        })
        .map(|step| match step {
            CascadeStep::Gone(_) => unreachable!("filtered out above"),
            CascadeStep::Entry(index) => job.cascade[index].unconfirmed("not checked"),
            CascadeStep::Leg(index, kind) | CascadeStep::Cancel(index, kind) => {
                job.cascade[index].leg_unknown(kind, "not confirmed")
            }
            CascadeStep::Lot(bracket, lot) => {
                let bracket = &job.brackets[bracket];
                let entry = bracket
                    .cascade
                    .map_or("", |c| job.cascade[c].entry.as_str());
                let name = format!("the order with client ID {}", bracket.lot_id(lot));
                bracket.lot_unknown(entry, lot, &name, "not checked")
            }
        })
        .collect()
}
/// A cancellation's per-row results across its batches, so a partial batch
/// never hides the later algo batch and the terminal names what is still open.
#[derive(Default)]
struct CancelReport {
    /// A cascaded leg's display name by its requested native id.
    names: HashMap<String, String>,
    /// Legs left open because their entry's zero fill wasn't proven (TEAL-19), and named
    /// entries that turned out filled.
    unconfirmed: Vec<String>,
    /// Entries too large to link, whose legs stay: each counts against the budget.
    unlinked: Vec<String>,
    /// Each row by the native ID of its order.
    outcomes: Vec<(Option<String>, ElementOutcome)>,
    /// A named entry's own named stop or take-profit: (entry, algo), by native ID.
    linked: Vec<(String, String)>,
    left: Vec<String>,
    first_code: Option<String>,
    /// The terminal's "still open" summary, appended to the projected message.
    note: Option<String>,
}
impl CancelReport {
    fn record(&mut self, outcomes: ElementOutcomes, acks: &[Ack<'_>], requested: &[Requested]) {
        self.outcomes.extend(own_rows(requested, outcomes.0));
        for (ack, target) in acks.iter().zip(requested) {
            if matches!(ack.s_code, "" | "0" | "51400") {
                continue;
            }
            self.first_code.get_or_insert_with(|| ack.s_code.to_owned());
            let name = self
                .names
                .get(target.id())
                .map_or(target.id(), String::as_str);
            self.left
                .push(format!("{name}: {} (code {})", ack.s_msg, ack.s_code));
        }
    }
    /// Diagnostics a terminal failure must still carry, drained once.
    fn notes(&mut self) -> Vec<String> {
        let notes = self.pending_notes();
        self.left.clear();
        self.unconfirmed.clear();
        notes
    }
    fn pending_notes(&self) -> Vec<String> {
        let mut notes = Vec::new();
        if !self.left.is_empty() {
            notes.push(format!("OKX left open: {}", self.left.join_with("; ")));
        }
        notes.extend(self.unconfirmed.iter().cloned());
        notes
    }
    /// The terminal refusal, whose rows `end` adds, when any target was definitively refused.
    fn refusal(&mut self, status: u16, cascade: &[Cascade]) -> Option<VenueError> {
        if self.left.is_empty() && self.unconfirmed.is_empty() {
            return None;
        }
        let notes = (!self.left.is_empty())
            .then(|| {
                format!(
                    "OKX left {} of {} orders open: {}",
                    self.left.len(),
                    self.outcomes.len(),
                    self.left.join_with("; ")
                )
            })
            .into_iter()
            .chain(self.unconfirmed.iter().cloned())
            .collect::<Vec<_>>();
        let message = bounded_notes(cascade, &self.unlinked, notes);
        self.left.clear();
        self.unconfirmed.clear();
        self.note = Some(message.clone());
        Some(rejection(message, self.first_code.as_deref(), status))
    }

    /// An entry's own row said how it ended, so its result no longer waits to be confirmed.
    fn gone_entry_ended(&mut self, entry: &str, end: OrderEnd, symbol: &str) {
        let mut rows = self.outcomes.iter_mut();
        let Some((_, row)) = rows.find(|(id, _)| id.as_deref() == Some(entry)) else {
            return;
        };
        row.result = match end {
            OrderEnd::Cancelled => ElementResult::Applied {
                effect: AppliedEffect::Cancel,
                target_order_id: Some(entry.to_owned()),
                position_key: None,
            },
            OrderEnd::Filled(amount) => {
                let error = already_filled(symbol, amount);
                let said = error.message.trim_end_matches('.');
                self.unconfirmed.push(said.to_owned());
                ElementResult::NotSent {
                    error: Some(Box::new(error)),
                }
            }
            OrderEnd::Triggered => return,
        };
    }

    /// A live or filled entry keeps its stop: takes the legs of `entries` out of the cancels
    /// still to be sent, and reports each as not sent with `why`.
    fn hold_legs(&mut self, entries: &[&str], why: &str, steps: &mut VecDeque<Step>) {
        let held: Vec<String> = (self.linked.iter())
            .filter(|(entry, _)| entries.contains(&entry.as_str()))
            .map(|(_, algo)| algo.clone())
            .collect();
        if held.is_empty() {
            return;
        }
        steps.retain_mut(|step| {
            if step.cascade.is_some() || !step.cancels() {
                return true;
            }
            let (kept, out): (Vec<Requested>, Vec<Requested>) = (step.requested().into_iter())
                .partition(|row| !held.iter().any(|id| id == row.id()));
            if out.is_empty() {
                return true;
            }
            for row in out {
                if why == PART_FILLED_LEG {
                    self.unconfirmed.push(kept_leg(row.id(), why));
                } else {
                    self.left.push(format!("{}: {why}", row.id()));
                }
                let error = VenueError::new(why).outcome(Outcome::NotSent);
                let result = ElementResult::NotSent {
                    error: Some(Box::new(error)),
                };
                self.outcomes
                    .push((Some(row.id().to_owned()), cancel_row(result)));
            }
            let Ok(body) = serde_json::to_string(&kept) else {
                return false;
            };
            step.body = body;
            step.expected = kept.len();
            !kept.is_empty()
        });
    }
}
/// 51400 covers a filled entry, whose stop now protects a position. So an entry with a named leg
/// still to cancel is read first, and only a cancel with nothing filled lets that leg go.
/// The read waits behind the plain cancels, which no slow answer may hold up.
fn read_gone_entries(job: &mut Job, acks: &[Ack<'_>], requested: &[Requested]) {
    let regular = |step: &Step| step.path == "/api/v5/trade/cancel-batch-orders";
    let at = (job.steps.iter().position(|step| !regular(step))).unwrap_or(job.steps.len());
    for (ack, target) in acks.iter().zip(requested) {
        let entry = target.id();
        if ack.s_code != "51400" || !(job.cancel_report.linked.iter()).any(|(own, _)| own == entry)
        {
            continue;
        }
        let index = job.cancelling_regular.iter().position(|own| own == entry);
        match (index, step("/api/v5/trade/order", &(), 0, false)) {
            (Some(index), Ok(mut read)) => {
                read.query = Some(format!(
                    "instId={}&ordId={}",
                    safe_cex_engine::url::encode_component(&target.inst_id),
                    safe_cex_engine::url::encode_component(entry)
                ));
                read.cascade = Some(CascadeStep::Gone(index));
                job.steps.insert(at, read);
            }
            _ => job
                .cancel_report
                .hold_legs(&[entry], HELD_LEG, &mut job.steps),
        }
    }
}
/// Unanswered reads of 5 s each that one bound of 120 s has room for.
const READS_PER_BOUND: usize = 20;
/// Takes the bound for a gone entry's read only as that read goes out: with it, a lost read
/// stops nothing else. A read that came back in time lets the next one take a new bound. An
/// entry whose read gets none keeps its legs.
fn admit_gone_read(cx: &mut Cx<'_, Pending>, job: &mut Job, context: &Context) {
    while let Some(CascadeStep::Gone(index)) = job.steps.front().and_then(|step| step.cascade) {
        // Kept while a write is uncertain: then its reads still count.
        if job.bounded_reads > 0
            && cx.now < context.deadline()
            && cx.end_independent_writes(context)
        {
            job.bounded_reads = 0;
        }
        let bounded = match job.bounded_reads {
            0 => (cx.plan_independent_writes(context, 120, 120_000)).is_ok(),
            reads => reads < READS_PER_BOUND,
        };
        if bounded {
            job.bounded_reads += 1;
            return;
        }
        job.steps.pop_front();
        let entry = job.cancelling_regular[index].clone();
        (job.cancel_report).hold_legs(&[&entry], HELD_LEG, &mut job.steps);
    }
}
/// The bound is not for the orders the trader named, nor one read's for another entry's legs.
fn end_cleanup(cx: &mut Cx<'_, Pending>, job: &mut Job, context: &Context) {
    let next = job.steps.front().and_then(|step| step.cascade);
    if matches!(next, Some(CascadeStep::Gone(_))) {
        return;
    }
    let read = std::mem::take(&mut job.bounded_reads) > 0;
    if read || next.is_none() {
        cx.end_independent_writes(context);
    }
}
fn own_rows(
    requested: &[Requested],
    rows: Vec<ElementOutcome>,
) -> impl Iterator<Item = (Option<String>, ElementOutcome)> {
    let ids = requested.iter().map(|row| Some(row.id().to_owned()));
    ids.zip(rows)
}
/// One job takes every order of a cancel: it batches plain orders, then algos, settles row by
/// row and cancels every entry before a leg.
pub(crate) const SHARED_CANCEL: CancelGroup = CancelGroup {
    key: 1,
    max: usize::MAX,
    one_symbol: false,
};
/// A cancel that ends early still has a row for each of its orders: the earlier batches', the
/// failed batch's own or `failed` for each, and those of the batches that were never sent.
fn cut_cancel_rows(
    job: &Job,
    own: Vec<ElementOutcome>,
    failed: &ElementResult,
) -> Vec<ElementOutcome> {
    let requested = |step: &Step| match step.cascade {
        None => step.requested(),
        Some(_) => Vec::new(),
    };
    let all =
        |ids: &[Requested], result: &ElementResult| vec![cancel_row(result.clone()); ids.len()];
    let mut rows = job.cancel_report.outcomes.clone();
    let mut steps = job.steps.iter();
    let current = steps.next().map(requested).unwrap_or_default();
    if current.is_empty() {
        // A cascade's own cancel is for no order the command names.
        rows.extend(own.into_iter().map(|row| (None, row)));
    } else if own.len() == current.len() {
        rows.extend(own_rows(&current, own));
    } else {
        rows.extend(own_rows(&current, all(&current, failed)));
    }
    for ids in steps.map(requested) {
        rows.extend(own_rows(
            &ids,
            all(&ids, &ElementResult::NotSent { error: None }),
        ));
    }
    rows_by_order(&job.named, rows)
}
fn cancel_row(result: ElementResult) -> ElementOutcome {
    ElementOutcome {
        element: Element {
            index: 0,
            client_order_id: None,
            role: None,
        },
        result,
    }
}
#[derive(Clone, Copy, PartialEq)]
enum LookupStage {
    Order,
    Ticker,
}
/// Cancel All on a stale list first reads the symbol's resting orders from OKX,
/// then cancels what that read lists; an unread list cancels nothing (TEAL-935).
struct SymbolRead {
    symbol: String,
    inst_id: String,
    /// The `ORDER_KINDS` list being read.
    kind: usize,
    /// Native id and algo family of every working row read so far.
    listed: Vec<(String, bool)>,
}
/// OKX's pending-order lists answer at most this many rows a page.
const PENDING_PAGE: usize = 100;
struct AmendLookup {
    stage: LookupStage,
    order: Order,
    price: Option<f64>,
    amount: Option<f64>,
}
#[derive(Clone, PartialEq)]
pub(crate) struct ObservedAlgo {
    pub order: Order,
    pub trigger: bool,
    trigger_price: Option<f64>,
    trailing: Option<TrailingOrder>,
}
impl ObservedAlgo {
    pub(crate) fn new(row: &wire::OrderRow<'_>, order: &Order) -> Option<Self> {
        if !matches!(
            row.ord_type,
            "trigger" | "conditional" | "oco" | "move_order_stop"
        ) {
            return None;
        }
        let trailing = (row.ord_type == "move_order_stop").then(|| TrailingOrder {
            inst_id: row.inst_id.into(),
            td_mode: row.td_mode.into(),
            side: row.side.into(),
            pos_side: row.pos_side.into(),
            ccy: row.ccy.into(),
            tag: row.tag.into(),
            ord_type: "move_order_stop",
            sz: row.sz.into(),
            reduce_only: row.reduce_only,
            algo_cl_ord_id: row.algo_cl_ord_id.into(),
            active_px: row.active_px.into(),
            callback_ratio: row.callback_ratio.into(),
            callback_spread: row.callback_spread.into(),
        });
        Some(Self {
            order: order.clone(),
            trigger: row.ord_type == "trigger",
            trigger_price: row
                .move_trigger_px
                .parse::<f64>()
                .ok()
                .filter(|n| n.is_finite() && *n > 0.),
            trailing,
        })
    }
}
#[derive(Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct TrailingOrder {
    inst_id: String,
    td_mode: String,
    side: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pos_side: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    ccy: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    tag: String,
    ord_type: &'static str,
    sz: String,
    reduce_only: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    algo_cl_ord_id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    active_px: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    callback_ratio: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    callback_spread: String,
}
impl TrailingOrder {
    fn valid(&self) -> bool {
        let positive = |s: &str| s.parse::<f64>().is_ok_and(|n| n.is_finite() && n > 0.);
        matches!(self.td_mode.as_str(), "cross" | "isolated" | "cash")
            && matches!(self.pos_side.as_str(), "" | "net" | "long" | "short")
            && positive(&self.sz)
            && (self.active_px.is_empty() || positive(&self.active_px))
            && ((positive(&self.callback_spread) && self.callback_ratio.is_empty())
                || (positive(&self.callback_ratio) && self.callback_spread.is_empty()))
    }
}
#[derive(PartialEq)]
enum SwapPhase {
    Cancel,
    Replace,
    Restore,
}
/// A stop OKX can't change in place: cancelled, replaced, and put back if that is refused.
struct StopSwap {
    source: SwapSource,
    phase: SwapPhase,
    /// The old order's put-back, then the same one under a fresh ID.
    restore: VecDeque<Step>,
    /// OKX still held the old order's ID, so its put-back went out under a fresh one.
    renamed: bool,
    /// The bracket the old order belongs to, taken before its cancel ends it.
    link: Option<String>,
    /// Why the replacement isn't there: OKX refused it, or it never left.
    refusal: Option<VenueError>,
}
/// How the swap's last write ended.
#[derive(Clone, Copy, PartialEq)]
enum SwapEnd {
    Unknown,
    Refused,
    NotSent,
}
enum SwapSource {
    Trailing(Box<TrailingSource>),
    Pair(Box<PairSource>),
}
struct TrailingSource {
    original: ObservedAlgo,
    replacement: TrailingOrder,
    quote: Option<(f64, f64)>,
}
impl StopSwap {
    /// `None` until the old order's cancel landed: it may still stand.
    /// Then it names what is left with nothing proven in the old order's place.
    fn left_behind(&self, end: SwapEnd) -> Option<String> {
        let restoring = match self.phase {
            SwapPhase::Cancel => return None,
            SwapPhase::Replace => false,
            SwapPhase::Restore => true,
        };
        let old = self.source.old();
        let symbol = &old.symbol;
        let what = if old.kind == OrderType::TakeProfit {
            "take profit"
        } else {
            "stop"
        };
        let trailing = matches!(self.source, SwapSource::Trailing(_));
        Some(match (trailing, end) {
            (true, SwapEnd::Unknown) if restoring && self.refused() => format!(
                "Your {symbol} replacement {what} was declined, and restoring the original wasn’t confirmed. Check your open orders before adding protection."
            ),
            (true, SwapEnd::Unknown) => "Your old trailing stop was cancelled, but its replacement wasn’t confirmed, so this position may have no stop. Check your open orders before adding another stop.".into(),
            (true, _) => "The old OKX trailing stop was canceled and could not be replaced; the position is unprotected".into(),
            (false, SwapEnd::Unknown) if !restoring => "Your open order was cancelled, but its replacement wasn’t confirmed, so both your take profit and stop loss may be gone. Check your open orders before adding another.".into(),
            // The web's `linked-pair-*` texts, word for word.
            (false, SwapEnd::Unknown) if self.refused() => format!(
                "Your {symbol} {what} was cancelled and OKX declined the linked pair. Putting the {what} back wasn’t confirmed. Check your open orders before adding protection."
            ),
            (false, SwapEnd::Unknown) => format!(
                "Your {symbol} {what} was cancelled, but the linked pair was not sent. Putting the {what} back wasn’t confirmed. Check your open orders before adding protection."
            ),
            (false, SwapEnd::Refused) if !restoring => format!(
                "Your {symbol} {what} was removed: its replacement was refused, please re-place it"
            ),
            (false, SwapEnd::Refused) if self.refused() => "Your open order was cancelled, but its replacement and the put-back were both refused, so these coins have no take profit or stop loss".into(),
            (false, SwapEnd::NotSent) if self.refused() => format!(
                "Your {symbol} {what} was cancelled, OKX declined the linked pair, and the {what} could not be put back. These coins have no protection; please re-place it."
            ),
            (false, _) => format!(
                "Your {symbol} {what} was cancelled, but the linked pair was not sent and the {what} could not be put back. These coins have no protection; please re-place it."
            ),
        })
    }
    /// `message` when the put-back couldn't be prepared either. A pair's last sentence says so
    /// itself, so only the second reason is added, if it is another one.
    fn unprepared(&self, message: &str, reason: safe_cex_engine::request_context::Error) -> String {
        let reason = reason.to_string();
        match self.source {
            SwapSource::Trailing(_) => {
                format!("{message}; restoring the original order couldn’t be prepared: {reason}")
            }
            SwapSource::Pair(_) if message == reason => reason,
            SwapSource::Pair(_) => format!("{message}; {reason}"),
        }
    }
    /// Whether OKX itself refused the replacement.
    fn refused(&self) -> bool {
        (self.refusal.as_ref()).is_some_and(|error| error.outcome == Some(Outcome::Rejected))
    }
}
/// A Spot stop or take profit a linked pair takes the place of (TEAL-1285).
struct PairSource {
    resting: Order,
    stop_loss: f64,
    take_profit: f64,
}
impl SwapSource {
    fn restored(&self) -> &'static str {
        match self {
            Self::Trailing(_) => "the original OKX trailing stop was restored",
            Self::Pair(_) => "your original order was put back",
        }
    }

    /// The order being replaced.
    fn old(&self) -> &Order {
        match self {
            Self::Trailing(trailing) => &trailing.original.order,
            Self::Pair(pair) => &pair.resting,
        }
    }

    /// A pair OKX is bound to refuse must not cost the trader the order it replaces.
    fn pair_ready(&self, store: &safe_cex_engine::Store, now: f64) -> Result<(), String> {
        let Self::Pair(pair) = self else {
            return Ok(());
        };
        let current = store.order(&pair.resting.id).filter(|current| {
            let mut same = (*current).clone();
            same.status = pair.resting.status;
            same == pair.resting
                && matches!(
                    current.status,
                    OrderStatus::Open | OrderStatus::Updating | OrderStatus::Canceling
                )
        });
        if current.is_none() {
            return Err("The order to link has changed. Nothing was changed.".into());
        }
        let last = safe_cex_engine::protective_amend::fresh_reference(
            store,
            &pair.resting.symbol,
            StopTriggerType::LastPrice,
            now,
        )
        .ok_or("OKX needs a last price under 5 s old to link these orders. Nothing was changed.")?;
        if pair.stop_loss >= last || last >= pair.take_profit {
            return Err("The last price must be between the stop loss and the take profit. Nothing was changed.".into());
        }
        Ok(())
    }
}
enum Finish {
    Ids,
    Amend(String),
    Empty,
    Leverage(String, f64),
    Mode(bool),
}

impl Finish {
    fn unknown_text(&self) -> &'static str {
        match self {
            Finish::Leverage(..) => UNKNOWN_LEVERAGE_TEXT,
            Finish::Mode(_) => UNKNOWN_MODE_TEXT,
            _ => UNKNOWN_OUTCOME_TEXT,
        }
    }
}

impl Job {
    fn track_writes(&mut self) {
        if !matches!(self.finish, Finish::Ids) || self.swap.is_some() || self.lookup.is_some() {
            return;
        }
        let mut elements = Vec::new();
        for step in &mut self.steps {
            if !step.collect_ids || step.receipts.is_empty() {
                return;
            }
            step.write_index = Some(elements.len());
            for (row, receipt) in step.receipts.iter().enumerate() {
                elements.push(Element {
                    index: elements.len(),
                    client_order_id: Some(receipt.identity.clone()),
                    role: step.roles.get(row).copied().flatten(),
                });
            }
        }
        self.writes = Some(WritePlan::new(elements));
    }
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct OrderPayload {
    #[serde(skip)]
    symbol: String,
    /// Reporting only, never sent: set on a bracketed order's own entry and legs (AGT-214).
    #[serde(skip)]
    role: Option<LegRole>,
    /// The `algoClOrdId` is the caller's, so no write may fold this leg into another algo (TEAL-550).
    #[serde(skip)]
    caller_algo_id: bool,
    inst_id: String,
    td_mode: &'static str,
    tag: String,
    side: OrderSide,
    ord_type: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pos_side: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cl_ord_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    algo_cl_ord_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sz: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tgt_ccy: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ban_amend: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    px: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reduce_only: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    close_fraction: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trigger_px: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    order_px: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trigger_px_type: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sl_trigger_px: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sl_ord_px: Option<Cow<'static, str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sl_trigger_px_type: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tp_trigger_px: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tp_ord_px: Option<Cow<'static, str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tp_trigger_px_type: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    active_px: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    callback_ratio: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    callback_spread: Option<String>,
}

const FULL_POSITION_HELD: &str =
    "OKX allows one full-position TP/SL. Edit the existing order or remove it first.";
/// OKX keeps one full-position TP/SL algo, so a full leg joins its partner and only one ID survives.
const CALLER_ID_MERGED: &str = "OKX would merge this full-position leg and the other one into one TP/SL algo, which keeps only one caller client order ID. Nothing was placed.";

enum AlgoWrite {
    Place(Box<OrderPayload>),
    Join(LegAmend),
}

/// Adds or deletes one leg of an existing OKX TP/SL algo through amend-algos.
/// Adding a leg to a one-leg `conditional` makes it an `oco`; deleting one leg
/// of an `oco` (trigger and order price "0") leaves a `conditional` (AGT-98).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LegAmend {
    inst_id: String,
    algo_id: String,
    cxl_on_fail: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    new_sl_trigger_px: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    new_sl_ord_px: Option<Cow<'static, str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    new_sl_trigger_px_type: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    new_tp_trigger_px: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    new_tp_ord_px: Option<Cow<'static, str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    new_tp_trigger_px_type: Option<&'static str>,
}

impl LegAmend {
    fn new(inst_id: &str, algo_id: &str) -> Self {
        Self {
            inst_id: inst_id.into(),
            algo_id: algo_id.into(),
            cxl_on_fail: false,
            new_sl_trigger_px: None,
            new_sl_ord_px: None,
            new_sl_trigger_px_type: None,
            new_tp_trigger_px: None,
            new_tp_ord_px: None,
            new_tp_trigger_px_type: None,
        }
    }

    /// The missing leg of a placed full payload, executed at market like the payload.
    fn add(inst_id: &str, algo_id: &str, payload: &OrderPayload) -> Self {
        let mut amend = Self::new(inst_id, algo_id);
        if payload.sl_trigger_px.is_some() {
            amend.new_sl_trigger_px = payload.sl_trigger_px.clone();
            amend.new_sl_ord_px = payload.sl_ord_px.clone();
            amend.new_sl_trigger_px_type = payload.sl_trigger_px_type;
        } else {
            amend.new_tp_trigger_px = payload.tp_trigger_px.clone();
            amend.new_tp_ord_px = payload.tp_ord_px.clone();
            amend.new_tp_trigger_px_type = payload.tp_trigger_px_type;
        }
        amend
    }

    fn delete(inst_id: &str, algo_id: &str, stop: bool) -> Self {
        let mut amend = Self::new(inst_id, algo_id);
        if stop {
            amend.new_sl_trigger_px = Some("0".into());
            amend.new_sl_ord_px = Some("0".into());
        } else {
            amend.new_tp_trigger_px = Some("0".into());
            amend.new_tp_ord_px = Some("0".into());
        }
        amend
    }
}

/// `Some(true)` for a lone full-position SL, `Some(false)` for a lone full TP.
fn single_full_leg(payload: &OrderPayload) -> Option<bool> {
    if payload.ord_type != "conditional" || payload.close_fraction != Some("1") {
        return None;
    }
    match (&payload.sl_trigger_px, &payload.tp_trigger_px) {
        (Some(_), None) => Some(true),
        (None, Some(_)) => Some(false),
        _ => None,
    }
}

fn complements(placed: &OrderPayload, payload: &OrderPayload) -> bool {
    matches!(
        (single_full_leg(placed), single_full_leg(payload)),
        (Some(a), Some(b)) if a != b
    ) && placed.inst_id == payload.inst_id
        && placed.side == payload.side
        && placed.pos_side == payload.pos_side
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Cancel<'a> {
    inst_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    ord_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    algo_id: Option<&'a str>,
}
/// The id a cancel request named.
#[derive(serde::Deserialize, Serialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct Requested {
    inst_id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    ord_id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    algo_id: String,
}
impl Requested {
    fn id(&self) -> &str {
        if self.algo_id.is_empty() {
            &self.ord_id
        } else {
            &self.algo_id
        }
    }
}

const SIMPLE_MODE_HEDGE: &str =
    "OKX hedge mode needs a margin account mode; switch it in OKX Settings (Trading mode)";

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Ack<'a> {
    #[serde(default)]
    ord_id: &'a str,
    /// Present on a cancel row: an empty or plain one proves no bracket (TEAL-19).
    #[serde(default)]
    cl_ord_id: Option<&'a str>,
    #[serde(default)]
    algo_id: &'a str,
    #[serde(default)]
    s_code: &'a str,
    #[serde(borrow, default = "empty_ack_message")]
    s_msg: std::borrow::Cow<'a, str>,
}

fn empty_ack_message<'a>() -> std::borrow::Cow<'a, str> {
    std::borrow::Cow::Borrowed("")
}

impl Okx {
    pub(crate) fn trade_command(&mut self, cx: &mut Cx<'_, Pending>, command: Command) {
        if self.is_spot()
            && matches!(
                command,
                Command::FetchLeverage { .. }
                    | Command::SetLeverage { .. }
                    | Command::SetMarginType { .. }
                    | Command::SetPositionMode { .. }
            )
        {
            self.refuse_entry(
                cx,
                not_sent("OKX Spot uses cash trading").kind(ErrorKind::Unsupported),
            );
            return;
        }
        let (id, result) = match command {
            Command::PlaceOrders { command, orders } => (command, self.plan_place(cx, orders)),
            Command::CancelOrders { command, ids } => (command, self.plan_cancel(cx, ids)),
            Command::CancelSymbolOrders { command, symbol } => {
                let loaded = cx.store.loaded();
                if !loaded.orders || loaded.orders_stale {
                    (command, symbol_read_job(cx, symbol))
                } else {
                    let ids = self.symbol_cancel_ids(cx, &symbol);
                    cx.cancel_targets(command, ids.clone());
                    (command, self.plan_cancel(cx, ids))
                }
            }
            Command::AmendOrder {
                command,
                id,
                price,
                amount,
            } => (command, self.plan_amend(cx, &id, price, amount)),
            // The engine binds the command when the read is admitted.
            Command::FetchLeverage { command: _, symbol } => {
                self.fetch_leverage(cx, symbol);
                return;
            }
            Command::SetMarginType { .. } => {
                self.refuse_entry(
                    cx,
                    not_sent("Only cross mode is supported").kind(ErrorKind::Unsupported),
                );
                return;
            }
            Command::SetLeverage {
                command,
                symbol,
                leverage,
                side: _,
            } => {
                #[derive(Serialize)]
                #[serde(rename_all = "camelCase")]
                struct Leverage<'a> {
                    inst_id: &'a str,
                    lever: String,
                    mgn_mode: &'static str,
                }
                let result = (|| {
                    let m = cx
                        .store
                        .market(&symbol)
                        .ok_or_else(|| format!("unknown market {symbol}"))?;
                    if !leverage.is_finite() {
                        return Err("leverage must be finite".into());
                    }
                    let leverage = num::clamp_leverage(
                        leverage,
                        m.limits.leverage.min,
                        m.limits.leverage.max,
                    )?;
                    let step = step(
                        "/api/v5/account/set-leverage",
                        &Leverage {
                            inst_id: &m.id,
                            lever: num::format(leverage),
                            mgn_mode: "cross",
                        },
                        0,
                        false,
                    )?;
                    Ok(job(vec![step], Finish::Leverage(symbol, leverage)))
                })();
                (command, result)
            }
            Command::SetPositionMode {
                command,
                hedged,
                symbol: _,
            } => {
                #[derive(Serialize)]
                #[serde(rename_all = "camelCase")]
                struct Mode {
                    pos_mode: &'static str,
                }
                // OKX keeps a spot-mode (acctLv 1) account one-way: the write would
                // not take, and the next config read would put one-way back.
                let result = if hedged && self.account.account_level == 1 {
                    Err(SIMPLE_MODE_HEDGE.into())
                } else if cx.store.positions().iter().any(|p| p.contracts > 0.0) {
                    Err("Please close all positions before switching position mode".into())
                } else {
                    step(
                        "/api/v5/account/set-position-mode",
                        &Mode {
                            pos_mode: if hedged {
                                "long_short_mode"
                            } else {
                                "net_mode"
                            },
                        },
                        0,
                        false,
                    )
                    .map(|s| job(vec![s], Finish::Mode(hedged)))
                };
                (command, result)
            }
            _ => return,
        };
        if self.credentials.is_none() || !self.account.ready {
            self.refuse_entry(cx, not_sent("OKX account is not ready"));
            return;
        }
        match result {
            Ok(job) => self.start_job(cx, id, job),
            Err(error) => self.refuse_entry(cx, not_sent(error).kind(ErrorKind::InvalidInput)),
        }
    }

    fn primary_credential(&self) -> Option<Credential> {
        self.credentials.as_ref().map(|identity| Credential {
            slot: CredentialSlot::Primary,
            reference: identity.credential.clone(),
        })
    }

    /// Genuine entry, then one serial Plan per command. Native optimistic
    /// status follows a successful admission, never a refused one.
    fn start_job(&mut self, cx: &mut Cx<'_, Pending>, command: CommandId, mut job: Job) {
        let Ok(preflight) = cx.begin_preflight(PreflightPolicy {
            purpose: PreflightPurpose::WriteAfterReads,
            read_credential: (job.lookup.is_some()
                || job.symbol_read.is_some()
                || !job.cascade.is_empty())
            .then(|| self.primary_credential())
            .flatten(),
            write_credential: self.primary_credential(),
        }) else {
            return;
        };
        job.track_writes();
        if job.steps.is_empty() {
            let _ = match self.finish_effects(cx, &mut job) {
                Ok(data) => cx.done_empty_plan(&preflight, data),
                Err(error) => cx.fail_preflight(&preflight, VenueError::new(error)),
            };
            return;
        }
        let Some(credential) = self.primary_credential() else {
            let _ = cx.fail_preflight(&preflight, not_sent("OKX account is not ready"));
            return;
        };
        let policy = SerialPolicy {
            credential: Some(credential),
            pacing: None,
            refusals_complete: true,
        };
        let call = next_call(&job);
        let (plan, slot) = match cx.admit_serial_plan(&preflight, call, policy) {
            Ok(admitted) => admitted,
            Err(reason) => {
                let _ = cx.fail_preflight(&preflight, not_sent(reason.venue_error().message));
                return;
            }
        };
        for (order, status) in &mut job.optimistic {
            if let Some(current) = cx.store.order(order) {
                *status = current.status;
            }
            cx.store.set_order_status(
                order,
                if matches!(job.finish, Finish::Amend(_)) {
                    OrderStatus::Updating
                } else {
                    OrderStatus::Canceling
                },
            );
        }
        job.preflight = Some(preflight);
        job.plan = Some(plan);
        self.trading.jobs.insert(command, job);
        self.issue(cx, command, slot);
    }

    /// A write refused before I/O admits a terminal-only Mutation owner, so the
    /// engine caps it at NotSent. A rejected admission already failed the command.
    fn refuse_entry(&self, cx: &mut Cx<'_, Pending>, error: VenueError) {
        let credential = self.credentials.as_ref().map(|identity| Credential {
            slot: CredentialSlot::Primary,
            reference: identity.credential.clone(),
        });
        if let Ok(context) = cx.admit_http_command(Policy {
            operation: Operation::Mutation,
            credential,
            timeout_ms: 20_000,
            pacing: None,
            retry: RetryPolicy::Never,
        }) {
            let _ = cx.fail_context(&context, error);
        }
    }

    fn plan_place(
        &self,
        cx: &Cx<'_, Pending>,
        mut orders: Vec<PlaceOrderOpts>,
    ) -> Result<Job, String> {
        if self.is_spot() {
            // The engine refuses a buy with either flag. A sell only ever spends held coins
            // (OKX refuses more, 51008), so it needs neither.
            for order in &mut orders {
                order.reduce_only = None;
                order.close = None;
            }
        }
        if orders.iter().any(|order| {
            order.bybit_bbo.is_some() || order.bybit_slippage_tolerance_ticks.is_some()
        }) {
            return Err("Bybit execution controls are supported only on Bybit".into());
        }
        if orders
            .iter()
            .any(|order| order.implied_volatility.is_some())
        {
            return Err("Implied volatility is supported only for options".into());
        }
        // AGT-115: legs are derived only after a limit/market entry; an algo entry
        // would be placed without them, so refuse the whole command before any write.
        if orders
            .iter()
            .any(|o| o.stop_entry_with_attached_legs() && !(self.is_spot() && o.linked_exit_pair()))
        {
            return Err(stop_entry_legs_refusal("OKX"));
        }
        let mut seen = HashSet::new();
        for o in &orders {
            let m = cx
                .store
                .market(&o.symbol)
                .ok_or_else(|| format!("Market {} not found on OKX", o.symbol))?;
            if self.is_spot() {
                // Its only legs are a standalone OCO's, which close the order's own side.
                crate::spot::validate_order(o, m)?;
            } else if o.stop_loss.is_some() || o.take_profit.is_some() {
                // The legs go out after the entry, so OKX would refuse one with the position open.
                let sent = |price: Option<f64>| {
                    price
                        .filter(|price| *price != 0.0)
                        .map(|price| adjusted(price, m.precision.price, false))
                        .transpose()
                };
                let as_sent = PlaceOrderOpts {
                    price: sent(o.price)?,
                    stop_loss: sent(o.stop_loss)?,
                    take_profit: sent(o.take_profit)?,
                    ..o.clone()
                };
                let reference = |source| {
                    self.price_delivered(&m.id, source)
                        .then(|| fresh_reference(cx.store, &o.symbol, source, cx.now))
                        .flatten()
                };
                if let Some(reason) =
                    attached_leg_refusal(&as_sent, (SL_TRIGGER, TP_TRIGGER), reference)
                {
                    return Err(reason);
                }
            }
            if let Some(id) = &o.client_order_id {
                // A caller ID shaped as a bracket link would cascade to foreign legs.
                if id.is_empty()
                    || id.len() > 32
                    || !id.bytes().all(|c| c.is_ascii_alphanumeric())
                    || reserved_link_id(id)
                    || !seen.insert(id)
                {
                    return Err(format!("Invalid or duplicated OKX client order ID {id}"));
                }
                // TEAL-550: a standalone SL/TP is one conditional algo carrying `algoClOrdId`.
                let standalone_stop = matches!(o.kind, OrderType::StopLoss | OrderType::TakeProfit)
                    && (o.trigger_price.is_none() || o.redundant_protective_trigger());
                let plain = matches!(o.kind, OrderType::Limit | OrderType::Market)
                    && o.trigger_price.is_none();
                let spot_algo = self.is_spot() && (o.kind == OrderType::Conditional);
                if !(plain || standalone_stop || spot_algo)
                    || (!spot_algo && (o.stop_loss.is_some() || o.take_profit.is_some()))
                    || o.amount > m.limits.amount.max
                {
                    return Err(
                        "Caller client order ID requires exactly one plain native order".into(),
                    );
                }
            }
        }
        if let Some(pair) = orders
            .iter()
            .find(|o| o.linked_exit_pair() && o.replaces_order_id.is_some())
        {
            if orders.len() != 1 {
                return Err("Linking to an open order must be sent on its own.".into());
            }
            return self.plan_pair_swap(cx, pair);
        }
        let mut regular = Vec::new();
        let mut algos = Vec::new();
        let mut derived = Vec::new();
        for o in orders {
            if is_algo(o.kind) {
                algos.push((o, false, None));
                continue;
            }
            let m = cx.store.market(&o.symbol).expect("preflight market");
            if !m.limits.amount.max.is_finite()
                || m.limits.amount.max <= 0.0
                || m.precision.amount <= 0.0
            {
                return Err("invalid market size limits".into());
            }
            let amount = adjusted(o.amount, m.precision.amount, false)?;
            if !amount.is_finite() {
                return Err("Order amount must be finite after adjustment".into());
            }
            let max = lot_floor(m.limits.amount.max, m.precision.amount)?;
            if o.client_order_id.is_some() && amount > max {
                return Err(
                    "Caller client order ID requires exactly one plain native order".into(),
                );
            }
            if max <= 0.0 || amount / max > 10_000.0 {
                return Err("order exceeds safe split bounds".into());
            }
            let bracket =
                o.stop_loss.is_some_and(|v| v != 0.0) || o.take_profit.is_some_and(|v| v != 0.0);
            let mut remaining = amount;
            let mut count = 0;
            let first_lot = regular.len();
            while remaining > 0.0 {
                let size = remaining.min(max);
                let mut payload = self.order_payload(cx, &o, size)?;
                payload.role = bracket.then_some(LegRole::Entry);
                count += 1;
                regular.push(payload);
                remaining = num::adjust(remaining - size, m.precision.amount);
            }
            if o.client_order_id.is_some() && count != 1 {
                return Err(
                    "Caller client order ID requires exactly one plain native order".into(),
                );
            }
            // A bracket's lots share their client ID stem with its legs, so a
            // cancel can find them from any client (TEAL-19, TEAL-185).
            let link = (bracket && count <= MAX_LINKED_LOTS)
                .then(|| bracket_link(cx, self.broker_tag(), count))
                .transpose()?;
            let legs: Vec<_> = [
                (OrderType::StopLoss, o.stop_loss),
                (OrderType::TakeProfit, o.take_profit),
            ]
            .into_iter()
            .filter(|(_, price)| price.is_some_and(|v| v != 0.0))
            .map(|(kind, _)| kind)
            .collect();
            let unlinked = bracket && link.is_none();
            let mark = entry_mark(&legs, count > 1);
            for (index, lot) in regular[first_lot..].iter_mut().enumerate() {
                if let Some(link) = &link {
                    let id = format!("{link}{mark}");
                    lot.cl_ord_id = Some(if count > 1 {
                        with_lot_index(&id, index + 1)
                    } else {
                        id
                    });
                } else if unlinked {
                    // Too many lots to link: the marker lets their cancel warn.
                    let stem = bracket_link(cx, self.broker_tag(), 1)?;
                    lot.cl_ord_id = Some(unlinked_lot_id(&stem));
                }
            }
            if bracket {
                // Legacy TS derives full-input protection after formatting all entry lots.
                for (kind, price) in [
                    (OrderType::StopLoss, o.stop_loss),
                    (OrderType::TakeProfit, o.take_profit),
                ] {
                    if let Some(price) = price.filter(|v| *v != 0.0) {
                        let mut leg = o.clone();
                        leg.kind = kind;
                        leg.side = o.side.opposite();
                        leg.price = Some(price);
                        leg.trigger_price = None;
                        leg.client_order_id = None;
                        leg.stop_loss = None;
                        leg.take_profit = None;
                        leg.reduce_only = Some(true);
                        derived.push((leg, true, link.clone()));
                    }
                }
            }
        }
        algos.extend(derived);
        algos.sort_by_key(|(o, _, _)| match o.kind {
            OrderType::StopLoss => 0,
            OrderType::TrailingStopLoss => 1,
            OrderType::TakeProfit => 2,
            _ => 3,
        });
        // Build every payload before issuing a write, including protective legs.
        let algos = algos
            .into_iter()
            .map(|(o, leg, link)| {
                let mut payload = self.order_payload(cx, &o, o.amount)?;
                payload.role = leg.then(|| algo_role(&payload));
                // A leg closes its own entry, never the position held beside it. An opening entry is
                // cross; a reduce-only entry's leg has nothing of its own to close.
                if leg && !self.is_spot() {
                    payload.td_mode = "cross";
                }
                if let Some(link) = link {
                    payload.algo_cl_ord_id = Some(format!("{link}{}", leg_mark(o.kind)));
                }
                Ok(payload)
            })
            .collect::<Result<Vec<_>, String>>()?;
        let mut algos = self.full_position_algos(cx, algos)?;
        self.seal_bracket_links(&mut regular, &mut algos)?;
        let mut steps = Vec::new();
        for batch in regular.chunks(20) {
            steps.push(placement_step(
                "/api/v5/trade/batch-orders",
                batch,
                batch.len(),
                true,
            )?);
        }
        for write in algos {
            steps.push(match write {
                AlgoWrite::Place(payload) => {
                    placement_step("/api/v5/trade/order-algo", &*payload, 1, true)?
                }
                AlgoWrite::Join(amend) => step("/api/v5/trade/amend-algos", &amend, 1, true)?,
            });
        }
        Ok(job(steps, Finish::Ids))
    }

    /// TEAL-1285: a Spot pair naming a resting stop or take profit takes its place. OKX adds no side
    /// to a Spot algo (51543) and that order holds the coins (51008), so it is cancelled first and
    /// put back if the pair is refused. It must still be exactly the order the caller showed.
    fn plan_pair_swap(&self, cx: &Cx<'_, Pending>, pair: &PlaceOrderOpts) -> Result<Job, String> {
        let id = pair.replaces_order_id.as_deref().unwrap_or_default();
        let market = cx
            .store
            .market(&pair.symbol)
            .ok_or_else(|| format!("Market {} not found on OKX", pair.symbol))?;
        let resting = cx
            .store
            .order(id)
            .filter(|o| o.status == OrderStatus::Open && o.symbol == pair.symbol)
            .ok_or("The order to link is no longer open. Nothing was changed.")?;
        let suffix = match resting.kind {
            OrderType::StopLoss => "_sl",
            OrderType::TakeProfit => "_tp",
            _ => "",
        };
        let paired = cx
            .store
            .orders()
            .iter()
            .any(|o| o.id != id && native_id(&o.id) == native_id(id));
        let trigger = self
            .trading
            .algo_orders
            .get(id)
            .is_some_and(|observed| observed.trigger);
        // Only what `order_payload` can write again exactly: the whole order, at market, on last.
        let limit = resting
            .extra
            .as_ref()
            .and_then(|extra| extra.conditional_order_price)
            .is_some_and(|price| price > 0.0);
        let on_last = matches!(
            resting.trigger_type,
            None | Some(StopTriggerType::LastPrice)
        );
        if suffix.is_empty()
            || !id.ends_with(suffix)
            || resting.side != pair.side
            || resting.filled != 0.0
            || paired
            || trigger
            || limit
            || !on_last
        {
            return Err(
                "OKX can only link to a single stop loss or take profit sell. Nothing was changed."
                    .into(),
            );
        }
        let payload = self.order_payload(cx, pair, pair.amount)?;
        let held = if resting.kind == OrderType::StopLoss {
            pair.stop_loss
        } else {
            pair.take_profit
        };
        let held = crate::spot::price(held.unwrap_or_default(), market)?;
        if payload.sz.as_deref() != Some(&*num::format(resting.amount))
            || held != crate::spot::price(resting.price, market)?
        {
            return Err("The open order's price or size has changed. Nothing was changed. Check it and try again.".into());
        }
        let source = SwapSource::Pair(Box::new(PairSource {
            resting: resting.clone(),
            stop_loss: pair.stop_loss.unwrap_or_default(),
            take_profit: pair.take_profit.unwrap_or_default(),
        }));
        source.pair_ready(cx.store, cx.now)?;
        let mut original = pair.clone();
        original.kind = resting.kind;
        original.price = Some(resting.price);
        original.stop_loss = None;
        original.take_profit = None;
        // OKX frees the ID with the cancel, so whoever tracks the order by it still finds it.
        original.client_order_id = resting.client_order_id.clone();
        let mut restore = VecDeque::new();
        loop {
            let payload = self.order_payload(cx, &original, resting.amount)?;
            let path = "/api/v5/trade/order-algo";
            restore.push_back(placement_step(path, &payload, 1, true)?);
            if original.client_order_id.take().is_none() {
                break;
            }
        }
        let mut result = self.plan_cancel(cx, vec![id.into()])?;
        result.steps.push_back(placement_step(
            "/api/v5/trade/order-algo",
            &payload,
            1,
            true,
        )?);
        result.swap = Some(StopSwap {
            source,
            phase: SwapPhase::Cancel,
            restore,
            renamed: false,
            link: (self.trading.link(native_id(&resting.id)))
                .or(resting.client_order_id.as_deref())
                .filter(|id| id.is_ascii() && reserved_link_id(id))
                .map(str::to_owned),
            refusal: None,
        });
        result.continue_cancel_errors = false;
        result.finish = Finish::Ids;
        Ok(result)
    }

    /// Writes into each linked entry and its legs how many writes can follow the
    /// entry's batch before its last leg, so any client can bound how long a
    /// leg OKX hasn't seen may still be in flight. A command too long to count is
    /// refused before any write, so no bracket loses its link silently.
    fn seal_bracket_links(
        &self,
        regular: &mut [OrderPayload],
        algos: &mut [AlgoWrite],
    ) -> Result<(), String> {
        let at = LINK_COUNT_AT;
        let batches = regular.len().div_ceil(20);
        // A split bracket's lots all carry its first lot's count, the largest,
        // so each lot's bound stays an upper bound (TEAL-185).
        let mut sealed: Vec<(String, String)> = Vec::new();
        for (row, entry) in regular.iter_mut().enumerate() {
            // Still unsealed: the count after the tag is the `00` placeholder.
            let Some(stem) = entry
                .cl_ord_id
                .as_deref()
                .filter(|id| {
                    id.len() == 32
                        && id.get(LINK_TAG_AT..LINK_COUNT_AT + 2) == Some("LK00")
                        && !unlinked_lot(id)
                })
                .map(leg_stem)
            else {
                continue;
            };
            let digit = if let Some((_, digit)) = sealed.iter().find(|(s, _)| *s == stem) {
                digit.clone()
            } else {
                let legs = |write: &AlgoWrite| {
                    matches!(write, AlgoWrite::Place(leg)
                        if leg.algo_cl_ord_id.as_deref().is_some_and(|id| id.starts_with(&stem)))
                };
                let digit = algos
                    .iter()
                    .rposition(legs)
                    .map(|last| batches - row / 20 + last)
                    .and_then(write_count)
                    .ok_or(TOO_MANY_BRACKETS)?;
                for write in algos.iter_mut() {
                    let AlgoWrite::Place(leg) = write else {
                        continue;
                    };
                    let Some(id) = leg
                        .algo_cl_ord_id
                        .as_mut()
                        .filter(|id| id.starts_with(&stem))
                    else {
                        continue;
                    };
                    id.replace_range(at..at + 2, &digit);
                }
                sealed.push((stem, digit.clone()));
                digit
            };
            let id = entry.cl_ord_id.as_mut().expect("linked entry");
            id.replace_range(at..at + 2, &digit);
        }
        Ok(())
    }

    /// OKX keeps ONE entire-position TP/SL algo per position and refuses a
    /// second with 51088. A full SL and TP placed together become one `oco`
    /// algo (as ccxt places them). A lone full leg for a position whose full
    /// algo holds only the other leg joins it through amend-algos, which OKX
    /// turns into an `oco` carrying both legs (verified on a live account,
    /// AGT-98). Any other full leg beside a held full algo is refused before
    /// any write: same kind, both legs already held, or both legs at once.
    fn full_position_algos(
        &self,
        cx: &Cx<'_, Pending>,
        payloads: Vec<OrderPayload>,
    ) -> Result<Vec<AlgoWrite>, String> {
        let mut placed: Vec<OrderPayload> = Vec::new();
        for payload in payloads {
            if let Some(partner) = placed.iter_mut().find(|p| complements(p, &payload)) {
                if partner.caller_algo_id || payload.caller_algo_id {
                    return Err(CALLER_ID_MERGED.into());
                }
                partner.ord_type = "oco";
                partner.role = partner.role.or(payload.role).map(|_| LegRole::Other);
                if payload.sl_trigger_px.is_some() {
                    partner.sl_trigger_px = payload.sl_trigger_px;
                    partner.sl_ord_px = payload.sl_ord_px;
                    partner.sl_trigger_px_type = payload.sl_trigger_px_type;
                } else {
                    partner.tp_trigger_px = payload.tp_trigger_px;
                    partner.tp_ord_px = payload.tp_ord_px;
                    partner.tp_trigger_px_type = payload.tp_trigger_px_type;
                }
                continue;
            }
            placed.push(payload);
        }
        let mut joined = HashSet::new();
        let mut writes = Vec::with_capacity(placed.len());
        for payload in placed {
            if payload.close_fraction != Some("1") || !self.holds_full_position_algo(cx, &payload) {
                writes.push(AlgoWrite::Place(Box::new(payload)));
                continue;
            }
            match self.joinable_full_algo(cx, &payload) {
                Some(_) if payload.caller_algo_id || self.holds_caller_full_leg(cx, &payload) => {
                    return Err(CALLER_ID_MERGED.into());
                }
                Some(algo_id) if joined.insert(algo_id.clone()) => writes.push(AlgoWrite::Join(
                    LegAmend::add(&payload.inst_id, &algo_id, &payload),
                )),
                _ => return Err(FULL_POSITION_HELD.into()),
            }
        }
        Ok(writes)
    }

    /// The position already has an open entire-position TP or SL. Full rows
    /// carry the zero-size sentinel; trigger rows always have a size.
    fn holds_full_position_algo(&self, cx: &Cx<'_, Pending>, payload: &OrderPayload) -> bool {
        cx.store
            .orders()
            .iter()
            .any(|o| self.is_full_position_leg(o, payload))
    }

    /// A held full leg whose `algoClOrdId` is not one this SDK generates (under this account's
    /// broker code or the default one, which an older leg may carry) names a caller:
    /// joining would put the new leg under that caller's ID (TEAL-550).
    fn holds_caller_full_leg(&self, cx: &Cx<'_, Pending>, payload: &OrderPayload) -> bool {
        cx.store.orders().iter().any(|o| {
            self.is_full_position_leg(o, payload)
                && o.client_order_id
                    .as_deref()
                    .is_some_and(|id| !id.starts_with(self.broker_tag()) && !id.starts_with(BROKER))
        })
    }

    fn is_full_position_leg(&self, o: &Order, payload: &OrderPayload) -> bool {
        o.symbol == payload.symbol
            && o.side == payload.side
            && matches!(o.kind, OrderType::StopLoss | OrderType::TakeProfit)
            && o.amount == 0.0
            && matches!(o.status, OrderStatus::Open | OrderStatus::Updating)
            && !self
                .trading
                .algo_orders
                .get(&o.id)
                .is_some_and(|observed| observed.trigger)
    }

    /// The native algo a lone full leg can join: the position's only full
    /// algo, holding just the opposite leg.
    fn joinable_full_algo(&self, cx: &Cx<'_, Pending>, payload: &OrderPayload) -> Option<String> {
        let held_kind = match single_full_leg(payload)? {
            true => OrderType::TakeProfit,
            false => OrderType::StopLoss,
        };
        let mut held = cx
            .store
            .orders()
            .iter()
            .filter(|o| self.is_full_position_leg(o, payload));
        let only = held.next()?;
        if held.next().is_some() || only.kind != held_kind {
            return None;
        }
        let suffix = if held_kind == OrderType::StopLoss {
            "_sl"
        } else {
            "_tp"
        };
        only.id.strip_suffix(suffix).map(str::to_owned)
    }

    /// The margin mode of the position this order closes: OKX refuses an order naming the other one (TEAL-1313).
    /// `searches`: after repeated refusals it may name the other mode. Only for an order that can never open.
    fn closing_mode(
        &self,
        cx: &Cx<'_, Pending>,
        o: &PlaceOrderOpts,
        searches: bool,
    ) -> &'static str {
        let Some(position) = closed_position(cx, &o.symbol, o.side) else {
            return "cross";
        };
        let isolated = position.margin_type == Some(MarginType::Isolated);
        // With both positions known the listed one's mode is right, and the other names the other position.
        let other = searches
            && !cx
                .store
                .second_positions()
                .iter()
                .any(|second| second.id == position.id)
            && self
                .trading
                .unmatched_stops
                .get(&position.id)
                .is_some_and(|stop| stop.held == Held::of(cx, position) && stop.tries_other_mode());
        if isolated != other {
            "isolated"
        } else {
            "cross"
        }
    }

    /// The position a standalone TP/SL placement closes.
    fn tpsl_position<'a>(cx: &'a Cx<'_, Pending>, step: &Step) -> Option<&'a Position> {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Stop {
            inst_id: String,
            side: OrderSide,
            ord_type: String,
        }
        // A bracket leg names its own entry's margin mode, not the held position's.
        if step.path != "/api/v5/trade/order-algo" || step.roles.iter().any(Option::is_some) {
            return None;
        }
        let stop = serde_json::from_str::<Stop>(&step.body).ok()?;
        if !matches!(stop.ord_type.as_str(), "conditional" | "oco") {
            return None;
        }
        let market = cx.store.market_by_id(&stop.inst_id)?;
        closed_position(cx, &market.symbol, stop.side)
    }

    /// Counts a TP/SL OKX refused because it found no such position.
    fn note_unmatched_stop(&mut self, cx: &Cx<'_, Pending>, step: &Step) {
        let Some(position) = Self::tpsl_position(cx, step) else {
            return;
        };
        let held = Held::of(cx, position);
        let refusals = self
            .trading
            .unmatched_stops
            .get(&position.id)
            .filter(|seen| seen.held == held)
            .map_or(0, |seen| seen.refusals);
        self.trading.unmatched_stops.insert(
            position.id.clone(),
            UnmatchedStop {
                held,
                refusals: refusals + 1,
            },
        );
    }

    fn order_payload(
        &self,
        cx: &Cx<'_, Pending>,
        o: &PlaceOrderOpts,
        amount: f64,
    ) -> Result<OrderPayload, String> {
        let m = cx
            .store
            .market(&o.symbol)
            .ok_or_else(|| format!("unknown market {}", o.symbol))?;
        let algo = is_algo(o.kind);
        let size = adjusted(
            amount,
            m.precision.amount,
            !self.is_spot() && algo && o.kind != OrderType::Conditional,
        )?;
        if o.kind == OrderType::Conditional && !size.is_finite() {
            return Err("Conditional amount must be finite after adjustment".into());
        }
        let protective = matches!(
            o.kind,
            OrderType::StopLoss | OrderType::TakeProfit | OrderType::TrailingStopLoss
        );
        let conditional = o.kind == OrderType::Conditional;
        let closing =
            protective || o.reduce_only == Some(true) || (conditional && o.close == Some(true));
        // One-way mode refuses the flag on a trigger order (51205); hedge mode takes it (TEAL-1232).
        if conditional && closing && !cx.store.hedged() {
            return Err(reduce_only_trigger_refusal("OKX"));
        }
        let pos_side = if !self.is_spot() && cx.store.hedged() {
            Some(if (o.side == OrderSide::Buy) != closing {
                "long"
            } else {
                "short"
            })
        } else {
            None
        };
        let td_mode = if self.is_spot() {
            "cash"
        } else if closing {
            // A trailing stop keeps the held mode: it must never look for a position to act on.
            self.closing_mode(cx, o, protective && o.kind != OrderType::TrailingStopLoss)
        } else {
            "cross"
        };
        let mut p = OrderPayload {
            symbol: o.symbol.clone(),
            inst_id: m.id.clone(),
            td_mode,
            tag: self.broker_tag().into(),
            side: o.side,
            ord_type: match o.kind {
                OrderType::Limit if o.time_in_force == Some(TimeInForce::PostOnly) => "post_only",
                OrderType::Limit => "limit",
                OrderType::Market => "market",
                OrderType::Conditional => "trigger",
                OrderType::TrailingStopLoss => "move_order_stop",
                _ => "conditional",
            },
            pos_side,
            ..empty_payload(self.broker_tag())
        };
        let generated = || generated_order_id(cx, self.broker_tag());
        if algo {
            p.caller_algo_id = o.client_order_id.is_some();
            p.algo_cl_ord_id = Some(match &o.client_order_id {
                Some(id) => id.clone(),
                None => generated()?,
            });
        } else {
            p.cl_ord_id = Some(match &o.client_order_id {
                Some(id) => id.clone(),
                None => generated()?,
            });
        }
        if self.is_spot() && o.linked_exit_pair() {
            p.ord_type = "oco";
            p.sz = Some(num::format(size));
            p.sl_trigger_px = o
                .stop_loss
                .map(|px| crate::spot::price(px, m))
                .transpose()?;
            p.tp_trigger_px = o
                .take_profit
                .map(|px| crate::spot::price(px, m))
                .transpose()?;
            p.sl_ord_px = Some("-1".into());
            p.tp_ord_px = Some("-1".into());
            p.sl_trigger_px_type = Some("last");
            p.tp_trigger_px_type = Some("last");
            return Ok(p);
        }
        if !algo {
            if self.is_spot() && o.kind == OrderType::Market {
                p.tgt_ccy = Some("base_ccy");
                p.ban_amend = Some(true);
            }
            p.sz = Some(num::format(size));
            p.reduce_only = o.reduce_only.filter(|b| *b);
            if o.kind == OrderType::Limit {
                p.px = Some(num::format(adjusted(
                    o.price.unwrap_or(0.0),
                    m.precision.price,
                    false,
                )?));
            }
        }
        match o.kind {
            OrderType::Conditional => {
                p.reduce_only = closing.then_some(true);
                p.sz = Some(num::format(size));
                p.trigger_px = Some(num::format(adjusted(
                    o.trigger_price.unwrap_or(0.0),
                    m.precision.price,
                    false,
                )?));
                // Like TS, a zero price means market execution once triggered.
                p.order_px = Some(if let Some(price) = o.price.filter(|p| *p != 0.0) {
                    num::format(adjusted(price, m.precision.price, false)?)
                } else {
                    "-1".into()
                });
                p.trigger_px_type = Some(trigger_name(o.trigger_type));
            }
            OrderType::StopLoss | OrderType::TakeProfit => {
                if size > 0.0 {
                    p.sz = Some(num::format(size));
                } else {
                    p.close_fraction = Some("1");
                }
                if self.is_spot() {
                    if o.side == OrderSide::Buy {
                        p.tgt_ccy = Some("base_ccy");
                    }
                } else {
                    p.reduce_only = Some(true);
                }
                let price = num::format(adjusted(
                    o.stop_trigger().unwrap_or(0.0),
                    m.precision.price,
                    false,
                )?);
                let execution = match o.stop_limit_price() {
                    Some(limit) => num::format(adjusted(limit, m.precision.price, false)?).into(),
                    None => Cow::Borrowed("-1"),
                };
                if o.kind == OrderType::StopLoss {
                    p.sl_trigger_px = Some(price);
                    p.sl_ord_px = Some(execution);
                    p.sl_trigger_px_type = Some(trigger_name(
                        o.sl_trigger_type
                            .or((!self.is_spot()).then_some(SL_TRIGGER)),
                    ));
                } else {
                    p.tp_trigger_px = Some(price);
                    p.tp_ord_px = Some(execution);
                    p.tp_trigger_px_type =
                        Some(trigger_name(o.tp_trigger_type.or(Some(TP_TRIGGER))));
                }
            }
            OrderType::TrailingStopLoss => {
                p.reduce_only = Some(true);
                p.active_px = Some("");
                p.callback_ratio = Some("");
                let last = fresh_last(cx, &o.symbol).ok_or(
                    "OKX trailing stop needs a last price under 5 s old; nothing was placed",
                )?;
                p.callback_spread = Some(num::format(trailing_distance(
                    m,
                    o.side,
                    o.price.unwrap_or(0.0),
                    last,
                    "nothing was placed",
                )?));
                // OKX refuses closeFraction here with 50014 "sz can not be empty".
                if size <= 0.0 {
                    return Err("OKX trailing stop needs a size".into());
                }
                p.sz = Some(num::format(size));
            }
            _ => {}
        }
        Ok(p)
    }

    /// What a linked entry, its sibling lots and their legs share in their client IDs.
    pub(crate) fn bracket_stem(&self, order: &Order) -> Option<String> {
        (self.trading.link(&order.id))
            .or_else(|| self.trading.link(native_id(&order.id)))
            .or(order.client_order_id.as_deref())
            .filter(|id| id.is_ascii() && reserved_link_id(id))
            .map(leg_stem)
    }

    /// The same for an order OKX accepted whose row has not arrived.
    pub(crate) fn acknowledged_stem(&self, id: &str) -> Option<String> {
        self.trading.acknowledged.get(id)?.family.clone()
    }

    fn plan_cancel(&self, cx: &Cx<'_, Pending>, ids: Vec<String>) -> Result<Job, String> {
        self.plan_cancel_listed(cx, ids, &HashMap::new())
    }

    /// The symbol's working orders as the store and this client's placement acks know them.
    fn symbol_cancel_ids(&self, cx: &Cx<'_, Pending>, symbol: &str) -> Vec<String> {
        let mut ids: Vec<_> = cx
            .store
            .orders()
            .iter()
            .filter(|o| {
                o.symbol == symbol
                    && matches!(
                        o.status,
                        OrderStatus::Open | OrderStatus::Creating | OrderStatus::Updating
                    )
            })
            .map(|o| o.id.clone())
            .collect();
        ids.extend(
            self.trading
                .acknowledged
                .iter()
                .filter(|(_, order)| order.symbol == symbol)
                .map(|(id, _)| id.clone()),
        );
        ids
    }

    /// Cancels `ids`; `listed` names the instrument and algo family of native ids
    /// OKX's own read listed that neither the store nor an ack knows.
    fn plan_cancel_listed(
        &self,
        cx: &Cx<'_, Pending>,
        ids: Vec<String>,
        listed: &HashMap<String, (String, bool)>,
    ) -> Result<Job, String> {
        let mut regular = Vec::new();
        let mut algos = Vec::new();
        let mut legs = Vec::new();
        let mut seen = HashSet::new();
        let mut optimistic = Vec::new();
        let mut lost = Vec::new();
        // A row a snapshot dropped may still rest: its kept copy names its instrument
        // and algo family (AGT-394, TEAL-289).
        let row = |id: &str| cx.store.order(id).or_else(|| cx.store.lost_order(id));
        for id in &ids {
            let (inst_id, native, algo) = if let Some(o) = row(id) {
                let m = cx
                    .store
                    .market(&o.symbol)
                    .ok_or_else(|| "unknown market".to_owned())?;
                let delete_leg = lone_leg(cx, &ids, o, &self.trading.algo_orders);
                if cx.store.order(id).is_some() {
                    optimistic.push((id.clone(), o.status));
                } else {
                    lost.push(id.clone());
                    if unproven_sibling(cx, &ids, o, delete_leg.is_some()) {
                        return Err(format!(
                            "Order {id} may have a stop-loss or take-profit sibling that isn’t among your open orders, so it wasn’t cancelled. Check Open Orders."
                        ));
                    }
                }
                if delete_leg.is_some() && self.is_spot() {
                    // OKX answers 51543: a Spot algo's sides can be moved, never removed.
                    return Err("OKX Spot can’t remove just one side of a linked take profit and stop loss. Nothing was cancelled. To remove them, cancel both together.".into());
                }
                if let Some(stop) = delete_leg {
                    // Cancel-algos would take the sibling leg with it.
                    if seen.insert((m.id.as_str(), native_id(id))) {
                        legs.push(LegAmend::delete(&m.id, native_id(id), stop));
                    }
                    continue;
                }
                (m.id.as_str(), native_id(id), is_algo(o.kind))
            } else if let Some(order) = self.trading.acknowledged.get(id) {
                (order.inst_id.as_str(), id.as_str(), order.algo)
            } else if let Some((inst_id, algo)) = listed.get(id) {
                (inst_id.as_str(), id.as_str(), *algo)
            } else {
                return Err(unreconciled_cancel(cx.store, id));
            };
            if !seen.insert((inst_id, native)) {
                continue;
            }
            if algo {
                algos.push(Cancel {
                    inst_id,
                    ord_id: None,
                    algo_id: Some(native),
                });
            } else {
                regular.push(Cancel {
                    inst_id,
                    ord_id: Some(id),
                    algo_id: None,
                });
            }
        }
        let cancelling_regular: Vec<String> = regular
            .iter()
            .filter_map(|c| c.ord_id.map(str::to_owned))
            .collect();
        let mut steps = Vec::new();
        for batch in regular.chunks(20) {
            steps.push(step(
                "/api/v5/trade/cancel-batch-orders",
                batch,
                batch.len(),
                false,
            )?);
        }
        for batch in algos.chunks(10) {
            steps.push(step(
                "/api/v5/trade/cancel-algos",
                batch,
                batch.len(),
                false,
            )?);
        }
        for leg in legs {
            let mut delete = step("/api/v5/trade/amend-algos", &leg, 1, false)?;
            delete.leg_delete = true;
            steps.push(delete);
        }
        // A linked entry, or one whose row has not arrived yet, is read back after
        // its cancel; only its own row and OKX's legs decide the cascade.
        let cancelling: Vec<String> = ids
            .iter()
            .filter(|id| {
                row(id).map_or_else(
                    || {
                        self.trading.acknowledged.get(*id).map_or_else(
                            || listed.get(*id).is_some_and(|(_, algo)| *algo),
                            |a| a.algo,
                        )
                    },
                    |o| is_algo(o.kind),
                )
            })
            .map(|id| native_id(id).to_owned())
            .collect();
        let mut cascade = Vec::new();
        let mut unlinked = Vec::new();
        let mut unlinked_entries = Vec::new();
        for id in &ids {
            // A lot of a bracket too large to link: its legs stay, so say so.
            let client = self.trading.link(id).map(str::to_owned).or_else(|| {
                row(id).map_or_else(
                    || {
                        self.trading
                            .acknowledged
                            .get(id)
                            .and_then(|a| a.link.clone())
                    },
                    |o| o.client_order_id.clone(),
                )
            });
            if client.as_deref().is_some_and(unlinked_lot) {
                if row(id).is_none_or(|o| o.filled == 0.0 && !is_algo(o.kind)) {
                    unlinked.push(format!(
                        "Entry {id} is one part of an order split into more than {MAX_LINKED_LOTS} parts, which OKX can’t link to its stop-loss and take-profit, so they may still be open. Cancel them if you no longer want them"
                    ));
                    unlinked_entries.push(id.clone());
                }
                continue;
            }
            // The link this client placed outranks the store's, which a later
            // update may have dropped or changed; the read-back must then match it.
            let stored_link = |entry: &Order| {
                self.trading
                    .link(id)
                    .or_else(|| {
                        entry
                            .client_order_id
                            .as_deref()
                            .filter(|id| entry_link(Some(id)).is_some())
                    })
                    .map(str::to_owned)
            };
            let (inst_id, known) = match row(id) {
                Some(entry)
                    if !is_algo(entry.kind)
                        && entry.filled == 0.0
                        && stored_link(entry).is_some() =>
                {
                    let inst_id = cx
                        .store
                        .market(&entry.symbol)
                        .ok_or_else(|| "unknown market".to_owned())?
                        .id
                        .clone();
                    (inst_id, stored_link(entry).unwrap_or_default())
                }
                // An unfilled entry whose row has no client ID may still be another
                // client's bracket: one read-back by ordId decides (empty `known`).
                Some(entry)
                    if !is_algo(entry.kind)
                        && entry.filled == 0.0
                        && entry.client_order_id.as_deref().is_none_or(str::is_empty) =>
                {
                    let inst_id = cx
                        .store
                        .market(&entry.symbol)
                        .ok_or_else(|| "unknown market".to_owned())?
                        .id
                        .clone();
                    (inst_id, String::new())
                }
                None => match self.trading.acknowledged.get(id) {
                    Some(order) if order.link.is_some() => (
                        order.inst_id.clone(),
                        order.link.clone().unwrap_or_default(),
                    ),
                    _ => continue,
                },
                Some(_) => continue,
            };
            if cascade.iter().any(|c: &Cascade| c.entry == *id) {
                continue;
            }
            let mut read = step("/api/v5/trade/order", &(), 0, false)?;
            read.query = Some(format!(
                "instId={}&ordId={}",
                safe_cex_engine::url::encode_component(&inst_id),
                safe_cex_engine::url::encode_component(id)
            ));
            read.cascade = Some(CascadeStep::Entry(cascade.len()));
            steps.push(read);
            cascade.push(Cascade {
                entry: id.clone(),
                inst_id,
                cancelling: cancelling.clone(),
                known,
                link: String::new(),
                side: String::new(),
                pos_side: String::new(),
                settled: false,
                read: false,
            });
        }
        let mut result = job(steps, Finish::Empty);
        result.optimistic = optimistic;
        result.continue_cancel_errors = true;
        result.cascade = cascade;
        result.cancelling_regular = cancelling_regular;
        result.lost = lost;
        let stem = |id: &String| match row(id) {
            Some(order) => self.bracket_stem(order),
            None => self.acknowledged_stem(id),
        };
        for entry in &result.cancelling_regular {
            let Some(own) = stem(entry) else { continue };
            let legs = ids.iter().filter(|id| {
                stem(id).as_ref() == Some(&own)
                    && cancelling.iter().any(|algo| algo == native_id(id))
            });
            let legs = legs.map(|leg| (entry.clone(), native_id(leg).to_owned()));
            result.cancel_report.linked.extend(legs);
        }
        result.named = ids;
        result.cancel_report.unconfirmed = unlinked;
        result.cancel_report.unlinked = unlinked_entries;
        Ok(result)
    }

    fn plan_amend(
        &self,
        cx: &Cx<'_, Pending>,
        id: &str,
        price: Option<f64>,
        amount: Option<f64>,
    ) -> Result<Job, String> {
        if let Some(order) = cx.store.order(id)
            && ((cx.frame_fed()
                && matches!(
                    order.kind,
                    OrderType::StopLoss | OrderType::TakeProfit | OrderType::TrailingStopLoss
                ))
                || (order.kind == OrderType::TrailingStopLoss
                    && safe_cex_engine::protective_amend::fresh_reference(
                        cx.store,
                        &order.symbol,
                        StopTriggerType::LastPrice,
                        cx.now,
                    )
                    .is_none()))
        {
            return lookup_job(cx, order.clone(), price, amount, LookupStage::Order);
        }
        self.plan_amend_known(cx, id, price, amount, None)
    }

    /// `quote` is a last price read for this edit when the store's was stale.
    fn plan_amend_known(
        &self,
        cx: &Cx<'_, Pending>,
        id: &str,
        price: Option<f64>,
        amount: Option<f64>,
        quote: Option<f64>,
    ) -> Result<Job, String> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Amend<'a> {
            inst_id: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            cxl_on_fail: Option<bool>,
            #[serde(skip_serializing_if = "Option::is_none")]
            ord_id: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            algo_id: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            new_px: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            new_sz: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            new_trigger_px: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            new_ord_px: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            new_trigger_px_type: Option<&'static str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            new_sl_trigger_px: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            new_sl_ord_px: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            new_sl_trigger_px_type: Option<&'static str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            new_tp_trigger_px: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            new_tp_ord_px: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            new_tp_trigger_px_type: Option<&'static str>,
        }
        let o = cx
            .store
            .order(id)
            .ok_or_else(|| format!("unknown order {id}"))?;
        if o.kind == OrderType::Market
            || !matches!(o.status, OrderStatus::Open | OrderStatus::Updating)
        {
            return Err("Only active limit or algo orders can be amended".into());
        }
        let m = cx
            .store
            .market(&o.symbol)
            .ok_or_else(|| "unknown market".to_owned())?;
        let oco = matches!(o.kind, OrderType::StopLoss | OrderType::TakeProfit)
            && cx.store.orders().iter().any(|other| {
                other.id != o.id
                    && other.symbol == o.symbol
                    && native_id(&other.id) == native_id(id)
                    && matches!(other.kind, OrderType::StopLoss | OrderType::TakeProfit)
            });
        let mut a = Amend {
            inst_id: &m.id,
            cxl_on_fail: (o.kind != OrderType::Limit).then_some(false),
            ord_id: None,
            algo_id: None,
            new_px: None,
            new_sz: None,
            new_trigger_px: None,
            new_ord_px: None,
            new_trigger_px_type: None,
            new_sl_trigger_px: None,
            new_sl_ord_px: None,
            new_sl_trigger_px_type: None,
            new_tp_trigger_px: None,
            new_tp_ord_px: None,
            new_tp_trigger_px_type: None,
        };
        if let Some(amount) = amount.filter(|_| o.amount != 0.0) {
            let size = adjusted(amount, m.precision.amount, false)?;
            if self.is_spot() && (size < m.limits.amount.min || size > m.limits.amount.max) {
                return Err("OKX Spot amend amount is outside the market limits".into());
            }
            a.new_sz = Some(num::format(size));
        }
        let mut result = if o.kind == OrderType::Limit {
            a.ord_id = Some(id);
            if let Some(price) = price {
                if !price.is_finite() || price <= 0.0 {
                    return Err("invalid order price".into());
                }
                a.new_px = Some(if self.is_spot() {
                    crate::spot::price(price, m)?
                } else {
                    num::format(price)
                });
            }
            job(
                vec![step("/api/v5/trade/amend-order", &a, 1, false)?],
                Finish::Amend(id.into()),
            )
        } else if o.kind == OrderType::Conditional
            || self
                .trading
                .algo_orders
                .get(id)
                .is_some_and(|observed| observed.trigger)
        {
            a.algo_id = Some(native_id(id));
            a.new_trigger_px = Some(num::format(adjusted(
                price.unwrap_or(o.price),
                m.precision.price,
                false,
            )?));
            let limit = o
                .extra
                .as_ref()
                .and_then(|e| e.conditional_order_price)
                .unwrap_or(-1.0);
            a.new_ord_px = Some(if limit > 0.0 {
                num::format(num::adjust(limit, m.precision.price))
            } else {
                "-1".into()
            });
            a.new_trigger_px_type = Some(trigger_name(o.trigger_type));
            job(
                vec![step("/api/v5/trade/amend-algos", &a, 1, false)?],
                Finish::Amend(id.into()),
            )
        } else if oco || matches!(o.kind, OrderType::StopLoss | OrderType::TakeProfit) {
            a.algo_id = Some(native_id(id));
            let price = num::format(adjusted(
                price.unwrap_or(o.price),
                m.precision.price,
                false,
            )?);
            let order_price = o
                .extra
                .as_ref()
                .and_then(|e| e.conditional_order_price)
                .filter(|p| *p > 0.0)
                .map_or_else(
                    || "-1".into(),
                    |p| num::format(num::adjust(p, m.precision.price)),
                );
            if o.kind == OrderType::StopLoss {
                a.new_sl_trigger_px = Some(price);
                a.new_sl_ord_px = (o.amount != 0.0).then_some(order_price);
                a.new_sl_trigger_px_type = Some(trigger_name(o.trigger_type));
            } else {
                a.new_tp_trigger_px = Some(price);
                a.new_tp_ord_px = (o.amount != 0.0).then_some(order_price);
                a.new_tp_trigger_px_type = Some(trigger_name(o.trigger_type));
            }
            job(
                vec![step("/api/v5/trade/amend-algos", &a, 1, false)?],
                Finish::Amend(id.into()),
            )
        } else {
            if o.kind != OrderType::TrailingStopLoss {
                return Err("Unsupported OKX protective replacement".into());
            }
            let original = self.trading.algo_orders.get(id)
                .filter(|native| native.order == *o)
                .cloned().ok_or("OKX trailing parameters are unproven; refresh before editing, the stop is unchanged")?;
            let native = original
                .trailing
                .as_ref()
                .filter(|native| native.valid())
                .ok_or("OKX trailing parameters cannot be restored; the stop is unchanged")?;
            // Until activation there is no trail to measure a dragged level against.
            if price.is_some()
                && wire::pending_activation(&native.active_px).is_some()
                && original.trigger_price.is_none()
            {
                return Err(
                    "OKX trailing stop not active yet; re-place it to change its distance".into(),
                );
            }
            // A trailing stop placed before TEAL-1232 rests without the flag its row claims.
            let mut native = native.clone();
            native.reduce_only = true;
            let mut replacement = native.clone();
            if let Some(amount) = amount {
                let size = adjusted(amount, m.precision.amount, false)?;
                if size < trailing_minimum(self, m) || size > m.limits.amount.max {
                    return Err(
                        "OKX trailing size is outside market limits; the stop is unchanged".into(),
                    );
                }
                replacement.sz = num::format(size);
            }
            if let Some(level) = price {
                let last = quote.or_else(|| fresh_last(cx, &o.symbol)).ok_or(
                    "OKX trailing edit needs a last price under 5 s old; the stop is unchanged",
                )?;
                let distance = trailing_distance(m, o.side, level, last, "the stop is unchanged")?;
                // A ratio order stays a ratio: OKX takes one of the two, never both.
                if replacement.callback_ratio.is_empty() {
                    replacement.callback_spread = num::format(distance);
                } else {
                    let ratio = num::adjust(distance / last, TRAILING_RATIO_STEP);
                    if ratio <= 0.0 {
                        return Err(format!(
                            "OKX trailing stop at {level} is too close to the last price {last}; the stop is unchanged"
                        ));
                    }
                    replacement.callback_ratio = num::format(ratio);
                }
            }
            replacement.algo_cl_ord_id = generated_order_id(cx, self.broker_tag())?;
            let mut restored = native;
            restored.algo_cl_ord_id = generated_order_id(cx, self.broker_tag())?;
            let restore = trailing_step(&o.symbol, &restored)?;
            let mut result = self.plan_cancel(cx, vec![id.into()])?;
            result
                .steps
                .push_back(trailing_step(&o.symbol, &replacement)?);
            result.swap = Some(StopSwap {
                source: SwapSource::Trailing(Box::new(TrailingSource {
                    original,
                    replacement,
                    quote: None,
                })),
                phase: SwapPhase::Cancel,
                restore: VecDeque::from([restore]),
                renamed: false,
                link: None,
                refusal: None,
            });
            result.replacing_stop = Some((o.symbol.clone(), o.side, o.kind));
            result.continue_cancel_errors = false;
            result.finish = Finish::Ids;
            result
        };
        if result.optimistic.is_empty() {
            result.optimistic.push((id.into(), o.status));
        }
        Ok(result)
    }

    pub(crate) fn swap_release_veto(
        &self,
        store: &safe_cex_engine::Store,
        pending: &Pending,
        release: &safe_cex_engine::request_context::HttpRelease,
    ) -> Result<(), VenueError> {
        let Pending::Trade(request) = pending else {
            return Ok(());
        };
        let Some(swap) = self
            .trading
            .jobs
            .get(&request.command)
            .and_then(|job| job.swap.as_ref())
        else {
            return Ok(());
        };
        if swap.phase != SwapPhase::Cancel || request.path != "/api/v5/trade/cancel-algos" {
            return Ok(());
        }
        let SwapSource::Trailing(amend) = &swap.source else {
            return swap
                .source
                .pair_ready(store, release.time.raw_ms)
                .map_err(|reason| not_sent(reason).kind(ErrorKind::InvalidInput));
        };
        let unchanged = || {
            not_sent(
                "OKX trailing stop changed or its price/size is unproven; the stop is unchanged",
            )
            .kind(ErrorKind::InvalidInput)
        };
        let source = &amend.original.order;
        let current = store.order(&source.id).ok_or_else(unchanged)?;
        let mut normalized = current.clone();
        normalized.status = source.status;
        if normalized != *source
            || !matches!(
                current.status,
                OrderStatus::Open | OrderStatus::Updating | OrderStatus::Canceling
            )
            || self.trading.algo_orders.get(&source.id) != Some(&amend.original)
        {
            return Err(unchanged());
        }
        let market = store.market(&source.symbol).ok_or_else(unchanged)?;
        let size = amend
            .replacement
            .sz
            .parse::<f64>()
            .map_err(|_| unchanged())?;
        let minimum = trailing_minimum(self, market);
        if !amend.replacement.valid()
            || !minimum.is_finite()
            || !market.limits.amount.max.is_finite()
            || minimum < 0.
            || size < minimum
            || size > market.limits.amount.max
            || adjusted(size, market.precision.amount, false).ok() != Some(size)
        {
            return Err(unchanged());
        }
        let now = release.time.raw_ms;
        let store_quote = store
            .reference_seen_at(&source.symbol, StopTriggerType::LastPrice)
            .filter(|seen| *seen <= now)
            .and_then(|seen| {
                safe_cex_engine::protective_amend::fresh_reference(
                    store,
                    &source.symbol,
                    StopTriggerType::LastPrice,
                    now,
                )
                .map(|last| (last, seen))
            });
        let read_quote = amend.quote.filter(|(_, at)| {
            *at <= now && now - at <= safe_cex_engine::protective_amend::FRESH_TICKER_MS
        });
        let (last, _) = match (store_quote, read_quote) {
            (Some(store), Some(read)) => {
                if read.1 > store.1 {
                    read
                } else {
                    store
                }
            }
            (Some(quote), None) | (None, Some(quote)) => quote,
            (None, None) => return Err(unchanged()),
        };
        if amend
            .original
            .trigger_price
            .is_some_and(|trigger| match source.side {
                OrderSide::Sell => last <= trigger,
                OrderSide::Buy => last >= trigger,
            })
        {
            return Err(unchanged());
        }
        // activePx is activation, not a fixed stop trigger; either side of last is valid.
        Ok(())
    }

    /// Mints the next call's leg from its slot and releases it signed. Progress
    /// receipts publish after admission and before the physical release.
    fn issue(&mut self, cx: &mut Cx<'_, Pending>, command: CommandId, slot: Slot) {
        let Some(job) = self.trading.jobs.get(&command) else {
            return;
        };
        let plan = job.plan.clone().expect("admitted Plan");
        // The command places orders, but this step cancels one: its answer is judged as a cancel.
        let cancels = job.swap.as_ref().is_some_and(|swap| {
            swap.phase == SwapPhase::Cancel && matches!(swap.source, SwapSource::Pair(_))
        });
        #[cfg(test)]
        let refused = self.trading.refused_legs.borrow_mut().pop_front();
        #[cfg(not(test))]
        let refused = None;
        let context = match refused {
            Some(reason) => Err(reason),
            None if cancels => cx.plan_leg_context_with_intent(&plan, &slot, Intent::Cancel),
            None => cx.plan_leg_context(&plan, &slot),
        };
        let context = match context {
            Ok(context) => context,
            Err(reason) => {
                let error = reason.venue_error();
                if self.start_put_back(command, &error).is_some() {
                    return self.issue(cx, command, slot);
                }
                // A put-back is owed because of an earlier failure: both reasons are kept.
                let swap = (self.trading.jobs.get(&command)).and_then(|job| job.swap.as_ref());
                let first = swap.and_then(|swap| Some((swap, swap.refusal.as_ref()?)));
                let error = VenueError::new(match first {
                    Some((swap, first)) => swap.unprepared(&first.message, reason),
                    None => error.message,
                });
                return self.end(cx, command, None, error, false);
            }
        };
        // The engine ends a 5xx itself, so what it may have cost is said before the send.
        if let Some(words) = job
            .swap
            .as_ref()
            .and_then(|a| a.left_behind(SwapEnd::Unknown))
        {
            let _ = cx.present_plan_failure(&plan, words);
        }
        let step = job.steps.front().expect("issued step");
        cx.command_progress(command, step.receipts.clone());
        self.release(cx, command, slot, context);
    }

    /// Signs and releases the job's front step on `context`.
    fn release(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        slot: Slot,
        context: Context,
    ) {
        let rest = self.rest();
        let Some(job) = self.trading.jobs.get_mut(&command) else {
            return;
        };
        let step = job.steps.front().expect("issued step");
        if job.pending_write.is_none()
            && let (Some(expected), Some(writes)) = (step.write_index, &mut job.writes)
        {
            let recorded = (0..step.receipts.len()).try_for_each(|offset| {
                writes.record(
                    expected + offset,
                    ElementResult::Unknown {
                        error: Box::new(unknown_outcome(VenueError::new(UNKNOWN_OUTCOME_TEXT))),
                    },
                )
            });
            if recorded.is_ok() {
                job.pending_write = Some(expected);
            } else {
                job.writes = None;
                cx.notice(
                    safe_cex_engine::Level::Warn,
                    safe_cex_engine::log::code::REQUEST_FAILED,
                    "OKX write outcome reporting is unavailable",
                );
            }
        }
        let read = step.query.is_some();
        let path = step.query.as_ref().map_or_else(
            || step.path.to_owned(),
            |query| format!("{}?{query}", step.path),
        );
        let url = format!("{rest}{path}");
        let recipe = sign::Http::new(self.credentials.clone(), path).demo(self.options.testnet);
        let body = (!read).then(|| step.body.clone());
        let request = Request {
            command,
            slot,
            context: context.clone(),
            path: step.path,
        };
        if let Err((pending, reason)) = cx.request_signed_managed(
            context,
            None,
            if read { Method::Get } else { Method::Post },
            url,
            body,
            Box::new(recipe),
            Pending::Trade(request),
        ) && let Pending::Trade(request) = pending
        {
            self.call_failed(cx, request, not_sent(reason.venue_error().message), false);
        }
    }

    /// Native completion effects and result, once every call has settled.
    fn finish_effects(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        job: &mut Job,
    ) -> Result<String, String> {
        for (id, status) in std::mem::take(&mut job.optimistic) {
            if cx
                .store
                .order(&id)
                .is_some_and(|o| matches!(o.status, OrderStatus::Updating | OrderStatus::Canceling))
            {
                cx.store.set_order_status(&id, status);
            }
        }
        match &job.finish {
            Finish::Leverage(symbol, leverage) => {
                *self
                    .account
                    .leverage_versions
                    .entry(symbol.clone())
                    .or_default() += 1;
                let leverage = *leverage;
                cx.store.update_setting(symbol, |s| {
                    s.leverage = leverage;
                    s.margin_type = Some(MarginType::Cross);
                });
                cx.hold_setting(SettingKey::Leverage(symbol.clone()));
                self.account_after_settings(cx);
                Ok("[]".into())
            }
            Finish::Mode(hedged) => {
                self.account.mode_version += 1;
                cx.store.set_hedged(*hedged);
                cx.hold_setting(SettingKey::Hedged);
                self.account_after_settings(cx);
                Ok("[]".into())
            }
            Finish::Amend(id) => {
                // The ack answers the command and moves no row (TEAL-226).
                self.schedule_amend_census(cx);
                serde_json::to_string(&[id]).map_err(|e| e.to_string())
            }
            Finish::Ids => serde_json::to_string(&job.ids).map_err(|e| e.to_string()),
            Finish::Empty => Ok("[]".into()),
        }
    }

    fn finish(&mut self, cx: &mut Cx<'_, Pending>, request: Request) {
        let Some(mut job) = self.trading.jobs.remove(&request.command) else {
            return;
        };
        let plan = job.plan.clone().expect("admitted Plan");
        let _ = cx.finish_plan_call(&plan, &request.slot, &request.context);
        let _ = match self.finish_effects(cx, &mut job) {
            Ok(data) => match cx.done_plan(&plan, data) {
                Ok(()) => Ok(()),
                Err(_) => cx.fail_plan(&plan, VenueError::new("OKX job ended without its call")),
            },
            Err(error) => cx.fail_plan(&plan, VenueError::new(error)),
        };
    }

    /// The cancelled entry's own row decides its legs: only a cancel with zero
    /// fill takes them, and any read that cannot prove that leaves them open by name.
    fn cascade_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        response: Response<'_>,
        at: CascadeStep,
    ) {
        let protocol_now = cx.protocol_now();
        let absent_legs = &self.trading.absent_legs;
        let Some(job) = self.trading.jobs.get_mut(&request.command) else {
            return;
        };
        job.steps.pop_front();
        let rows = (|| {
            if !(200..300).contains(&response.status) {
                return Err(format!("HTTP {}", response.status));
            }
            let envelope: wire::Envelope<'_> =
                serde_json::from_str(response.body).map_err(|_| "unreadable reply".to_owned())?;
            // A linked leg that was never placed, or is long gone, is not an order.
            if matches!(at, CascadeStep::Leg(..)) && envelope.code == "51603" {
                return Ok(Vec::new());
            }
            if envelope.code != "0" {
                return Err(format!("{} (code {})", envelope.msg, envelope.code));
            }
            envelope
                .data
                .and_then(|data| serde_json::from_str::<Vec<wire::OrderRow<'_>>>(data.get()).ok())
                .ok_or_else(|| "unreadable order row".to_owned())
        })();
        let mut follow = Vec::new();
        match at {
            CascadeStep::Entry(index) => {
                job.cascade[index].read = true;
                let cascade = &job.cascade[index];
                let mut cancelled = false;
                let mut read_client = String::new();
                let decided = rows.and_then(|rows| {
                    let [row] = rows.as_slice() else {
                        return Err("expected exactly one order row".to_owned());
                    };
                    if row.ord_id != cascade.entry || row.inst_id != cascade.inst_id {
                        return Err("foreign order row".into());
                    }
                    cancelled = matches!(row.state, "canceled" | "mmp_canceled");
                    read_client = row.cl_ord_id.to_owned();
                    // An entry read back only because its row had no client ID: no
                    // client ID (an OKX-UI order) or a plain one is not a bracket.
                    let unidentified = cascade.known.is_empty();
                    if unidentified
                        && entry_link(Some(row.cl_ord_id)).is_none()
                        && (row.cl_ord_id.is_empty() || !reserved_link_id(row.cl_ord_id))
                    {
                        return Ok(None);
                    }
                    // A negative or non-finite fill is unreadable, never "not zero".
                    let filled = row
                        .acc_fill_sz
                        .parse::<f64>()
                        .ok()
                        .filter(|n| n.is_finite() && *n >= 0.0)
                        .ok_or("unreadable fill size")?;
                    // A partly filled entry keeps its legs.
                    if filled > 0.0 {
                        return Ok(None);
                    }
                    if unlinked_lot(row.cl_ord_id) {
                        return Err(format!(
                            "it is one part of an order split into more than {MAX_LINKED_LOTS} parts, which OKX can’t link"
                        ));
                    }
                    // This entry is known linked: a row that can't name the link proves
                    // nothing, so its legs are named as possibly open (ruling 6a).
                    let Some(link) = entry_link(Some(row.cl_ord_id)) else {
                        return Err("OKX didn’t report its link".to_owned());
                    };
                    // Another stem or leg mark would read the wrong legs, or too few.
                    if !unidentified && row.cl_ord_id != cascade.known {
                        return Err("its link doesn’t match the one placed".to_owned());
                    }
                    match row.state {
                        "canceled" | "mmp_canceled" => {
                            // An unreadable creation time is treated as recent.
                            let settled = row
                                .c_time
                                .parse::<f64>()
                                .is_ok_and(|created| protocol_now - created > link.window);
                            Ok(Some((
                                link,
                                (row.side.to_owned(), row.pos_side.to_owned()),
                                settled,
                            )))
                        }
                        state => Err(format!("its state is {state}")),
                    }
                });
                // OKX just proved the entry cancelled: a later terminal never reverts it to open.
                if cancelled {
                    let entry = cascade.entry.clone();
                    job.optimistic.retain(|(id, _)| *id != entry);
                }
                // A split lot's bracket, from the link placed or else the one read back.
                let known = cascade.known.clone();
                let split = [known.as_str(), read_client.as_str()]
                    .into_iter()
                    .find_map(|id| {
                        entry_link(Some(id))
                            .filter(|l| l.lot.is_some())
                            .map(|l| (l, id.to_owned()))
                    });
                let bracket = split.map(|(link, id)| bracket_for(job, link, id));
                match decided {
                    Ok(Some((link, (side, pos_side), settled))) => {
                        if let Err(error) =
                            cx.plan_independent_writes(&request.context, 120, 120_000)
                        {
                            let plan = job.plan.clone().expect("admitted cascade");
                            let mut error = error.venue_error();
                            error.message = format!(
                                "{}. {}",
                                error.message,
                                job.cascade[index].unconfirmed("cleanup could not be admitted")
                            );
                            error.presents = true;
                            let _ = cx.fail_plan(&plan, error);
                            return;
                        }
                        let cascade = &mut job.cascade[index];
                        cascade.link = link.stem;
                        cascade.side = side;
                        cascade.pos_side = pos_side;
                        cascade.settled = settled;
                        match (bracket, link.lot) {
                            (Some(b), Some((lot, _))) => {
                                job.brackets[b].confirmed[lot] = true;
                                job.brackets[b].cascade.get_or_insert(index);
                                follow = advance(job, cx, b);
                            }
                            _ => follow = leg_reads(job, cx, index, link.legs),
                        }
                    }
                    Ok(None) => {
                        if let Some(b) = bracket {
                            job.brackets[b].stopped = true;
                        }
                    }
                    Err(reason) => {
                        let message = job.cascade[index].unconfirmed(&reason);
                        job.cancel_report.unconfirmed.push(message);
                        if let Some(b) = bracket {
                            job.brackets[b].stopped = true;
                        }
                    }
                }
            }
            CascadeStep::Lot(b, lot) => {
                let owner = job.brackets[b]
                    .cascade
                    .expect("a sibling is read only after a lot of its bracket");
                let expected = job.brackets[b].lot_id(lot);
                let cascade = &job.cascade[owner];
                let decided = rows.and_then(|rows| {
                    let [row] = rows.as_slice() else {
                        return Err("expected exactly one order row".to_owned());
                    };
                    if row.cl_ord_id != expected
                        || row.inst_id != cascade.inst_id
                        || row.side != cascade.side
                    {
                        return Err("its row doesn’t match the entry".to_owned());
                    }
                    let filled = row
                        .acc_fill_sz
                        .parse::<f64>()
                        .ok()
                        .filter(|n| n.is_finite() && *n >= 0.0)
                        .ok_or("unreadable fill size")?;
                    // A fill keeps its protection; a live lot still uses the legs.
                    if filled > 0.0 {
                        return Ok(false);
                    }
                    // A lot this command cancels is confirmed only once it reads
                    // cancelled; `live` there is its cancel still landing.
                    let cancelling = job.cancelling_regular.iter().any(|id| id == row.ord_id);
                    match row.state {
                        "canceled" | "mmp_canceled" => Ok(true),
                        "live" if cancelling => {
                            Err("it still reads live after its cancel".to_owned())
                        }
                        "live" => Ok(false),
                        state => Err(format!("its state is {state:?}")),
                    }
                });
                match decided {
                    Ok(true) => {
                        job.brackets[b].confirmed[lot] = true;
                        follow = advance(job, cx, b);
                    }
                    Ok(false) => job.brackets[b].stopped = true,
                    Err(reason) => {
                        let name = cx
                            .store
                            .orders()
                            .iter()
                            .find(|o| o.client_order_id.as_deref() == Some(expected.as_str()))
                            .map_or_else(
                                || format!("the order with client ID {expected}"),
                                |o| format!("order {}", o.id),
                            );
                        let bracket = &job.brackets[b];
                        let message = bracket.lot_unknown(&cascade.entry, lot, &name, &reason);
                        job.cancel_report.unconfirmed.push(message);
                        job.brackets[b].stopped = true;
                    }
                }
            }
            CascadeStep::Leg(index, kind) => {
                let cascade = &job.cascade[index];
                let expected = format!("{}{}", cascade.link, leg_mark(kind));
                let live = rows.and_then(|rows| match rows.as_slice() {
                    // The entry names this leg, so absence on a recent entry may be a
                    // placement still in flight; on an older one it was never placed,
                    // as it wasn't when this client saw it refused or never sent.
                    [] if cascade.settled || absent_legs.contains(&expected) => Ok(None),
                    [] => Err("OKX has no record of it yet".to_owned()),
                    [row]
                        if row.inst_id == cascade.inst_id
                            && !row.algo_id.is_empty()
                            && row.algo_cl_ord_id == expected
                            // Hedge mode closes through the entry's own posSide instead.
                            && (row.reduce_only
                                || (matches!(row.pos_side, "long" | "short")
                                    && row.pos_side == cascade.pos_side))
                            && !row.side.is_empty()
                            && row.side != cascade.side =>
                    {
                        // Only a proven terminal state resolves the leg; an active one
                        // (including `pause`) is cancelled, and an unknown one is named.
                        match row.state {
                            "live" | "partially_effective" | "pause" => {
                                Ok(Some(row.algo_id.to_owned())
                                    .filter(|algo| !cascade.cancelling.contains(algo)))
                            }
                            "effective" | "canceled" | "order_failed" | "partially_failed" => {
                                Ok(None)
                            }
                            state => Err(format!("its state is {state:?}")),
                        }
                    }
                    _ => Err("its row doesn’t match the entry".to_owned()),
                });
                match live {
                    Ok(Some(algo)) => {
                        let suffix = if kind == OrderType::StopLoss {
                            "_sl"
                        } else {
                            "_tp"
                        };
                        job.cancel_report.names.insert(
                            algo.clone(),
                            format!(
                                "{} leg {algo}{suffix} of cancelled entry {}",
                                leg_name(kind),
                                cascade.entry
                            ),
                        );
                        let row = [Cancel {
                            inst_id: &cascade.inst_id,
                            ord_id: None,
                            algo_id: Some(&algo),
                        }];
                        match step("/api/v5/trade/cancel-algos", &row, 1, false) {
                            Ok(mut cancel) => {
                                cancel.cascade = Some(CascadeStep::Cancel(index, kind));
                                follow.push(cancel);
                            }
                            Err(error) => {
                                job.cancel_report
                                    .unconfirmed
                                    .push(cascade.leg_unknown(kind, &error));
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(reason) => {
                        let message = cascade.leg_unknown(kind, &reason);
                        job.cancel_report.unconfirmed.push(message);
                    }
                }
            }
            CascadeStep::Gone(index) => {
                let entry = job.cancelling_regular[index].clone();
                let end = (rows.is_ok())
                    .then(|| crate::gone_order::order_end(response.body, &entry))
                    .flatten();
                let row = rows.ok().and_then(|rows| rows.into_iter().next());
                let filled = (row.as_ref()).and_then(|row| row.acc_fill_sz.parse::<f64>().ok());
                let kept = match (end, filled) {
                    (Some(OrderEnd::Cancelled), Some(0.0)) => None,
                    (Some(OrderEnd::Cancelled), Some(filled)) if filled > 0.0 => {
                        Some(PART_FILLED_LEG)
                    }
                    _ => Some(HELD_LEG),
                };
                if let Some(why) = kept {
                    (job.cancel_report).hold_legs(&[&entry], why, &mut job.steps);
                }
                if let Some(end) = end {
                    let market = row.and_then(|row| cx.store.market_by_id(row.inst_id));
                    let symbol = market.map_or("", |market| &market.symbol);
                    job.cancel_report.gone_entry_ended(&entry, end, symbol);
                    for id in job.named.iter().filter(|id| native_id(id) == entry) {
                        cx.cancel_found_gone(request.command, id, Some(end));
                    }
                }
            }
            CascadeStep::Cancel(..) => unreachable!("leg cancels settle as writes"),
        }
        for (offset, next) in follow.into_iter().enumerate() {
            job.steps.insert(offset, next);
        }
        admit_gone_read(cx, job, &request.context);
        let plan = job.plan.clone().expect("admitted Plan");
        if job.steps.is_empty() {
            if let Some(refusal) = (job.cancel_report).refusal(response.status, &job.cascade) {
                let _ = cx.finish_plan_call(&plan, &request.slot, &request.context);
                return self.end(cx, request.command, None, refusal, false);
            }
            return self.finish(cx, request);
        }
        let call = next_call(job);
        match cx.continue_serial_plan(&plan, &request.slot, &request.context, call) {
            Ok(slot) => {
                end_cleanup(cx, job, &request.context);
                self.issue(cx, request.command, slot)
            }
            Err(reason) => {
                let error = VenueError::new(reason.venue_error().message);
                self.end(cx, request.command, Some(&request), error, false);
            }
        }
    }

    fn amend_source_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        response: Response<'_>,
    ) {
        if !(200..300).contains(&response.status)
            || serde_json::from_str::<wire::Envelope<'_>>(response.body)
                .is_ok_and(|envelope| envelope.code != "0")
        {
            let mut error = crate::account::read_error(
                &response,
                "OKX native order parameters could not be read; the order is unchanged".into(),
            );
            error.outcome = Some(Outcome::NotSent);
            return self.end(cx, request.command, Some(&request), error, false);
        }
        let prepared = (|| -> Result<Job, VenueError> {
            let lookup = self
                .trading
                .jobs
                .get(&request.command)
                .and_then(|job| job.lookup.as_ref())
                .ok_or("OKX amendment source retired")?;
            if cx.store.order(&lookup.order.id) != Some(&lookup.order) {
                return Err(safe_cex_engine::protective_amend::refused(Some(
                    "OKX order changed while its native parameters were read; the order is unchanged".into(),
                )));
            }
            if !(200..300).contains(&response.status) {
                return Err(
                    "OKX native order parameters could not be read; the order is unchanged".into(),
                );
            }
            let envelope: wire::Envelope<'_> = serde_json::from_str(response.body)
                .map_err(|_| "OKX’s original order details couldn’t be read")?;
            if envelope.code != "0" {
                return Err(format!(
                    "OKX {}: {}; the order is unchanged",
                    envelope.code, envelope.msg
                )
                .into());
            }
            if lookup.stage == LookupStage::Ticker {
                #[derive(serde::Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Quote<'a> {
                    inst_id: &'a str,
                    last: &'a str,
                }
                let quotes: Vec<Quote<'_>> =
                    serde_json::from_str(envelope.data.ok_or("Missing OKX ticker")?.get())
                        .map_err(|_| "OKX’s current price couldn’t be read")?;
                let [quote] = quotes.as_slice() else {
                    return Err("OKX ticker must name exactly one instrument".into());
                };
                let market = cx
                    .store
                    .market(&lookup.order.symbol)
                    .ok_or("Unknown OKX market")?;
                let last = quote
                    .last
                    .parse::<f64>()
                    .ok()
                    .filter(|n| n.is_finite() && *n > 0.)
                    .ok_or("Invalid OKX ticker price")?;
                if quote.inst_id != market.id {
                    return Err("Foreign OKX ticker; the stop is unchanged".into());
                }
                let mut next = self.plan_amend_known(
                    cx,
                    &lookup.order.id,
                    lookup.price,
                    lookup.amount,
                    Some(last),
                )?;
                let Some(SwapSource::Trailing(trailing)) =
                    next.swap.as_mut().map(|swap| &mut swap.source)
                else {
                    return Err("OKX ticker has no protective owner".into());
                };
                trailing.quote = Some((last, cx.now));
                return Ok(next);
            }
            let rows: Vec<wire::OrderRow<'_>> = serde_json::from_str(
                envelope
                    .data
                    .ok_or("Missing OKX native order source")?
                    .get(),
            )
            .map_err(|_| "OKX’s original order details couldn’t be read")?;
            let [row] = rows.as_slice() else {
                return Err("OKX native order source must name exactly one order".into());
            };
            let market = cx
                .store
                .market(&lookup.order.symbol)
                .ok_or("Unknown OKX market")?;
            let wanted_side = if lookup.order.side == OrderSide::Buy {
                "buy"
            } else {
                "sell"
            };
            let admitted = matches!(row.state, "live" | "partially_effective" | "pause")
                && row.algo_id == native_id(&lookup.order.id)
                && row.inst_id == market.id
                && row.side == wanted_side
                && match lookup.order.kind {
                    OrderType::TrailingStopLoss => row.ord_type == "move_order_stop",
                    OrderType::StopLoss => {
                        row.ord_type == "trigger"
                            || matches!(row.ord_type, "conditional" | "oco")
                                && num::parse(row.sl_trigger_px) > 0.
                    }
                    OrderType::TakeProfit => {
                        row.ord_type == "trigger"
                            || matches!(row.ord_type, "conditional" | "oco")
                                && num::parse(row.tp_trigger_px) > 0.
                    }
                    _ => false,
                };
            if !admitted {
                return Err("OKX native order source is foreign, terminal or changed; the order is unchanged".into());
            }
            let order = lookup.order.clone();
            let (price, amount) = (lookup.price, lookup.amount);
            let observed =
                ObservedAlgo::new(row, &order).ok_or("Unproven OKX native algo parameters")?;
            self.trading.algo_orders.insert(order.id.clone(), observed);
            if order.kind == OrderType::TrailingStopLoss
                && safe_cex_engine::protective_amend::fresh_reference(
                    cx.store,
                    &order.symbol,
                    StopTriggerType::LastPrice,
                    cx.now,
                )
                .is_none()
            {
                return Ok(lookup_job(cx, order, price, amount, LookupStage::Ticker)?);
            }
            Ok(self.plan_amend_known(cx, &order.id, price, amount, None)?)
        })();
        let next = match prepared {
            Ok(next) => next,
            Err(error) => {
                let error = error.outcome(Outcome::NotSent);
                return self.end(cx, request.command, Some(&request), error, false);
            }
        };
        self.continue_with(cx, request, next);
    }

    /// Replaces a read's job with the writes it prepared, on the same Plan.
    fn continue_with(&mut self, cx: &mut Cx<'_, Pending>, request: Request, mut next: Job) {
        let previous = self
            .trading
            .jobs
            .remove(&request.command)
            .expect("live source Plan");
        let plan = previous.plan.expect("admitted source Plan");
        next.preflight = previous.preflight;
        next.plan = Some(plan.clone());
        for (id, status) in &mut next.optimistic {
            if let Some(current) = cx.store.order(id) {
                *status = current.status;
            }
            cx.store.set_order_status(
                id,
                if matches!(next.finish, Finish::Amend(_)) {
                    OrderStatus::Updating
                } else {
                    OrderStatus::Canceling
                },
            );
        }
        let call = next_call(&next);
        let empty = next.steps.is_empty();
        self.trading.jobs.insert(request.command, next);
        if empty {
            return self.finish(cx, request);
        }
        match cx.continue_serial_plan(&plan, &request.slot, &request.context, call) {
            Ok(slot) => self.issue(cx, request.command, slot),
            Err(reason) => self.end(
                cx,
                request.command,
                Some(&request),
                not_sent(reason.venue_error().message),
                false,
            ),
        }
    }

    /// One page of the stale-list Cancel All read: the next page or list, or the
    /// cancel of every working row it listed. Anything unreadable cancels nothing.
    fn symbol_read_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        response: Response<'_>,
    ) {
        let spot = self.is_spot();
        let Some(read) = self
            .trading
            .jobs
            .get_mut(&request.command)
            .and_then(|job| job.symbol_read.as_mut())
        else {
            return;
        };
        let symbol = read.symbol.clone();
        let page = (|| -> Result<Option<Step>, String> {
            if !(200..300).contains(&response.status) {
                return Err(format!("HTTP {}", response.status));
            }
            let envelope: wire::Envelope<'_> = serde_json::from_str(response.body)
                .map_err(|_| "OKX’s reply couldn’t be read".to_owned())?;
            if envelope.code != "0" {
                return Err(format!("OKX {}: {}", envelope.code, envelope.msg));
            }
            let rows: Vec<&serde_json::value::RawValue> =
                serde_json::from_str(envelope.data.ok_or("OKX sent no order list")?.get())
                    .map_err(|_| "OKX’s order list couldn’t be read".to_owned())?;
            let mut cursor = String::new();
            for item in &rows {
                let row: crate::account::RowIdentity = serde_json::from_str(item.get())
                    .map_err(|_| "an order on OKX couldn’t be read".to_owned())?;
                cursor = crate::account::page_cursor(read.kind, &row.ord_id, &row.algo_id).into();
                // The list also names margin orders on a Spot market, which Spot never cancels.
                if crate::account::terminal_state(&row.state)
                    || crate::account::unmodelled_algo(&row.ord_type)
                    || (spot && !crate::spot::cash_mode(&row.td_mode))
                {
                    continue;
                }
                let native = if read.kind == 0 {
                    &row.ord_id
                } else {
                    &row.algo_id
                };
                if row.inst_id != read.inst_id || native.is_empty() {
                    return Err("an order on OKX couldn’t be read".into());
                }
                read.listed.push((native.clone(), read.kind > 0));
            }
            if rows.len() >= PENDING_PAGE {
                if cursor.is_empty() {
                    return Err("OKX’s order list couldn’t be paged".into());
                }
                return symbol_read_step(&read.inst_id, read.kind, &cursor).map(Some);
            }
            read.kind += 1;
            if read.kind == crate::account::ORDER_KINDS.len() {
                return Ok(None);
            }
            symbol_read_step(&read.inst_id, read.kind, "").map(Some)
        })();
        let next = match page {
            Err(detail) => {
                let error = not_sent(symbol_unread(&symbol, &detail));
                return self.end(cx, request.command, Some(&request), error, false);
            }
            Ok(Some(page)) => {
                let job = self
                    .trading
                    .jobs
                    .get_mut(&request.command)
                    .expect("read job");
                job.steps.clear();
                job.steps.push_back(page);
                let plan = job.plan.clone().expect("admitted read Plan");
                let call = next_call(job);
                return match cx.continue_serial_plan(&plan, &request.slot, &request.context, call) {
                    Ok(slot) => self.issue(cx, request.command, slot),
                    Err(reason) => {
                        let error = not_sent(symbol_unread(&symbol, &reason.venue_error().message));
                        self.end(cx, request.command, Some(&request), error, false)
                    }
                };
            }
            Ok(None) => {
                let read = self
                    .trading
                    .jobs
                    .get_mut(&request.command)
                    .and_then(|job| job.symbol_read.take())
                    .expect("read job");
                let next = self.read_symbol_cancel(cx, *read);
                if let Ok(next) = &next {
                    cx.cancel_targets(request.command, next.named.clone());
                }
                next
            }
        };
        match next {
            Ok(next) => self.continue_with(cx, request, next),
            Err(error) => {
                let error = not_sent(error);
                self.end(cx, request.command, Some(&request), error, false)
            }
        }
    }

    /// The cancel of every working order OKX listed for the symbol: a known row by its
    /// store id, so its legs and brackets follow as usual, and any other by its native id.
    fn read_symbol_cancel(&self, cx: &Cx<'_, Pending>, read: SymbolRead) -> Result<Job, String> {
        let mut ids = Vec::new();
        let mut listed = HashMap::new();
        for (native, algo) in read.listed {
            let stored: Vec<String> = cx
                .store
                .orders()
                .iter()
                .filter(|o| {
                    o.symbol == read.symbol && native_id(&o.id) == native && is_algo(o.kind) == algo
                })
                .map(|o| o.id.clone())
                .collect();
            if stored.is_empty() {
                if !self.trading.acknowledged.contains_key(&native) {
                    listed.insert(native.clone(), (read.inst_id.clone(), algo));
                }
                ids.push(native);
            } else {
                ids.extend(stored);
            }
        }
        // A placement OKX acknowledged may not be listed yet.
        ids.extend(
            self.trading
                .acknowledged
                .iter()
                .filter(|(_, order)| order.symbol == read.symbol)
                .map(|(id, _)| id.clone()),
        );
        let mut seen = HashSet::new();
        ids.retain(|id| seen.insert(id.clone()));
        self.plan_cancel_listed(cx, ids, &listed)
    }

    pub(crate) fn trade_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        response: Response<'_>,
    ) {
        let Some(plan) = self
            .trading
            .jobs
            .get(&request.command)
            .and_then(|job| job.plan.clone())
        else {
            return;
        };
        // Exact released DATA custody before any decode, Store or job change.
        if cx.validate_plan_delivery(&plan, &request.context).is_err() {
            return;
        }
        if self
            .trading
            .jobs
            .get(&request.command)
            .is_some_and(|job| job.lookup.is_some())
        {
            return self.amend_source_response(cx, request, response);
        }
        if self
            .trading
            .jobs
            .get(&request.command)
            .is_some_and(|job| job.symbol_read.is_some())
        {
            return self.symbol_read_response(cx, request, response);
        }
        if let Some(index) = self
            .trading
            .jobs
            .get(&request.command)
            .and_then(|job| job.steps.front())
            .and_then(|step| step.cascade)
            .filter(|at| !matches!(at, CascadeStep::Cancel(..)))
        {
            return self.cascade_response(cx, request, response, index);
        }
        // OKX 50004 explicitly leaves execution unknown, including HTTP 200/400 replies.
        let parsed = serde_json::from_str::<wire::Envelope<'_>>(response.body);
        if response.status == 408
            || (500..600).contains(&response.status)
            || parsed.as_ref().is_ok_and(|reply| reply.code == "50004")
        {
            let message = format!("OKX HTTP {}: {}", response.status, response.body);
            let _ = cx.http_write_unproven(&request.context, &message);
            let mut error = VenueError::new(message).outcome(Outcome::Unknown);
            if let Ok(reply) = &parsed {
                error = error.venue_code(reply.code).venue_message(reply.msg);
            }
            return self.end(cx, request.command, Some(&request), error, true);
        }
        // A placement row naming an order contradicts any failure around it.
        let placing = self
            .trading
            .jobs
            .get(&request.command)
            .and_then(|job| job.steps.front())
            .is_some_and(Step::creates);
        let names_order = |data: Option<&serde_json::value::RawValue>| {
            data.and_then(|data| serde_json::from_str::<Vec<Ack<'_>>>(data.get()).ok())
                .is_some_and(|acks| {
                    acks.iter()
                        .any(|a| !a.ord_id.is_empty() || !a.algo_id.is_empty())
                })
        };
        if !(200..300).contains(&response.status) {
            let code = parsed.as_ref().ok().map(|reply| reply.code);
            let named = placing && parsed.as_ref().is_ok_and(|reply| names_order(reply.data));
            let message = format!("OKX HTTP {}: {}", response.status, response.body);
            return self.failure_with(cx, request, code, message, response.status, !named);
        }
        let envelope = match parsed {
            Ok(envelope) => envelope,
            Err(e) => return self.unproven(cx, request, &e.to_string()),
        };
        let acks = envelope
            .data
            .and_then(|data| serde_json::from_str::<Vec<Ack<'_>>>(data.get()).ok())
            .filter(|acks| {
                // Owned text is the existing failed-empty-envelope recovery only.
                // Success and nonempty-msg envelopes still refuse escaped messages.
                (envelope.code != "0" && envelope.msg.is_empty())
                    || acks
                        .iter()
                        .all(|ack| matches!(&ack.s_msg, std::borrow::Cow::Borrowed(_)))
            });
        let Some(mut acks) = acks else {
            if matches!(envelope.code, "0" | "2") {
                return self.unproven(cx, request, "OKX’s reply couldn’t be read");
            }
            let message = write_failure_message(&envelope);
            return self.failure(cx, request, Some(envelope.code), message, response.status);
        };
        // A leg deletion on an algo that is already gone answers 51527 with no
        // algoId (live okx-t, AGT-98); like 51400 for cancel-algos, the leg is gone.
        let deleted_leg = self
            .trading
            .jobs
            .get(&request.command)
            .and_then(|job| job.steps.front())
            .filter(|step| step.leg_delete)
            .and_then(|step| serde_json::from_str::<Requested>(&step.body).ok());
        if let (Some(named), [ack]) = (&deleted_leg, acks.as_mut_slice())
            && ack.s_code == "51527"
            && ack.algo_id.is_empty()
        {
            ack.s_code = "51400";
            ack.algo_id = &named.algo_id;
        }
        // A placement row naming an order may have created it, whatever the codes
        // around it say: such a failure is never a refusal.
        let enveloped = matches!(envelope.code, "0" | "2");
        let named = |a: &Ack<'_>| !a.ord_id.is_empty() || !a.algo_id.is_empty();
        let contradicted = placing
            && acks.iter().any(|a| {
                named(a)
                    && (matches!(a.s_code, "" | "0") || a.s_code.starts_with("51"))
                    && (!enveloped || !matches!(a.s_code, "" | "0"))
            });
        // A refused envelope with no failing rows is one whole native failure.
        if !enveloped && (contradicted || acks.iter().all(|a| matches!(a.s_code, "" | "0"))) {
            let message = write_failure_message(&envelope);
            let code = Some(envelope.code);
            return self.failure_with(cx, request, code, message, response.status, !contradicted);
        }
        let Some(job) = self.trading.jobs.get_mut(&request.command) else {
            return;
        };
        let step = job.steps.front_mut().expect("inflight step");
        step.refused_by_row = step.creates()
            && matches!(acks.as_slice(), [a] if a.s_code.starts_with("51")
                && a.ord_id.is_empty()
                && a.algo_id.is_empty());
        step.unknown_row = acks.iter().position(|ack| {
            (!matches!(ack.s_code, "" | "0")
                && matches!(
                    CODES.verdict(&native(ack.s_code, ack.s_msg.as_ref()), Intent::Place),
                    Verdict::Unknown(_)
                ))
                || (matches!(ack.s_code, "" | "0")
                    && ack.ord_id.is_empty()
                    && ack.algo_id.is_empty())
        });
        if let (Some(writes), Some(index)) = (&mut job.writes, job.pending_write)
            && acks.len() == step.expected
        {
            let recorded = placement_results(cx, &request.context, &acks, step.creates()).and_then(
                |results| {
                    results
                        .into_iter()
                        .enumerate()
                        .try_for_each(|(offset, result)| writes.record(index + offset, result))
                        .map_err(|error| VenueError::new(error.to_string()))
                },
            );
            if recorded.is_ok() {
                job.pending_write = None;
            } else {
                job.writes = None;
                job.pending_write = None;
                cx.notice(
                    safe_cex_engine::Level::Warn,
                    safe_cex_engine::log::code::REQUEST_FAILED,
                    "OKX write outcome reporting is unavailable",
                );
            }
        }
        if step.collect_ids && matches!(envelope.code, "0" | "2") {
            #[derive(serde::Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct Identity {
                inst_id: String,
                #[serde(default)]
                cl_ord_id: Option<String>,
                #[serde(default)]
                algo_cl_ord_id: Option<String>,
            }
            let identities = if step.path == "/api/v5/trade/batch-orders" {
                serde_json::from_str::<Vec<Identity>>(&step.body)
            } else {
                serde_json::from_str::<Identity>(&step.body).map(|row| vec![row])
            };
            let identities = match identities {
                Ok(rows) if rows.len() == acks.len() => rows,
                _ => {
                    return self.unproven(
                        cx,
                        request,
                        "OKX accepted order identity is unavailable",
                    );
                }
            };
            // A leg put back still belongs to its entry, whatever ID it now has.
            let carried = (job.swap.as_ref())
                .filter(|swap| swap.phase == SwapPhase::Restore)
                .and_then(|swap| swap.link.clone());
            self.account.revision += 1;
            for (ack, identity) in acks.iter().zip(identities) {
                if !ack.s_code.is_empty() && ack.s_code != "0" {
                    continue;
                }
                let id = if ack.algo_id.is_empty() {
                    ack.ord_id
                } else {
                    ack.algo_id
                };
                if id.is_empty() {
                    continue;
                }
                if !self.account.order_final(id)
                    && let Some(market) = cx.store.market_by_id(&identity.inst_id)
                {
                    let link = identity
                        .cl_ord_id
                        .clone()
                        .filter(|id| entry_link(Some(id)).is_some() || unlinked_lot(id));
                    let family = (carried.as_deref())
                        .or(identity.cl_ord_id.as_deref())
                        .or(identity.algo_cl_ord_id.as_deref())
                        .filter(|id| id.is_ascii() && reserved_link_id(id))
                        .map(leg_stem);
                    let known = link.as_deref().or(carried.as_deref());
                    TradingState::remember_link(&mut self.trading.links, id, known);
                    self.trading.acknowledged.insert(
                        id.into(),
                        Acknowledged {
                            symbol: market.symbol.clone(),
                            inst_id: identity.inst_id,
                            algo: !ack.algo_id.is_empty(),
                            link,
                            family,
                            version: self.account.revision,
                        },
                    );
                }
                job.ids.push(id.into());
            }
        }
        let missing_id = step.collect_ids
            && matches!(envelope.code, "0" | "2")
            && acks.iter().any(|ack| {
                matches!(ack.s_code, "" | "0") && ack.ord_id.is_empty() && ack.algo_id.is_empty()
            });
        if missing_id || contradicted || acks.iter().any(|ack| ack.s_code == "50004") {
            let message = if missing_id {
                "OKX placement response missing order ID"
            } else if contradicted {
                CONTRADICTED_PLACEMENT
            } else {
                "OKX didn’t confirm this change (50004). Check your open orders before trying again."
            };
            // Preserve proven siblings in this same unproven batch. Recording
            // only an empty Unknown fact loses them in the engine projection.
            // Keep the existing Internal/Unknown classification and halt.
            if step.collect_ids && matches!(envelope.code, "0" | "2") {
                let ids: Vec<String> = acks
                    .iter()
                    .filter(|ack| matches!(ack.s_code, "" | "0"))
                    .map(|ack| {
                        if ack.algo_id.is_empty() {
                            ack.ord_id
                        } else {
                            ack.algo_id
                        }
                    })
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned)
                    .collect();
                if !ids.is_empty() {
                    let fact =
                        safe_cex_engine::classify::unproven_reply(message).with_order_ids(&ids);
                    let _ = cx.http_write_fact(
                        &request.context,
                        WriteFact::Failed {
                            fact,
                            known_effects: true,
                        },
                        None,
                    );
                    let error = VenueError::new(message).outcome(Outcome::Unknown);
                    return self.end(cx, request.command, Some(&request), error, true);
                }
            }
            return self.unproven(cx, request, message);
        }
        // Placement success needs its new native ID. Cancel identities are
        // matched against the requested rows below, including native refusals.
        if step.expected > 0
            && acks.iter().any(|ack| {
                matches!(ack.s_code, "" | "0")
                    && ack.ord_id.is_empty()
                    && ack.algo_id.is_empty()
                    && (step.collect_ids || ack.s_code.is_empty())
            })
        {
            return self.unproven(
                cx,
                request,
                "OKX success acknowledgement omitted native order identity",
            );
        }
        if step.expected > 0 && acks.len() != step.expected {
            return self.unproven(cx, request, "OKX write response row count mismatch");
        }
        let requested = step.requested();
        if step.cancels()
            && (requested.len() != step.expected
                || acks.iter().enumerate().any(|(index, ack)| {
                    requested.get(index).is_none_or(|named| {
                        named.id().is_empty()
                            || ack.ord_id != named.ord_id
                            || ack.algo_id != named.algo_id
                    })
                }))
        {
            return self.unproven(cx, request, "OKX cancel row identity missing or mismatched");
        }
        if step.collect_ids
            && acks.len() == step.expected
            && acks.iter().all(|ack| {
                if ack.s_code.is_empty() || ack.s_code == "0" {
                    !ack.ord_id.is_empty() || !ack.algo_id.is_empty()
                } else {
                    // 51xxx are explicit trading-rule rejections; transport/server
                    // timeout codes do not prove that the venue rejected a write.
                    ack.s_code.starts_with("51")
                }
            })
        {
            cx.placement_resolved(request.command);
        }
        let failed = acks.iter().filter(|a| {
            !matches!(a.s_code, "" | "0") && !(job.continue_cancel_errors && a.s_code == "51400")
        });
        let first_code = failed.clone().next().map(|a| a.s_code);
        // Only 51xxx proves a refused leg, and an accepted leg means something happened.
        let definitive = failed.clone().all(|a| a.s_code.starts_with("51"))
            && !acks.iter().any(|a| {
                (job.continue_cancel_errors && a.s_code == "51400")
                    || (matches!(a.s_code, "" | "0")
                        && (!a.ord_id.is_empty() || !a.algo_id.is_empty()))
            });
        // 51503 ("already filled or canceled") or, for a stop, 51291 ("The bot doesn't
        // exist or has already stopped") refusing an edit that changed nothing yet.
        let order_gone = definitive
            && !job.effective
            && matches!(job.finish, Finish::Amend(_))
            && first_code.is_some_and(|code| gone_code(step.path, code));
        let errors: Vec<_> = failed
            .map(|a| format!("{} (code {})", a.s_msg, a.s_code))
            .collect();
        let (expected, continue_cancel_errors) = (step.expected, job.continue_cancel_errors);
        if expected == 0 && envelope.code != "0" {
            // Settings have no order IDs, but a sole refused row still names the
            // native failure. Never infer a whole-call refusal from mixed rows.
            if envelope.msg.is_empty()
                && let [ack] = acks.as_slice()
                && !matches!(ack.s_code, "" | "0")
                && !ack.s_msg.is_empty()
            {
                return self.failure(
                    cx,
                    request,
                    Some(ack.s_code),
                    ack.s_msg.to_string(),
                    response.status,
                );
            }
            let message = if envelope.msg.is_empty() && !errors.is_empty() {
                errors.join_with("; ")
            } else {
                write_failure_message(&envelope)
            };
            return self.failure(cx, request, Some(envelope.code), message, response.status);
        }
        // Record the call's fact before any continuation or terminal.
        let recorded = if expected > 0 {
            // A cancel row may answer with no id: the request named it.
            let items: Vec<_> = acks
                .iter()
                .enumerate()
                .map(|(index, ack)| {
                    if matches!(ack.s_code, "" | "0") {
                        BatchItem::Accepted(if !ack.algo_id.is_empty() {
                            ack.algo_id
                        } else if !ack.ord_id.is_empty() {
                            ack.ord_id
                        } else {
                            requested.get(index).map_or("", Requested::id)
                        })
                    } else {
                        BatchItem::Native(native(ack.s_code, ack.s_msg.as_ref()))
                    }
                })
                .collect();
            if step.cancels() {
                cx.http_write_applied_batch(
                    &request.context,
                    &CODES,
                    expected,
                    &items,
                    errors.join_with("; "),
                    None,
                )
            } else {
                cx.http_write_batch(
                    &request.context,
                    &CODES,
                    expected,
                    &items,
                    errors.join_with("; "),
                    None,
                )
            }
        } else {
            let accepted = WriteFact::Accepted { order_ids: vec![] };
            cx.http_write_fact(&request.context, accepted, None)
                .map(|_| WriteResult::Accepted { order_ids: vec![] })
        };
        let unproven = match &recorded {
            Ok(WriteResult::PartialUnknown(_)) | Err(_) => true,
            Ok(WriteResult::Failed(error)) => error.outcome == Some(Outcome::Unknown),
            Ok(_) => false,
        };
        let refused = |mut error: VenueError| {
            if !definitive {
                error.outcome = None;
            }
            error
        };
        if unproven {
            let message = if errors.is_empty() {
                write_failure_message(&envelope)
            } else {
                errors.join_with("; ")
            };
            let mut error = VenueError::new(message).outcome(Outcome::Unknown);
            if step.cancels() {
                error.message = format!("{}. {UNKNOWN_OUTCOME_TEXT}", error.message);
                // Native facts still supply kind/code/partial; retain the venue's guidance.
                error.presents = true;
                error.elements = Some(Box::new(cancel_outcomes(&response, &acks, &requested)));
            }
            return self.end(cx, request.command, Some(&request), error, true);
        }
        // A stop already gone (51400) may have just fired: nothing takes its place, and only a
        // read clears its row.
        if first_code == Some("51400")
            && let Some(swap) = (job.swap.as_ref()).filter(|swap| swap.phase == SwapPhase::Cancel)
        {
            let message = match swap.source {
                SwapSource::Pair(_) => {
                    "The order to link is no longer open. Nothing was placed.".into()
                }
                SwapSource::Trailing(_) => errors.join_with("; "),
            };
            let mut error = rejection(message, first_code, response.status);
            error.cause_code = Some(ErrorCause::OrderGone);
            error.presents = true;
            return self.end(cx, request.command, Some(&request), error, false);
        }
        let read_after =
            continue_cancel_errors && acks.iter().any(|a| !matches!(a.s_code, "" | "0"));
        // A cancellation whose rows are all identity-validated and proven settles
        // per row, whatever the envelope code: OKX answers a partial batch `2`,
        // and stopping there left every later algo cancel unsent (AGT-69).
        let cancel_rows =
            continue_cancel_errors && matches!(envelope.code, "0" | "1" | "2") && step.cancels();
        // Legacy TS's response interceptor throws on every nonzero envelope.
        if envelope.code != "0" && !cancel_rows {
            let mut error = if errors.is_empty() {
                // A satisfied cancel row stays quiet unless the empty envelope
                // would otherwise erase its only available native diagnostic.
                if envelope.msg.is_empty()
                    && let Some(ack) = acks.iter().find(|ack| !matches!(ack.s_code, "" | "0"))
                {
                    rejection(
                        format!("{} (code {})", ack.s_msg, ack.s_code),
                        Some(envelope.code),
                        response.status,
                    )
                    .venue_code(ack.s_code)
                    .venue_message(ack.s_msg.as_ref())
                } else {
                    rejection(
                        write_failure_message(&envelope),
                        Some(envelope.code),
                        response.status,
                    )
                }
            } else {
                refused(rejection(
                    errors.join_with("; "),
                    first_code,
                    response.status,
                ))
            };
            if order_gone {
                error.cause_code = Some(ErrorCause::OrderGone);
            }
            if step.cancels() {
                error.elements = Some(Box::new(cancel_outcomes(&response, &acks, &requested)));
            }
            self.end(cx, request.command, Some(&request), error, false);
            if continue_cancel_errors && acks.iter().any(|a| a.s_code == "51400") {
                self.account_refresh(cx);
            }
            return;
        }
        if !errors.is_empty() {
            if !continue_cancel_errors {
                let mut error = refused(rejection(
                    errors.join_with("; "),
                    first_code,
                    response.status,
                ));
                if order_gone {
                    error.cause_code = Some(ErrorCause::OrderGone);
                }
                return self.end(cx, request.command, Some(&request), error, false);
            }
            for error in errors {
                cx.command_error(request.command, error);
            }
        }
        let accepted_stop = (self.trading.jobs.get(&request.command))
            .and_then(|job| Self::tpsl_position(cx, job.steps.front()?));
        if let Some(position) = accepted_stop {
            self.trading.unmatched_stops.remove(&position.id);
        }
        // A gone order's own frame may never come: only a read clears its row.
        let Some(job) = self.trading.jobs.get_mut(&request.command) else {
            return;
        };
        // A leg join or deletion is still an amend-algos ack: it moves no row
        // and asks for the census an edit's ack does (TEAL-231).
        let leg_amended = !matches!(job.finish, Finish::Amend(_))
            && job
                .steps
                .front()
                .is_some_and(|step| step.path == "/api/v5/trade/amend-algos")
            && acks.iter().any(|a| matches!(a.s_code, "" | "0"));
        job.steps.pop_front();
        if let Some(swap) = job.swap.as_mut()
            && swap.phase == SwapPhase::Cancel
        {
            swap.phase = SwapPhase::Replace;
        }
        if cancel_rows {
            job.cancel_report.record(
                cancel_outcomes(&response, &acks, &requested),
                &acks,
                &requested,
            );
            job.effective |= acks.iter().any(|a| matches!(a.s_code, "" | "0"));
            let refused: Vec<&str> = (acks.iter().zip(&requested))
                .filter(|(ack, _)| !matches!(ack.s_code, "" | "0" | "51400"))
                .map(|(_, target)| target.id())
                .collect();
            job.cancel_report
                .hold_legs(&refused, HELD_LEG, &mut job.steps);
            read_gone_entries(job, &acks, &requested);
            // 51400 covers a fill too: each such order's own status decides (TEAL-1262).
            for (ack, target) in acks.iter().zip(&requested) {
                if ack.s_code == "51400" {
                    for id in job.named.iter().filter(|id| native_id(id) == target.id()) {
                        cx.cancel_found_gone(request.command, id, None);
                    }
                }
            }
            // Cancelled or absent at OKX (51400): a kept copy ends; a read relists it if live.
            let ended: Vec<&str> = job
                .lost
                .iter()
                .filter(|id| {
                    acks.iter().zip(&requested).any(|(ack, target)| {
                        matches!(ack.s_code, "" | "0" | "51400") && target.id() == native_id(id)
                    })
                })
                .map(String::as_str)
                .collect();
            cx.store.forget_lost_orders(&ended);
            // An ID-less entry is read back only once OKX accepted its cancel (a
            // refused or already-gone row left nothing this client orphaned) and
            // only if the cancel row itself didn't already show a non-bracket id.
            let no_read: Vec<&str> = acks
                .iter()
                .zip(&requested)
                .filter(|(ack, _)| {
                    !matches!(ack.s_code, "" | "0")
                        || ack.cl_ord_id.is_some_and(|id| {
                            entry_link(Some(id)).is_none() && !reserved_link_id(id)
                        })
                })
                .map(|(_, target)| target.id())
                .collect();
            let cascade = &job.cascade;
            job.steps.retain(|step| {
                !matches!(step.cascade, Some(CascadeStep::Entry(index))
                    if cascade[index].known.is_empty()
                        && no_read.contains(&native_id(&cascade[index].entry)))
            });
        } else {
            job.effective = true;
        }
        admit_gone_read(cx, job, &request.context);
        let cancel_refusal = if job.steps.is_empty() {
            job.cancel_report.refusal(response.status, &job.cascade)
        } else {
            None
        };
        if let Some(refusal) = cancel_refusal {
            self.end(cx, request.command, Some(&request), refusal, false);
        } else if job.steps.is_empty() {
            let restored = job
                .swap
                .as_mut()
                .filter(|a| a.phase == SwapPhase::Restore)
                .and_then(|a| Some((a.refusal.take()?, a.source.restored())));
            if let Some((mut refusal, restored)) = restored {
                refusal.message = format!("{}; {restored}", refusal.message);
                refusal.protection = Some(safe_cex_engine::error::Protection::Restored);
                refusal.presents = true;
                self.end(cx, request.command, Some(&request), refusal, false);
            } else {
                self.finish(cx, request);
            }
        } else {
            let (call, swaps) = (next_call(job), job.swap.is_some());
            match self.next_slot(cx, &plan, &request, call) {
                Ok(slot) => {
                    if let Some(job) = self.trading.jobs.get_mut(&request.command) {
                        end_cleanup(cx, job, &request.context);
                    }
                    self.issue(cx, request.command, slot)
                }
                Err(reason) => {
                    let mut error = VenueError::new(reason.venue_error().message);
                    if swaps {
                        // The replacement never left, so the old order goes back.
                        error.outcome = Some(Outcome::NotSent);
                    }
                    self.end(cx, request.command, Some(&request), error, false);
                }
            }
        }
        if leg_amended {
            self.schedule_amend_census(cx);
        }
        if read_after {
            self.account_refresh(cx);
        }
    }

    /// A delivered answer that cannot prove the write: recorded unproven, then
    /// Unknown. Optimistic status stays for the engine's reconcile snapshot.
    fn unproven(&mut self, cx: &mut Cx<'_, Pending>, request: Request, message: &str) {
        let _ = cx.http_write_unproven(&request.context, message);
        let error = VenueError::new(message).outcome(Outcome::Unknown);
        self.end(cx, request.command, Some(&request), error, true);
    }

    /// One whole native failure. A code the table does not prove refused ends
    /// Unknown rather than Rejected.
    fn failure(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        code: Option<&str>,
        message: String,
        status: u16,
    ) {
        self.failure_with(cx, request, code, message, status, true);
    }

    /// `refusable` is false when a row contradicts the failure, so it ends Unknown.
    fn failure_with(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        code: Option<&str>,
        message: String,
        status: u16,
        refusable: bool,
    ) {
        let evidence = code
            .filter(|code| !code.is_empty())
            .map(|code| native(code, &message));
        let failure = if refusable {
            cx.http_write_failure(
                &request.context,
                &CODES,
                evidence.as_ref(),
                message.clone(),
                None,
            )
        } else {
            // A contradicting row weakens the classified fact; it never proves a refusal.
            cx.classify_write(&request.context, &CODES, evidence.as_ref(), message.clone())
                .and_then(|fact| {
                    let fact = fact.unproven();
                    let verdict = fact.verdict();
                    let failed = WriteFact::Failed {
                        fact,
                        known_effects: false,
                    };
                    let grant = cx.http_write_fact(&request.context, failed, None)?;
                    Ok((verdict, grant))
                })
        };
        let (verdict, grant) = match failure {
            Ok((verdict, grant)) => (Ok(verdict), grant),
            Err(error) => (Err(error), None),
        };
        // One re-signed resend of a 50113 refusal; the journal refuses a second.
        if let Some(grant) = grant {
            let plan = self
                .trading
                .jobs
                .get(&request.command)
                .and_then(|job| job.plan.clone());
            if let Some(plan) = plan
                && let Ok(context) =
                    cx.plan_resend_context(&plan, &request.slot, &request.context, grant)
            {
                self.release(cx, request.command, request.slot, context);
                return;
            }
        }
        let mut error = rejection(message, code, status);
        if matches!(
            verdict,
            Ok(Verdict::Refused(_) | Verdict::RefusedCause(_) | Verdict::RefusedResend(_))
        ) {
            // The edited order or stop already ended, and this edit changed nothing.
            if code.is_some_and(|code| gone_code(request.path, code))
                && self
                    .trading
                    .jobs
                    .get(&request.command)
                    .is_some_and(|job| !job.effective && matches!(job.finish, Finish::Amend(_)))
            {
                error.cause_code = Some(ErrorCause::OrderGone);
            }
            self.end(cx, request.command, Some(&request), error, false);
        } else {
            let error = error.outcome(Outcome::Unknown);
            self.end(cx, request.command, Some(&request), error, true);
        }
    }

    pub(crate) fn trade_sign_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        error: VenueError,
    ) {
        self.call_failed(cx, request, error, false);
    }

    pub(crate) fn trade_lost(&mut self, cx: &mut Cx<'_, Pending>, request: Request, error: &str) {
        let error = VenueError::new(error).outcome(Outcome::Unknown);
        self.call_failed(cx, request, error, true);
    }

    /// The call failed without a delivered answer: settle it, then end the job.
    fn call_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        mut error: VenueError,
        mut uncertain: bool,
    ) {
        // A lost read proves nothing of its entry, whose legs stay: the other cancels go on.
        if cx.independent_write_plan_active(&request.context)
            && let Some(at @ CascadeStep::Gone(_)) =
                (self.trading.jobs.get(&request.command)).and_then(|job| job.steps.front()?.cascade)
        {
            let unread = Response {
                status: 200,
                headers: "",
                body: "",
            };
            return self.cascade_response(cx, request, unread, at);
        }
        if cx.independent_write_plan_active(&request.context)
            && let Some(job) = self.trading.jobs.get_mut(&request.command)
            && let Some(CascadeStep::Cancel(index, kind)) =
                job.steps.front().and_then(|step| step.cascade)
        {
            job.cancel_report
                .unconfirmed
                .push(job.cascade[index].leg_unknown(kind, &error.message));
            job.steps.pop_front();
            let plan = job.plan.clone().expect("admitted cascade");
            if !job.steps.is_empty()
                && let Ok(slot) =
                    cx.continue_serial_plan(&plan, &request.slot, &request.context, next_call(job))
            {
                self.issue(cx, request.command, slot);
                return;
            }
        }
        if !uncertain && error.outcome == Some(Outcome::NotSent) {
            match self.put_back(cx, &request, &error) {
                Some(Ok(())) => return,
                Some(Err(message)) => error.message = message,
                None => {}
            }
        }
        if let Some(plan) = self
            .trading
            .jobs
            .get(&request.command)
            .and_then(|job| job.plan.clone())
        {
            let _ = cx.finish_plan_failed_call(&plan, &request.slot, &request.context);
        }
        // A lost cascade read writes nothing: the entry cancel already settled.
        if let Some(job) = self.trading.jobs.get_mut(&request.command)
            && job.steps.front().is_some_and(|step| {
                matches!(
                    step.cascade,
                    Some(
                        CascadeStep::Entry(_)
                            | CascadeStep::Lot(..)
                            | CascadeStep::Leg(..)
                            | CascadeStep::Gone(_)
                    )
                )
            })
        {
            error = VenueError::new(format!(
                "OKX’s follow-up check after the cancel failed: {}",
                error.message
            ));
            uncertain = false;
        }
        // A read writes nothing: the symbol's orders are unread and none was cancelled.
        if let Some(read) = self
            .trading
            .jobs
            .get(&request.command)
            .and_then(|job| job.symbol_read.as_ref())
        {
            error = not_sent(symbol_unread(&read.symbol, &error.message));
            uncertain = false;
        }
        self.end(cx, request.command, None, error, uncertain);
    }

    /// Makes the old order's put-back the job's next step: once when its replacement was refused
    /// or never left, and once more under a fresh ID while OKX still holds the old one (51068).
    fn start_put_back(&mut self, command: CommandId, error: &VenueError) -> Option<Plan> {
        let job = self.trading.jobs.get_mut(&command)?;
        let swap = job.swap.as_mut()?;
        match swap.phase {
            SwapPhase::Cancel => return None,
            SwapPhase::Replace => {}
            SwapPhase::Restore
                if error.venue_code.as_deref() == Some(ID_TAKEN)
                    && error.protection != Some(safe_cex_engine::error::Protection::Restored) => {}
            SwapPhase::Restore => return None,
        }
        let step = swap.restore.pop_front()?;
        if swap.phase == SwapPhase::Restore {
            swap.renamed = true;
        } else {
            swap.phase = SwapPhase::Restore;
            swap.refusal = Some(error.clone());
        }
        job.steps.clear();
        job.steps.push_back(step);
        Some(job.plan.clone().expect("admitted swap Plan"))
    }

    /// Settles `request` and admits the job's next call; a refusal sends and changes nothing.
    fn next_slot(
        &self,
        cx: &mut Cx<'_, Pending>,
        plan: &Plan,
        request: &Request,
        call: SerialCall,
    ) -> Result<Slot, safe_cex_engine::request_context::Error> {
        #[cfg(test)]
        if let Some(reason) = self.trading.refused_calls.borrow_mut().pop_front() {
            return Err(reason);
        }
        cx.continue_serial_plan(plan, &request.slot, &request.context, call)
    }

    /// Sends the put-back after `request`, or returns the message when it can't be prepared.
    /// `None` when there is none to send.
    fn put_back(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: &Request,
        error: &VenueError,
    ) -> Option<Result<(), String>> {
        let plan = self.start_put_back(request.command, error)?;
        Some(match self.next_slot(cx, &plan, request, SERIAL) {
            Ok(slot) => {
                self.issue(cx, request.command, slot);
                Ok(())
            }
            Err(reason) => {
                let swap = (self.trading.jobs.get(&request.command)?.swap.as_ref())?;
                Err(swap.unprepared(&error.message, reason))
            }
        })
    }

    /// Fails the job under its owner. After a step took effect a later
    /// rejection never means nothing happened, and an uncertain write keeps its
    /// optimistic status for the reconcile snapshot.
    fn end(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        current: Option<&Request>,
        mut error: VenueError,
        uncertain: bool,
    ) {
        let unknown_text = self
            .trading
            .jobs
            .get(&command)
            .map_or(UNKNOWN_OUTCOME_TEXT, |job| job.finish.unknown_text());
        if uncertain {
            error = unknown_outcome(error);
            error.message = unknown_text.into();
        }
        // Its own terminal frame may never come: only a read takes it out of the book (F9N).
        if !uncertain && error.cause_code == Some(ErrorCause::OrderGone) {
            self.schedule_amend_census(cx);
        }
        let mut sent = current.is_some() && error.outcome != Some(Outcome::NotSent);
        if !uncertain
            && matches!(error.outcome, Some(Outcome::Rejected | Outcome::NotSent))
            && let Some(request) = current
        {
            match self.put_back(cx, request, &error) {
                Some(Ok(())) => return,
                Some(Err(message)) => {
                    sent = false;
                    error.message = message;
                }
                None => {}
            }
        }
        let Some(mut job) = self.trading.jobs.remove(&command) else {
            return;
        };
        // Whatever held the old ID may still be ending: the read shows what is really open.
        if job.swap.as_ref().is_some_and(|swap| swap.renamed) {
            self.schedule_amend_census(cx);
        }
        if !uncertain
            && error.outcome == Some(Outcome::Rejected)
            && error.venue_code.as_deref() == Some(NO_POSITION)
            && let Some(step) = job.steps.front()
        {
            self.note_unmatched_stop(cx, step);
        }
        // The current leg is absent only when it was never sent, or its own row refused
        // it; read before an earlier effect clears the outcome.
        let current_absent = !uncertain
            && (error.outcome == Some(Outcome::NotSent)
                || (error.outcome == Some(Outcome::Rejected)
                    && job.steps.front().is_some_and(|step| step.refused_by_row)));
        self.trading
            .remember_absent_legs(&job.steps, current_absent);
        // Every unresolved leg, and every cascade call left unsent or unproven,
        // names what may stay open (TEAL-19).
        let mut notes = job.cancel_report.notes();
        notes.extend(cascade_notes(&job));
        if !notes.is_empty() {
            error.message = format!(
                "{}. {}",
                error.message,
                bounded_notes(&job.cascade, &job.cancel_report.unlinked, notes)
            );
            error.presents = true;
        }
        if let (Some(writes), Some(index)) = (&mut job.writes, job.pending_write.take()) {
            let classified = if uncertain {
                error.clone().outcome(Outcome::Unknown)
            } else {
                error.clone()
            };
            let recorded = (0..job.steps.front().map_or(0, |step| step.receipts.len()))
                .try_for_each(|offset| {
                    let result = if matches!(
                        classified.outcome,
                        Some(Outcome::NotSent | Outcome::Rejected)
                    ) && !classified
                        .partial
                        .as_ref()
                        .is_some_and(|partial| !partial.order_ids.is_empty())
                    {
                        ElementResult::NotSent {
                            error: Some(Box::new(classified.clone())),
                        }
                    } else {
                        ElementResult::Unknown {
                            error: Box::new(unknown_outcome(classified.clone())),
                        }
                    };
                    writes.record(index + offset, result)
                });
            if recorded.is_err() {
                job.writes = None;
                cx.notice(
                    safe_cex_engine::Level::Warn,
                    safe_cex_engine::log::code::REQUEST_FAILED,
                    "OKX write outcome reporting is unavailable",
                );
            }
        }
        if !uncertain
            && matches!(error.outcome, Some(Outcome::Rejected | Outcome::NotSent))
            && current.is_some_and(|request| request.path == "/api/v5/trade/amend-algos")
            // A cancel job's amend-algos call is a leg deletion, not a stop edit.
            && !job.continue_cancel_errors
            // A stop that already ended is not standing unchanged.
            && error.cause_code != Some(ErrorCause::OrderGone)
        {
            error.message = format!("{}; your stop is unchanged by this edit", error.message);
            error.presents = true;
        }
        let swap_end = match (uncertain, sent) {
            (true, _) => SwapEnd::Unknown,
            (false, true) => SwapEnd::Refused,
            (false, false) => SwapEnd::NotSent,
        };
        let left_behind = job.swap.as_ref().and_then(|a| a.left_behind(swap_end));
        // Why the pair isn't there comes first, whatever then stopped the put-back.
        if let Some(swap) = &job.swap
            && matches!(swap.source, SwapSource::Pair(_))
            && let Some(first) = &swap.refusal
            && !error.message.starts_with(&first.message)
        {
            error.message = format!("{}; {}", first.message, error.message);
        }
        if let Some(words) = &left_behind
            && error.protection != Some(safe_cex_engine::error::Protection::Restored)
        {
            error.presents = true;
            // Unconfirmed, these words say all of it, so nothing generic is joined to them.
            error.message = if uncertain {
                words.clone()
            } else {
                error.protection = Some(safe_cex_engine::error::Protection::Unprotected);
                format!("{}; {words}", error.message)
            };
        }
        let outcome = error.outcome;
        if job.effective && !uncertain {
            error.outcome = None;
        }
        // The old stop's cancel landed and nothing replaced it: its row must not read Open.
        let mut note = job
            .replacing_stop
            .as_ref()
            .filter(|_| job.effective && job.ids.is_empty() && job.swap.is_none())
            .map(|(symbol, side, kind)| {
                safe_cex_engine::error::stop_gone_text(symbol, *side, *kind, uncertain)
            });
        let stop_gone = note.is_some();
        if let Some(left) = job.cancel_report.note.take() {
            note = Some(match note {
                Some(note) => format!("{note}; {left}"),
                None => left,
            });
        }
        if uncertain && let Some(step) = job.steps.front().filter(|step| step.query.is_none()) {
            cx.command_error(command, unknown_text);
            // The request itself is in the Requests Log, never the user's text.
            if left_behind.is_none() {
                note = Some(match note {
                    Some(note) => format!("{note}; {unknown_text}"),
                    None => unknown_text.to_owned(),
                });
            }
            // Replyless failures are reported once by the engine's #3359 hook.
            // Native decoded replies keep their existing companion event.
            if current.is_some() {
                let indexed_unknown = error.elements.as_ref().and_then(|elements| {
                    elements
                        .0
                        .iter()
                        .find(|element| matches!(element.result, ElementResult::Unknown { .. }))
                });
                let identity =
                    reporting_identity(step, indexed_unknown.map(|element| element.element.index));
                let mut fields = vec![
                    ("command", command.into()),
                    (
                        "placedCount",
                        job.ids.iter().map(|_| 1.0).sum::<f64>().into(),
                    ),
                    // Only the unconfirmed identity: telemetry never carries the request body.
                    (
                        "unknownRequest",
                        identity.clone().unwrap_or_default().into(),
                    ),
                ];
                if let Some(element) = indexed_unknown
                    && let ElementResult::Unknown { error } = &element.result
                {
                    fields.push(("index", (element.element.index as f64).into()));
                    if let Some(identity) = identity {
                        fields.push(("targetOrderId", identity.into()));
                    }
                    if let Some(code) = &error.venue_code {
                        fields.push(("venueCode", code.to_string().into()));
                    }
                }
                cx.event(Level::Warn, "order.outcome_unknown", unknown_text, fields);
            }
        }
        // A sibling rests: the caller must be told even though this call failed.
        if !job.ids.is_empty() {
            error = error.partial_ids(&job.ids);
        }
        let restored = error.protection == Some(safe_cex_engine::error::Protection::Restored);
        for (id, status) in std::mem::take(&mut job.optimistic) {
            // Its put-back carries the same client ID, which must name one row.
            if restored && left_behind.is_some() {
                cx.store.remove_orders(&[&id]);
                continue;
            }
            if !uncertain
                && cx.store.order(&id).is_some_and(|o| {
                    matches!(o.status, OrderStatus::Updating | OrderStatus::Canceling)
                })
            {
                cx.store.set_order_status(
                    &id,
                    if stop_gone || left_behind.is_some() {
                        OrderStatus::Canceled
                    } else {
                        status
                    },
                );
            }
        }
        if let Some(writes) = &job.writes {
            error = writes.attach(error);
        }
        if job.continue_cancel_errors {
            let own = error.elements.take().map_or_else(Vec::new, |rows| rows.0);
            let failed = Box::new(VenueError {
                outcome,
                ..error.clone()
            });
            let failed = if outcome == Some(Outcome::Unknown) {
                ElementResult::Unknown { error: failed }
            } else {
                ElementResult::NotSent {
                    error: Some(failed),
                }
            };
            let rows = cut_cancel_rows(&job, own, &failed);
            error.elements = (!rows.is_empty()).then(|| Box::new(ElementOutcomes(rows)));
        }
        let _ = match (&job.plan, &job.preflight) {
            (Some(plan), _) => {
                if let Some(request) = current {
                    let _ = cx.finish_plan_call(plan, &request.slot, &request.context);
                }
                match &note {
                    Some(note) => cx.fail_plan_noted(plan, error, note),
                    None => cx.fail_plan(plan, error),
                }
            }
            (None, Some(preflight)) => cx.fail_preflight(preflight, error),
            (None, None) => Ok(()),
        };
        // Settings are idempotent: re-read the venue's value so the shown
        // leverage or mode is OKX's own, not the unconfirmed request.
        if uncertain {
            match &job.finish {
                Finish::Leverage(symbol, _) => self.account_reread_setting(cx, Some(symbol)),
                Finish::Mode(_) => self.account_reread_setting(cx, None),
                _ => {}
            }
        }
    }

    pub(crate) fn trading_unproven_evidence(
        &self,
        request: &Request,
        evidence: &mut safe_cex_engine::request_context::UnprovenEvidence,
    ) {
        let Some(job) = self.trading.jobs.get(&request.command) else {
            return;
        };
        if job.continue_cancel_errors {
            let unknown = VenueError::new(UNKNOWN_OUTCOME_TEXT).outcome(Outcome::Unknown);
            let unknown = ElementResult::Unknown {
                error: Box::new(unknown),
            };
            let rows = cut_cancel_rows(job, Vec::new(), &unknown);
            evidence.write_plan(&WritePlan::from(rows));
        }
        if job
            .steps
            .front()
            .is_some_and(|step| matches!(step.cascade, Some(CascadeStep::Cancel(..))))
        {
            return;
        }
        if let Some(writes) = job.writes.as_ref() {
            evidence.write_plan(writes);
        }
        // The engine seals this terminal itself: it still names every leg the
        // cascade left unresolved or unchecked (TEAL-19).
        let notes: Vec<_> = job
            .cancel_report
            .pending_notes()
            .into_iter()
            .chain(cascade_notes(job))
            .collect();
        if !notes.is_empty() {
            evidence.note(&bounded_notes(
                &job.cascade,
                &job.cancel_report.unlinked,
                notes,
            ));
        }
    }

    /// The engine retired a write owner itself (for example an unproven 408/5xx):
    /// forget the job. Its optimistic status stays for the reconcile snapshot.
    pub(crate) fn retire_trading(&mut self, owner: &HttpOwnerRetirement) {
        self.trading.jobs.retain(|_, job| {
            !job.preflight
                .as_ref()
                .is_some_and(|preflight| owner.matches_preflight(preflight))
        });
    }
}

/// Bounded correlation for a released write: its endpoint. The order snapshot
/// reconciles; OKX has no late reconcile codec.
pub(crate) fn trade_reconciliation(
    request: &Request,
) -> Result<ReconciliationData, safe_cex_engine::request_context::Error> {
    ReconciliationData::new(request.path.to_owned())
}

/// Passive outcomes for an identity-validated native cancellation batch.
/// Indices match the batch's request rows and its partial.failed_index.
/// Use the engine's released-write verdict, including rate-limit uncertainty.
fn cancel_outcomes(
    response: &Response<'_>,
    acks: &[Ack<'_>],
    requested: &[Requested],
) -> ElementOutcomes {
    ElementOutcomes(
        acks.iter()
            .zip(requested)
            .enumerate()
            .map(|(index, (ack, target))| {
                let verdict = safe_cex_engine::classify::verdict(
                    &CODES,
                    Intent::Cancel,
                    Released::Response(response),
                    Some(&native(ack.s_code, ack.s_msg.as_ref())),
                );
                let result = if matches!(ack.s_code, "" | "0") {
                    ElementResult::Applied {
                        effect: AppliedEffect::Cancel,
                        target_order_id: Some(target.id().into()),
                        position_key: None,
                    }
                } else if verdict == Verdict::Satisfied(SatisfiedIntent::Cancel) {
                    // This row is seen only when the command failed over another order, so
                    // nothing asked whether this one was cancelled or filled.
                    ElementResult::Unknown {
                        error: Box::new(
                            closed_unconfirmed("", GONE_ORDER_TEXT, false)
                                .venue_code(ack.s_code)
                                .venue_message(ack.s_msg.as_ref()),
                        ),
                    }
                } else {
                    let mut error = VenueError::new(format!(
                        "OKX cancellation target {}: {} (code {})",
                        target.id(),
                        ack.s_msg,
                        ack.s_code
                    ))
                    .venue_code(ack.s_code)
                    .venue_message(ack.s_msg.as_ref());
                    if let Some(kind) = verdict.kind() {
                        error.kind = Some(kind);
                    }
                    if verdict.is_refusal() {
                        ElementResult::NotSent {
                            error: Some(Box::new(error.outcome(Outcome::Rejected))),
                        }
                    } else {
                        error.outcome = Some(Outcome::Unknown);
                        error.message = format!("{}. {UNKNOWN_OUTCOME_TEXT}", error.message);
                        ElementResult::Unknown {
                            error: Box::new(error),
                        }
                    }
                };
                ElementOutcome {
                    element: Element {
                        index,
                        client_order_id: None,
                        role: None,
                    },
                    result,
                }
            })
            .collect(),
    )
}

/// A missing native reason is explicit; never invent one from a malformed row.
fn write_failure_message(envelope: &wire::Envelope<'_>) -> String {
    if envelope.msg.is_empty() {
        format!(
            "OKX {}: operation failed without per-order diagnostics",
            envelope.code
        )
    } else {
        format!("OKX {}: {}", envelope.code, envelope.msg)
    }
}

/// A definitive OKX refusal. Its kind comes from the table (the native code,
/// else a documented status row), `rejected` when neither names one.
fn rejection(message: String, code: Option<&str>, status: u16) -> VenueError {
    let by_code = code.filter(|code| !code.is_empty()).and_then(|code| {
        CODES
            .verdict(&native(code, ""), safe_cex_engine::classify::Intent::Place)
            .kind()
    });
    let by_status = || {
        CODES
            .status
            .iter()
            .find(|(documented, _)| *documented == status)
            .and_then(|(_, verdict)| verdict.kind())
    };
    let kind = by_code.or_else(by_status).unwrap_or(ErrorKind::Rejected);
    // System errors and busy replies do not prove the venue refused the write.
    let outcome = if matches!(code, Some("50001" | "50013" | "50026")) {
        Outcome::Unknown
    } else {
        Outcome::Rejected
    };
    let mut error = VenueError::new(message).kind(kind).outcome(outcome);
    if let Some(code) = code.filter(|code| !code.is_empty()) {
        error = error.venue_code(code);
    }
    error
}

fn unknown_outcome(mut error: VenueError) -> VenueError {
    if error.venue_message.is_none() {
        error.venue_message = Some(error.message.clone().into());
    }
    error.message = UNKNOWN_OUTCOME_TEXT.into();
    error.outcome = Some(Outcome::Unknown);
    // Presentation only; the engine still classifies the retained write facts.
    error.presents = true;
    error
}

fn native_refusal(
    cx: &Cx<'_, Pending>,
    context: &Context,
    ack: &Ack<'_>,
) -> Result<ElementResult, VenueError> {
    let fact = cx
        .classify_write(
            context,
            &CODES,
            Some(&native(ack.s_code, ack.s_msg.as_ref())),
            ack.s_msg.as_ref(),
        )
        .map_err(|error| error.venue_error())?;
    let error = fact.error().clone();
    Ok(
        if matches!(
            fact.verdict(),
            Verdict::Refused(_) | Verdict::RefusedCause(_) | Verdict::RefusedResend(_)
        ) {
            ElementResult::NotSent {
                error: Some(Box::new(error)),
            }
        } else {
            ElementResult::Unknown {
                error: Box::new(unknown_outcome(error)),
            }
        },
    )
}

fn placement_results(
    cx: &Cx<'_, Pending>,
    context: &Context,
    acks: &[Ack<'_>],
    creates: bool,
) -> Result<Vec<ElementResult>, VenueError> {
    acks.iter()
        .map(|ack| {
            if matches!(ack.s_code, "" | "0") {
                let id = if ack.algo_id.is_empty() {
                    ack.ord_id
                } else {
                    ack.algo_id
                };
                return Ok(if id.is_empty() {
                    ElementResult::Unknown {
                        error: Box::new(unknown_outcome(
                            VenueError::new(
                                "OKX placement acknowledgement omitted native identity",
                            )
                            .kind(ErrorKind::Internal)
                            .outcome(Outcome::Unknown),
                        )),
                    }
                } else {
                    ElementResult::Placed {
                        order_ids: vec![id.into()],
                    }
                });
            }
            // A refused placement row that names an order may have created it; an
            // amend row only echoes its target.
            if creates
                && ack.s_code.starts_with("51")
                && (!ack.ord_id.is_empty() || !ack.algo_id.is_empty())
            {
                return Ok(ElementResult::Unknown {
                    error: Box::new(unknown_outcome(
                        VenueError::new(CONTRADICTED_PLACEMENT)
                            .kind(ErrorKind::Internal)
                            .outcome(Outcome::Unknown),
                    )),
                });
            }
            native_refusal(cx, context, ack)
        })
        .collect()
}

/// Refused before any request was sent.
fn not_sent(message: impl Into<String>) -> VenueError {
    VenueError::new(message).outcome(Outcome::NotSent)
}

fn empty_payload(broker: &str) -> OrderPayload {
    OrderPayload {
        symbol: String::new(),
        role: None,
        caller_algo_id: false,
        inst_id: String::new(),
        td_mode: "cross",
        tag: broker.into(),
        side: OrderSide::Buy,
        ord_type: "limit",
        pos_side: None,
        cl_ord_id: None,
        algo_cl_ord_id: None,
        sz: None,
        tgt_ccy: None,
        ban_amend: None,
        px: None,
        reduce_only: None,
        close_fraction: None,
        trigger_px: None,
        order_px: None,
        trigger_px_type: None,
        sl_trigger_px: None,
        sl_ord_px: None,
        sl_trigger_px_type: None,
        tp_trigger_px: None,
        tp_ord_px: None,
        tp_trigger_px_type: None,
        active_px: None,
        callback_ratio: None,
        callback_spread: None,
    }
}
/// An algo's part in a split bracket: a lone stop-loss or take-profit trigger, or
/// another kind (trailing, conditional, or a full-position `oco` holding both legs).
fn algo_role(payload: &OrderPayload) -> LegRole {
    match (&payload.sl_trigger_px, &payload.tp_trigger_px) {
        (Some(_), None) => LegRole::StopLoss,
        (None, Some(_)) => LegRole::TakeProfit,
        _ => LegRole::Other,
    }
}
fn step<T: Serialize + ?Sized>(
    path: &'static str,
    body: &T,
    expected: usize,
    collect_ids: bool,
) -> Result<Step, String> {
    Ok(Step {
        query: None,
        receipts: Vec::new(),
        path,
        body: serde_json::to_string(body).map_err(|e| e.to_string())?,
        expected,
        collect_ids,
        write_index: None,
        unknown_row: None,
        leg_delete: false,
        roles: Vec::new(),
        cascade: None,
        refused_by_row: false,
    })
}

/// Presentation metadata only; never a dispatch, validation or retry decision.
fn reporting_identity(step: &Step, index: Option<usize>) -> Option<String> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Identity {
        cl_ord_id: Option<String>,
        algo_cl_ord_id: Option<String>,
        ord_id: Option<String>,
        algo_id: Option<String>,
    }
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum Payload {
        Rows(Vec<Identity>),
        Row(Identity),
    }
    let row = match serde_json::from_str::<Payload>(&step.body).ok()? {
        Payload::Rows(rows) => rows
            .into_iter()
            .nth(index.or(step.unknown_row).unwrap_or(0))?,
        Payload::Row(row) => row,
    };
    row.cl_ord_id
        .or(row.algo_cl_ord_id)
        .or(row.ord_id)
        .or(row.algo_id)
}
fn next_call(job: &Job) -> SerialCall {
    if job.lookup.is_some()
        || job.symbol_read.is_some()
        || job.steps.front().is_some_and(|step| step.query.is_some())
    {
        SerialCall {
            operation: Operation::Read,
            timeout_ms: 5_000,
            attempts: 1,
            ..SERIAL
        }
    } else {
        SERIAL
    }
}
fn symbol_read_job(cx: &Cx<'_, Pending>, symbol: String) -> Result<Job, String> {
    let inst_id = cx
        .store
        .market(&symbol)
        .ok_or_else(|| "unknown market".to_owned())?
        .id
        .clone();
    let mut result = job(vec![symbol_read_step(&inst_id, 0, "")?], Finish::Empty);
    result.symbol_read = Some(Box::new(SymbolRead {
        symbol,
        inst_id,
        kind: 0,
        listed: Vec::new(),
    }));
    Ok(result)
}
/// One page of one `ORDER_KINDS` list of `inst_id`'s pending orders.
fn symbol_read_step(inst_id: &str, kind: usize, after: &str) -> Result<Step, String> {
    let inst_id = safe_cex_engine::url::encode_component(inst_id);
    let (path, mut query) = if kind == 0 {
        ("/api/v5/trade/orders-pending", format!("instId={inst_id}"))
    } else {
        (
            "/api/v5/trade/orders-algo-pending",
            format!(
                "instId={inst_id}&ordType={}",
                crate::account::ORDER_KINDS[kind]
            ),
        )
    };
    if !after.is_empty() {
        query.push_str(&format!(
            "&after={}",
            safe_cex_engine::url::encode_component(after)
        ));
    }
    let mut read = step(path, &(), 0, false)?;
    read.query = Some(query);
    Ok(read)
}
fn symbol_unread(symbol: &str, detail: &str) -> String {
    format!(
        "OKX couldn’t list your open {symbol} orders ({detail}), so none were cancelled. They may still be open."
    )
}
fn lookup_job(
    cx: &Cx<'_, Pending>,
    order: Order,
    price: Option<f64>,
    amount: Option<f64>,
    stage: LookupStage,
) -> Result<Job, String> {
    let (path, query) = match stage {
        LookupStage::Order => (
            "/api/v5/trade/order-algo",
            format!(
                "algoId={}",
                safe_cex_engine::url::encode_component(native_id(&order.id))
            ),
        ),
        LookupStage::Ticker => (
            "/api/v5/market/ticker",
            format!(
                "instId={}",
                safe_cex_engine::url::encode_component(
                    &cx.store
                        .market(&order.symbol)
                        .ok_or("Unknown OKX market")?
                        .id
                )
            ),
        ),
    };
    let mut source = step(path, &(), 0, false)?;
    source.query = Some(query);
    let mut result = job(vec![source], Finish::Empty);
    result.lookup = Some(Box::new(AmendLookup {
        stage,
        order,
        price,
        amount,
    }));
    Ok(result)
}
/// A plain generated ID never carries the bracket link tag (TEAL-19).
fn generated_order_id(cx: &Cx<'_, Pending>, broker: &str) -> Result<String, String> {
    safe_cex_crypto::uuid::uuid_with_entropy(|bytes| cx.fill_entropy(bytes)).map(|id| {
        let mut id: String = format!("{broker}{id}").chars().take(32).collect();
        if reserved_link_id(&id) {
            id.replace_range(LINK_TAG_AT..=LINK_TAG_AT, "x");
        }
        id
    })
}
/// A bracket's client ID stem: the broker code, random characters, `LK` and the
/// write count, one short of OKX's 32 so each order appends its own mark. The
/// tag sits at a fixed offset, so any broker code reads the same link. A split
/// bracket's last two random characters are the lot index (`0` on its legs) and
/// the lot total (TEAL-185).
fn bracket_link(cx: &Cx<'_, Pending>, broker: &str, lots: usize) -> Result<String, String> {
    let lot_digits = if lots > 1 { 2 } else { 0 };
    let wanted = LINK_TAG_AT
        .checked_sub(broker.len() + lot_digits)
        .filter(|n| *n >= 8)
        .ok_or("OKX broker code leaves no room for a bracket link")?;
    let mut stem = String::new();
    while stem.len() < wanted {
        stem.push_str(&safe_cex_crypto::uuid::uuid_with_entropy(|bytes| {
            cx.fill_entropy(bytes)
        })?);
    }
    stem.truncate(wanted);
    if lots > 1 {
        stem.push('0');
        stem.push(char::from(COUNT_DIGITS.as_bytes()[lots]));
    }
    // The write count is sealed once the Plan's order is known.
    Ok(format!("{broker}{stem}{LINK_TAG}00"))
}
/// Marks every bracket link at a fixed offset of a 32-character ID, whatever its
/// broker code. New plain IDs never carry it; an older one matches it, with a
/// valid count and mark, about once in 80,000.
const LINK_TAG: &str = "LK";
const LINK_TAG_AT: usize = 27;
const LINK_COUNT_AT: usize = LINK_TAG_AT + LINK_TAG.len();
/// A split lot's index, then the lot total, just before the tag.
const LOT_INDEX_AT: usize = LINK_TAG_AT - 2;
/// The most lots a split bracket links. Each cancel reads its lots back one at
/// a time; a larger bracket places unlinked, as before, and its cancel warns
/// that the legs may still be open (TEAL-185, lead ruling).
pub(crate) const MAX_LINKED_LOTS: usize = 20;
/// The link's two-digit write count, in base 62: how many writes can follow
/// the entry's batch up to its last leg (1–3,843).
const COUNT_DIGITS: &str = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
fn write_count(writes: usize) -> Option<String> {
    let digits = COUNT_DIGITS.as_bytes();
    (1..digits.len() * digits.len()).contains(&writes).then(|| {
        [digits[writes / digits.len()], digits[writes % digits.len()]]
            .iter()
            .map(|d| char::from(*d))
            .collect()
    })
}
const TOO_MANY_BRACKETS: &str = "Too many orders with a stop-loss or take-profit in one placement on OKX. Place them in smaller groups.";
/// Each write takes at most two 20 s attempts; one more bounds the entry's own.
const WRITE_BOUND_MS: f64 = 40_000.0;
/// OKX refuses a request timestamp more than 30 s from its own clock, so a
/// cancelling client's age reading of an entry is off by no more than this.
const CLOCK_TOLERANCE_MS: f64 = 30_000.0;
/// The entry's last character names the legs it was placed with; a split lot
/// uses its own letters, which a single-lot reader doesn't recognise.
fn entry_mark(legs: &[OrderType], split: bool) -> char {
    match (legs, split) {
        ([OrderType::StopLoss], false) => 'S',
        ([OrderType::TakeProfit], false) => 'T',
        (_, false) => 'B',
        ([OrderType::StopLoss], true) => 'Y',
        ([OrderType::TakeProfit], true) => 'Z',
        (_, true) => 'X',
    }
}
/// A lot of a bracket split past [`MAX_LINKED_LOTS`]: the tag with count `00`,
/// which no link carries, and this mark. Its legs are unlinked.
const UNLINKED_LOT_MARK: char = 'U';
fn unlinked_lot_id(stem: &str) -> String {
    format!("{}{UNLINKED_LOT_MARK}", &stem[..31])
}
fn unlinked_lot(id: &str) -> bool {
    reserved_link_id(id)
        && id.get(LINK_COUNT_AT..LINK_COUNT_AT + 2) == Some("00")
        && id.ends_with(UNLINKED_LOT_MARK)
}
fn leg_name(kind: OrderType) -> &'static str {
    if kind == OrderType::StopLoss {
        "stop-loss"
    } else {
        "take-profit"
    }
}
fn leg_mark(kind: OrderType) -> char {
    if kind == OrderType::StopLoss {
        's'
    } else {
        't'
    }
}
/// Every 32-character ID with the tag at its offset belongs to bracket links,
/// sealed or not.
fn reserved_link_id(id: &str) -> bool {
    id.len() == 32 && id.get(LINK_TAG_AT..LINK_COUNT_AT) == Some(LINK_TAG)
}
/// The stem a linked entry's legs carry: a split lot's index becomes `0`.
fn leg_stem(id: &str) -> String {
    if matches!(id.as_bytes()[31], b'X' | b'Y' | b'Z') {
        with_lot_index(&id[..31], 0)
    } else {
        id[..31].to_owned()
    }
}
/// A parsed bracket link.
struct EntryLink {
    /// What each leg's `algoClOrdId` adds its mark to.
    stem: String,
    legs: &'static [OrderType],
    /// How long after its creation one of the legs may still be in flight.
    window: f64,
    /// A split lot's index and the bracket's lot total.
    lot: Option<(usize, usize)>,
}
/// A split lot's client ID with its index replaced: a sibling's, or `0` for the legs.
fn with_lot_index(id: &str, index: usize) -> String {
    let mut id = id.to_owned();
    id.replace_range(
        LOT_INDEX_AT..=LOT_INDEX_AT,
        &char::from(COUNT_DIGITS.as_bytes()[index]).to_string(),
    );
    id
}
/// A linked entry's link: its legs' stem, the legs it was placed with, how long
/// one of them may still be in flight, and a split lot's place.
fn entry_link(client: Option<&str>) -> Option<EntryLink> {
    let id = client.filter(|id| id.is_ascii() && reserved_link_id(id))?;
    let digit = |at: usize| COUNT_DIGITS.find(char::from(id.as_bytes()[at]));
    let writes = digit(LINK_COUNT_AT)? * COUNT_DIGITS.len() + digit(LINK_COUNT_AT + 1)?;
    if writes == 0 {
        return None;
    }
    let (legs, split): (&'static [OrderType], bool) = match id.as_bytes()[31] {
        b'S' => (&[OrderType::StopLoss], false),
        b'T' => (&[OrderType::TakeProfit], false),
        b'B' => (&[OrderType::StopLoss, OrderType::TakeProfit], false),
        b'Y' => (&[OrderType::StopLoss], true),
        b'Z' => (&[OrderType::TakeProfit], true),
        b'X' => (&[OrderType::StopLoss, OrderType::TakeProfit], true),
        _ => return None,
    };
    let lot = if split {
        let (index, total) = (digit(LOT_INDEX_AT)?, digit(LOT_INDEX_AT + 1)?);
        if !(2..=MAX_LINKED_LOTS).contains(&total) || !(1..=total).contains(&index) {
            return None;
        }
        Some((index, total))
    } else {
        None
    };
    Some(EntryLink {
        stem: leg_stem(id),
        legs,
        window: (writes as f64 + 1.0) * WRITE_BOUND_MS + CLOCK_TOLERANCE_MS,
        lot,
    })
}
fn trailing_step(symbol: &str, payload: &TrailingOrder) -> Result<Step, String> {
    let mut write = step("/api/v5/trade/order-algo", payload, 1, true)?;
    if !payload.algo_cl_ord_id.is_empty() {
        write.receipts.push(OrderIdentityReceipt {
            symbol: symbol.into(),
            kind: OrderIdentityKind::ClientOrderId,
            identity: payload.algo_cl_ord_id.clone(),
        });
    }
    Ok(write)
}
fn job(steps: Vec<Step>, finish: Finish) -> Job {
    Job {
        preflight: None,
        plan: None,
        steps: steps.into(),
        writes: None,
        pending_write: None,
        ids: Vec::new(),
        finish,
        optimistic: Vec::new(),
        continue_cancel_errors: false,
        cancel_report: CancelReport::default(),
        effective: false,
        replacing_stop: None,
        swap: None,
        lookup: None,
        symbol_read: None,
        cascade: Vec::new(),
        brackets: Vec::new(),
        cancelling_regular: Vec::new(),
        bounded_reads: 0,
        lost: Vec::new(),
        named: Vec::new(),
    }
}
/// `Some(true)` when cancelling `order`, the SL leg of a two-leg OKX algo whose
/// TP leg stays open and is not also being cancelled (`Some(false)` for a TP).
/// Native `trigger` algos carry one leg whose kind follows the reference price,
/// so they never take a leg deletion.
fn lone_leg(
    cx: &Cx<'_, Pending>,
    cancelling: &[String],
    order: &Order,
    observed: &HashMap<String, ObservedAlgo>,
) -> Option<bool> {
    if observed.get(&order.id).is_some_and(|algo| algo.trigger) {
        return None;
    }
    let (stop, sibling) = match order.kind {
        OrderType::StopLoss => (true, "_tp"),
        OrderType::TakeProfit => (false, "_sl"),
        _ => return None,
    };
    let algo = order.id.strip_suffix(if stop { "_sl" } else { "_tp" })?;
    let sibling = format!("{algo}{sibling}");
    let held = cx.store.order(&sibling).is_some_and(|o| {
        o.symbol == order.symbol
            && matches!(o.status, OrderStatus::Open | OrderStatus::Updating)
            && !observed.get(&sibling).is_some_and(|algo| algo.trigger)
    });
    (held && !cancelling.contains(&sibling)).then_some(stop)
}
/// Cancel-algos may take a kept or evicted sibling. Without a live sibling for a
/// leg deletion, missing copies after capacity eviction cannot prove it safe.
fn unproven_sibling(
    cx: &Cx<'_, Pending>,
    cancelling: &[String],
    order: &Order,
    can_delete_leg: bool,
) -> bool {
    let sibling = match order.kind {
        OrderType::StopLoss => order.id.strip_suffix("_sl").map(|a| format!("{a}_tp")),
        OrderType::TakeProfit => order.id.strip_suffix("_tp").map(|a| format!("{a}_sl")),
        _ => None,
    };
    sibling.is_some_and(|sibling| {
        !cancelling.contains(&sibling)
            && (cx
                .store
                .lost_order(&sibling)
                .is_some_and(|o| o.symbol == order.symbol)
                || (cx.store.lost_order_copies_evicted() && !can_delete_leg))
    })
}
/// Why a cancel of `id` with no row, kept copy or acknowledgement is refused unsent.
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
pub(crate) fn is_algo(kind: OrderType) -> bool {
    !matches!(kind, OrderType::Limit | OrderType::Market)
}
pub(crate) fn native_id(id: &str) -> &str {
    id.strip_suffix("_sl")
        .or_else(|| id.strip_suffix("_tp"))
        .or_else(|| id.strip_suffix("_tsl"))
        .unwrap_or(id)
}
/// What an unnamed stop or take profit triggers on.
const SL_TRIGGER: StopTriggerType = StopTriggerType::MarkPrice;
const TP_TRIGGER: StopTriggerType = StopTriggerType::LastPrice;

fn trigger_name(value: Option<StopTriggerType>) -> &'static str {
    match value {
        Some(StopTriggerType::MarkPrice) => "mark",
        Some(StopTriggerType::IndexPrice) => "index",
        _ => "last",
    }
}
/// A callbackRatio's precision: 0.0001 is a hundredth of a percent.
const TRAILING_RATIO_STEP: f64 = 0.0001;

fn fresh_last(cx: &Cx<'_, Pending>, symbol: &str) -> Option<f64> {
    safe_cex_engine::protective_amend::fresh_reference(
        cx.store,
        symbol,
        StopTriggerType::LastPrice,
        cx.now,
    )
}

/// Tealstreet sends a trailing stop's price as its stop level (chart drags, `trail`), while
/// OKX trails by a distance from last; Bybit and Binance convert the level the same way.
fn trailing_distance(
    m: &Market,
    side: OrderSide,
    level: f64,
    last: f64,
    outcome: &str,
) -> Result<f64, String> {
    let behind = match side {
        OrderSide::Sell => level < last,
        OrderSide::Buy => level > last,
    };
    if !level.is_finite() || level <= 0.0 || !behind {
        return Err(format!(
            "OKX trailing stop at {level} is not behind the last price {last}; {outcome}"
        ));
    }
    adjusted((last - level).abs(), m.precision.price, false).map_err(|_| {
        format!("OKX trailing stop at {level} is too close to the last price {last}; {outcome}")
    })
}

/// A trailing stop's minimum `sz`, in contracts as `sz` counts them
/// (`limits.amount.min` keeps the legacy base `minSz * ctVal`).
fn trailing_minimum(okx: &Okx, market: &Market) -> f64 {
    safe_cex_engine::Venue::order_minimum(okx, market, OrderType::TrailingStopLoss).amount
}

fn adjusted(value: f64, precision: f64, allow_zero: bool) -> Result<f64, String> {
    if !value.is_finite() || value < 0.0 || !precision.is_finite() || precision <= 0.0 {
        return Err("order amount/price must be finite".into());
    }
    let result = num::adjust(value, precision);
    if result < 0.0 || (result == 0.0 && (!allow_zero || value > 0.0)) {
        Err("Order amount or price is too small".into())
    } else {
        Ok(result)
    }
}

// Integer decimal units avoid floor(0.3 / 0.1) losing an entire lot.
fn lot_floor(max: f64, step: f64) -> Result<f64, String> {
    let max_text = max.to_string();
    let step_text = step.to_string();
    let decimals = |text: &str| text.split_once('.').map_or(0, |(_, tail)| tail.len());
    let places = decimals(&max_text).max(decimals(&step_text));
    let units = |text: &str| -> Option<u128> {
        let value = text.replace('.', "").parse::<u128>().ok()?;
        value.checked_mul(10u128.checked_pow((places - decimals(text)).try_into().ok()?)?)
    };
    let max_units = units(&max_text).ok_or("invalid market size limits")?;
    let step_units = units(&step_text)
        .filter(|n| *n > 0)
        .ok_or("invalid market lot size")?;
    Ok(num::adjust((max_units / step_units) as f64 * step, step))
}

fn placement_step<T: Serialize + ?Sized + PlacementIdentities>(
    path: &'static str,
    body: &T,
    expected: usize,
    collect_ids: bool,
) -> Result<Step, String> {
    let mut write = step(path, body, expected, collect_ids)?;
    write.receipts = body.identities();
    write.roles = body.identity_roles();
    Ok(write)
}
trait PlacementIdentities {
    fn identities(&self) -> Vec<OrderIdentityReceipt>;
    /// Each receipt's bracket role, row for row with `identities`.
    fn identity_roles(&self) -> Vec<Option<LegRole>>;
}
impl PlacementIdentities for OrderPayload {
    fn identity_roles(&self) -> Vec<Option<LegRole>> {
        vec![self.role; self.identities().len()]
    }
    fn identities(&self) -> Vec<OrderIdentityReceipt> {
        self.cl_ord_id
            .iter()
            .chain(self.algo_cl_ord_id.iter())
            .map(|identity| OrderIdentityReceipt {
                symbol: self.symbol.clone(),
                kind: OrderIdentityKind::ClientOrderId,
                identity: identity.clone(),
            })
            .collect()
    }
}
impl<const N: usize> PlacementIdentities for [OrderPayload; N] {
    fn identities(&self) -> Vec<OrderIdentityReceipt> {
        self.as_slice().identities()
    }
    fn identity_roles(&self) -> Vec<Option<LegRole>> {
        self.as_slice().identity_roles()
    }
}
impl PlacementIdentities for [OrderPayload] {
    fn identities(&self) -> Vec<OrderIdentityReceipt> {
        self.iter()
            .flat_map(PlacementIdentities::identities)
            .collect()
    }
    fn identity_roles(&self) -> Vec<Option<LegRole>> {
        self.iter()
            .flat_map(PlacementIdentities::identity_roles)
            .collect()
    }
}

// Rule 5 (Sam, 2026-11-20): display wording only; outcome and no-retry checks stay.
impl Okx {
    pub(crate) fn independent_cleanup_expired(
        &mut self,
        owner: safe_cex_engine::request_context::Owner,
        mut error: VenueError,
    ) -> VenueError {
        let safe_cex_engine::request_context::Owner::Command { id, .. } = owner else {
            return error;
        };
        let Some(job) = self
            .trading
            .jobs
            .get_mut(&id)
            .filter(|job| job.plan.as_ref().is_some_and(|plan| plan.owner() == owner))
        else {
            return error;
        };
        let notes = job
            .cancel_report
            .notes()
            .into_iter()
            .chain(cascade_notes(job))
            .collect::<Vec<_>>();
        if !notes.is_empty() {
            error.message = format!(
                "{}. {}",
                error.message,
                bounded_notes(&job.cascade, &job.cancel_report.unlinked, notes)
            );
            error.presents = true;
        }
        if let Some(writes) = &job.writes {
            error = writes.attach(error);
        }
        error
    }
}

#[cfg(test)]
mod code_table_tests {
    use super::*;
    use safe_cex_engine::classify::Intent;

    /// assert_table covers the status rows (never Satisfied or RefusedResend) and
    /// shadowing (an exact row after its range panics); OKX adds two of its own.
    #[test]
    fn the_okx_table_satisfies_the_engine_invariants() {
        safe_cex_engine::classify::assert_table(&CODES);
        for row in CODES.rows {
            if matches!(row.verdict, Verdict::Satisfied(_)) {
                assert_eq!(row.key, Key::Int(51400), "{row:?}");
                assert_eq!(row.only, Some(Intent::Cancel), "{row:?}");
            } else {
                assert_eq!(row.only, None, "{row:?}");
            }
            // 50113 (signature) is the one documented re-sign.
            if matches!(row.verdict, Verdict::RefusedResend(_)) {
                assert_eq!(row.key, Key::Int(50113), "{row:?}");
            }
            // No auth or permission code ever proves a write landed.
            if matches!(row.key, Key::Int(code) if (50100..=50199).contains(&code) || code == 50030)
            {
                assert!(!matches!(row.verdict, Verdict::Satisfied(_)), "{row:?}");
            }
        }
        // Every exact 51xxx row sits before the range it refines.
        let range = CODES
            .rows
            .iter()
            .position(|row| row.key == Key::Range(51000, 51999))
            .unwrap();
        for (index, row) in CODES.rows.iter().enumerate() {
            if let Key::Int(code) = row.key
                && (51000..=51999).contains(&code)
            {
                assert!(index < range, "{code} is shadowed by the 51xxx range");
            }
        }
    }

    #[test]
    fn exact_rows_win_over_their_range_and_unlisted_codes_prove_nothing() {
        let verdict = |code| CODES.verdict(&native(code, "native"), Intent::Place);
        assert_eq!(verdict("51000"), Verdict::Refused(ErrorKind::InvalidInput));
        assert_eq!(
            verdict("51008"),
            Verdict::Refused(ErrorKind::InsufficientBalance)
        );
        for code in ["51119", "51127", "51131", "51502", "59200"] {
            assert_eq!(
                verdict(code),
                Verdict::Refused(ErrorKind::InsufficientBalance),
                "{code}"
            );
        }
        for code in [
            "51001", "51006", "51020", "51121", "51122", "51137", "51203",
        ] {
            assert_eq!(
                verdict(code),
                Verdict::Refused(ErrorKind::InvalidInput),
                "{code}"
            );
        }
        // State and risk refusals in the range stay plain rejections.
        assert_eq!(verdict("51004"), Verdict::Refused(ErrorKind::Rejected));
        assert_eq!(verdict("51999"), Verdict::Refused(ErrorKind::Rejected));
        assert_eq!(verdict("50011"), Verdict::Refused(ErrorKind::RateLimited));
        assert_eq!(
            verdict("50113"),
            Verdict::RefusedResend(ErrorKind::AuthInvalid)
        );
        for unproven in ["50001", "50004", "50013", "50026", "52000", "59999"] {
            assert_eq!(verdict(unproven), Verdict::Unknown(None), "{unproven}");
        }
    }
}

#[cfg(test)]
mod code_tests {
    use super::*;
    use safe_cex_engine::classify::Intent;

    #[test]
    fn a_timeout_in_the_trading_range_is_not_a_refusal() {
        for code in ["51149", "51054", "51412", "51767"] {
            assert!(
                matches!(
                    CODES.verdict(&native(code, ""), Intent::Place),
                    Verdict::Unknown(_)
                ),
                "{code}"
            );
        }
        assert!(matches!(
            CODES.verdict(&native("51999", ""), Intent::Place),
            Verdict::Refused(_)
        ));
    }
}

#[cfg(test)]
mod typed_refusal_tests {
    use super::*;
    #[test]
    fn typed_refusals_keep_unknown_statuses_and_codes_untyped() {
        use safe_cex_engine::classify::{self, Intent, Native, NativeCode, Released};
        for (code, cause) in [(51169, "REDUCE_ONLY_NO_POSITION")] {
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
                    &CODES,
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
                &CODES,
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
