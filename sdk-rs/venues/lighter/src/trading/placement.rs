//! A sendTx acknowledgement means the sequencer queued the transaction, not that
//! the order rests or filled. Each ordinary placement stays pending until
//! authoritative venue state (`accountOrders`, or a failed `tx`) proves it.
//! A plain limit modify is proven by its transaction alone (AGT-77).
use super::*;
use safe_cex_engine::ErrorCause;
use safe_cex_engine::request_context::{PendingPlacement, Scope};
use safe_cex_engine::write_plan::{Element, ElementResult, LegRole, WritePlan};
use std::borrow::Cow;

/// Ten seconds bounds the proof; past it the outcome is reported Unknown.
pub(super) const PROOF_BOUND_MS: u32 = 10_000;
/// A read this slow gets a second one beside it, so one that hangs cannot use up the bound. The
/// slow one is not dropped: its late answer still counts.
const SLOW_READ_MS: f64 = 4_000.0;
const POLL_MS: [f64; 5] = [250.0, 500.0, 1_000.0, 1_500.0, 2_000.0];
/// `accountOrders` accepts at most 20 client order indexes per read.
const ROWS_PER_READ: usize = 20;
const REASON_BYTES: usize = 160;
/// The legacy pace between a proven placement and the command's next write.
const NEXT_WRITE_PACE_MS: f64 = 100.0;

pub(super) struct Proof {
    pub receipt: Option<PendingPlacement>,
    /// Client order indexes, in transaction order, paired with `hashes`; a group has one hash.
    pub ids: Vec<String>,
    pub hashes: Vec<String>,
    shapes: Vec<Shape>,
    pub deadline: f64,
    pub token: u64,
    polls: usize,
    /// How many reads were sent; a read's number says what it started after.
    reads: u64,
    /// The newest read, while its answer is still awaited.
    waiting: Option<u64>,
    verdicts: HashMap<String, Verdict>,
    pub outcome: Option<Result<(), VenueError>>,
    /// One grouped transaction, entry first: its legs succeed or fail by role.
    group: bool,
    /// The group's entry rested, then ended with no fill: no position came of it.
    entry_gone: bool,
    /// A ModifyOrder: only its `tx` can prove it, and its receipt names the order.
    modify: bool,
    target: Option<ModifyTarget>,
    /// The modify tx's venue `transaction_time` in ms (µs precision), once read back executed.
    executed_at: Option<f64>,
    /// Placements whose executed transaction reports an error, with its words and the
    /// number of reads sent by then: only a later `accountOrders` read can say nothing filled.
    errored: HashMap<String, (u64, Refusal)>,
}
/// The stored row a proven plain limit modify leaves (TEAL-219).
pub(super) struct ModifyTarget {
    /// The (price, amount) the row read when the edit was planned.
    pub observed: (f64, f64),
    /// The modify's native price and its tick, in store units.
    pub price: (f64, f64),
    /// The filled amount when planned, and the native size the modify leaves (every
    /// plain modify sends one, a price-only edit too) and its step, in store units.
    pub size: (f64, f64, f64),
    /// The account's unordered-write count when the edit was planned.
    pub planned: u64,
}
/// What a row's status can prove depends on how the order executes.
#[derive(Clone, Copy)]
pub(crate) struct Shape {
    /// Market or IOC limit: it either fills at once or ends with no effect.
    pub immediate: bool,
    /// Stop or take-profit: it waits untriggered as `pending`.
    pub trigger: bool,
}
impl Shape {
    pub(super) fn of(order: &sign::Order) -> Self {
        let trigger = matches!(order.order_type, 2..=5);
        Self {
            immediate: !trigger && order.time_in_force == 0,
            trigger,
        }
    }
}
/// One order of a grouped placement, named by its client order index.
pub(super) struct GroupLeg {
    pub id: String,
    pub shape: Shape,
    pub role: LegRole,
}
#[derive(Clone)]
enum Verdict {
    Live,
    Refused(Refusal),
}
/// Lighter's reason: an order status, or a transaction's words (empty when it gave only a code) and
/// its code when it gives one.
#[derive(Clone)]
struct Refusal {
    native: String,
    code: Option<u64>,
}
impl Refusal {
    fn status(native: &str) -> Self {
        Self {
            native: native.into(),
            code: None,
        }
    }
    /// Lighter's words, or its code when it gave no words.
    fn words(&self) -> Cow<'_, str> {
        match (self.code, self.native.as_str()) {
            (Some(code), "") => format!("Lighter code {code}").into(),
            (_, native) => native.into(),
        }
    }
    /// The same for the user: a known status in plain words.
    fn shown(&self) -> Cow<'_, str> {
        reason_text(&self.native).map_or_else(|| self.words(), Cow::from)
    }
}
pub enum ProofRead {
    /// The client order indexes it asks for.
    Orders {
        token: u64,
        number: u64,
        ids: Vec<String>,
    },
    Tx {
        token: u64,
        number: u64,
        id: String,
    },
    /// A plain cancel's orders (`cancel.rs`).
    Cancels {
        token: u64,
    },
}
impl ProofRead {
    fn token(&self) -> u64 {
        match self {
            Self::Orders { token, .. } | Self::Tx { token, .. } | Self::Cancels { token } => *token,
        }
    }
    /// A cancel's read belongs to no placement proof, so it has no number.
    fn number(&self) -> u64 {
        match self {
            Self::Orders { number, .. } | Self::Tx { number, .. } => *number,
            Self::Cancels { .. } => 0,
        }
    }
}
impl Proof {
    pub(super) fn new(
        receipt: PendingPlacement,
        ids: Vec<String>,
        hashes: Vec<String>,
        shapes: Vec<Shape>,
        deadline: f64,
        token: u64,
    ) -> Self {
        Self {
            receipt: Some(receipt),
            ids,
            hashes,
            shapes,
            deadline,
            token,
            polls: 0,
            reads: 0,
            waiting: None,
            verdicts: HashMap::new(),
            outcome: None,
            group: false,
            entry_gone: false,
            modify: false,
            target: None,
            executed_at: None,
            errored: HashMap::new(),
        }
    }
    pub(super) fn modify(
        receipt: PendingPlacement,
        id: String,
        hash: String,
        target: Option<ModifyTarget>,
        deadline: f64,
        token: u64,
    ) -> Self {
        Self {
            receipt: Some(receipt),
            ids: vec![id],
            hashes: vec![hash],
            shapes: Vec::new(),
            deadline,
            token,
            polls: 0,
            reads: 0,
            waiting: None,
            verdicts: HashMap::new(),
            outcome: None,
            group: false,
            entry_gone: false,
            modify: true,
            target,
            executed_at: None,
            errored: HashMap::new(),
        }
    }
    pub(super) fn of_group(mut self, group: bool) -> Self {
        self.group = group;
        self
    }
    /// A plain limit modify reads its census once proven, not at the ACK: one answered
    /// before the tx read-back cannot be ordered against it and would block the move.
    pub(super) fn defers_census(&self) -> bool {
        self.modify && self.target.is_some()
    }
    /// Orders already proven live, kept as evidence when the batch ends Unknown.
    pub(super) fn live(&self) -> Vec<String> {
        self.ids
            .iter()
            .filter(|id| matches!(self.verdicts.get(*id), Some(Verdict::Live)))
            .cloned()
            .collect()
    }
    pub(super) fn unresolved(&self) -> Vec<String> {
        self.ids
            .iter()
            .filter(|id| !self.verdicts.contains_key(*id))
            .cloned()
            .collect()
    }
}

