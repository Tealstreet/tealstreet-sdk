//! A sendTx acknowledgement means the sequencer queued the transaction, not that
//! the order rests or filled. Each ordinary placement stays pending until
//! authoritative venue state (`accountOrders`, or a failed `tx`) proves it.
//! A plain limit modify is proven by its transaction alone (AGT-77).
use super::*;
use safe_cex_engine::request_context::{PendingPlacement, Scope};
use safe_cex_engine::write_plan::{Element, ElementResult, LegRole, WritePlan};

/// Ten seconds bounds the proof; past it the outcome is reported Unknown.
pub(super) const PROOF_BOUND_MS: u32 = 10_000;
const POLL_MS: [f64; 5] = [250.0, 500.0, 1_000.0, 1_500.0, 2_000.0];
/// `accountOrders` accepts at most 20 client order indexes per read.
const ROWS_PER_READ: usize = 20;
const REASON_BYTES: usize = 160;
/// The legacy pace between a proven placement and the command's next write.
const NEXT_WRITE_PACE_MS: f64 = 100.0;

pub(super) struct Proof {
    pub receipt: Option<PendingPlacement>,
    /// Client order indexes, in transaction order, paired with `hashes`.
    pub ids: Vec<String>,
    pub hashes: Vec<String>,
    shapes: Vec<Shape>,
    pub deadline: f64,
    pub token: u64,
    polls: usize,
    inflight: bool,
    verdicts: HashMap<String, Verdict>,
    /// Lighter's code for each order its failed transaction refused.
    codes: HashMap<String, u64>,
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
    /// The native reason: an order status or a failed transaction's text.
    Refused(String),
}
pub enum ProofRead {
    Orders { token: u64 },
    Tx { token: u64, id: String },
}
impl ProofRead {
    fn token(&self) -> u64 {
        match self {
            Self::Orders { token } | Self::Tx { token, .. } => *token,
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
            inflight: false,
            verdicts: HashMap::new(),
            codes: HashMap::new(),
            outcome: None,
            group: false,
            entry_gone: false,
            modify: false,
            target: None,
            executed_at: None,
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
            inflight: false,
            verdicts: HashMap::new(),
            codes: HashMap::new(),
            outcome: None,
            group: false,
            entry_gone: false,
            modify: true,
            target,
            executed_at: None,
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
    #[serde(default)]
    orders: Vec<OrderRow>,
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
enum Amount {
    Text(String),
    Number(f64),
}
impl Amount {
    fn positive(&self) -> bool {
        match self {
            Self::Text(text) => text.parse::<f64>().is_ok_and(|n| n > 0.0),
            Self::Number(n) => *n > 0.0,
        }
    }
    fn zero(&self) -> bool {
        match self {
            Self::Text(text) => text.parse::<f64>().is_ok_and(|n| n == 0.0),
            Self::Number(n) => *n == 0.0,
        }
    }
}
#[derive(Deserialize)]
struct TxReply {
    #[serde(default)]
    code: Option<Number>,
    #[serde(default)]
    status: Option<Number>,
    #[serde(default)]
    event_info: Option<EventText>,
    /// The sequencer's time for the tx (µs; units detected as for frames), the clock
    /// order frames are stamped with. Read leniently: it must never fail the proof.
    #[serde(default)]
    transaction_time: Option<TxTime>,
}

/// Refused through the engine's one reduce-only reason, not the words below.
const REDUCE_ONLY_STATUS: &str = "canceled-reduce-only";
/// Keeps its words below, which then end with the engine's post-only reason.
const POST_ONLY_STATUS: &str = "canceled-post-only";
const MARGIN_STATUS: &str = "canceled-margin-not-allowed";
/// Lighter's codes for a failed transaction: no margin for the order, and a nonce out of order.
const NO_MARGIN_CODE: u64 = 21739;
const NONCE_CODE: u64 = 21104;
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
        _ if status.starts_with("cancel") => Some("the order ended without filling"),
        _ => None,
    })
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
    if refusal_text(status).is_some() {
        return Some(Verdict::Refused(status.into()));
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
        "open" | "filled" => Some(Verdict::Live),
        "pending" if shape.trigger => Some(Verdict::Live),
        // An unfilled market/IOC order that ended had no effect at all.
        _ if later_cancel && shape.immediate => Some(Verdict::Refused(status.into())),
        // A resting order the venue accepted and something later cancelled.
        _ if later_cancel => Some(Verdict::Live),
        _ => None,
    }
}
/// The one rule for an order of a group, its entry included, whoever reads the row: an ordinary
/// placement of that `shape`, except that a leg ended as `canceled-child` is not there.
fn leg_verdict(row: &OrderRow, shape: Shape) -> Option<Verdict> {
    match verdict(row, shape)? {
        Verdict::Live if row.status == CHILD_STATUS => Some(Verdict::Refused(CHILD_STATUS.into())),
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
        Verdict::Refused(native) => Err(refused(&native)),
    })
}
/// A refused placement in the user's words.
fn refused(native: &str) -> VenueError {
    if native == REDUCE_ONLY_STATUS {
        return VenueError::reduce_only_refused(native);
    }
    let message = format!(
        "Lighter did not place the order: {}",
        reason_text(native).unwrap_or(native)
    );
    if native == POST_ONLY_STATUS {
        return VenueError::post_only_refused(message, native);
    }
    VenueError::new(message)
        .kind(ErrorKind::Rejected)
        .outcome(Outcome::Rejected)
        .venue_message(native.to_owned())
}
/// A known partial result of one batch, always a whole ladder: how many orders are placed,
/// and why Lighter refused the rest. A refused order's nonce fails the ones signed after
/// it, so every different reason is given. The kind is `InsufficientBalance` only when missing
/// margin is why every refused order failed.
fn orders_partly_refused(
    live: &[String],
    refused: &[(String, String)],
    codes: &HashMap<String, u64>,
) -> VenueError {
    let mut reasons: Vec<&str> = Vec::new();
    for (_, native) in refused {
        let reason = reason_text(native).unwrap_or(native);
        if !reasons.contains(&reason) {
            reasons.push(reason);
        }
    }
    VenueError::new(format!(
        "Lighter placed {} of {} orders and refused {}: {}",
        live.len(),
        live.len() + refused.len(),
        refused.len(),
        reasons.join("; ")
    ))
    .kind(if only_margin(refused, codes) {
        ErrorKind::InsufficientBalance
    } else {
        ErrorKind::Rejected
    })
    .venue_message(refused[0].1.clone())
    .partial_ids(live)
}
/// Whether missing margin explains every refusal, in transaction order. A failed transaction
/// does not take its nonce, so one refused for margin fails the later ones on theirs; an order
/// cancelled for margin did take it, and explains no nonce failure.
fn only_margin(refused: &[(String, String)], codes: &HashMap<String, u64>) -> bool {
    let mut nonce_left = false;
    refused.iter().all(|(id, native)| {
        if native == MARGIN_STATUS {
            return true;
        }
        let code = codes.get(id).copied();
        if code.map_or(native.starts_with("not enough margin"), |code| {
            code == NO_MARGIN_CODE
        }) {
            nonce_left = true;
            return true;
        }
        nonce_left && code.map_or(native == "invalid nonce", |code| code == NONCE_CODE)
    })
}
/// Why a transaction failed: Lighter's code, when it gives one, and its words.
type TxRefusal = (Option<u64>, String);
/// `event_info` has no schema: a reason is plain text, or JSON (in text or not) holding one.
#[derive(Deserialize)]
#[serde(untagged)]
enum EventText {
    Text(String),
    Info(Box<EventInfo>),
    Other(serde::de::IgnoredAny),
}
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
}
impl EventText {
    fn refusal(&self) -> Option<TxRefusal> {
        match self {
            Self::Text(text) => {
                let text = text.trim();
                if text.starts_with(['{', '[']) {
                    return serde_json::from_str::<EventInfo>(text).ok()?.refusal();
                }
                (!text.is_empty()).then(|| (None, bounded(text)))
            }
            Self::Info(info) => info.refusal(),
            Self::Other(_) => None,
        }
    }
}
impl EventInfo {
    fn refusal(&self) -> Option<TxRefusal> {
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
        ]
        .into_iter()
        .flatten()
        .find_map(EventText::refusal);
        match said {
            Some((own, text)) => Some((own.or(code), text)),
            None => code.map(|code| (Some(code), format!("Lighter code {code}"))),
        }
    }
}
fn bounded(text: &str) -> String {
    let mut end = text.len().min(REASON_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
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
        if proof.inflight {
            return;
        }
        if proof.modify {
            let (token, id, hash) = (proof.token, proof.ids[0].clone(), proof.hashes[0].clone());
            proof.polls += 1;
            let url = format!("{}/api/v1/tx?by=hash&value={hash}", self.host());
            self.proof_request(cx, url, None, None, ProofRead::Tx { token, id });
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
            ProofRead::Orders { token },
        );
    }

    fn proof_request(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        url: String,
        credential: Option<safe_cex_engine::request_context::Credential>,
        recipe: Option<Box<dyn safe_cex_engine::SignStep>>,
        read: ProofRead,
    ) {
        let token = read.token();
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
        if let Some(proof) = self.proof_mut(token) {
            proof.inflight = true;
        }
    }

    /// The next read follows a short backoff, never past the bound.
    fn proof_schedule(&mut self, cx: &mut Cx<'_, Pending>) {
        let Some(proof) = self
            .trading
            .active
            .as_ref()
            .and_then(|job| job.proof.as_ref())
            .filter(|p| p.outcome.is_none())
        else {
            return;
        };
        let delay = POLL_MS[proof.polls.saturating_sub(1).min(POLL_MS.len() - 1)];
        if self.trading.proof_timer.is_none() && cx.now + delay < proof.deadline {
            self.trading.proof_timer = Some(cx.set_timer(delay));
        }
    }

    pub(crate) fn proof_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) -> bool {
        if self.trading.proof_timer != Some(timer) {
            return false;
        }
        self.trading.proof_timer = None;
        let job = self.trading.active.as_ref();
        if job
            .and_then(|job| job.proof.as_ref())
            .is_some_and(|p| p.outcome.is_some())
        {
            if let Some(wait) = job.and_then(|job| job.condition.as_ref()) {
                let _ = cx.release_condition_wait(wait);
            }
        } else {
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
        let Some(proof) = self.proof_mut(token) else {
            return;
        };
        proof.inflight = false;
        let ok = (200..300).contains(&response.status);
        match read {
            ProofRead::Orders { .. } => {
                let reply = serde_json::from_str::<OrdersReply>(response.body)
                    .ok()
                    .filter(|r| ok && r.code.as_ref().and_then(Number::integer) == Some(200));
                let mut seen = HashSet::new();
                for row in reply.iter().flat_map(|r| &r.orders) {
                    let Some(id) = row.client_order_index.as_ref().and_then(Number::integer) else {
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
                // A row that has not appeared may belong to a failed transaction.
                let missing = reply.is_some().then(|| {
                    let rowless: Vec<(String, String)> = proof
                        .unresolved()
                        .into_iter()
                        .filter(|id| !seen.contains(id))
                        .filter_map(|id| {
                            let index = proof.ids.iter().position(|own| *own == id)?;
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
                    self.proof_request(cx, url, None, None, ProofRead::Tx { token, id });
                    return;
                }
            }
            ProofRead::Tx { id, .. } => {
                let reply = serde_json::from_str::<TxReply>(response.body)
                    .ok()
                    .filter(|r| ok && r.code.as_ref().and_then(Number::integer) == Some(200));
                match reply.as_ref().and_then(|r| r.status.as_ref()?.integer()) {
                    Some(0) => {
                        // A zero with no reason may be a default: it proves nothing.
                        let refusal = reply
                            .as_ref()
                            .and_then(|r| r.event_info.as_ref()?.refusal());
                        if let Some((code, reason)) = refusal {
                            // A group is one transaction: its failure refuses every leg.
                            let failed = if proof.group {
                                proof.unresolved()
                            } else {
                                vec![id]
                            };
                            for id in failed {
                                if let Some(code) = code {
                                    proof.codes.insert(id.clone(), code);
                                }
                                proof.verdicts.insert(id, Verdict::Refused(reason.clone()));
                            }
                            // A failed tx may not consume its nonce; the next write
                            // reads the venue's own (AGT-77).
                            self.trading.next_nonce.invalidate();
                        }
                    }
                    // A placement's executed tx can still cancel its order; a modify's cannot.
                    Some(status) if proof.modify && executed(status) => {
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
        self.proof_schedule(cx);
    }

    /// A reduce-only leg next may need a fresh account read. Only the parked
    /// proof can wait for it: a released settle has no call left to park on.
    fn proof_hold_for_position(&mut self, cx: &mut Cx<'_, Pending>) -> bool {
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
        let Some(proof) = self.proof_mut(read.token()) else {
            return;
        };
        proof.inflight = false;
        self.proof_schedule(cx);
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
    fn group_partly_refused(&self, live: &[String], refused: &[(String, String)]) -> VenueError {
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
        let native = &refused[0].1;
        let error = VenueError::new(format!(
            "Lighter placed the {} but not the {}: {}",
            names(&mut live.iter()),
            names(&mut refused.iter().map(|(id, _)| id)),
            if native == CHILD_STATUS {
                "cancelled by Lighter"
            } else {
                reason_text(native).unwrap_or(native)
            }
        ))
        .kind(ErrorKind::Rejected)
        .venue_message(native.clone())
        .partial_ids(live);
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
            } else if let Some((_, native)) = refused.iter().find(|(id, _)| *id == leg.id) {
                let mut error = self::refused(native);
                if native == CHILD_STATUS {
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
                        if matches!(verdict, Verdict::Refused(native) if native == CHILD_STATUS) {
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
        let refused: Vec<(String, String)> = proof
            .ids
            .iter()
            .filter_map(|id| match proof.verdicts.get(id) {
                Some(Verdict::Refused(reason)) => Some((id.clone(), reason.clone())),
                _ => None,
            })
            .collect();
        let code = refused
            .first()
            .and_then(|(id, _)| proof.codes.get(id).copied());
        let with_code = |error: VenueError| match code {
            Some(code) => error.venue_code(code.to_string()),
            None => error,
        };
        let codes = proof.codes.clone();
        let ids = proof.ids.clone();
        let live = proof.live();
        let group = proof.group;
        let receipt = proof.receipt.take();
        let modify = proof.modify;
        let deferred_census = proof.defers_census();
        let target = proof.target.take();
        let executed_at = proof.executed_at;
        let outcome = if let (true, Some((_, native))) = (modify, refused.first()) {
            let error = with_code(
                VenueError::new(format!("Lighter order not changed: {native}"))
                    .kind(ErrorKind::Rejected)
                    .outcome(Outcome::Rejected)
                    .venue_message(native.clone()),
            );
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
            let (_, native) = &refused[0];
            let error = with_code(self::refused(native));
            match receipt.map(|r| cx.reject_pending_placement(r, error.clone())) {
                Some(Ok(())) => Err(error),
                _ => Err(uncertain("Invalid Lighter placement evidence")),
            }
        } else {
            match receipt.map(|r| cx.resolve_placement_identity(r, live.clone())) {
                Some(Ok(())) if group => Err(with_code(self.group_partly_refused(&live, &refused))),
                Some(Ok(())) => Err(with_code(orders_partly_refused(&live, &refused, &codes))),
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
        if let Some(timer) = self.trading.proof_timer.take() {
            cx.clear_timer(timer);
        }
        if deferred_census {
            self.refresh_orders_after_write(cx);
        } else if outcome.is_err() {
            self.refresh_orders(cx);
        }
        let job = self.trading.active.as_mut().unwrap();
        let paced = outcome.is_ok() && !job.steps.is_empty();
        job.proof.as_mut().unwrap().outcome = Some(outcome);
        if paced && self.proof_hold_for_position(cx) {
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