#[derive(Deserialize)]
struct OrdersReply {
    #[serde(default)]
    code: Option<Number>,
    /// A reply without the list says nothing about the orders missing from it.
    #[serde(default)]
    orders: Option<Vec<OrderRow>>,
}
#[derive(Deserialize)]
struct OrderRow {
    #[serde(default)]
    client_order_index: Option<Number>,
    #[serde(default)]
    status: String,
    #[serde(default)]
    filled_base_amount: Option<Amount>,
}
/// A tx time as a number or numeric text; anything else is ignored, not an error.
#[derive(Deserialize)]
#[serde(untagged)]
enum TxTime {
    Number(f64),
    Text(String),
    Other(serde::de::IgnoredAny),
}
impl TxTime {
    fn value(&self) -> Option<f64> {
        match self {
            Self::Number(n) => Some(*n),
            Self::Text(text) => text.parse().ok(),
            Self::Other(_) => None,
        }
    }
}
#[derive(Deserialize)]
#[serde(untagged)]
pub(super) enum Amount {
    Text(String),
    Number(f64),
}
impl Amount {
    pub(super) fn value(&self) -> f64 {
        match self {
            Self::Text(text) => text.parse().unwrap_or(0.0),
            Self::Number(n) => *n,
        }
    }
    fn zero(&self) -> bool {
        match self {
            Self::Text(text) => text.parse() == Ok(0.0),
            Self::Number(n) => *n == 0.0,
        }
    }
    fn positive(&self) -> bool {
        self.value() > 0.0
    }
}
#[derive(Deserialize)]
struct TxReply {
    #[serde(default)]
    code: Option<Number>,
    #[serde(default)]
    status: Option<Number>,
    #[serde(default)]
    event_info: Option<Box<serde_json::value::RawValue>>,
    /// The sequencer's time for the tx (µs; units detected as for frames), the clock
    /// order frames are stamped with. Read leniently: it must never fail the proof.
    #[serde(default)]
    transaction_time: Option<TxTime>,
}

/// Refused through the engine's one reduce-only reason, not the words below.
const REDUCE_ONLY_STATUS: &str = "canceled-reduce-only";
/// "invalid reduce only direction": a reduce-only order with nothing on that side to reduce.
const NOTHING_TO_REDUCE: u64 = 21738;
/// "invalid order index": an edit of an order that has already filled or been cancelled.
const ORDER_ENDED: u64 = 21700;
/// Keeps its words below, which then end with the engine's post-only reason.
const POST_ONLY_STATUS: &str = "canceled-post-only";
const MARGIN_STATUS: &str = "canceled-margin-not-allowed";
/// Lighter's codes for a failed transaction: no margin for the order, and a nonce out of order.
const NO_MARGIN: u64 = 21739;
const WRONG_NONCE: u64 = 21104;
/// A group's child that ended because its entry did.
const CHILD_STATUS: &str = "canceled-child";
/// Native order statuses that refuse an order before it ever rests or fills.
/// Plain `canceled`, expiry and OCO/child/liquidation cancels follow acceptance.
fn refusal_text(status: &str) -> Option<&'static str> {
    Some(match status {
        MARGIN_STATUS => "not enough margin",
        POST_ONLY_STATUS => "the post-only order would have crossed the book",
        REDUCE_ONLY_STATUS => safe_cex_engine::error::REDUCE_ONLY_REFUSED,
        "canceled-position-not-allowed" => "the position is not allowed",
        "canceled-too-much-slippage" => "too much slippage",
        "canceled-not-enough-liquidity" => "not enough liquidity",
        "canceled-self-trade" => "self-trade prevention",
        "canceled-invalid-balance" => "invalid balance",
        _ => return None,
    })
}
/// Native tx statuses past execution (pending is 1, failed 0).
fn executed(status: u64) -> bool {
    (2..=5).contains(&status)
}
/// The words for a refusal: a pre-rest reason, or an immediate order that ended unfilled.
fn reason_text(status: &str) -> Option<&'static str> {
    refusal_text(status).or(match status {
        "canceled-expired" => Some("the order expired without filling"),
        // Exact statuses: a transaction's own words may also start with "cancel".
        "canceled" | "cancelled" | "canceled-oco" | "canceled-child" | "canceled-liquidation" => {
            Some("the order ended without filling")
        }
        _ => None,
    })
}
/// Lighter has the order resting, or a stop waiting for its trigger or its entry.
pub(crate) fn taken(status: &str, trigger: bool) -> bool {
    status == "open" || trigger && status == "pending"
}
/// Exact native statuses only: an unlisted spelling, or `in-progress` before
/// execution, stays unresolved and ends Unknown at the bound, never ok.
fn verdict(row: &OrderRow, shape: Shape) -> Option<Verdict> {
    if row
        .filled_base_amount
        .as_ref()
        .is_some_and(Amount::positive)
    {
        return Some(Verdict::Live);
    }
    let status = row.status.as_str();
    // A row that does not say how much filled cannot say that nothing did.
    let refused = || {
        let unfilled = row.filled_base_amount.as_ref().is_some_and(Amount::zero);
        unfilled.then(|| Verdict::Refused(Refusal::status(status)))
    };
    if refusal_text(status).is_some() {
        return refused();
    }
    let later_cancel = matches!(
        status,
        "canceled"
            | "cancelled"
            | "canceled-expired"
            | "canceled-oco"
            | "canceled-child"
            | "canceled-liquidation"
    );
    match status {
        "filled" => Some(Verdict::Live),
        _ if taken(status, shape.trigger) => Some(Verdict::Live),
        // An unfilled market/IOC order that ended had no effect at all.
        _ if later_cancel && shape.immediate => refused(),
        // A resting order the venue accepted and something later cancelled.
        _ if later_cancel => Some(Verdict::Live),
        _ => None,
    }
}
/// A stop Lighter has taken, by the account's own orders, needs no further read, which may be
/// failing (FGM). A listed limit order can still be refused, so it waits.
fn accept_listed_stops(cx: &mut Cx<'_, Pending>, proof: &mut Proof) {
    // An edit's order was listed before it: that says nothing about the edit.
    if proof.modify {
        return;
    }
    let listed: Vec<String> = proof
        .ids
        .iter()
        .zip(&proof.shapes)
        .filter(|(id, shape)| shape.trigger && !proof.verdicts.contains_key(*id))
        .filter(|(id, _)| {
            cx.store.orders().iter().any(|order| {
                order.status == OrderStatus::Open
                    && order.client_order_id.as_ref() == Some(*id)
                    && order.extra.as_ref().is_some_and(|extra| extra.taken)
            })
        })
        .map(|(id, _)| id.clone())
        .collect();
    for id in listed {
        cx.order_accepted(&id);
        proof.verdicts.insert(id, Verdict::Live);
    }
}
/// Whether a [`leg_decision`] refusal only followed the entry's own end.
pub(crate) fn ended_with_its_entry(refusal: &VenueError) -> bool {
    refusal.venue_message.as_deref() == Some(CHILD_STATUS)
}
/// The one rule for an order of a group, its entry included, whoever reads the row: an ordinary
/// placement of that `shape`, except that a leg ended as `canceled-child` is not there.
fn leg_verdict(row: &OrderRow, shape: Shape) -> Option<Verdict> {
    match verdict(row, shape)? {
        Verdict::Live if row.status == CHILD_STATUS => {
            Some(Verdict::Refused(Refusal::status(CHILD_STATUS)))
        }
        decided => Some(decided),
    }
}
/// `leg_verdict` from a raw stream or snapshot row.
pub(crate) fn leg_decision(
    raw: &serde_json::value::RawValue,
    shape: Shape,
) -> Option<Result<(), VenueError>> {
    #[derive(Deserialize)]
    struct Nested<'a> {
        #[serde(default, borrow)]
        order: Option<&'a serde_json::value::RawValue>,
    }
    let nested = serde_json::from_str::<Nested<'_>>(raw.get()).ok()?;
    let row = serde_json::from_str::<OrderRow>(nested.order.unwrap_or(raw).get()).ok()?;
    Some(match leg_verdict(&row, shape)? {
        Verdict::Live => Ok(()),
        Verdict::Refused(refusal) => Err(refused(&refusal, true)),
    })
}
/// With Lighter's own words and code, each only when it gave them.
fn coded(mut error: VenueError, refusal: &Refusal) -> VenueError {
    error.venue_message = None;
    if !refusal.native.is_empty() {
        error = error.venue_message(refusal.native.as_str());
    }
    match refusal.code {
        Some(code) => error.venue_code(code.to_string()),
        None => error,
    }
}
/// A refused placement in the user's words. A group's code can be any leg's, and its entry is never
/// reduce-only, so there `NOTHING_TO_REDUCE` keeps Lighter's own words.
fn refused(refusal: &Refusal, group: bool) -> VenueError {
    let native = refusal.native.as_str();
    if native == REDUCE_ONLY_STATUS || (!group && refusal.code == Some(NOTHING_TO_REDUCE)) {
        return coded(VenueError::reduce_only_refused(native), refusal);
    }
    let message = format!("Lighter did not place the order: {}", refusal.shown());
    if native == POST_ONLY_STATUS {
        return VenueError::post_only_refused(message, native);
    }
    let error = VenueError::new(message)
        .kind(ErrorKind::Rejected)
        .outcome(Outcome::Rejected);
    coded(error, refusal)
}
/// A known partial result of one batch, always a whole ladder: how many orders are placed,
/// and why Lighter refused the rest. A refused order's nonce fails the ones signed after
/// it, so every different reason is given.
fn orders_partly_refused(
    live: &[String],
    refused: &[(String, Refusal)],
    only_margin: bool,
) -> VenueError {
    let mut reasons: Vec<Cow<'_, str>> = Vec::new();
    for (_, refusal) in refused {
        let reason = if refusal.code == Some(NOTHING_TO_REDUCE) {
            safe_cex_engine::error::REDUCE_ONLY_REFUSED.into()
        } else {
            refusal.shown()
        };
        if !reasons.contains(&reason) {
            reasons.push(reason);
        }
    }
    let error = VenueError::new(format!(
        "Lighter placed {} of {} orders and refused {}: {}",
        live.len(),
        live.len() + refused.len(),
        refused.len(),
        reasons.join("; ")
    ))
    .kind(if only_margin {
        ErrorKind::InsufficientBalance
    } else {
        ErrorKind::Rejected
    })
    .partial_ids(live);
    coded(error, &refused[0].1)
}
/// Whether missing margin explains every refusal, in transaction order. A failed transaction
/// leaves its nonce unused, so one refused for margin fails the later ones on theirs. An order
/// cancelled for margin took its nonce, as did a transaction that ran (`ran`).
fn only_margin(refused: &[(String, Refusal)], ran: impl Fn(&str) -> bool) -> bool {
    let mut nonce_left = false;
    refused.iter().all(|(id, refusal)| {
        let native = refusal.native.as_str();
        if native == MARGIN_STATUS {
            return true;
        }
        if refusal
            .code
            .map_or(native.starts_with("not enough margin"), |code| {
                code == NO_MARGIN
            })
        {
            nonce_left |= !ran(id);
            return true;
        }
        nonce_left
            && refusal
                .code
                .map_or(native == "invalid nonce", |code| code == WRONG_NONCE)
    })
}
/// `event_info` has no schema: a reason is plain text, or JSON (in text or not) holding one.
#[derive(Deserialize)]
#[serde(untagged)]
enum EventText {
    Text(String),
    Info(Box<EventInfo>),
    Other(serde::de::IgnoredAny),
}
/// The fields `event_info` has been seen to give a reason in.
#[derive(Deserialize)]
struct EventInfo {
    #[serde(default)]
    code: Option<Number>,
    #[serde(default)]
    ae: Option<EventText>,
    #[serde(default)]
    error: Option<EventText>,
    #[serde(default)]
    err: Option<EventText>,
    #[serde(default)]
    message: Option<EventText>,
    #[serde(default)]
    reason: Option<EventText>,
    /// A group's event nests its first order's own event here.
    #[serde(default)]
    oe: Option<EventText>,
}
impl EventText {
    fn refusal(&self) -> Option<Refusal> {
        match self {
            Self::Text(text) => {
                let text = text.trim();
                if text.starts_with(['{', '[']) {
                    return serde_json::from_str::<EventInfo>(text).ok()?.refusal();
                }
                // A bare JSON value (`false`, `0`, `null`) is no words.
                let bare = serde_json::from_str::<serde::de::IgnoredAny>(text).is_ok();
                (!text.is_empty() && !bare).then(|| Refusal::status(&bounded(text)))
            }
            Self::Info(info) => info.refusal(),
            Self::Other(_) => None,
        }
    }
}
impl EventInfo {
    fn refusal(&self) -> Option<Refusal> {
        let code = self
            .code
            .as_ref()
            .and_then(Number::integer)
            .filter(|code| !matches!(code, 0 | 200));
        let said = [
            &self.ae,
            &self.error,
            &self.err,
            &self.message,
            &self.reason,
            &self.oe,
        ]
        .into_iter()
        .flatten()
        .find_map(EventText::refusal);
        match said {
            Some(said) => Some(Refusal {
                code: said.code.or(code),
                ..said
            }),
            None => code.map(|code| Refusal {
                native: String::new(),
                code: Some(code),
            }),
        }
    }
}
/// An executed transaction's event. Only these fields count, so no other one can spoil it.
#[derive(Deserialize)]
struct Executed<'a> {
    #[serde(default)]
    ae: Option<EventText>,
    /// The order this transaction created, `i` its index: zero when it created none.
    #[serde(default, borrow)]
    to: Option<&'a serde_json::value::RawValue>,
    /// Its trade, `s` the size: zero when nothing filled.
    #[serde(default, borrow)]
    t: Option<&'a serde_json::value::RawValue>,
}
impl Executed<'_> {
    /// Only two readable zeros say that the transaction made no order and no fill.
    fn made_nothing(&self) -> bool {
        #[derive(Deserialize)]
        struct Order {
            i: Number,
        }
        #[derive(Deserialize)]
        struct Trade {
            s: Number,
        }
        let order = self.to.map(|raw| serde_json::from_str::<Order>(raw.get()));
        let trade = self.t.map(|raw| serde_json::from_str::<Trade>(raw.get()));
        matches!((order, trade), (Some(Ok(order)), Some(Ok(trade)))
            if order.i.integer() == Some(0) && trade.s.integer() == Some(0))
    }
}
/// What an executed transaction says about its action. A missing or unreadable `ae` says nothing.
enum Effect {
    Worked,
    Failed {
        refusal: Refusal,
        made_nothing: bool,
    },
}
/// The two answers recorded live for an action that did nothing at all: a stop with nothing to
/// reduce, and an edit of an order that has ended. Any other error may follow a partial fill.
fn changed_nothing(code: Option<u64>, made_nothing: bool, modify: bool, stop: bool) -> bool {
    match code {
        Some(NOTHING_TO_REDUCE) => stop && !modify && made_nothing,
        // An edit's event has no `to` or `t`, and an order that has ended cannot fill.
        Some(ORDER_ENDED) => modify,
        _ => false,
    }
}
impl TxReply {
    /// The event itself: Lighter sends its JSON as text.
    fn event(&self) -> Option<String> {
        let raw = self.event_info.as_ref()?.get();
        Some(serde_json::from_str(raw).unwrap_or_else(|_| raw.to_owned()))
    }
    fn effect(&self) -> Option<Effect> {
        let event = self.event()?;
        let event = serde_json::from_str::<Executed>(&event).ok()?;
        let ae = event.ae.as_ref()?;
        if matches!(ae, EventText::Text(text) if text.trim().is_empty()) {
            return Some(Effect::Worked);
        }
        Some(Effect::Failed {
            refusal: ae.refusal()?,
            made_nothing: event.made_nothing(),
        })
    }
    /// Why a failed transaction failed. Nothing readable is no reason.
    fn failure(&self) -> Option<Refusal> {
        EventText::Text(self.event()?).refusal()
    }
}
fn bounded(text: &str) -> String {
    let mut end = text.len().min(REASON_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

impl Job {
    /// What its proof reads are told by.
    fn proof_token(&self) -> Option<u64> {
        let sweep = self.sweep.as_ref().map(cancel::Sweep::proof_token);
        sweep.or_else(|| self.proof.as_ref().map(|proof| proof.token))
    }
}

impl Lighter {
    fn proof_mut(&mut self, token: u64) -> Option<&mut Proof> {
        self.trading
            .active
            .as_mut()?
            .proof
            .as_mut()
            .filter(|proof| proof.token == token && proof.outcome.is_none())
    }

    /// One read of every unresolved placement; the first runs at acknowledgement.
    pub(super) fn proof_poll(&mut self, cx: &mut Cx<'_, Pending>) {
        let Some(job) = self.trading.active.as_mut() else {
            return;
        };
        let Some(proof) = job.proof.as_mut().filter(|p| p.outcome.is_none()) else {
            return;
        };
        if proof.waiting.is_some() {
            return;
        }
        let number = proof.reads + 1;
        if proof.modify {
            let (token, id, hash) = (proof.token, proof.ids[0].clone(), proof.hashes[0].clone());
            proof.polls += 1;
            let url = format!("{}/api/v1/tx?by=hash&value={hash}", self.host());
            self.proof_request(cx, url, None, None, ProofRead::Tx { token, number, id });
            return;
        }
        // Rotate the window so a batch beyond one read's limit is read in turn.
        let unresolved = proof.unresolved();
        let start = (proof.polls * ROWS_PER_READ) % unresolved.len().max(1);
        let ids: Vec<String> = unresolved
            .iter()
            .cycle()
            .skip(start)
            .take(ROWS_PER_READ.min(unresolved.len()))
            .cloned()
            .collect();
        let token = proof.token;
        proof.polls += 1;
        let (Some(account), Some(identity)) =
            (self.account.account_index, self.account.identity.clone())
        else {
            self.proof_schedule(cx);
            return;
        };
        let url = format!(
            "{}/api/v1/accountOrders?account_index={account}&client_order_indexes={}",
            self.host(),
            ids.join(",")
        );
        let credential = Some(crate::primary_credential(&identity));
        // The query form also passes the browser CORS proxy, as the orders census does.
        let Ok(recipe) = self.auth_recipe(identity, sign::AuthPlacement::Query) else {
            self.proof_schedule(cx);
            return;
        };
        self.proof_request(
            cx,
            url,
            credential,
            Some(recipe),
            ProofRead::Orders { token, number, ids },
        );
    }

    pub(super) fn proof_request(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        url: String,
        credential: Option<safe_cex_engine::request_context::Credential>,
        recipe: Option<Box<dyn safe_cex_engine::SignStep>>,
        read: ProofRead,
    ) {
        let (token, number) = (read.token(), read.number());
        let context = match cx.http_context(
            Scope::Background,
            Policy {
                operation: Operation::Read,
                credential,
                timeout_ms: 20_000,
                pacing: None,
                retry: RetryPolicy::Never,
            },
        ) {
            Ok(context) => context,
            Err(_) => {
                self.proof_schedule(cx);
                return;
            }
        };
        let pending = Pending::Proof {
            context: context.clone(),
            read,
        };
        let sent = match recipe {
            Some(recipe) => cx
                .request_signed_managed(context, None, Method::Get, url, None, recipe, pending)
                .map_err(drop),
            None => cx
                .request_managed(context, None, Method::Get, url, None, pending)
                .map_err(drop),
        };
        if sent.is_err() {
            self.proof_schedule(cx);
            return;
        }
        let Some(proof) = self.proof_mut(token) else {
            return;
        };
        proof.reads = number;
        let joins = proof.waiting.replace(number).is_some();
        let deadline = proof.deadline;
        // A late answer's follow-up joins a read still waiting: that read's own timer stays.
        if joins && self.trading.proof_timer.is_some() {
            return;
        }
        self.clear_proof_timer(cx);
        if cx.now + SLOW_READ_MS < deadline {
            self.trading.proof_timer = Some(cx.set_timer(SLOW_READ_MS));
        }
    }

    fn clear_proof_timer(&mut self, cx: &mut Cx<'_, Pending>) {
        if let Some(timer) = self.trading.proof_timer.take() {
            cx.clear_timer(timer);
        }
    }

    /// The newest read ended, answered or not. An older one ending changes no plan.
    fn proof_read_ended(&mut self, cx: &mut Cx<'_, Pending>, read: &ProofRead) {
        let Some(proof) = self.proof_mut(read.token()) else {
            return;
        };
        if proof.waiting == Some(read.number()) {
            proof.waiting = None;
            self.clear_proof_timer(cx);
        }
    }

    /// The next read follows a short backoff, never past the bound.
    fn proof_schedule(&mut self, cx: &mut Cx<'_, Pending>) {
        if self
            .trading
            .active
            .as_ref()
            .is_some_and(|job| job.sweep.is_some())
        {
            self.sweep_schedule(cx);
            return;
        }
        let Some(proof) = self
            .trading
            .active
            .as_ref()
            .and_then(|job| job.proof.as_ref())
            .filter(|p| p.outcome.is_none() && p.waiting.is_none())
        else {
            return;
        };
        let delay = POLL_MS[proof.polls.saturating_sub(1).min(POLL_MS.len() - 1)];
        if self.trading.proof_timer.is_none() && cx.now + delay < proof.deadline {
            self.trading.proof_timer = Some(cx.set_timer(delay));
        }
    }

    pub(crate) fn proof_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) -> bool {
        let owns = |parked: &Parked| parked.timer == Some(timer);
        let attend = |own: &mut Self, cx: &mut Cx<'_, Pending>| {
            own.proof_timer(cx, timer);
        };
        if self.trade_attend_to(cx, owns, attend) {
            return true;
        }
        if self.trading.proof_timer != Some(timer) {
            return false;
        }
        self.trading.proof_timer = None;
        let job = self.trading.active.as_ref();
        if job.is_some_and(|job| job.sweep.is_some()) {
            self.sweep_poll(cx);
            return true;
        }
        if job
            .and_then(|job| job.proof.as_ref())
            .is_some_and(|p| p.outcome.is_some())
        {
            // A parked placement's next order waits for its place (`trade_unpark`).
            if self.trading.aside.is_none()
                && let Some(wait) = job.and_then(|job| job.condition.as_ref())
            {
                let _ = cx.release_condition_wait(wait);
            }
        } else {
            if let Some(proof) = self.trading.active.as_mut().and_then(|j| j.proof.as_mut()) {
                proof.waiting = None;
            }
            self.proof_poll(cx);
        }
        true
    }

    pub(crate) fn proof_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        read: ProofRead,
        response: Response<'_>,
    ) {
        let token = read.token();
        let owns = |parked: &Parked| parked.job.proof_token() == Some(token);
        if self.trading.parked.iter().any(owns) {
            self.trade_attend_to(cx, owns, |own, cx| own.proof_response(cx, read, response));
            return;
        }
        if matches!(read, ProofRead::Cancels { .. }) {
            self.sweep_response(cx, token, Some(response));
            return;
        }
        self.proof_read_ended(cx, &read);
        let Some(proof) = self.proof_mut(token) else {
            return;
        };
        let ok = (200..300).contains(&response.status);
        match read {
            ProofRead::Cancels { .. } => {}
            ProofRead::Orders {
                number, ids: asked, ..
            } => {
                let reply = serde_json::from_str::<OrdersReply>(response.body)
                    .ok()
                    .filter(|r| ok && r.code.as_ref().and_then(Number::integer) == Some(200));
                let mut seen = HashSet::new();
                let rows = reply.as_ref().and_then(|r| r.orders.as_ref());
                // Without the list, or with a row that does not say whose it is, no order is missing.
                let mut complete = rows.is_some();
                for row in rows.into_iter().flatten() {
                    let Some(id) = row.client_order_index.as_ref().and_then(Number::integer) else {
                        complete = false;
                        continue;
                    };
                    let id = id.to_string();
                    seen.insert(id.clone());
                    let Some(index) = proof.ids.iter().position(|own| *own == id) else {
                        continue;
                    };
                    let shape = proof.shapes[index];
                    let decided = if proof.group {
                        leg_verdict(row, shape)
                    } else {
                        verdict(row, shape)
                    };
                    if !proof.verdicts.contains_key(&id)
                        && let Some(verdict) = decided
                    {
                        if proof.group && index == 0 {
                            proof.entry_gone = row.status.starts_with("cancel")
                                && row.filled_base_amount.as_ref().is_some_and(Amount::zero);
                        }
                        if matches!(verdict, Verdict::Live) {
                            cx.order_accepted(&id);
                        }
                        proof.verdicts.insert(id, verdict);
                    }
                }
                // A missing row means no order and no fill only in a read that began after the
                // transaction was seen to have run. An earlier one could have been too soon.
                if complete {
                    for id in asked.into_iter().filter(|id| !seen.contains(id)) {
                        if !proof.verdicts.contains_key(&id)
                            && let Some((sent, reason)) = proof.errored.get(&id)
                            && number > *sent
                        {
                            let refused = Verdict::Refused(reason.clone());
                            proof.verdicts.insert(id, refused);
                        }
                    }
                }
                accept_listed_stops(cx, proof);
                // A row that has not appeared may belong to a failed transaction.
                let missing = reply.is_some().then(|| {
                    let rowless: Vec<(String, String)> = proof
                        .unresolved()
                        .into_iter()
                        .filter(|id| !seen.contains(id) && !proof.errored.contains_key(id))
                        .filter_map(|id| {
                            // A group is one transaction: every leg has its hash.
                            let index = if proof.group {
                                0
                            } else {
                                proof.ids.iter().position(|own| *own == id)?
                            };
                            Some((id, proof.hashes.get(index)?.clone()))
                        })
                        .collect();
                    // Rotate so one pending transaction cannot hide another's refusal.
                    (!rowless.is_empty()).then(|| rowless[proof.polls % rowless.len()].clone())
                });
                if self.proof_conclude(cx, token) {
                    return;
                }
                if let Some(Some((id, hash))) = missing {
                    let url = format!("{}/api/v1/tx?by=hash&value={hash}", self.host());
                    let number = self.proof_mut(token).map_or(0, |p| p.reads) + 1;
                    let read = ProofRead::Tx { token, number, id };
                    self.proof_request(cx, url, None, None, read);
                    return;
                }
            }
            ProofRead::Tx { id, .. } => {
                let reply = serde_json::from_str::<TxReply>(response.body)
                    .ok()
                    .filter(|r| ok && r.code.as_ref().and_then(Number::integer) == Some(200));
                let effect = reply.as_ref().and_then(TxReply::effect);
                let stop = proof
                    .ids
                    .iter()
                    .position(|own| *own == id)
                    .and_then(|index| proof.shapes.get(index))
                    .is_some_and(|shape| shape.trigger);
                let status = reply.as_ref().and_then(|r| r.status.as_ref()?.integer());
                match (status, effect) {
                    // It took its nonce, so the next write keeps the one after it. A group's error
                    // does not say which of its orders exist, so there only their rows decide.
                    (
                        Some(status),
                        Some(Effect::Failed {
                            refusal,
                            made_nothing,
                        }),
                    ) if executed(status) && !proof.group => {
                        if changed_nothing(refusal.code, made_nothing, proof.modify, stop) {
                            proof.verdicts.insert(id, Verdict::Refused(refusal));
                        } else if !proof.modify && made_nothing {
                            let sent = proof.reads;
                            proof.errored.entry(id).or_insert((sent, refusal));
                        }
                    }
                    (Some(0), _) => {
                        // A zero with no reason may be a default: it proves nothing.
                        if let Some(refusal) = reply.as_ref().and_then(TxReply::failure) {
                            // A group is one transaction: its failure refuses every leg.
                            let failed = if proof.group {
                                proof.unresolved()
                            } else {
                                vec![id]
                            };
                            for id in failed {
                                proof.verdicts.insert(id, Verdict::Refused(refusal.clone()));
                            }
                            // A failed tx may not consume its nonce; the next write
                            // reads the venue's own (AGT-77).
                            self.trading.doubt_nonce();
                        }
                    }
                    // A placement's executed tx can still cancel its order; a modify's has moved it.
                    (Some(status), Some(Effect::Worked)) if proof.modify && executed(status) => {
                        proof.executed_at = reply
                            .as_ref()
                            .and_then(|r| r.transaction_time.as_ref()?.value())
                            .filter(|time| time.is_finite() && *time > 0.0)
                            .map(crate::account::venue_millis);
                        proof.verdicts.insert(id, Verdict::Live);
                    }
                    _ => {}
                }
                if self.proof_conclude(cx, token) {
                    return;
                }
            }
        }
        self.proof_retry(cx, token);
    }

    /// Nothing decided yet: the account's own orders may still prove a stop.
    fn proof_retry(&mut self, cx: &mut Cx<'_, Pending>, token: u64) {
        let Some(proof) = self.proof_mut(token) else {
            return;
        };
        accept_listed_stops(cx, proof);
        if !self.proof_conclude(cx, token) {
            self.proof_schedule(cx);
        }
    }

    /// A reduce-only leg next may need a fresh account read. Only the parked
    /// proof can wait for it: a released settle has no call left to park on.
    pub(super) fn proof_hold_for_position(&mut self, cx: &mut Cx<'_, Pending>) -> bool {
        let Some(job) = self.trading.active.as_mut() else {
            return false;
        };
        let command = job.command;
        let Some(Step::Position {
            symbol,
            side,
            requested,
        }) = job.steps.front_mut()
        else {
            return false;
        };
        if *requested || cx.frame_fed() || has_position(cx, symbol, *side) {
            return false;
        }
        *requested = true;
        self.refresh_account(cx);
        let Some(serial) = self.account_snapshot_serial() else {
            return false;
        };
        if self.trading.retired_snapshot == Some(serial) {
            return false;
        }
        self.trading.position_wait = Some(PositionWait {
            command,
            serial,
            confirmed: None,
        });
        true
    }

    pub(crate) fn proof_failed(&mut self, cx: &mut Cx<'_, Pending>, read: ProofRead) {
        let token = read.token();
        let owns = |parked: &Parked| parked.job.proof_token() == Some(token);
        if self.trading.parked.iter().any(owns) {
            self.trade_attend_to(cx, owns, |own, cx| own.proof_failed(cx, read));
            return;
        }
        if let ProofRead::Cancels { token } = read {
            self.sweep_response(cx, token, None);
            return;
        }
        self.proof_read_ended(cx, &read);
        self.proof_retry(cx, token);
    }

    /// A proven modify moves its stored row when the proof concludes: with the
    /// private socket down no frame follows (TEAL-219).
    /// With the tx's venue time, the row moves only if every write since planning
    /// is stamped before the tx. Without it, only a row still reading as planned moves.
    fn apply_proven_modify(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        id: &str,
        target: &ModifyTarget,
        executed_at: Option<f64>,
    ) {
        // A frame-fed page's rows come from its source, which records no write to
        // order against the proof; the source streams the edit instead.
        if cx.frame_fed() {
            return;
        }
        let Some(before) = cx.store.order(id).cloned() else {
            return;
        };
        if before.status != OrderStatus::Open {
            return;
        }
        let (planned_filled, left, step) = target.size;
        let (price, tick) = target.price;
        // Within half a native unit: a one-tick edit elsewhere is never "as planned".
        let on_unit = |got: f64, want: f64, unit: f64| (got - want).abs() < unit / 2.0;
        let as_planned = on_unit(before.price, target.observed.0, tick)
            && on_unit(before.amount, target.observed.1, step);
        let movable = match executed_at {
            Some(at) => {
                let movable = self.modify_movable(id, at, target.planned);
                self.record_modify_executed(id, at);
                movable
            }
            // Without a tx time a changed fill may or may not predate the modify.
            None => as_planned && before.filled == planned_filled,
        };
        if !movable {
            return;
        }
        // The modify left `left` unfilled: the total is that plus the filled amount it
        // executed against, which every write since planning predates (or, untimed, is
        // still planning's).
        let total = num::adjust(before.filled + left, step);
        // The move changes no fill, so `last_update` keeps the write that set it: a later
        // amend's execution veto reads the boundary it would without the move, never the
        // local clock, which may be skewed either way from the venue's.
        cx.store.update_order(id, |order| {
            order.price = price;
            order.amount = total;
            order.remaining = num::decimal_subtract(total, order.filled).max(0.0);
            let extra = order.extra.get_or_insert_with(OrderExtra::default);
            extra.remaining_native = Some(order.remaining);
            extra.remaining_notional = Some(order.remaining * order.price);
        });
    }

    /// A known partial result: which legs of the group are placed, and which the venue
    /// refused and why. Its journal covers the whole command, so a ladder's later,
    /// unsent orders are counted too; one holding other orders reports words alone.
    fn group_partly_refused(&self, live: &[String], refused: &[(String, Refusal)]) -> VenueError {
        let job = self.trading.active.as_ref().unwrap();
        let names = |ids: &mut dyn Iterator<Item = &String>| {
            let names: Vec<&str> = ids
                .filter_map(|id| job.group_legs.iter().find(|leg| leg.id == *id))
                .map(|leg| match leg.role {
                    LegRole::Entry => "entry",
                    LegRole::StopLoss => "stop loss",
                    LegRole::TakeProfit => "take profit",
                    LegRole::Other => "order",
                })
                .collect();
            names.join(" and ")
        };
        let refusal = &refused[0].1;
        let reason = refusal.shown();
        let error = VenueError::new(format!(
            "Lighter placed the {} but not the {}: {}",
            names(&mut live.iter()),
            names(&mut refused.iter().map(|(id, _)| id)),
            if refusal.native == CHILD_STATUS {
                "cancelled by Lighter"
            } else {
                &reason
            }
        ))
        .kind(ErrorKind::Rejected)
        .partial_ids(live);
        let error = coded(error, refusal);
        let whole = job
            .steps
            .iter()
            .all(|step| matches!(step, Step::Group { .. }))
            && job
                .ids
                .iter()
                .all(|id| job.group_legs.iter().any(|leg| leg.id == *id));
        if !whole {
            return error;
        }
        let mut journal = WritePlan::new(
            job.group_legs
                .iter()
                .enumerate()
                .map(|(index, leg)| Element {
                    index,
                    client_order_id: Some(leg.id.clone()),
                    role: Some(leg.role),
                })
                .collect(),
        );
        for (index, leg) in job.group_legs.iter().enumerate() {
            let result = if live.contains(&leg.id) || job.ids.contains(&leg.id) {
                ElementResult::Placed {
                    order_ids: vec![leg.id.clone()],
                }
            } else if let Some((_, refusal)) = refused.iter().find(|(id, _)| *id == leg.id) {
                let mut error = self::refused(refusal, true);
                if refusal.native == CHILD_STATUS {
                    error.message = "cancelled by Lighter".into();
                }
                ElementResult::NotSent {
                    error: Some(Box::new(error)),
                }
            } else {
                continue;
            };
            let _ = journal.record(index, result);
        }
        journal.attach(error)
    }

    /// Every placement proven: resolve or refuse the receipt and release the
    /// Plan. A mix of live and refused orders is a known partial result, not Unknown.
    fn proof_conclude(&mut self, cx: &mut Cx<'_, Pending>, token: u64) -> bool {
        let Some(proof) = self.proof_mut(token) else {
            return true;
        };
        if proof.group {
            match proof.verdicts.get(&proof.ids[0]).cloned() {
                // No stop outlives an entry Lighter refused; their rows may lag or never come.
                Some(entry @ Verdict::Refused(_)) => {
                    for id in &proof.ids[1..] {
                        if !matches!(proof.verdicts.get(id), Some(Verdict::Refused(_))) {
                            proof.verdicts.insert(id.clone(), entry.clone());
                        }
                    }
                }
                // Placed, then cancelled whole. After any fill, a cancelled child leaves
                // the position without it and stays refused.
                Some(Verdict::Live) if proof.entry_gone => {
                    for verdict in proof.verdicts.values_mut() {
                        if matches!(verdict, Verdict::Refused(refusal) if refusal.native == CHILD_STATUS)
                        {
                            *verdict = Verdict::Live;
                        }
                    }
                }
                _ => {}
            }
        }
        if !proof.unresolved().is_empty() {
            return false;
        }
        let refused: Vec<(String, Refusal)> = proof
            .ids
            .iter()
            .filter_map(|id| match proof.verdicts.get(id) {
                Some(Verdict::Refused(reason)) => Some((id.clone(), reason.clone())),
                _ => None,
            })
            .collect();
        let only_margin = only_margin(&refused, |id| proof.errored.contains_key(id));
        let ids = proof.ids.clone();
        let live = proof.live();
        let group = proof.group;
        let receipt = proof.receipt.take();
        let modify = proof.modify;
        let deferred_census = proof.defers_census();
        let target = proof.target.take();
        let executed_at = proof.executed_at;
        let outcome = if let (true, Some((_, refusal))) = (modify, refused.first()) {
            let ended = refusal.code == Some(ORDER_ENDED);
            let reason = if ended {
                "the order is no longer open".into()
            } else {
                refusal.words()
            };
            let mut error = VenueError::new(format!("Lighter order not changed: {reason}"))
                .kind(ErrorKind::Rejected)
                .outcome(Outcome::Rejected);
            if ended {
                error = error.cause_code(ErrorCause::OrderGone);
            }
            let error = coded(error, refusal);
            match receipt.map(|r| cx.reject_pending_placement(r, error.clone())) {
                Some(Ok(())) => Err(error),
                _ => Err(uncertain("Invalid Lighter amend evidence")),
            }
        } else if refused.is_empty() {
            match receipt.map(|r| cx.resolve_placement_identity(r, ids.clone())) {
                Some(Ok(())) => Ok(()),
                _ => Err(uncertain("Invalid Lighter placement evidence")),
            }
        } else if refused.len() == ids.len() {
            let (_, refusal) = &refused[0];
            let mut error = self::refused(refusal, group);
            // Lighter says the same for a position on the wrong side, which is not this cause.
            if !group
                && refusal.code == Some(NOTHING_TO_REDUCE)
                && let Some(symbol) = cx.store.order(&ids[0]).map(|order| order.symbol.clone())
                && !cx
                    .store
                    .positions()
                    .iter()
                    .any(|p| p.symbol == symbol && p.contracts > 0.0)
            {
                error = error.cause_code(ErrorCause::ReduceOnlyNoPosition);
            }
            match receipt.map(|r| cx.reject_pending_placement(r, error.clone())) {
                Some(Ok(())) => Err(error),
                _ => Err(uncertain("Invalid Lighter placement evidence")),
            }
        } else {
            match receipt.map(|r| cx.resolve_placement_identity(r, live.clone())) {
                Some(Ok(())) if group => Err(self.group_partly_refused(&live, &refused)),
                Some(Ok(())) => Err(orders_partly_refused(&live, &refused, only_margin)),
                _ => Err(uncertain("Invalid Lighter placement evidence")),
            }
        };
        if outcome.is_ok() {
            if let (true, Some(target)) = (modify, &target) {
                self.apply_proven_modify(cx, &ids[0], target, executed_at);
            }
            let job = self.trading.active.as_mut().unwrap();
            job.ids.extend(ids);
            job.effective = true;
        } else if !modify && !refused.is_empty() {
            if !live.is_empty() {
                let job = self.trading.active.as_mut().unwrap();
                job.ids.extend(live);
                job.effective = true;
            }
            for (id, _) in &refused {
                self.account.unnamed_placements.remove(id);
                self.record_cancel(id, cx.now);
                cx.store.remove_orders(&[id]);
            }
        }
        self.clear_proof_timer(cx);
        if deferred_census {
            self.refresh_orders_after_write(cx);
        } else if outcome.is_err() {
            self.refresh_orders(cx);
        }
        let job = self.trading.active.as_mut().unwrap();
        let paced = outcome.is_ok() && !job.steps.is_empty();
        job.proof.as_mut().unwrap().outcome = Some(outcome);
        if paced && self.trading.aside.is_none() && self.proof_hold_for_position(cx) {
            return true;
        }
        let job = self.trading.active.as_mut().unwrap();
        if paced {
            self.trading.proof_timer = Some(cx.set_timer(NEXT_WRITE_PACE_MS));
        } else if let Some(wait) = &job.condition {
            let _ = cx.release_condition_wait(wait);
        }
        true
    }
}
