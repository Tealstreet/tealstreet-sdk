//! Serialized nonce allocation and submissions. Transport failures never replay writes.
mod cancel;
mod placement;
pub(crate) mod protection;
mod reference;
use crate::{Lighter, Pending, sign};
pub use placement::ProofRead;
pub(crate) use placement::{ended_with_its_entry, leg_decision, taken};
pub(crate) use reference::PRICE_READ_PACING;
pub use reference::ReferenceRead;
use safe_cex_engine::builder_fee::BuilderFee;
use safe_cex_engine::classify::{CodeTable, Key, Native, NativeCode, Row, Verdict, WriteFact};
use safe_cex_engine::model::*;
use safe_cex_engine::request_context::plan::{CallAuth, SerialCall, SerialPolicy, Slot};
use safe_cex_engine::request_context::{
    Context, Operation, Plan, Policy, Preflight, PreflightPolicy, PreflightPurpose, RetryPolicy,
};
use safe_cex_engine::setting_holds::SettingKey;
use safe_cex_engine::text::JoinWith;
use safe_cex_engine::{
    Command, CommandId, Cx, ErrorKind, Method, Outcome, Response, TimerId, VenueError, num,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};

const UNKNOWN_TEXT: &str =
    "We couldn’t confirm this change. Check your open orders before trying again.";

const TIER_MESSAGE: &str = "Lighter requires Plus or Premium account tier for Tealstreet partner-attributed orders with non-zero integrator fees. Switch this account to Plus or Premium, then retry.";
const APPROVAL_MESSAGE: &str = "Tealstreet partner attribution is not yet approved for this Lighter account. Open Account Settings, edit this Lighter account, then click \"Approve Builder Fee\" and retry.";
const POSITION_READ_TIMEOUT_MS: f64 = 10_000.0;
/// How long a leverage or margin mode change waits for the account's own setting.
const SETTING_READ_TIMEOUT_MS: u32 = 5_000;
// Provisional: no recorded Lighter private tape measures the ACK-to-stream gap,
// so the group proof bound matches POSITION_READ_TIMEOUT_MS; refine at live smoke.
const GROUP_PROOF_BOUND_MS: u32 = 10_000;
const GROUP_PENDING_MESSAGE: &str = "is awaiting confirmation of its grouped placement";
const SETTING_UNREAD: &str = "The change wasn't sent. Please try again.";
const RATE_MESSAGE: &str = "Lighter rate limit is active; wait before retrying. Limits can apply to IP, account or transaction quota.";
/// A 21104 the fresh-nonce retry could not clear: the transaction was not accepted.
const NONCE_REASON: &str =
    "another tab, device or app may be using this API key at the same time. Try again.";
const MAX_CLIENT_INDEX: u64 = (1 << 48) - 1;
/// Prefixes an Unknown message's JSON list of order indexes that may rest; the
/// engine-sealed telemetry hook reads it back (TEAL-913).
pub(crate) const UNKNOWN_INDEXES: &str = "; unknown order indexes: ";
const PLACED_INDEXES: &str = "; previously placed order indexes: ";

#[derive(Default)]
pub struct Trading {
    queue: VecDeque<Job>,
    active: Option<Job>,
    /// Jobs with nothing to send until Lighter confirms what they sent. They gave their place to
    /// a cancel, which so never waits for that (TEAL-1284).
    parked: Vec<Parked>,
    /// The active job's side while a parked one is attended to (`trade_attend`).
    aside: Option<Aside>,
    /// The highest nonce of a transaction Lighter accepted.
    accepted_nonce: Option<u64>,
    inflight: bool,
    waiting_limits: bool,
    /// Bounded by the signer's safe-integer nonce range.
    next_nonce: safe_cex_engine::nonce::VenueCounter<{ (1 << 53) - 1 }>,
    /// Captured with the in-flight nextNonce request.
    nonce_ticket: safe_cex_engine::nonce::SeedTicket,
    next_id: u64,
    timer: Option<TimerId>,
    position_wait: Option<PositionWait>,
    /// The active change waits for the half of the setting it was not given.
    setting_wait: bool,
    retired_snapshot: Option<u64>,
    retired_effects: Vec<Effect>,
    uncertain_settings: HashMap<String, u64>,
    proof_timer: Option<TimerId>,
    proof_token: u64,
    /// When the last price read could start: the next waits `PACING` after it.
    price_read_at: Option<f64>,
}
struct Parked {
    job: Job,
    timer: Option<TimerId>,
}

impl Trading {
    /// The cancel that may go while others are parked: the first one in the queue, unless an order that
    /// closes or protects, or an edit, was queued before it.
    fn next_cancel(&self) -> Option<usize> {
        let at = self.queue.iter().position(|job| job.sweep.is_some())?;
        self.queue
            .iter()
            .take(at)
            .all(|job| job.opens)
            .then_some(at)
    }
}
struct Aside {
    active: Option<Job>,
    timer: Option<TimerId>,
    inflight: bool,
    waiting_limits: bool,
    setting_wait: bool,
    position_wait: Option<PositionWait>,
}
struct PositionWait {
    command: CommandId,
    serial: u64,
    confirmed: Option<bool>,
}
struct Job {
    preflight: Preflight,
    plan: Option<Plan>,
    slot: Option<Slot>,
    live: Option<Context>,
    delay_ms: u32,
    waiting_plan: bool,
    condition: Option<safe_cex_engine::request_context::ConditionWait>,
    effect: Option<Effect>,
    command: CommandId,
    steps: VecDeque<Step>,
    ids: Vec<String>,
    builder_stage: u8,
    /// The builder (or exemption) decided once when the job first reaches the
    /// fee gate, so the gate, approval and signing never disagree mid-job.
    builder: Option<Option<sign::Builder>>,
    /// The current transaction has spent its one fresh-nonce retry (TEALSTREET-NEXT-FC5:
    /// a multi-order cancel spent one budget for every transaction).
    retried_nonce: bool,
    /// A nonce refusal is in this job's journal; a later uncertain write presents over it.
    nonce_refused: bool,
    amend: Option<Order>,
    /// What a proven plain limit modify leaves on the stored row (TEAL-219).
    modify_target: Option<placement::ModifyTarget>,
    protection: Option<protection::Edit>,
    amend_filled: bool,
    /// A write took effect, so a later failure cannot mean nothing happened.
    effective: bool,
    reference_checked: bool,
    /// Every grouped-order leg this job prepared, entry included; held against cancel/amend.
    group_legs: Vec<placement::GroupLeg>,
    /// Legs of acknowledged groups that the stream or a snapshot must prove.
    group_accepted: Vec<String>,
    group_seen: HashSet<String>,
    /// The plan is parked in a settle-only wait for group proof.
    settled: bool,
    /// An acknowledged ordinary placement awaiting venue proof.
    proof: Option<placement::Proof>,
    /// The settled placement call a released proof continues from.
    handoff: Option<Context>,
    /// The latest submission, which a venue-owned Unknown reports.
    submission_request: Option<safe_cex_engine::RequestId>,
    /// A decoded reply already reported this job's Unknown.
    unknown_reported: bool,
    /// The queue head's current transaction cannot rest: the venue definitively
    /// refused it, or it failed NotSent before release. Cleared when it submits again.
    head_refused: bool,
    /// A plain cancel's orders, each with its own outcome.
    sweep: Option<cancel::Sweep>,
    /// A placement whose every order may open a position: only such a one is overtaken by a cancel.
    opens: bool,
    /// The last nonce it sent, and the last of its own that Lighter accepted.
    sent_nonce: Option<u64>,
    accepted_nonce: Option<u64>,
    /// How many orders a placement asked for.
    asked: usize,
    /// A cancel of everything ended it before all of them were sent.
    stopped: Option<VenueError>,
}
struct UnknownJournal {
    placed: Vec<String>,
    unknown: Vec<String>,
}

/// Whether `order` may open a position. A stop, take-profit or closing order can't.
fn opens(order: &PlaceOrderOpts) -> bool {
    use OrderType::{StopLoss, TakeProfit, TrailingStopLoss};
    !matches!(order.kind, StopLoss | TakeProfit | TrailingStopLoss)
        && order.reduce_only != Some(true)
        && order.close != Some(true)
}

impl Job {
    /// It only waits for Lighter's own word on what it sent. A protective edit never gives way.
    fn waits_for_proof(&self) -> bool {
        self.waiting_plan
            && self.condition.is_some()
            && self.protection.is_none()
            && (self.settled || self.sweep.is_some() || self.unproven())
    }
    /// It waits for that, and its next order, if any, neither closes nor protects.
    fn gives_way(&self) -> bool {
        self.waits_for_proof() && (self.steps.is_empty() || self.opens || self.sweep.is_some())
    }
    fn unproven(&self) -> bool {
        (self.proof.as_ref()).is_some_and(|proof| proof.outcome.is_none())
    }
    /// Its last order was confirmed and the next may go.
    fn may_go_on(&self) -> bool {
        !self.steps.is_empty()
            && (self.proof.as_ref()).is_some_and(|proof| matches!(proof.outcome, Some(Ok(()))))
    }
    /// The orders of a placement that were not sent.
    fn unsent(&self) -> usize {
        self.steps.iter().map(Step::orders).sum()
    }
    /// Every acknowledged group leg has been seen by its own id.
    fn group_proven(&self) -> bool {
        self.group_accepted
            .iter()
            .all(|id| self.group_seen.contains(id))
    }
    fn unknown_journal(&self) -> UnknownJournal {
        let mut unknown: Vec<_> = self
            .group_accepted
            .iter()
            .filter(|id| !self.group_seen.contains(*id))
            .cloned()
            .collect();
        unknown.extend(self.proof.iter().flat_map(placement::Proof::unresolved));
        // While a proof owns the acknowledged step, the queue head was never sent.
        if !self.settled && self.proof.is_none() && !self.head_refused {
            unknown.extend(
                self.steps
                    .front()
                    .map(Step::placement_ids)
                    .unwrap_or_default(),
            );
        }
        let placed: Vec<_> = self
            .ids
            .iter()
            .cloned()
            .chain(self.proof.iter().flat_map(placement::Proof::live))
            .filter(|id| !unknown.contains(id))
            .collect();
        UnknownJournal { placed, unknown }
    }
}
impl UnknownJournal {
    fn words(&self, base: &str) -> String {
        let mut words = base.to_string();
        for (label, ids) in [
            (UNKNOWN_INDEXES, &self.unknown),
            (PLACED_INDEXES, &self.placed),
        ] {
            if !ids.is_empty() {
                words = format!("{words}{label}{}", serde_json::to_string(ids).unwrap());
            }
        }
        words
    }
}
enum Step {
    Position {
        symbol: String,
        side: OrderSide,
        requested: bool,
    },
    Place(Vec<Prepared>),
    /// One create_grouped_orders transaction: parent, then SL, then TP.
    Group {
        grouping: u8,
        orders: Vec<Prepared>,
    },
    Cancel(Box<Order>),
    Modify(sign::Modify),
    CancelProof,
    RestoreProof,
    Setting {
        symbol: String,
        leverage: Option<f64>,
        isolated: Option<bool>,
    },
}
impl Step {
    /// How many orders of a placement it sends; an entry and its own legs are one.
    fn orders(&self) -> usize {
        match self {
            Self::Place(orders) => orders.len(),
            Self::Group { .. } => 1,
            _ => 0,
        }
    }
    fn placement_ids(&self) -> Vec<String> {
        match self {
            Self::Place(orders) | Self::Group { orders, .. } => {
                orders.iter().map(|p| p.order.id.clone()).collect()
            }
            _ => Vec::new(),
        }
    }
}

struct Prepared {
    native: sign::Order,
    order: Order,
}
pub enum Request {
    Approval,
    Reference(Box<ReferenceRead>),
    Nonce,
    CancelProof,
    RestoreProof,
    Submit(Submission),
}
pub struct Submission {
    effect: Effect,
    count: usize,
    /// A grouped placement is never resent, even on a nonce refusal.
    grouped: bool,
}
#[derive(Clone)]
enum Effect {
    Modify,
    Place,
    Cancel,
    Setting {
        symbol: String,
        leverage: f64,
        isolated: bool,
    },
}
#[derive(Deserialize, Default)]
struct Reply {
    #[serde(default)]
    code: Option<Number>,
    #[serde(default)]
    message: String,
    #[serde(default)]
    nonce: Option<Number>,
    #[serde(default)]
    tx_hash: Option<Hashes>,
    #[serde(default, rename = "txHash")]
    tx_hash_camel: Option<Hashes>,
}
#[derive(Deserialize)]
#[serde(untagged)]
enum Hashes {
    One(String),
    Many(Vec<String>),
}
#[derive(Deserialize)]
#[serde(untagged)]
enum Number {
    Text(String),
    Integer(u64),
}
impl Number {
    fn integer(&self) -> Option<u64> {
        match self {
            Self::Text(s) => s.parse().ok(),
            Self::Integer(n) => Some(*n),
        }
    }
}
#[derive(Deserialize, Default)]
struct ApprovalReply {
    #[serde(default)]
    code: Option<Number>,
    #[serde(default)]
    accounts: Vec<ApprovalAccount>,
    #[serde(default)]
    account: Option<ApprovalAccount>,
}
#[derive(Deserialize, Default)]
struct ApprovalAccount {
    #[serde(default)]
    approved_integrators: Vec<Integrator>,
}
#[derive(Deserialize)]
struct Integrator {
    #[serde(alias = "accountIndex")]
    account_index: Number,
    #[serde(alias = "approvalExpiry")]
    approval_expiry: Number,
    #[serde(default, alias = "maxPerpsMakerFee")]
    max_perps_maker_fee: Option<Number>,
    #[serde(default, alias = "maxPerpsTakerFee")]
    max_perps_taker_fee: Option<Number>,
}

fn protection_unknown_text(message: &str) -> String {
    if message.contains("Check your open orders") || message.contains("Check Open Orders") {
        message.to_owned()
    } else {
        format!("{message}. {UNKNOWN_TEXT}")
    }
}

impl Lighter {
    /// An authoritative stream row. `client_index` is the row's own client order
    /// index when present; only it can prove a grouped leg, once `proves_leg` says its
    /// status is a decision.
    pub(crate) fn trade_order_observed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        id: &str,
        client_index: Option<&str>,
        filled: f64,
        status: OrderStatus,
        proves_leg: bool,
    ) {
        for job in self.trading.jobs_mut() {
            if job.amend.as_ref().is_some_and(|old| {
                old.id == id && (filled > old.filled || status == OrderStatus::Closed)
            }) {
                job.amend_filled = true;
            }
        }
        self.sweep_observed(cx, id, client_index, filled, status);
        if let Some(client_index) = client_index {
            self.note_client_order(client_index, id);
            if proves_leg {
                self.trade_group_observed(cx, client_index);
            }
        }
    }

    /// Group legs are proven only in their own namespace: a row's client order
    /// index. Native order indexes can coincide with our minted indexes.
    pub(crate) fn trade_group_observed(&mut self, cx: &mut Cx<'_, Pending>, client_index: &str) {
        for job in self.trading.jobs_mut() {
            if job.group_legs.iter().any(|leg| leg.id == client_index) {
                job.group_seen.insert(client_index.to_string());
            }
        }
        if self
            .trading
            .active
            .as_ref()
            .is_some_and(|job| job.effect.is_some())
        {
            self.stage_group_unknown(cx);
        }
        for job in self.trading.jobs() {
            if job.settled
                && job.group_proven()
                && let Some(wait) = &job.condition
            {
                let _ = cx.release_condition_wait(wait);
            }
        }
    }

    /// The private stream is the only proof source; losing it while a group is
    /// settling ends the wait now, and the ready handler reports Unknown.
    pub(crate) fn trade_stream_lost(&mut self, cx: &mut Cx<'_, Pending>) {
        for job in self.trading.jobs().filter(|job| job.settled) {
            if let Some(wait) = &job.condition {
                let _ = cx.release_condition_wait(wait);
            }
        }
    }

    /// After every step: park in a settle-only wait until the stream proves
    /// each acknowledged leg, or fail Unknown with every id.
    fn trade_settle_group(&mut self, cx: &mut Cx<'_, Pending>) {
        let job = self.trading.active.as_mut().unwrap();
        let (Some(plan), Some(slot), Some(context)) =
            (job.plan.clone(), job.slot.take(), job.live.take())
        else {
            self.trade_group_unconfirmed(cx);
            return;
        };
        match cx.serial_plan_settle_wait(&plan, &slot, &context, GROUP_PROOF_BOUND_MS) {
            Ok(wait) => {
                job.condition = Some(wait);
                job.waiting_plan = true;
                job.settled = true;
                self.trade_give_way(cx);
            }
            Err(_) => {
                job.slot = Some(slot);
                job.live = Some(context);
                self.trade_group_unconfirmed(cx);
            }
        }
    }

    /// Words for an engine-sealed Unknown (5xx, timeout) of the in-flight
    /// submission while acknowledged group legs are unproven, which never reaches
    /// `trade_finish`: those legs and the submission are unknown (TEAL-913).
    fn stage_group_unknown(&mut self, cx: &mut Cx<'_, Pending>) {
        let Some(job) = self.trading.active.as_ref() else {
            return;
        };
        if job.group_accepted.is_empty() || job.protection.is_some() || job.amend.is_some() {
            return;
        }
        if let Some(plan) = &job.plan {
            let _ = cx.present_plan_failure(plan, job.unknown_journal().words(UNKNOWN_TEXT));
        }
    }

    /// Unknown with every accepted id kept and the plan's uncertainty inherited;
    /// an orders refresh follows so the next complete snapshot reconciles. No replay.
    fn trade_group_unconfirmed(&mut self, cx: &mut Cx<'_, Pending>) {
        if let Some(plan) = self
            .trading
            .active
            .as_ref()
            .and_then(|job| job.plan.clone())
        {
            let _ = cx.inherit_plan_uncertainty(&plan);
        }
        self.trading.doubt_nonce();
        self.refresh_orders(cx);
        self.trade_finish(cx, uncertain("Lighter accepted the grouped order but the account stream did not confirm every leg; check open orders before retrying"));
    }

    pub(crate) fn trade_execution_observed(&mut self, id: &str, timestamp: f64) {
        for job in self.trading.jobs_mut() {
            if job
                .amend
                .as_ref()
                .is_some_and(|old| old.id == id && timestamp >= old.last_update)
            {
                job.amend_filled = true;
            }
        }
    }

    /// The order index a cancel id names: a current row, then a UI cancel's pin, then a
    /// client mapping, which only its native order's own row or kept copy may address.
    fn cancel_index(
        &self,
        store: &safe_cex_engine::Store,
        command: CommandId,
        id: String,
    ) -> String {
        if store.order(&id).is_some()
            || store
                .visible_cancel_order(command)
                .is_some_and(|pinned| pinned.id == id)
        {
            return id;
        }
        self.account.client_orders.get(&id).cloned().unwrap_or(id)
    }

    pub(crate) fn trade_command(&mut self, cx: &mut Cx<'_, Pending>, cmd: Command) {
        let mut amend = None;
        let mut modify_target = None;
        let mut protection = None;
        let mut sweep = None;
        let places = matches!(cmd, Command::PlaceOrders { .. });
        let opens = matches!(&cmd, Command::PlaceOrders { orders, .. } if orders.iter().all(opens));
        let (command, steps) = match cmd {
            Command::PlaceOrders { command, orders } => {
                // This venue cannot honor a caller ID, including on a later batch item.
                if orders.iter().any(|o| o.client_order_id.is_some()) {
                    refuse(
                        cx,
                        not_sent("Lighter does not support caller client order IDs"),
                    );
                    return;
                }
                let steps = match self.prepare_orders(cx, orders) {
                    Ok(steps) => steps,
                    Err(error) => {
                        refuse(cx, not_sent(error));
                        return;
                    }
                };
                (command, steps)
            }
            Command::CancelOrders { command, ids } => match self.plan_cancels(cx, command, ids) {
                Ok((steps, rows)) => {
                    sweep = rows;
                    (command, steps)
                }
                Err(error) => {
                    refuse(cx, error);
                    return;
                }
            },
            Command::CancelSymbolOrders { command, symbol } => {
                let ids = self.symbol_orders(cx.store, &symbol);
                match self.plan_cancels(cx, command, ids) {
                    Ok((steps, rows)) => {
                        sweep = rows;
                        (command, steps)
                    }
                    Err(error) => {
                        refuse(cx, error);
                        return;
                    }
                }
            }
            Command::AmendOrder {
                command,
                id,
                price,
                amount,
            } => {
                // The ID a placement returned is its client index. Once the stream names the
                // native row, that row holds the original, not our optimistic copy (TEAL-942).
                let named = self.account.client_orders.get(&id).filter(|native| {
                    **native != id
                        && cx.store.order(native).is_some()
                        && self.account.records.contains_key(&id)
                        && cx
                            .store
                            .order(&id)
                            .is_none_or(|o| o.client_order_id.is_none())
                });
                let id = match named {
                    Some(native) => native.clone(),
                    None if cx.store.order(&id).is_some() => id,
                    None => self.account.client_orders.get(&id).cloned().unwrap_or(id),
                };
                if self
                    .trading
                    .jobs()
                    .any(|j| j.amend.as_ref().is_some_and(|o| o.id == id))
                {
                    refuse(
                        cx,
                        not_sent("Lighter order already has an amendment pending"),
                    );
                    return;
                }
                if self.group_pending(&id) {
                    refuse(
                        cx,
                        not_sent(format!("Lighter order {id} {GROUP_PENDING_MESSAGE}")),
                    );
                    return;
                }
                let Some(old) = cx.store.order(&id).cloned() else {
                    refuse(cx, not_sent("Lighter order not found"));
                    return;
                };
                // Only a filled order keeps its row; a cancelled one is not found above.
                if old.status == OrderStatus::Closed {
                    refuse(
                        cx,
                        not_sent(
                            "Lighter order was already filled or cancelled; check Open Orders",
                        )
                        .cause_code(safe_cex_engine::ErrorCause::OrderGone),
                    );
                    return;
                }
                if !matches!(old.status, OrderStatus::Open | OrderStatus::Creating) {
                    refuse(cx, not_sent("Lighter order is not open for amendment"));
                    return;
                }
                if self.protection.complex.contains(&old.id)
                    || old.parent_id.is_some()
                    || old.take_profit.is_some()
                    || old.stop_loss.is_some()
                {
                    refuse(
                        cx,
                        not_sent("Lighter stop not changed: grouped or attached edit unsupported"),
                    );
                    return;
                }
                let native_stop = self
                    .protection
                    .originals
                    .get(&old.id)
                    .is_some_and(|source| {
                        source.observed == old
                            && source.waiting_mark
                            && matches!(source.native.order_type, 2..=5)
                    });
                if !native_stop
                    && old
                        .extra
                        .as_ref()
                        .is_some_and(|extra| extra.conditional_order_price.is_some())
                {
                    refuse(
                        cx,
                        not_sent("Lighter stop-limit edit is unsupported; stop not changed"),
                    );
                    return;
                }
                let original = self
                    .protection
                    .originals
                    .get(&old.id)
                    .filter(|original| original.observed == old);
                let tied = original.is_some_and(protection::Original::position_tied);
                if tied && amount.is_some_and(|total| total != old.amount) {
                    refuse(
                        cx,
                        not_sent(
                            "Lighter stop not changed: it closes the whole position, so only its price can change",
                        ),
                    );
                    return;
                }
                let left = match amount
                    .filter(|_| !tied)
                    .map(|total| safe_cex_engine::num::left_of_total(total, old.filled))
                    .transpose()
                {
                    Ok(left) => left,
                    Err(error) => {
                        refuse(cx, not_sent(error));
                        return;
                    }
                };
                let kind = old.kind;
                let max_slippage_pct = original.and_then(protection::Original::market_slippage_pct);
                if original.is_some_and(|original| matches!(original.native.order_type, 2 | 4))
                    && max_slippage_pct.is_none()
                {
                    refuse(
                        cx,
                        not_sent(
                            "Lighter stop not changed: original slippage bound unsupported; re-place it",
                        ),
                    );
                    return;
                }
                let opts = PlaceOrderOpts {
                    symbol: old.symbol.clone(),
                    kind,
                    side: old.side,
                    amount: left.unwrap_or(old.remaining),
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
                    close: old.close,
                    max_slippage_pct,
                    stp_mode: None,
                    bybit_bbo: None,
                    bybit_slippage_tolerance_ticks: None,
                    implied_volatility: None,
                    attached_stop_scope: None,
                    replaces_order_id: None,
                };
                let prepared = if tied {
                    self.prepare_tied(cx, opts, &old)
                } else {
                    self.prepare_orders(cx, vec![opts])
                };
                let mut steps = match prepared {
                    Ok(steps) => steps,
                    Err(error) => {
                        refuse(cx, not_sent(error));
                        return;
                    }
                };
                if matches!(old.kind, OrderType::StopLoss | OrderType::TakeProfit)
                    || old.reduce_only
                {
                    let Some(original) = self
                        .protection
                        .originals
                        .get(&old.id)
                        .filter(|o| o.observed == old)
                        .cloned()
                    else {
                        refuse(
                            cx,
                            safe_cex_engine::protective_amend::refused(Some(
                                "Lighter stop not changed: exact standalone original unavailable. Refresh and check your open orders before editing it.".into(),
                            )),
                        );
                        return;
                    };
                    let Some(Step::Place(orders)) = steps.front() else {
                        refuse(
                            cx,
                            not_sent("Lighter stop not changed: unsupported edit shape"),
                        );
                        return;
                    };
                    if steps.len() != 1 || orders.len() != 1 {
                        refuse(
                            cx,
                            not_sent("Lighter stop not changed: split edit unsupported"),
                        );
                        return;
                    }
                    if matches!(original.native.order_type, 3 | 5)
                        && if original.native.is_buy {
                            original.native.price < orders[0].native.trigger_price
                        } else {
                            original.native.price > orders[0].native.trigger_price
                        }
                    {
                        refuse(
                            cx,
                            not_sent(
                                "Lighter stop not changed: kept limit cannot execute at the new trigger; re-place with the intended limit",
                            ),
                        );
                        return;
                    }
                    if !self.protective_needs_reference(cx.store, &orders[0].order, cx.now)
                        && let Err(error) =
                            self.protective_reference(cx.store, &orders[0].order, cx.now)
                    {
                        refuse(cx, error);
                        return;
                    }
                    protection = Some(protection::Edit {
                        account_index: self.account.account_index,
                        original,
                        replacement: orders[0].order.clone(),
                        canceled: false,
                        restoring: false,
                        refusal: None,
                    });
                }
                if let Some(edit) = &protection
                    && edit.original.waiting_mark
                    && matches!(edit.original.native.order_type, 2..=5)
                    && let Some(Step::Place(orders)) = steps.front()
                    && matches!(
                        (edit.original.native.order_type, orders[0].native.order_type),
                        (2 | 3, 2) | (4 | 5, 4)
                    )
                {
                    steps = VecDeque::from([Step::Modify(sign::Modify {
                        market_index: edit.original.native.market_id,
                        index: edit.original.index,
                        base_amount: orders[0].native.amount,
                        price: if matches!(edit.original.native.order_type, 2 | 4) {
                            orders[0].native.price
                        } else {
                            edit.original.native.price
                        },
                        trigger_price: orders[0].native.trigger_price,
                    })]);
                } else if tied {
                    // A replacement could not be put back whole-position; only a modify keeps it.
                    refuse(
                        cx,
                        not_sent(
                            "Lighter stop not changed: a whole-position stop can only be moved while it waits on the mark price; re-place it",
                        ),
                    );
                    return;
                } else if protection.is_some() {
                    steps.push_front(Step::Cancel(Box::new(old.clone())));
                } else {
                    // An unguarded cancel-then-replace loses the order when the
                    // replacement is refused, so a plain limit edits in place.
                    let modify = match (steps.front(), steps.len()) {
                        (Some(Step::Place(orders)), 1)
                            if orders.len() == 1
                                && old.kind == OrderType::Limit
                                && orders[0].native.order_type == 0 =>
                        {
                            old.id.parse::<u64>().ok().map(|index| sign::Modify {
                                market_index: orders[0].native.market_id,
                                index,
                                base_amount: orders[0].native.amount,
                                price: orders[0].native.price,
                                trigger_price: 0,
                            })
                        }
                        _ => None,
                    };
                    let Some(modify) = modify else {
                        refuse(
                            cx,
                            not_sent(
                                "Lighter order not changed: this edit cannot be sent as one native modify; cancel and re-place it",
                            ),
                        );
                        return;
                    };
                    modify_target = self.metadata.get(&old.symbol).map(|meta| {
                        let unit = |native: f64, decimals: u32| {
                            let step = 10_f64.powi(-(decimals as i32));
                            (num::adjust(native * step, step), step)
                        };
                        let (left, step) = unit(modify.base_amount as f64, meta.size_decimals);
                        placement::ModifyTarget {
                            observed: (old.price, old.amount),
                            price: unit(f64::from(modify.price), meta.price_decimals),
                            size: (old.filled, left, step),
                            planned: self.unordered_writes(),
                        }
                    });
                    steps = VecDeque::from([Step::Modify(modify)]);
                }
                amend = Some(old);
                (command, steps)
            }
            Command::SetLeverage {
                command,
                symbol,
                leverage,
                side: _,
            } => (
                command,
                VecDeque::from([Step::Setting {
                    symbol,
                    leverage: Some(leverage),
                    isolated: None,
                }]),
            ),
            Command::SetMarginType {
                command,
                symbol,
                isolated,
            } => (
                command,
                VecDeque::from([Step::Setting {
                    symbol,
                    leverage: None,
                    isolated: Some(isolated),
                }]),
            ),
            Command::SetPositionMode {
                command: _,
                hedged,
                symbol: _,
            } => {
                if hedged {
                    refuse(
                        cx,
                        not_sent("Lighter supports one-way position mode only")
                            .kind(ErrorKind::Unsupported),
                    );
                } else {
                    if let Ok(preflight) = cx.begin_preflight(PreflightPolicy {
                        purpose: PreflightPurpose::WriteAfterReads,
                        read_credential: None,
                        write_credential: self
                            .account
                            .identity
                            .as_ref()
                            .map(crate::primary_credential),
                    }) {
                        cx.store.set_hedged(false);
                        let _ = cx.done_empty_plan(&preflight, "null".into());
                    }
                }
                return;
            }
            _ => return,
        };
        let group_legs = steps
            .iter()
            .filter_map(|step| match step {
                Step::Group { orders, .. } => Some(orders.iter().map(|p| placement::GroupLeg {
                    id: p.order.id.clone(),
                    shape: placement::Shape::of(&p.native),
                    role: safe_cex_engine::write_plan::LegRole::of_kind(p.order.kind),
                })),
                _ => None,
            })
            .flatten()
            .collect();
        let Ok(preflight) = cx.begin_preflight(PreflightPolicy {
            purpose: PreflightPurpose::WriteAfterReads,
            read_credential: protection
                .as_ref()
                .and(self.account.identity.as_ref())
                .map(crate::primary_credential),
            write_credential: self
                .account
                .identity
                .as_ref()
                .map(crate::primary_credential),
        }) else {
            return;
        };
        let trading = &self.trading;
        let queued =
            trading.active.is_some() || !trading.queue.is_empty() || !trading.parked.is_empty();
        if queued && cx.park_preflight_for(&preflight, None).is_err() {
            let _ = cx.fail_preflight(&preflight, "Lighter couldn’t prepare this request");
            return;
        }
        let cancels = sweep.is_some();
        let asked = if places {
            steps.iter().map(Step::orders).sum()
        } else {
            0
        };
        self.trading.queue.push_back(Job {
            preflight,
            plan: None,
            slot: None,
            live: None,
            delay_ms: 0,
            waiting_plan: false,
            condition: None,
            effect: None,
            command,
            steps,
            ids: vec![],
            builder_stage: 0,
            builder: None,
            retried_nonce: false,
            nonce_refused: false,
            amend,
            modify_target,
            protection,
            amend_filled: false,
            effective: false,
            reference_checked: false,
            group_legs,
            group_accepted: Vec::new(),
            group_seen: HashSet::new(),
            settled: false,
            proof: None,
            handoff: None,
            submission_request: None,
            unknown_reported: false,
            head_refused: false,
            sweep,
            opens,
            sent_nonce: None,
            accepted_nonce: None,
            asked,
            stopped: None,
        });
        if !queued {
            self.trade_kick(cx);
        } else if cancels && self.trading.active.is_some() {
            self.trade_give_way(cx);
        } else if cancels {
            self.trade_wake_next(cx);
        }
    }

    /// A leg of a grouped placement whose job has not finished.
    fn group_pending(&self, id: &str) -> bool {
        self.group_leg(id).is_some()
    }

    /// How a pending group's order `id` executes.
    pub(crate) fn group_leg(&self, id: &str) -> Option<placement::Shape> {
        self.trading
            .jobs()
            .flat_map(|job| &job.group_legs)
            .find_map(|leg| (leg.id == id).then_some(leg.shape))
    }

    /// None for an exempt account or a zero or unknown rate: no integrator attributes,
    /// and the fee gate's tier check and approval read are skipped with them.
    fn builder(&self) -> Option<sign::Builder> {
        if self.options.skip_builder_fee {
            return None;
        }
        // Lighter's fee unit is 1e-6 of notional: a hundredth of a basis point.
        let taker_fee = match self.options.builder_fee {
            BuilderFee::Standard => 250,
            BuilderFee::Unknown | BuilderFee::Rate(0) => return None,
            BuilderFee::Rate(rate) => rate,
        };
        self.options
            .integrator_account_index
            .or(if self.options.robinhood {
                Some(47_296)
            } else if self.options.testnet {
                None
            } else {
                Some(158_385)
            })
            .map(|account_index| sign::Builder {
                account_index,
                maker_fee: 0,
                taker_fee,
            })
    }

    /// The active job's latched builder; set by the fee gate before any signing.
    fn job_builder(&self) -> Option<sign::Builder> {
        self.trading
            .active
            .as_ref()
            .and_then(|job| job.builder)
            .expect("builder decided at the fee gate")
    }

    pub(crate) fn invalidate_protective_account(&mut self) {
        for job in self.trading.jobs_mut() {
            if let Some(edit) = &mut job.protection {
                // A later matching frame cannot revive this edit's retired binding.
                edit.account_index = None;
            }
        }
    }

    pub(crate) fn trade_kick(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.trading.inflight
            || self.trading.timer.is_some()
            || self.trading.position_wait.is_some()
            || self.trading.setting_wait
        {
            return;
        }
        if self.trading.active.is_none() && self.trading.parked.is_empty() {
            self.trading.active = self.trading.queue.pop_front();
        }
        let Some(job) = self.trading.active.as_ref() else {
            return;
        };
        if job.waiting_plan {
            return;
        }
        if let Some(stopped) = self.trade_stopped(cx)
            && let Some(job) = self.trading.active.as_mut()
        {
            job.steps.clear();
            job.stopped = Some(stopped);
        }
        let Some(job) = self.trading.active.as_ref() else {
            return;
        };
        // A sweep whose last call failed first reads a nonce, which keeps its Plan alive.
        let broken = job.sweep.as_ref().is_some_and(|sweep| sweep.broken);
        if job.steps.is_empty() && job.sweep.is_some() && !broken {
            self.sweep_settle(cx);
            return;
        }
        if job.steps.is_empty() && !broken {
            if !job.group_proven() {
                self.trade_settle_group(cx);
                return;
            }
            if let Some(stopped) = job.stopped.clone() {
                self.trade_finish(cx, stopped);
                return;
            }
            let job = self.trading.active.take().unwrap();
            if let Some(plan) = job.plan {
                if let (Some(slot), Some(context)) = (&job.slot, &job.live) {
                    let _ = cx.finish_plan_call(&plan, slot, context);
                }
                let _ = cx.done_plan(&plan, serde_json::to_string(&job.ids).unwrap());
            } else {
                let _ =
                    cx.done_empty_plan(&job.preflight, serde_json::to_string(&job.ids).unwrap());
            }
            self.trade_wake_next(cx);
            return;
        }
        if self.trading.aside.is_some() {
            return;
        }
        if let Err(error) = self.protective_account_veto() {
            self.trade_finish(cx, error);
            return;
        }
        if self.account.identity.is_none() {
            self.trade_finish(
                cx,
                not_sent("Lighter signer unavailable; execution is disabled"),
            );
            return;
        }
        if self.setting_unread(cx) {
            self.refresh_account(cx);
            self.trading.setting_wait = true;
            let preflight = self.trading.active.as_ref().unwrap().preflight.clone();
            if let Err(error) = cx.park_preflight_for(&preflight, Some(SETTING_READ_TIMEOUT_MS)) {
                self.trade_finish(cx, error.venue_error());
            }
            return;
        }
        if job.plan.is_none()
            && !job.reference_checked
            && job.protection.as_ref().is_some_and(|edit| {
                self.protective_needs_reference(cx.store, &edit.replacement, cx.now)
            })
        {
            self.trade_reference_start(cx);
            return;
        }
        if matches!(
            job.steps.front(),
            Some(Step::CancelProof | Step::RestoreProof)
        ) {
            let restoring = matches!(job.steps.front(), Some(Step::RestoreProof));
            let client = if restoring {
                job.ids.last().unwrap().parse().unwrap()
            } else {
                job.protection.as_ref().unwrap().original.client
            };
            let account = self.account.account_index.unwrap();
            let Some(context) = self.trade_context(cx, Operation::Read, None) else {
                return;
            };
            let recipe = match self
                .account
                .identity
                .clone()
                .ok_or_else(|| "Lighter signer unavailable".to_owned())
                .and_then(|identity| self.auth_recipe(identity, sign::AuthPlacement::Header))
            {
                Ok(recipe) => recipe,
                Err(error) => {
                    self.trade_finish(cx, uncertain(error));
                    return;
                }
            };
            self.trading.inflight = true;
            if let Err((_, error)) = cx.request_signed_managed(
                context,
                None,
                Method::Get,
                format!(
                    "{}/api/v1/accountOrders?account_index={account}&client_order_indexes={client}",
                    self.host()
                ),
                None,
                recipe,
                Pending::Trade(if restoring {
                    Request::RestoreProof
                } else {
                    Request::CancelProof
                }),
            ) {
                self.trading.inflight = false;
                self.trade_finish(cx, error.venue_error());
            }
            return;
        }
        if let Some(Step::Position {
            symbol,
            side,
            requested,
        }) = job.steps.front()
        {
            let present = has_position(cx, symbol, *side);
            if present {
                self.trading.active.as_mut().unwrap().steps.pop_front();
                self.trade_kick(cx);
            } else if *requested || cx.frame_fed() || job.handoff.is_some() {
                // Frame-fed positions are the data source's; there is no read to wait for.
                // A released proof has no call left to park a fresh read on either.
                self.trade_finish(cx, not_sent(safe_cex_engine::error::REDUCE_ONLY_REFUSED));
            } else {
                if let Some(Step::Position { requested, .. }) =
                    self.trading.active.as_mut().unwrap().steps.front_mut()
                {
                    *requested = true;
                }
                let command = self.trading.active.as_ref().unwrap().command;
                self.refresh_account(cx);
                let Some(serial) = self.account_snapshot_serial() else {
                    self.trade_finish(
                        cx,
                        not_sent(
                            "Lighter account read unavailable; reduce-only order was not sent",
                        ),
                    );
                    return;
                };
                if self.trading.retired_snapshot == Some(serial) {
                    self.trade_finish(cx, not_sent("Previous Lighter account read timed out; wait for a fresh snapshot before placing this reduce-only order"));
                    return;
                }
                self.trading.position_wait = Some(PositionWait {
                    command,
                    serial,
                    confirmed: None,
                });
                let preflight = self.trading.active.as_ref().unwrap().preflight.clone();
                let job = self.trading.active.as_mut().unwrap();
                let result = if let Some(plan) = &job.plan {
                    match (job.slot.take(), job.live.take()) {
                        (Some(slot), Some(context)) => cx
                            .serial_plan_condition_wait(
                                plan,
                                &slot,
                                &context,
                                serial_call(Operation::Mutation),
                                Some(POSITION_READ_TIMEOUT_MS as u32),
                            )
                            .map(|wait| {
                                job.condition = Some(wait);
                                job.waiting_plan = true;
                            }),
                        _ => Err(safe_cex_engine::request_context::Error::State),
                    }
                } else {
                    cx.park_preflight_for(&preflight, Some(POSITION_READ_TIMEOUT_MS as u32))
                };
                if let Err(error) = result {
                    self.trade_finish(cx, error.venue_error());
                }
            }
            return;
        }
        if let Some(old) = job.amend.as_ref()
            && job.ids.is_empty()
            && matches!(job.steps.front(), Some(Step::Place(_)))
            && (job.amend_filled
                || cx
                    .store
                    .order(&old.id)
                    .is_some_and(|o| o.filled > old.filled || o.status == OrderStatus::Closed))
        {
            self.trade_finish(
                cx,
                not_sent(
                    "Lighter source order filled during amendment; replacement was not placed",
                ),
            );
            return;
        }
        // A plain modify carries the size captured at preparation; a fill since
        // then would make it send a size the caller never asked for.
        if let Some(old) = job.amend.as_ref()
            && job.protection.is_none()
            && matches!(job.steps.front(), Some(Step::Modify(_)))
            && (job.amend_filled
                || cx.store.order(&old.id).is_some_and(|o| {
                    o.filled > old.filled
                        || o.status != OrderStatus::Open
                        || o.remaining != old.remaining
                }))
        {
            self.trade_finish(
                cx,
                not_sent(
                    "Lighter order changed during amendment; it was not modified, retry the edit",
                ),
            );
            return;
        }
        if self.account.account_index.is_none() || self.account.api_key_index.is_none() {
            self.trade_finish(cx, not_sent("Lighter account is not loaded yet"));
            return;
        }
        let builder = match self.trading.active.as_ref().unwrap().builder {
            Some(decided) => decided,
            None => {
                let decided = self.builder();
                self.trading.active.as_mut().unwrap().builder = Some(decided);
                decided
            }
        };
        let job = self.trading.active.as_ref().unwrap();
        if builder.is_some()
            && job
                .steps
                .iter()
                .any(|s| matches!(s, Step::Place(_) | Step::Group { .. }))
            && job.builder_stage < 2
        {
            if job.builder_stage == 0 {
                if !self.refresh_limits(cx) {
                    self.trading.waiting_limits = true;
                    let preflight = self.trading.active.as_ref().unwrap().preflight.clone();
                    if let Err(error) = cx.park_preflight_for(&preflight, None) {
                        self.trade_finish(cx, error.venue_error());
                    }
                    return;
                }
                if self.limits_standard() {
                    self.trade_finish(cx, not_sent(TIER_MESSAGE));
                    return;
                }
                // Frame-fed: no approval read; the venue refuses an unapproved
                // integrator (21149), mapped to APPROVAL_MESSAGE.
                self.trading.active.as_mut().unwrap().builder_stage =
                    if cx.frame_fed() { 2 } else { 1 };
                self.trade_kick(cx);
                return;
            }
            let account = self.account.account_index.unwrap();
            self.trading.inflight = true;
            self.trade_read(
                cx,
                format!("{}/api/v1/account?by=index&value={account}", self.host()),
                Request::Approval,
            );
            return;
        }
        let job = self.trading.active.as_ref().unwrap();
        if job.sweep.as_ref().is_some_and(|sweep| sweep.unlent) {
            self.trading.next_nonce.invalidate();
        }
        if !self.trading.next_nonce.seeded() {
            let account = self.account.account_index.unwrap();
            let key = self.account.api_key_index.unwrap();
            self.trading.inflight = true;
            self.trading.nonce_ticket = self.trading.next_nonce.ticket();
            self.trade_read(
                cx,
                format!(
                    "{}/api/v1/nextNonce?account_index={account}&api_key_index={key}",
                    self.host()
                ),
                Request::Nonce,
            );
            return;
        }
        let result = self.build_submission(cx);
        let (txs, effect) = match result {
            Ok(v) => v,
            Err(error) => {
                self.trade_finish(cx, not_sent(error));
                return;
            }
        };
        let count = txs.len();
        let intent = match &effect {
            Effect::Place => Some(safe_cex_engine::classify::Intent::Place),
            Effect::Modify => Some(safe_cex_engine::classify::Intent::Amend),
            Effect::Setting { .. } => Some(safe_cex_engine::classify::Intent::Setting),
            Effect::Cancel => None,
        };
        let Some(context) = self.trade_context(cx, Operation::Mutation, intent) else {
            return;
        };
        let mut reserved = Vec::with_capacity(count);
        for tx in txs {
            let Some(nonce) = self.trading.next_nonce.take() else {
                self.trading.next_nonce.invalidate();
                self.trade_finish(cx, not_sent("Lighter transaction nonce exhausted"));
                return;
            };
            reserved.push((tx, nonce));
            if let Some(job) = self.trading.active.as_mut() {
                job.sent_nonce = Some(nonce);
            }
            if let Some(sweep) = self
                .trading
                .active
                .as_mut()
                .and_then(|job| job.sweep.as_mut())
            {
                sweep.sent_nonce = Some(nonce);
            }
        }
        let recipe = (|| {
            let account = sign::Account::new(
                self.chain_id(),
                self.account
                    .account_index
                    .ok_or("Lighter account is not loaded yet")?,
                self.account
                    .api_key_index
                    .ok_or("Invalid Lighter API key index")?,
            )?
            .with_scheme(self.account.key_scheme);
            sign::TxRecipe::new(
                self.account
                    .identity
                    .clone()
                    .ok_or("Lighter signer unavailable")?,
                account,
                reserved,
            )
        })();
        let recipe = match recipe {
            Ok(recipe) => recipe,
            Err(error) => {
                self.trading.next_nonce.invalidate();
                self.trade_finish(cx, not_sent(error));
                return;
            }
        };
        let path = if count == 1 { "sendTx" } else { "sendTxBatch" };
        if let Effect::Setting { symbol, .. } = &effect {
            self.account_setting_write(symbol);
        }
        let job = self.trading.active.as_ref().unwrap();
        if let Some(edit) = &job.protection
            && let Some(plan) = &job.plan
        {
            let message = if edit.canceled {
                format!(
                    "Your {} protection wasn’t confirmed. Check your open orders before adding protection.",
                    edit.original.observed.symbol
                )
            } else {
                format!(
                    "Your {} stop edit wasn’t confirmed. Check your open orders before trying again.",
                    edit.original.observed.symbol
                )
            };
            let _ = cx.present_plan_failure(plan, message);
        }
        let grouped = matches!(job.steps.front(), Some(Step::Group { .. }));
        if let Some(Step::Place(orders) | Step::Group { orders, .. }) = job.steps.front() {
            cx.command_progress(
                job.command,
                orders
                    .iter()
                    .map(|prepared| OrderIdentityReceipt {
                        symbol: prepared.order.symbol.clone(),
                        kind: OrderIdentityKind::ClientOrderIndex,
                        identity: prepared.native.order_id.to_string(),
                    })
                    .collect(),
            );
        }
        let job = self.trading.active.as_mut().unwrap();
        job.effect = Some(effect.clone());
        job.head_refused = false;
        self.stage_group_unknown(cx);
        self.trading.inflight = true;
        match cx.request_signed_managed(
            context,
            None,
            Method::Post,
            format!("{}/api/v1/{path}", self.host()),
            None,
            Box::new(sign::FormRecipe(recipe)),
            Pending::Trade(Request::Submit(Submission {
                effect,
                count,
                grouped,
            })),
        ) {
            Ok(request) => {
                if let Some(job) = self.trading.active.as_mut() {
                    job.submission_request = Some(request);
                }
            }
            Err((_, error)) => {
                self.trading.inflight = false;
                self.trade_finish(cx, error.venue_error());
            }
        }
    }

    fn build_submission(
        &self,
        cx: &Cx<'_, Pending>,
    ) -> Result<(Vec<sign::Transaction>, Effect), String> {
        match self.trading.active.as_ref().unwrap().steps.front().unwrap() {
            Step::Position { .. } | Step::CancelProof | Step::RestoreProof => unreachable!(),
            Step::Place(orders) => {
                let builder = self.job_builder();
                Ok((
                    orders
                        .iter()
                        .map(|p| sign::Transaction::Create {
                            order: p.native.clone(),
                            builder,
                        })
                        .collect(),
                    Effect::Place,
                ))
            }
            Step::Group { grouping, orders } => Ok((
                vec![sign::Transaction::Grouped {
                    grouping: *grouping,
                    orders: orders.iter().map(|p| p.native.clone()).collect(),
                    builder: self.job_builder(),
                }],
                Effect::Place,
            )),
            Step::Modify(order) => Ok((
                vec![sign::Transaction::Modify(order.clone())],
                Effect::Modify,
            )),
            Step::Cancel(order) => Ok((
                vec![sign::Transaction::Cancel {
                    market_id: market_id(cx, &order.symbol)?,
                    order_id: order
                        .id
                        .parse()
                        .map_err(|_| "Invalid Lighter order index")?,
                }],
                Effect::Cancel,
            )),
            Step::Setting {
                symbol,
                leverage,
                isolated,
            } => {
                if self
                    .trading
                    .uncertain_settings
                    .get(symbol)
                    .is_some_and(|epoch| self.account_setting_epoch(symbol) <= *epoch)
                {
                    return Err("Lighter’s settings update hasn’t been confirmed. Wait for the account to refresh before changing settings again.".into());
                }
                let market = cx
                    .store
                    .market(symbol)
                    .ok_or_else(|| format!("Market {symbol} not found"))?;
                let setting = cx.store.setting(symbol);
                let margin_type = self.own_margin_type(cx, symbol).ok_or(SETTING_UNREAD)?;
                let previous_leverage = setting
                    .map(|s| s.leverage)
                    .filter(|n| n.is_finite() && *n > 0.0)
                    .unwrap_or_else(|| self.default_leverage(market));
                let leverage = leverage.unwrap_or(previous_leverage);
                if !leverage.is_finite() || leverage <= 0.0 {
                    return Err("Invalid Lighter leverage".into());
                }
                let leverage = snap_leverage(num::clamp_leverage(
                    leverage,
                    market.limits.leverage.min,
                    market.limits.leverage.max,
                )?);
                let isolated = isolated.unwrap_or(margin_type == MarginType::Isolated);
                Ok((
                    vec![sign::Transaction::Leverage {
                        market_id: market_id(cx, symbol)?,
                        leverage,
                        margin_mode: u8::from(isolated),
                    }],
                    Effect::Setting {
                        symbol: symbol.clone(),
                        leverage,
                        isolated,
                    },
                ))
            }
        }
    }

    pub(crate) fn trade_running(&self) -> bool {
        self.trading.active.is_some() || !self.trading.parked.is_empty()
    }

    pub(crate) fn trade_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        response: Response<'_>,
    ) {
        if let Request::Reference(read) = request {
            self.trade_reference_response(cx, *read, response);
            return;
        }
        let Some(context) = self
            .trading
            .active
            .as_ref()
            .and_then(|job| job.live.clone())
        else {
            return;
        };
        let valid = if let Some(plan) = self
            .trading
            .active
            .as_ref()
            .and_then(|job| job.plan.as_ref())
        {
            cx.validate_plan_delivery(plan, &context)
        } else {
            cx.validate_preflight_delivery(
                &self.trading.active.as_ref().unwrap().preflight,
                &context,
            )
        };
        if valid.is_err() {
            return;
        }
        self.trading.inflight = false;
        let kind = &request;
        if matches!(response.status, 405 | 429) && !matches!(kind, Request::Submit(_)) {
            if matches!(kind, Request::CancelProof | Request::RestoreProof) {
                self.trade_finish(cx, uncertain("Lighter’s rate limit prevented confirmation of your protection. Check your open orders before adding protection.").kind(ErrorKind::RateLimited));
                return;
            }
            let parsed = serde_json::from_str::<Reply>(response.body).ok();
            let mut error = not_sent(RATE_MESSAGE).kind(ErrorKind::RateLimited);
            if let Some(reply) = parsed {
                if let Some(code) = reply.code.as_ref().and_then(Number::integer) {
                    error = error.venue_code(code.to_string());
                }
                if !reply.message.is_empty() {
                    error.message = format!("{}; {RATE_MESSAGE}", reply.message);
                    error = error.venue_message(reply.message);
                }
            }
            if matches!(kind, Request::Nonce) && self.sweep_rate_limited(cx, &error) {
                return;
            }
            self.trade_finish(cx, error);
            return;
        }
        match request {
            Request::Reference(_) => unreachable!("handled reference response"),
            Request::Approval => {
                if response.status < 300
                    && let Ok(approval) = serde_json::from_str::<ApprovalReply>(response.body)
                    && approval.code.as_ref().and_then(Number::integer) == Some(200)
                {
                    // Approval is read only for a job whose latched decision kept the fee.
                    let builder = self.job_builder().unwrap();
                    let valid = approval
                        .accounts
                        .iter()
                        .chain(approval.account.iter())
                        .flat_map(|a| &a.approved_integrators)
                        .any(|a| {
                            a.account_index.integer() == Some(builder.account_index)
                                && a.approval_expiry
                                    .integer()
                                    .is_some_and(|expiry| expiry as f64 > cx.protocol_now())
                                && a.max_perps_maker_fee
                                    .as_ref()
                                    .and_then(Number::integer)
                                    .unwrap_or(0)
                                    >= u64::from(builder.maker_fee)
                                && a.max_perps_taker_fee
                                    .as_ref()
                                    .and_then(Number::integer)
                                    .is_some_and(|fee| fee >= u64::from(builder.taker_fee))
                        });
                    if !valid {
                        self.trade_finish(cx, not_sent(APPROVAL_MESSAGE));
                        return;
                    }
                }
                self.trading.active.as_mut().unwrap().builder_stage = 2;
                self.trade_read_finished(cx, &context);
                self.trade_kick(cx);
            }
            Request::Nonce => {
                let ticket = self.trading.nonce_ticket;
                let reply = serde_json::from_str::<Reply>(response.body);
                match reply {
                    Ok(reply)
                        if response.status < 300
                            && reply.code.as_ref().and_then(Number::integer) == Some(200) =>
                    {
                        let nonce = reply.nonce.as_ref().and_then(Number::integer);
                        // A parked job's doubt came after this read was sent: ask again.
                        if nonce.is_some() && ticket != self.trading.next_nonce.ticket() {
                            self.trade_read_finished(cx, &context);
                            self.trade_kick(cx);
                            return;
                        }
                        let seeded = nonce.is_some_and(|n| {
                            let trading = &mut self.trading;
                            let from = trading.nonce_from(n);
                            trading.accepted_nonce =
                                trading.accepted_nonce.filter(|last| *last < from);
                            trading.next_nonce.seed(ticket, from)
                        });
                        if !seeded && self.sweep_retry_nonce(cx) {
                            return;
                        }
                        if !seeded {
                            self.trade_finish(
                                cx,
                                not_sent("Lighter returned an invalid transaction nonce"),
                            );
                        } else {
                            self.sweep_nonce_read(cx, &context);
                            self.sweep_waits_for_lost(nonce.unwrap_or_default());
                            self.trade_read_finished(cx, &context);
                            self.trade_kick(cx);
                        }
                    }
                    _ if self.sweep_retry_nonce(cx) => {}
                    _ => {
                        self.trade_finish(cx, not_sent("Failed to fetch Lighter transaction nonce"))
                    }
                }
            }
            Request::RestoreProof => {
                self.trade_read_finished(cx, &context);
                let job = self.trading.active.as_ref().unwrap();
                let edit = job.protection.as_ref().unwrap();
                if !(200..300).contains(&response.status)
                    || !protection::restored_proof(response.body, edit, job.ids.last().unwrap())
                {
                    self.trade_finish(
                        cx,
                        uncertain("Lighter original put-back is unproven; check Open Orders"),
                    );
                    return;
                }
                let mut error = edit.refusal.clone().unwrap();
                error.message = format!(
                    "Your {} protection is unchanged: its replacement was refused, so the original protection was restored",
                    edit.original.observed.symbol
                );
                error.protection = Some(safe_cex_engine::error::Protection::Restored);
                error.presents = true;
                self.trading.active.as_mut().unwrap().protection = None;
                self.trade_finish(cx, error);
            }
            Request::CancelProof => {
                self.trade_read_finished(cx, &context);
                let valid = (200..300).contains(&response.status)
                    && protection::terminal_proof(
                        response.body,
                        &self
                            .trading
                            .active
                            .as_ref()
                            .unwrap()
                            .protection
                            .as_ref()
                            .unwrap()
                            .original,
                    );
                if !valid {
                    self.trade_finish(cx, uncertain("Lighter didn’t confirm the cancellation, so no replacement was sent. Check your open orders before trying again."));
                    return;
                }
                let old = self
                    .trading
                    .active
                    .as_ref()
                    .unwrap()
                    .amend
                    .as_ref()
                    .unwrap()
                    .clone();
                if self.trading.active.as_ref().unwrap().amend_filled {
                    self.trade_finish(cx, uncertain("Lighter source filled; replacement withheld"));
                    return;
                }
                self.record_cancel(&old.id, cx.now);
                cx.store.remove_orders(&[&old.id]);
                let job = self.trading.active.as_mut().unwrap();
                job.protection.as_mut().unwrap().canceled = true;
                job.steps.pop_front();
                self.trade_kick(cx);
            }
            Request::Submit(submission) => {
                let parsed = serde_json::from_str::<Reply>(response.body);
                let reply = match parsed {
                    Ok(reply) => reply,
                    Err(_) => {
                        let cause = Some(safe_cex_engine::ErrorCause::WriteDecodeUnproven);
                        let fact = safe_cex_engine::classify::unproven_reply(UNCERTAIN_RESULT)
                            .with_unknown_cause(cause);
                        let _ = cx.http_write_fact(
                            &context,
                            WriteFact::Failed {
                                fact,
                                known_effects: false,
                            },
                            None,
                        );
                        self.submission_uncertain(cx, &submission.effect);
                        let mut error = if matches!(response.status, 405 | 429) {
                            uncertain(format!("{UNCERTAIN_RESULT}; {RATE_MESSAGE}"))
                                .kind(ErrorKind::RateLimited)
                        } else {
                            uncertain(UNCERTAIN_RESULT)
                        };
                        error.presents = true;
                        self.decoded_unknown_telemetry(cx, response.status, &error);
                        if !self.sweep_failed(cx, &error, true) {
                            self.trade_finish(cx, error);
                        }
                        return;
                    }
                };
                let code = reply.code.as_ref().and_then(Number::integer);
                if submission.count == 1
                    && !submission.grouped
                    && !matches!(submission.effect, Effect::Modify)
                    && code == Some(21104)
                    && response.status < 500
                    && !matches!(response.status, 405 | 429)
                    && !(response.status == 408
                        && self.trading.active.as_ref().unwrap().protection.is_some())
                    && !self.trading.active.as_ref().unwrap().retried_nonce
                {
                    let job = self.trading.active.as_mut().unwrap();
                    job.retried_nonce = true;
                    job.nonce_refused = true;
                    self.trading.next_nonce.invalidate();
                    if !self.trade_refusal(
                        cx,
                        &context,
                        code.unwrap(),
                        &reply.message,
                        &reply.message,
                    ) {
                        return;
                    }
                    self.trading.active.as_mut().unwrap().delay_ms = 150;
                    self.trading.active.as_mut().unwrap().head_refused = true;
                    self.trade_kick(cx);
                    return;
                }
                let hashes = reply.tx_hash.as_ref().or(reply.tx_hash_camel.as_ref());
                let hash_count = match hashes {
                    Some(Hashes::One(s)) if !s.is_empty() => 1,
                    Some(Hashes::Many(v)) if v.iter().all(|s| !s.is_empty()) => v.len(),
                    _ => 0,
                };
                if response.status >= 300 || code != Some(200) || hash_count != submission.count {
                    self.trading.next_nonce.invalidate();
                    // The sequencer may still accept individual transactions of a refused batch.
                    let guarded = self.trading.active.as_ref().unwrap().protection.is_some();
                    // Native rate codes prove no refusal, even for an ordinary
                    // single transaction in HTTP 200. Weaken before journaling.
                    let unknown = (guarded && matches!(response.status, 405 | 408 | 429))
                        || matches!(code, Some(23000 | 23100))
                        || response.status >= 500
                        || (submission.grouped && (response.status == 408 || code == Some(21104)))
                        || code.is_none()
                        || code == Some(200)
                        || submission.count > 1
                        || (response.status < 300
                            && matches!(submission.effect, Effect::Place)
                            && !code.is_some_and(documented_place_refusal))
                        || (reply.message.is_empty()
                            && !matches!(code, Some(21520 | 21149 | 21132 | 21613)));
                    if unknown {
                        self.submission_uncertain(cx, &submission.effect);
                    } else if matches!(submission.effect, Effect::Setting { .. })
                        || (code == Some(21613) && matches!(submission.effect, Effect::Place))
                    {
                        self.refresh_account(cx);
                    }
                    let native_message = reply.message.clone();
                    let rate_limited = matches!(response.status, 405 | 429);
                    let job = self.trading.active.as_ref().unwrap();
                    // "Try again" only when this refusal is the whole command: nothing
                    // earlier in it was acknowledged, so nothing of it can have landed.
                    // `effective` is the operative condition (every ACK sets it); the id
                    // checks are belt-and-braces.
                    let nothing_earlier =
                        !job.effective && job.ids.is_empty() && job.group_accepted.is_empty();
                    let nonce_refused =
                        code == Some(21104) && !unknown && !rate_limited && nothing_earlier;
                    let mut message = match code {
                        _ if nonce_refused => format!("Lighter didn’t accept this change: {NONCE_REASON}"),
                        Some(21520) => TIER_MESSAGE.into(),
                        Some(21149) => APPROVAL_MESSAGE.into(),
                        Some(21613) => format!("Lighter rejected invalid margin mode; refreshing account state: {}", reply.message),
                        Some(21132) => "Lighter rejected margin mode switch: close open positions and orders on this market first".into(),
                        _ if reply.message.to_ascii_lowercase().contains("maker-only api key") => {
                            format!("{MAKER_ONLY_MESSAGE}: {}", reply.message)
                        }
                        _ if !reply.message.is_empty() => reply.message,
                        _ => UNCERTAIN_RESULT.into(),
                    };
                    self.refresh_orders(cx);
                    let explained = message != UNCERTAIN_RESULT;
                    if rate_limited {
                        message.push_str("; ");
                        message.push_str(RATE_MESSAGE);
                    }
                    let present_unknown = matches!(code, Some(23000 | 23100))
                        || (unknown && self.trading.active.as_ref().unwrap().nonce_refused);
                    if present_unknown {
                        message.push_str(". We couldn’t confirm this change. Check your open orders before trying again.");
                    }
                    let mut error = VenueError::new(message);
                    // Uncertainty, or a final nonce refusal, must supersede an earlier
                    // nonce refusal's words; the journal still owns outcome and effects.
                    error.presents = present_unknown || nonce_refused;
                    if matches!(submission.effect, Effect::Modify) {
                        let noun = if self.trading.active.as_ref().unwrap().protection.is_some() {
                            "stop"
                        } else {
                            "order"
                        };
                        error.message = if unknown {
                            format!(
                                "Your Lighter {noun} edit wasn’t confirmed: {}. Check your open orders before trying again.",
                                error.message
                            )
                        } else if nonce_refused {
                            format!("Lighter {noun} not changed: {NONCE_REASON}")
                        } else {
                            format!("Lighter {noun} not changed: {}", error.message)
                        };
                    }
                    if let Some(code) = code {
                        error = error.venue_code(code.to_string());
                    }
                    if nonce_refused {
                        error = error.cause_code(safe_cex_engine::ErrorCause::StaleNonce);
                    }
                    if !native_message.is_empty() {
                        error = error.venue_message(native_message);
                    }
                    let error = match code {
                        _ if unknown => error.outcome(Outcome::Unknown),
                        // A bare code with no reason keeps the uncertain text; claim nothing.
                        Some(code) if !explained => {
                            error.venue_code(code.to_string()).outcome(Outcome::Unknown)
                        }
                        // Other numeric codes on a sub-500 answer are explicit refusals.
                        Some(code) => error
                            .venue_code(code.to_string())
                            .kind(if rate_limited {
                                ErrorKind::RateLimited
                            } else {
                                ErrorKind::Rejected
                            })
                            .outcome(Outcome::Rejected),
                        None => error,
                    };
                    let error = if rate_limited {
                        error.kind(ErrorKind::RateLimited)
                    } else {
                        error
                    };
                    let error = self.note_replacement_lost(&submission.effect, error);
                    if unknown {
                        let _ = cx.http_write_unproven_result(&context, |evidence| {
                            if let Some(code) = &error.venue_code {
                                evidence.venue_code(code);
                            }
                            evidence.venue_message(
                                error.venue_message.as_deref().unwrap_or(&error.message),
                            );
                        });
                    } else if !self.trade_refusal(
                        cx,
                        &context,
                        code.unwrap(),
                        error.venue_message.as_deref().unwrap_or(&error.message),
                        &error.message,
                    ) {
                        return;
                    } else {
                        self.trading.active.as_mut().unwrap().head_refused = true;
                    }
                    if error.outcome == Some(Outcome::Unknown) {
                        self.decoded_unknown_telemetry(cx, response.status, &error);
                    }
                    if !self.sweep_failed(cx, &error, true) {
                        self.trade_finish(cx, error);
                    }
                    return;
                }
                let job = self.trading.active.as_mut().unwrap();
                job.accepted_nonce = job.sent_nonce;
                let accepted = job.accepted_nonce;
                self.trading.accepted_nonce = self.trading.accepted_nonce.max(accepted);
                if self.trading.active.as_ref().unwrap().sweep.is_some() {
                    self.sweep_acked(cx, &context);
                    return;
                }
                let ids: Vec<String> = match self.trading.active.as_ref().unwrap().steps.front() {
                    Some(Step::Modify(order)) => vec![order.index.to_string()],
                    Some(Step::Place(orders) | Step::Group { orders, .. }) => {
                        orders.iter().map(|p| p.order.id.clone()).collect()
                    }
                    _ => Vec::new(),
                };
                let hashes: Vec<String> = match hashes {
                    Some(Hashes::One(hash)) => vec![hash.clone()],
                    Some(Hashes::Many(hashes)) => hashes.clone(),
                    None => Vec::new(),
                };
                // The ACK proves the sequencer queued it, not that it rests or
                // filled. Ordinary placements wait for venue proof; a put-back
                // keeps its own RestoreProof, and groups their stream proof, except
                // on a frame-fed engine: it has no stream, so it reads their rows too.
                let job = self.trading.active.as_ref().unwrap();
                let read_group =
                    cx.frame_fed() && matches!(job.steps.front(), Some(Step::Group { .. }));
                let prove = read_group
                    || matches!(job.steps.front(), Some(Step::Place(_)))
                        && !job.protection.as_ref().is_some_and(|edit| edit.restoring);
                // A plain limit modify the venue refuses (margin) fails its tx (AGT-77).
                let prove_modify =
                    matches!(job.steps.front(), Some(Step::Modify(_))) && job.protection.is_none();
                let shapes: Vec<placement::Shape> = match job.steps.front() {
                    Some(Step::Place(orders) | Step::Group { orders, .. }) => orders
                        .iter()
                        .map(|p| placement::Shape::of(&p.native))
                        .collect(),
                    _ => Vec::new(),
                };
                let receipt = if prove || prove_modify {
                    cx.http_pending_placement(&context).ok()
                } else {
                    self.trading
                        .active
                        .as_mut()
                        .unwrap()
                        .ids
                        .extend(ids.iter().cloned());
                    None
                };
                if ((prove || prove_modify) && receipt.is_none())
                    || (!prove
                        && !prove_modify
                        && cx
                            .http_write_fact(
                                &context,
                                WriteFact::Accepted {
                                    order_ids: ids.clone(),
                                },
                                None,
                            )
                            .is_err())
                    || cx.validate_http_write_effects(&context).is_err()
                {
                    self.trade_finish(cx, uncertain("Invalid Lighter write evidence"));
                    return;
                }
                let job = self.trading.active.as_mut().unwrap();
                let step = job.steps.pop_front().unwrap();
                // The next transaction gets its own fresh-nonce retry.
                job.retried_nonce = false;
                if let Step::Group { orders, .. } = &step
                    && !read_group
                {
                    let job = self.trading.active.as_mut().unwrap();
                    job.group_accepted
                        .extend(orders.iter().map(|p| p.order.id.clone()));
                }
                match step {
                    Step::Position { .. } | Step::CancelProof | Step::RestoreProof => {
                        unreachable!()
                    }
                    Step::Place(orders) | Step::Group { orders, .. } => {
                        for mut p in orders {
                            p.order.last_update = cx.now;
                            // Known before the stream names its native id: the
                            // heal snapshot can drop this row first.
                            let placed = p.order.id.clone();
                            // The stream may have told all of it before this answer.
                            let native = self.account.client_orders.get(&placed);
                            if native.is_some_and(|native| {
                                *native != placed && self.account_order_terminal(native)
                            }) {
                                continue;
                            }
                            self.note_client_order(&placed, &placed);
                            self.account
                                .unnamed_placements
                                .insert(placed, p.order.clone());
                            self.record_placement(p.order.clone());
                            // A live terminal event can overtake the HTTP acknowledgement.
                            if !self.account_order_terminal(&p.order.id)
                                && !cx.store.order(&p.order.id).is_some_and(|o| {
                                    matches!(o.status, OrderStatus::Closed | OrderStatus::Canceled)
                                        || o.filled > 0.0
                                })
                            {
                                cx.store.upsert_order(p.order);
                            }
                        }
                    }
                    Step::Modify(order) => {
                        let captured = self.active_protective_original();
                        self.record_modify(&order.index.to_string(), captured.as_ref());
                    }
                    Step::Cancel(order) => {
                        if let Some(job) = self.trading.active.as_mut()
                            && job.amend.as_ref().is_some_and(|o| o.id == order.id)
                            && cx.store.order(&order.id).is_some_and(|o| {
                                o.filled > order.filled || o.status == OrderStatus::Closed
                            })
                        {
                            job.amend_filled = true;
                        }
                        // Only a protective edit cancels here; plain cancels are a sweep's.
                        let job = self.trading.active.as_mut().unwrap();
                        job.steps.push_front(Step::CancelProof);
                    }
                    Step::Setting {
                        leverage: asked_leverage,
                        isolated: asked_margin,
                        ..
                    } => {
                        if let Effect::Setting {
                            symbol,
                            leverage,
                            isolated,
                        } = submission.effect
                        {
                            self.account_setting_write(&symbol);
                            self.trading.uncertain_settings.remove(&symbol);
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
                            if asked_leverage.is_some() {
                                cx.hold_setting(SettingKey::Leverage(symbol.clone()));
                            }
                            if asked_margin.is_some() {
                                cx.hold_setting(SettingKey::MarginType(symbol.clone()));
                            }
                            self.refresh_account(cx);
                        }
                    }
                }
                if let Some(receipt) = receipt {
                    if !prove_modify {
                        self.trade_await_proof(cx, |deadline, token| {
                            placement::Proof::new(receipt, ids, hashes, shapes, deadline, token)
                                .of_group(read_group)
                        });
                        return;
                    }
                    let (Some(id), Some(hash)) = (ids.first().cloned(), hashes.first().cloned())
                    else {
                        self.trade_finish(cx, uncertain("Invalid Lighter write evidence"));
                        return;
                    };
                    let target = self.trading.active.as_mut().unwrap().modify_target.take();
                    self.trade_await_proof(cx, |deadline, token| {
                        placement::Proof::modify(receipt, id, hash, target, deadline, token)
                    });
                    return;
                }
                let job = self.trading.active.as_mut().unwrap();
                job.effective = true;
                job.effect = None;
                self.refresh_orders(cx);
                if self
                    .trading
                    .active
                    .as_ref()
                    .is_some_and(|job| !job.steps.is_empty())
                {
                    self.trading.active.as_mut().unwrap().delay_ms = 100;
                    self.trade_kick(cx);
                } else {
                    self.trade_kick(cx);
                }
            }
        }
    }

    /// Settle the acknowledged placement or modify call and park its Plan until
    /// the venue proves it; the bound's expiry reports Unknown.
    fn trade_await_proof(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        proof: impl FnOnce(f64, u64) -> placement::Proof,
    ) {
        self.trading.proof_token += 1;
        let token = self.trading.proof_token;
        let job = self.trading.active.as_mut().unwrap();
        job.effect = None;
        let (Some(plan), Some(slot), Some(context)) =
            (job.plan.clone(), job.slot.take(), job.live.take())
        else {
            self.trade_finish(cx, uncertain(UNCERTAIN_RESULT));
            return;
        };
        match cx.serial_plan_settle_wait(&plan, &slot, &context, placement::PROOF_BOUND_MS) {
            Ok(wait) => {
                job.condition = Some(wait);
                job.waiting_plan = true;
                job.handoff = Some(context);
                job.proof = Some(proof(cx.now + f64::from(placement::PROOF_BOUND_MS), token));
            }
            Err(_) => {
                job.slot = Some(slot);
                job.live = Some(context);
                self.trade_finish(cx, uncertain(UNCERTAIN_RESULT));
                return;
            }
        }
        let job = self.trading.active.as_ref().unwrap();
        if !job
            .proof
            .as_ref()
            .is_some_and(placement::Proof::defers_census)
        {
            self.refresh_orders(cx);
        }
        self.proof_poll(cx);
        self.trade_give_way(cx);
    }

    pub(crate) fn trade_failed(&mut self, cx: &mut Cx<'_, Pending>, request: Request, error: &str) {
        if let Request::Reference(read) = request {
            self.trade_reference_rejected(cx, *read, not_sent(error));
            return;
        }
        if self.trading.active.is_none() {
            return;
        }
        self.trading.inflight = false;
        match request {
            Request::Reference(_) => unreachable!("handled reference failure"),
            Request::Approval => {
                self.trade_finish(cx, not_sent(error).kind(ErrorKind::Network));
            }
            Request::RestoreProof => self.trade_finish(
                cx,
                uncertain(format!(
                    "Lighter original put-back is unproven: {error}; check Open Orders"
                )),
            ),
            Request::CancelProof => self.trade_finish(
                cx,
                uncertain(format!(
                    "Lighter cancellation proof unavailable: {error}; check Open Orders"
                )),
            ),
            Request::Nonce if self.sweep_retry_nonce(cx) => {}
            Request::Nonce => self.trade_finish(cx, not_sent(error).kind(ErrorKind::Network)),
            Request::Submit(s) => {
                self.submission_uncertain(cx, &s.effect);
                let error = uncertain(format!(
                    "Lighter didn’t confirm this change: {error}. Check your open orders before trying again."
                ));
                let error = self
                    .note_replacement_lost(&s.effect, error)
                    .kind(ErrorKind::Network);
                if !self.sweep_failed(cx, &error, false) {
                    self.trade_finish(cx, error);
                }
            }
        }
    }

    fn active_protective_original(&self) -> Option<protection::Original> {
        self.trading
            .active
            .as_ref()
            .and_then(|job| job.protection.as_ref())
            .map(|edit| edit.original.clone())
    }
    fn submission_uncertain(&mut self, cx: &mut Cx<'_, Pending>, effect: &Effect) {
        self.trading.next_nonce.invalidate();
        if matches!(effect, Effect::Modify) {
            let id = self
                .trading
                .active
                .as_ref()
                .unwrap()
                .amend
                .as_ref()
                .unwrap()
                .id
                .clone();
            let captured = self.active_protective_original();
            self.record_modify(&id, captured.as_ref());
        }
        // Frame-fed settings come from the data source, which reconciles them.
        if let Effect::Setting { symbol, .. } = effect
            && !cx.frame_fed()
        {
            self.account_setting_write(symbol);
            self.trading
                .uncertain_settings
                .insert(symbol.clone(), self.account_setting_epoch(symbol));
        }
        self.refresh_account(cx);
        self.refresh_orders(cx);
    }

    pub(crate) fn trade_limits_ready(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.trading.waiting_limits
            && let Some(job) = &self.trading.active
        {
            let _ = cx.request_preflight_ready(&job.preflight);
        }
    }

    pub(crate) fn trade_position_symbol(&self, serial: u64) -> Option<&String> {
        let wait = self
            .trading
            .position_wait
            .as_ref()
            .filter(|w| w.serial == serial)?;
        let job = self
            .trading
            .active
            .as_ref()
            .filter(|j| j.command == wait.command)?;
        match job.steps.front()? {
            Step::Position { symbol, .. } => Some(symbol),
            _ => None,
        }
    }
    fn own_margin_type(&self, cx: &Cx<'_, Pending>, symbol: &str) -> Option<MarginType> {
        (cx.store.setting(symbol).and_then(|s| s.margin_type))
            .or_else(|| self.isolated_only(symbol).then_some(MarginType::Isolated))
    }
    /// One action carries leverage and margin mode, so the half the active change was not given
    /// must be the account's own. True while that is not read yet.
    fn setting_unread(&self, cx: &Cx<'_, Pending>) -> bool {
        let Some(job) = self
            .trading
            .active
            .as_ref()
            .filter(|job| job.plan.is_none())
        else {
            return false;
        };
        let Some(Step::Setting { symbol, .. }) = job.steps.front() else {
            return false;
        };
        cx.store.market(symbol).is_some()
            && (self.account.account_index.is_none() || self.own_margin_type(cx, symbol).is_none())
    }
    /// The account read ended, well or not: the change goes on, or is refused.
    pub(crate) fn trade_setting_ready(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.trading.setting_wait
            && let Some(job) = &self.trading.active
        {
            let _ = cx.request_preflight_ready(&job.preflight);
        }
    }
    /// Frame-fed: the data source reads the account, and this frame may carry the setting.
    pub(crate) fn trade_setting_ingested(&mut self, cx: &mut Cx<'_, Pending>) {
        if !self.setting_unread(cx) {
            self.trade_setting_ready(cx);
        }
    }
    fn refuse_unread_setting(&mut self, cx: &mut Cx<'_, Pending>) {
        let text = if self.account.account_index.is_none() {
            "Lighter account is not loaded yet"
        } else {
            SETTING_UNREAD
        };
        self.trade_finish(cx, not_sent(text));
    }
    pub(crate) fn trade_account_ready(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        serial: u64,
        confirmed: bool,
    ) {
        if self.trading.position_wait.is_none() {
            return;
        }
        if self.trade_position_symbol(serial).is_none() {
            return;
        }
        if let Some(wait) = self.trading.position_wait.as_mut() {
            wait.confirmed = Some(confirmed);
        }
        if let Some(job) = &self.trading.active {
            if let Some(wait) = &job.condition {
                let _ = cx.release_condition_wait(wait);
            } else {
                let _ = cx.request_preflight_ready(&job.preflight);
            }
        }
    }
    /// An amend's replacement failed after its cancel landed: the order no longer rests.
    fn note_replacement_lost(&self, effect: &Effect, mut error: VenueError) -> VenueError {
        if matches!(effect, Effect::Place)
            && let Some(job) = self.trading.active.as_ref()
            && job.effective
            && job.ids.is_empty()
            && let Some(old) = &job.amend
        {
            let unknown = error.outcome == Some(Outcome::Unknown);
            // The protective plan presents Unknown with an Open Orders check.
            // An unproven replacement must not acquire a no-stop message.
            if unknown && job.protection.is_some() {
                return error;
            }
            let gone = if matches!(old.kind, OrderType::StopLoss | OrderType::TakeProfit) {
                safe_cex_engine::error::stop_gone_text(&old.symbol, old.side, old.kind, unknown)
            } else {
                safe_cex_engine::error::order_gone_text(&old.symbol, unknown)
            };
            error.message = safe_cex_engine::error::with_detail(&gone, &error.message);
        }
        error
    }

    fn decoded_unknown_telemetry(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        status: u16,
        error: &VenueError,
    ) {
        // Engine-sealed HTTP/transport failures never enter the submission decoder.
        if let Some(job) = self.trading.active.as_mut()
            && let Some(request) = job.submission_request
        {
            job.unknown_reported = true;
            let placed = job.unknown_journal().placed;
            let event =
                crate::telemetry::unknown(job.command, request, Some(status), error, &placed);
            cx.event(event.level, event.code, event.message, event.fields);
        }
    }

    fn trade_finish(&mut self, cx: &mut Cx<'_, Pending>, error: impl Into<VenueError>) {
        let mut error = error.into();
        if self.sweep_ended(cx, &error) {
            return;
        }
        if error.outcome == Some(Outcome::NotSent)
            && let Some(job) = self.trading.active.as_mut()
        {
            job.head_refused = true;
        }
        // An acknowledged group leg the stream has not proved may rest, so any
        // failure after it is Unknown, as `trade_group_unconfirmed` (TEAL-913).
        if error.outcome != Some(Outcome::Unknown)
            && let Some(job) = self.trading.active.as_ref()
            && !job.group_proven()
        {
            if let Some(plan) = &job.plan {
                let _ = cx.inherit_plan_uncertainty(plan);
            }
            error.outcome = Some(Outcome::Unknown);
            self.trading.doubt_nonce();
            self.refresh_orders(cx);
        }
        if self.protective_finish(cx, &mut error) {
            return;
        }
        if let Some(wait) = self.trading.position_wait.take() {
            self.trading.retired_snapshot = Some(wait.serial);
        }
        if let Some(timer) = self.trading.proof_timer.take() {
            cx.clear_timer(timer);
        }
        self.trading.waiting_limits = false;
        self.trading.setting_wait = false;
        if let Some(job) = self.trading.active.take() {
            if job.effect.is_some() {
                self.trading.next_nonce.invalidate();
            }
            let mut error = error;
            let journal = (error.outcome == Some(Outcome::Unknown)).then(|| job.unknown_journal());
            if let Some(journal) = &journal {
                error
                    .venue_message
                    .get_or_insert_with(|| error.message.clone().into());
                let base = if job.protection.is_some() || job.amend.is_some() {
                    protection_unknown_text(&error.message)
                } else {
                    UNKNOWN_TEXT.into()
                };
                error.message = journal.words(&base);
                if !journal.unknown.is_empty()
                    && !job.unknown_reported
                    && let Some(request) = job.submission_request
                {
                    let event = crate::telemetry::unknown(
                        job.command,
                        request,
                        None,
                        &error,
                        &journal.placed,
                    );
                    cx.event(event.level, event.code, event.message, event.fields);
                }
            } else if !job.ids.is_empty() && job.stopped.is_none() {
                let indexes = job.ids.join_with(",");
                error.message = format!("{}{PLACED_INDEXES}{indexes}", error.message);
            }
            if (job.effective || !job.ids.is_empty())
                && matches!(error.outcome, Some(Outcome::Rejected | Outcome::NotSent))
            {
                error.outcome = None;
            }
            if let Some(plan) = &job.plan
                && (job.protection.is_some() || error.outcome == Some(Outcome::Unknown))
            {
                // Re-presents the venue path's own already-composed message
                // (e.g. `not_sent("Lighter stop not changed: trigger crossed")`
                // from protective_edits::protection) on top of a definite leg
                // failure like `21104 invalid nonce`. Uses the override entry
                // point because the outcome here is typically `Rejected`.
                let _ = cx.override_plan_failure_message(plan, error.message.clone());
            }
            if let Some(plan) = &job.plan {
                if let (Some(slot), Some(context)) = (&job.slot, &job.live) {
                    let _ = cx.finish_plan_call(plan, slot, context);
                }
                let _ = cx.fail_plan(plan, error);
            } else {
                if let Some(context) = &job.live {
                    let _ = cx.finish_http_context(context);
                }
                let _ = cx.fail_preflight(&job.preflight, error);
            }
        }
        self.trade_wake_next(cx);
    }

    pub(crate) fn trade_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) -> bool {
        if self.proof_timer(cx, timer) {
            return true;
        }
        if self.trading.timer != Some(timer) {
            return false;
        }
        self.trading.timer = None;
        self.trade_kick(cx);
        true
    }

    fn mint_id(&mut self, cx: &Cx<'_, Pending>) -> Result<u64, String> {
        if self.trading.next_id >= MAX_CLIENT_INDEX {
            return Err("Lighter client order index namespace exhausted.".into());
        }
        let mut random = [0; 2];
        cx.fill_entropy(&mut random)?;
        let candidate = ((u128::from(cx.now as u64) * 100
            + u128::from(u16::from_le_bytes(random) % 100))
            % u128::from(MAX_CLIENT_INDEX)) as u64;
        // Every lot, bracket leg and batch shares this instance reservation.
        // Failed or uncertain sends never release an already prepared index.
        self.trading.next_id = candidate.max(self.trading.next_id + 1);
        Ok(self.trading.next_id)
    }

    fn prepare_orders(
        &mut self,
        cx: &Cx<'_, Pending>,
        orders: Vec<PlaceOrderOpts>,
    ) -> Result<VecDeque<Step>, String> {
        if orders
            .iter()
            .any(|o| o.bybit_bbo.is_some() || o.bybit_slippage_tolerance_ticks.is_some())
        {
            return Err("Bybit BBO and TickSize controls are not supported by Lighter".into());
        }
        // AGT-115: legs attach only to a limit/market entry; any other entry would be placed
        // without them, so refuse the whole command first. A reduce-only order with legs
        // never reaches the venue: the engine refuses it for every venue (AGT-120).
        if orders
            .iter()
            .any(PlaceOrderOpts::stop_entry_with_attached_legs)
        {
            return Err(safe_cex_engine::model::stop_entry_legs_refusal("Lighter"));
        }
        let batch = orders.len() > 1
            && orders.iter().all(|o| {
                o.symbol == orders[0].symbol
                    && o.kind == OrderType::Limit
                    && !o.reduce_only.unwrap_or(false)
                    && o.stop_loss.is_none()
                    && o.take_profit.is_none()
                    && cx
                        .store
                        .market(&o.symbol)
                        .is_some_and(|m| o.amount <= m.limits.amount.max)
            });
        let mut steps = VecDeque::new();
        let mut batched = Vec::new();
        for opts in orders {
            // The venue accepts a reduce-only with no position, then silently drops it.
            if matches!(opts.kind, OrderType::Limit | OrderType::Market)
                && opts.reduce_only.unwrap_or(false)
                && !has_position(cx, &opts.symbol, opts.side)
            {
                steps.push_back(Step::Position {
                    symbol: opts.symbol.clone(),
                    side: opts.side,
                    requested: false,
                });
            }
            if opts.kind == OrderType::Limit
                && !opts.reduce_only.unwrap_or(false)
                && (opts.stop_loss.is_some() || opts.take_profit.is_some())
            {
                steps.push_back(self.prepare_group(cx, &opts)?);
                continue;
            }
            let bracket = matches!(opts.kind, OrderType::Limit | OrderType::Market)
                && !opts.reduce_only.unwrap_or(false);
            let prepared = self.prepare_one(cx, &opts)?;
            if batch {
                batched.extend(prepared);
            } else {
                steps.extend(prepared.into_iter().map(|p| Step::Place(vec![p])));
            }
            if bracket {
                for (kind, trigger) in [
                    (OrderType::StopLoss, opts.stop_loss),
                    (OrderType::TakeProfit, opts.take_profit),
                ] {
                    if let Some(trigger) = trigger {
                        let mut child = opts.clone();
                        child.kind = kind;
                        child.side = opts.side.opposite();
                        child.price = Some(trigger);
                        child.trigger_price = Some(trigger);
                        child.stop_loss = None;
                        child.take_profit = None;
                        child.reduce_only = Some(true);
                        child.time_in_force = Some(TimeInForce::ImmediateOrCancel);
                        steps.extend(
                            self.prepare_one(cx, &child)?
                                .into_iter()
                                .map(|p| Step::Place(vec![p])),
                        );
                    }
                }
            }
        }
        if batch && !batched.is_empty() {
            steps.push_back(Step::Place(batched));
        }
        Ok(steps)
    }

    /// TS d94e9d744f1: a limit entry with protections is one grouped transaction,
    /// OTO (1) with one child or OTOCO (3) with both, parent then SL then TP.
    fn prepare_group(
        &mut self,
        cx: &Cx<'_, Pending>,
        opts: &PlaceOrderOpts,
    ) -> Result<Step, String> {
        const SPLIT: &str =
            "Lighter attached TP/SL limit orders cannot be split into multiple native lots.";
        let mut orders = self.prepare_one(cx, opts)?;
        if orders.len() != 1 {
            return Err(SPLIT.into());
        }
        for (kind, trigger) in [
            (OrderType::StopLoss, opts.stop_loss),
            (OrderType::TakeProfit, opts.take_profit),
        ] {
            let Some(trigger) = trigger else {
                continue;
            };
            let mut child = opts.clone();
            child.kind = kind;
            child.side = opts.side.opposite();
            child.price = Some(trigger);
            child.trigger_price = Some(trigger);
            child.stop_loss = None;
            child.take_profit = None;
            child.reduce_only = Some(true);
            child.time_in_force = Some(TimeInForce::ImmediateOrCancel);
            let mut leg = self.prepare_native(cx, &child, true)?;
            if leg.len() != 1 {
                return Err(SPLIT.into());
            }
            let mut leg = leg.pop().ok_or(SPLIT)?;
            // Children close the filled parent: native amount zero.
            leg.native.amount = 0;
            orders.push(leg);
        }
        Ok(Step::Group {
            grouping: if orders.len() == 3 { 3 } else { 1 },
            orders,
        })
    }

    /// The edit of a whole-position stop: one leg priced as placement prices it, sent with
    /// native amount 0 so it keeps closing the whole position, like a bracket's legs.
    fn prepare_tied(
        &mut self,
        cx: &Cx<'_, Pending>,
        mut opts: PlaceOrderOpts,
        old: &Order,
    ) -> Result<VecDeque<Step>, String> {
        let market = cx
            .store
            .market(&opts.symbol)
            .ok_or_else(|| format!("Market {} not found", opts.symbol))?;
        // Sizes only the pricing; the amount sent is 0.
        opts.amount = market.precision.amount;
        let mut legs = self.prepare_native(cx, &opts, true)?;
        let (Some(mut leg), true) = (legs.pop(), legs.is_empty()) else {
            return Err("Lighter stop not changed: split edit unsupported".into());
        };
        leg.native.amount = 0;
        leg.order.amount = old.amount;
        leg.order.remaining = old.remaining;
        Ok(VecDeque::from([Step::Place(vec![leg])]))
    }

    fn prepare_one(
        &mut self,
        cx: &Cx<'_, Pending>,
        opts: &PlaceOrderOpts,
    ) -> Result<Vec<Prepared>, String> {
        self.prepare_native(cx, opts, false)
    }

    fn prepare_native(
        &mut self,
        cx: &Cx<'_, Pending>,
        opts: &PlaceOrderOpts,
        parent_sized: bool,
    ) -> Result<Vec<Prepared>, String> {
        let market = cx
            .store
            .market(&opts.symbol)
            .ok_or_else(|| format!("Market {} not found", opts.symbol))?;
        let meta = self
            .metadata
            .get(&opts.symbol)
            .ok_or("Lighter market metadata missing")?;
        let market_id = market_id(cx, &opts.symbol)?;
        if !opts.amount.is_finite() || opts.amount <= 0.0 {
            return Err("Invalid Lighter order amount".into());
        }
        let amount = num::adjust(opts.amount, market.precision.amount);
        let conditional = matches!(opts.kind, OrderType::StopLoss | OrderType::TakeProfit);
        let is_market = opts.kind == OrderType::Market;
        if opts.kind == OrderType::Conditional {
            return Err("Lighter opening conditional orders are unsupported".into());
        }
        if opts.kind == OrderType::TrailingStopLoss {
            return Err("Lighter trailing stops are unsupported".into());
        }
        let trigger = if conditional {
            opts.trigger_price.or(opts.price).unwrap_or(0.0)
        } else {
            0.0
        };
        if conditional && (!trigger.is_finite() || trigger <= 0.0) {
            return Err("Trigger price is required for conditional Lighter orders".into());
        }
        let trigger = num::adjust(trigger, market.precision.price);
        let price = if is_market {
            let ticker = cx
                .store
                .ticker(&opts.symbol)
                .ok_or("No live Lighter price available for market-style order")?;
            let (side, other) = if opts.side == OrderSide::Buy {
                (ticker.ask, ticker.bid)
            } else {
                (ticker.bid, ticker.ask)
            };
            let midpoint = if ticker.ask > 0.0 && ticker.bid > 0.0 {
                (ticker.ask + ticker.bid) / 2.0
            } else {
                0.0
            };
            [
                side,
                ticker.mark,
                ticker.last,
                ticker.index,
                midpoint,
                other,
            ]
            .into_iter()
            .find(|p| p.is_finite() && *p > 0.0)
            .ok_or("No live Lighter price available for market-style order")?
                * if opts.side == OrderSide::Buy {
                    1.02
                } else {
                    0.98
                }
        } else if conditional {
            let slip = opts
                .max_slippage_pct
                .filter(|v| v.is_finite() && *v >= 0.0)
                .or_else(|| {
                    (self.options.stop_slippage_pct.is_finite()
                        && self.options.stop_slippage_pct >= 0.0)
                        .then_some(self.options.stop_slippage_pct)
                })
                .unwrap_or(1.0)
                .min(50.0);
            trigger
                * if opts.side == OrderSide::Buy {
                    1.0 + slip / 100.0
                } else {
                    1.0 - slip / 100.0
                }
        } else {
            opts.price.unwrap_or(0.0)
        };
        let price = num::adjust(price, market.precision.price);
        if !price.is_finite() || price <= 0.0 || amount <= 0.0 {
            return Err("Invalid Lighter order price or amount".into());
        }
        let size_decimals = meta.size_decimals;
        let price_decimals = meta.price_decimals;
        let min_quote = meta.min_quote;
        let max = market.limits.amount.max;
        let min = market.limits.amount.min;
        if !max.is_finite() || max <= 0.0 {
            return Err("Invalid Lighter market maximum size".into());
        }
        let least = if is_market { 0.0 } else { min };
        let amounts = num::split_lots(amount, max, least, market.precision.amount, 10_000)
            .ok_or("Lighter order would create too many lots")?;
        let tif = if conditional {
            Some(TimeInForce::ImmediateOrCancel)
        } else {
            opts.time_in_force
        };
        let time_in_force = if is_market
            || matches!(
                tif,
                Some(TimeInForce::ImmediateOrCancel | TimeInForce::FillOrKill)
            ) {
            0
        } else if tif == Some(TimeInForce::PostOnly) {
            2
        } else {
            1
        };
        let kind = match opts.kind {
            OrderType::Limit => 0,
            OrderType::Market => 1,
            OrderType::StopLoss => 2,
            OrderType::TakeProfit => 4,
            OrderType::Conditional | OrderType::TrailingStopLoss => unreachable!(),
        };
        let scaled_price = u32::try_from(scale(price, price_decimals)?)
            .map_err(|_| "Lighter price exceeds uint32 range")?;
        let scaled_trigger = u32::try_from(scale(trigger, price_decimals)?)
            .map_err(|_| "Lighter trigger exceeds uint32 range")?;
        let mut out = Vec::new();
        for amount in amounts {
            if amount <= 0.0
                || (!is_market && !parent_sized && (amount < min || amount * price < min_quote))
            {
                return Err(format!(
                    "Lighter order lot is below exchange minimums for {}",
                    opts.symbol
                ));
            }
            let scaled_amount = scale(amount, size_decimals)?;
            if scaled_amount == 0 {
                return Err("Lighter amount rounds to zero".into());
            }
            let id = self.mint_id(cx)?;
            let order = Order {
                id: id.to_string(),
                parent_id: None,
                status: OrderStatus::Open,
                symbol: opts.symbol.clone(),
                kind: opts.kind,
                side: opts.side,
                price: if conditional { trigger } else { price },
                amount,
                filled: 0.0,
                remaining: amount,
                reduce_only: opts.reduce_only.unwrap_or(false),
                close: opts.close,
                client_order_id: None,
                time_in_force: tif,
                last_update: cx.now,
                trigger_type: opts.trigger_type,
                take_profit: None,
                stop_loss: None,
                extra: None,
            };
            out.push(Prepared {
                native: sign::Order {
                    order_id: id,
                    market_id,
                    is_buy: opts.side == OrderSide::Buy,
                    price: scaled_price,
                    amount: scaled_amount,
                    order_type: kind,
                    time_in_force,
                    reduce_only: order.reduce_only,
                    trigger_price: scaled_trigger,
                    order_expiry: None,
                },
                order,
            });
        }
        Ok(out)
    }
}

fn market_id(cx: &Cx<'_, Pending>, symbol: &str) -> Result<u32, String> {
    cx.store
        .market(symbol)
        .and_then(|m| m.id.parse::<u32>().ok())
        .filter(|n| *n <= 32767 && *n != 255)
        .ok_or_else(|| format!("Invalid Lighter perps market {symbol}"))
}
fn has_position(cx: &Cx<'_, Pending>, symbol: &str, side: OrderSide) -> bool {
    cx.store.positions().iter().any(|p| {
        p.symbol == symbol
            && p.contracts > 0.0
            && ((p.side == PositionSide::Long) == (side == OrderSide::Sell))
    })
}
fn scale(value: f64, decimals: u32) -> Result<u64, String> {
    let n = (value * 10_f64.powi(i32::try_from(decimals).map_err(|_| "Invalid Lighter decimals")?))
        .round();
    if !n.is_finite() || !(0.0..=9_007_199_254_740_991.0).contains(&n) {
        return Err("Lighter scaled number exceeds safe integer range".into());
    }
    Ok(n as u64)
}
fn snap_leverage(requested: f64) -> f64 {
    [1.0, 2.0, 3.0, 5.0, 10.0, 15.0, 20.0, 25.0, 30.0, 50.0]
        .into_iter()
        .min_by(|a, b| (requested - a).abs().total_cmp(&(requested - b).abs()))
        .unwrap()
}
/// Lighter lets a maker-only key send only 0ms speed-bump transactions.
const MAKER_ONLY_MESSAGE: &str = "This Lighter API key is maker-only, which allows only post-only orders and cancels; change leverage or place market and stop orders from a key that is not maker-only";
const UNCERTAIN_RESULT: &str =
    "Lighter didn’t confirm this change. Check your open orders before trying again.";

/// Refused before any transaction was sent.
fn not_sent(message: impl Into<String>) -> VenueError {
    VenueError::new(message).outcome(Outcome::NotSent)
}
/// The submission may have executed; callers must reconcile before resending.
/// A code in a 200 that refuses one placement; any other stays Unknown. 21728 (duplicate
/// client index) and 29500 (internal) are not here, so they stay Unknown too.
/// docs.lighter.xyz/developers/reference/data-structures-constants-and-errors.md
fn documented_place_refusal(code: u64) -> bool {
    matches!(
        code,
        20001 | 20008 | 20011 | 20013
            | 21100..=21102 | 21104 | 21107..=21112 | 21120 | 21122 | 21123
            | 21149 | 21150 | 21153..=21155 | 21159 | 21161..=21163
            | 21301 | 21304 | 21305
            | 21506..=21508 | 21511 | 21515 | 21518 | 21520 | 21521
            | 21601 | 21602 | 21605 | 21613 | 21618 | 21631 | 21632 | 21638
            | 21701..=21706 | 21710..=21712 | 21717..=21723 | 21727 | 21729
            | 21733..=21735 | 21738..=21741 | 21743..=21745 | 21747 | 21748 | 21752
            | 52001 | 52002 | 62007..=62009
    )
}
fn uncertain(message: impl Into<String>) -> VenueError {
    VenueError::new(message).outcome(Outcome::Unknown)
}

/// A native pre-I/O refusal settles only the genuine Mutation entry.
fn refuse(cx: &mut Cx<'_, Pending>, error: VenueError) {
    cx.refuse_command(Operation::Mutation, error);
}

pub(crate) fn serial_call(operation: Operation) -> SerialCall {
    SerialCall {
        auth: CallAuth::Preflight,
        operation,
        timeout_ms: 20_000,
        attempts: 1,
        pacing: None,
    }
}
impl Trading {
    fn jobs(&self) -> impl Iterator<Item = &Job> {
        let aside = self.aside.iter().filter_map(|aside| aside.active.as_ref());
        (self.active.iter())
            .chain(aside)
            .chain(self.parked.iter().map(|parked| &parked.job))
            .chain(self.queue.iter())
    }
    fn jobs_mut(&mut self) -> impl Iterator<Item = &mut Job> {
        let aside = (self.aside.iter_mut()).filter_map(|aside| aside.active.as_mut());
        (self.active.iter_mut())
            .chain(aside)
            .chain(self.parked.iter_mut().map(|parked| &mut parked.job))
            .chain(self.queue.iter_mut())
    }
    /// A transaction of the active job may fail without using its nonce, so the next write reads
    /// Lighter's own. Not once Lighter accepted a later one, which proves that it was used; nor
    /// while one is on its way: its answer tells, and a read now could miss it and give its nonce
    /// out again.
    fn doubt_nonce(&mut self) {
        let own = self.active.as_ref().and_then(|job| job.sent_nonce);
        self.doubt_nonce_from(own);
    }
    /// `doubt_nonce` for a transaction sent with nonce `own`.
    fn doubt_nonce_from(&mut self, own: Option<u64>) {
        let proven = own.is_some_and(|own| self.accepted_nonce.is_some_and(|last| last > own));
        let sending = (self.aside.as_ref())
            .and_then(|aside| aside.active.as_ref())
            .is_some_and(|job| job.effect.is_some());
        if !proven && !sending {
            self.next_nonce.invalidate();
        }
    }
    /// The nonce to go on from when Lighter says `read`: its count may not have the transactions yet
    /// that it accepted and has not confirmed. After a nonce refusal only its own count holds.
    fn nonce_from(&self, read: u64) -> u64 {
        if self.active.as_ref().is_some_and(|job| job.retried_nonce) {
            return read;
        }
        let unclear = self.parked.iter().map(|parked| &parked.job);
        let unclear = unclear.filter(|job| job.waits_for_proof());
        let last = unclear.filter_map(|job| job.accepted_nonce).max();
        last.map_or(read, |last| read.max(last + 1))
    }
}
impl Lighter {
    /// Runs `act` on a parked job as if it were the active one. Nothing is sent meanwhile.
    fn trade_attend(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        at: usize,
        act: impl FnOnce(&mut Self, &mut Cx<'_, Pending>),
    ) {
        let trading = &mut self.trading;
        let Parked { job, timer } = trading.parked.remove(at);
        trading.aside = Some(Aside {
            active: trading.active.replace(job),
            timer: std::mem::replace(&mut trading.proof_timer, timer),
            inflight: std::mem::take(&mut trading.inflight),
            waiting_limits: std::mem::take(&mut trading.waiting_limits),
            setting_wait: std::mem::take(&mut trading.setting_wait),
            position_wait: trading.position_wait.take(),
        });
        act(self, cx);
        let trading = &mut self.trading;
        let own = trading.aside.take().expect("the active job's side");
        let job = std::mem::replace(&mut trading.active, own.active);
        let timer = std::mem::replace(&mut trading.proof_timer, own.timer);
        trading.inflight = own.inflight;
        trading.waiting_limits = own.waiting_limits;
        trading.setting_wait = own.setting_wait;
        trading.position_wait = own.position_wait;
        match (job, timer) {
            (Some(job), timer) => trading.parked.insert(at, Parked { job, timer }),
            (None, Some(timer)) => cx.clear_timer(timer),
            (None, None) => {}
        }
        if self.trading.active.is_some() {
            self.trade_give_way(cx);
        } else {
            self.trade_wake_next(cx);
        }
    }

    /// Runs `act` on the parked job that `is` names. False when none is.
    fn trade_attend_to(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        is: impl Fn(&Parked) -> bool,
        act: impl FnOnce(&mut Self, &mut Cx<'_, Pending>),
    ) -> bool {
        let Some(at) = self.trading.parked.iter().position(is) else {
            return false;
        };
        self.trade_attend(cx, at, act);
        true
    }

    /// An active job that only waits for its proof lets a waiting cancel, or a parked placement
    /// whose next order may go, take its place.
    fn trade_give_way(&mut self, cx: &mut Cx<'_, Pending>) {
        let trading = &mut self.trading;
        let wanted = trading.next_cancel().is_some()
            || trading.parked.iter().any(|parked| parked.job.may_go_on());
        if !wanted
            || trading.aside.is_some()
            || trading.inflight
            || trading.position_wait.is_some()
            || trading.setting_wait
            || !(trading.active.as_ref()).is_some_and(Job::gives_way)
        {
            return;
        }
        if let Some(job) = trading.active.take() {
            let timer = trading.proof_timer.take();
            trading.parked.push(Parked { job, timer });
        }
        self.trade_wake_next(cx);
    }

    /// A parked job is the active one again. One whose order was confirmed goes on.
    fn trade_unpark(&mut self, cx: &mut Cx<'_, Pending>, at: usize) {
        let Parked { job, timer } = self.trading.parked.remove(at);
        let goes_on = job.may_go_on();
        self.trading.active = Some(job);
        self.trading.proof_timer = timer;
        if !goes_on {
            return;
        }
        if self.proof_hold_for_position(cx) {
            if let Some(timer) = self.trading.proof_timer.take() {
                cx.clear_timer(timer);
            }
        } else if self.trading.proof_timer.is_none()
            && let Some(job) = &self.trading.active
            && let Some(wait) = &job.condition
        {
            let _ = cx.release_condition_wait(wait);
        }
    }

    /// Why the active placement's next order may not go: the trader cancelled everything.
    fn trade_stopped(&self, cx: &Cx<'_, Pending>) -> Option<VenueError> {
        let job = self.trading.active.as_ref().filter(|job| job.asked > 0)?;
        let unsent = job.unsent();
        let reason = match unsent {
            0 => return None,
            all if all == job.asked => cx.placement_dropped(job.command),
            _ => cx.placement_over(job.command),
        }?;
        let placed = job.asked - unsent;
        Some(safe_cex_engine::stopped_early(
            placed, job.asked, unsent, reason,
        ))
    }

    fn trade_context(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        operation: Operation,
        intent: Option<safe_cex_engine::classify::Intent>,
    ) -> Option<Context> {
        let job = self.trading.active.as_mut()?;
        if let Some(plan) = &job.plan
            && job.live.is_none()
            && job.slot.is_none()
            && let Some(handoff) = job.handoff.take()
        {
            // Only from the released proof's ready callback; the leg is definitive.
            match cx.continue_settled_serial_plan(plan, &handoff, serial_call(operation)) {
                Ok(slot) => {
                    job.slot = Some(slot);
                    job.delay_ms = 0;
                }
                Err(error) => {
                    self.trade_finish(cx, error.venue_error());
                    return None;
                }
            }
        }
        let job = self.trading.active.as_mut()?;
        let result = if let Some(plan) = &job.plan {
            if job.live.is_some() {
                let context = job.live.take().unwrap();
                let slot = job.slot.take().unwrap();
                if job.delay_ms > 0 {
                    let delay = std::mem::take(&mut job.delay_ms);
                    match cx.continue_serial_plan_after(
                        plan,
                        &slot,
                        &context,
                        delay,
                        serial_call(operation),
                    ) {
                        Ok(()) => {
                            job.waiting_plan = true;
                            self.trading.inflight = false;
                            return None;
                        }
                        Err(error) => Err(error),
                    }
                } else {
                    cx.continue_serial_plan(plan, &slot, &context, serial_call(operation))
                        .and_then(|slot| {
                            let context = Self::trade_plan_context(cx, plan, &slot, intent)?;
                            job.slot = Some(slot);
                            Ok(context)
                        })
                }
            } else if let Some(slot) = &job.slot {
                Self::trade_plan_context(cx, plan, slot, intent)
            } else {
                return None;
            }
        } else if operation == Operation::Read
            // Independent writes are lent only to a Plan that is already admitted.
            && !job.sweep.as_ref().is_some_and(|sweep| sweep.unlent)
        {
            cx.preflight_read_context(
                &job.preflight,
                Policy {
                    operation,
                    credential: job
                        .protection
                        .as_ref()
                        .and(self.account.identity.as_ref())
                        .map(crate::primary_credential),
                    timeout_ms: 20_000,
                    pacing: None,
                    retry: RetryPolicy::Never,
                },
                safe_cex_engine::request_context::plan::CallTerms {
                    timeout_ms: 20_000,
                    attempts: 1,
                    wait_ms: 0,
                    retry_window: safe_cex_engine::request_context::plan::RetryWindow::FreshAttempt,
                },
            )
        } else {
            let credential = crate::primary_credential(self.account.identity.as_ref()?);
            cx.admit_serial_plan(
                &job.preflight,
                serial_call(operation),
                SerialPolicy {
                    credential: Some(credential),
                    pacing: None,
                    refusals_complete: true,
                },
            )
            .and_then(|(plan, slot)| {
                let context = Self::trade_plan_context(cx, &plan, &slot, intent)?;
                job.plan = Some(plan);
                job.slot = Some(slot);
                Ok(context)
            })
        };
        match result {
            Ok(context) => {
                self.trading.active.as_mut().unwrap().live = Some(context.clone());
                Some(context)
            }
            Err(error) => {
                self.trade_finish(cx, error.venue_error());
                None
            }
        }
    }
    fn trade_plan_context(
        cx: &mut Cx<'_, Pending>,
        plan: &Plan,
        slot: &Slot,
        intent: Option<safe_cex_engine::classify::Intent>,
    ) -> Result<Context, safe_cex_engine::request_context::Error> {
        match intent {
            Some(intent) => cx.plan_leg_context_with_intent(plan, slot, intent),
            None => cx.plan_leg_context(plan, slot),
        }
    }
    fn trade_read(&mut self, cx: &mut Cx<'_, Pending>, url: String, request: Request) {
        let Some(context) = self.trade_context(cx, Operation::Read, None) else {
            return;
        };
        self.trading.inflight = true;
        if self.trading.active.as_ref().unwrap().protection.is_some() {
            let recipe = self.auth_recipe(
                self.account.identity.clone().unwrap(),
                sign::AuthPlacement::Header,
            );
            match recipe {
                Ok(recipe) => {
                    if let Err((_, error)) = cx.request_signed_managed(
                        context,
                        None,
                        Method::Get,
                        url,
                        None,
                        recipe,
                        Pending::Trade(request),
                    ) {
                        self.trading.inflight = false;
                        self.trade_finish(cx, error.venue_error());
                    }
                }
                Err(error) => {
                    self.trading.inflight = false;
                    self.trade_finish(cx, not_sent(error));
                }
            }
            return;
        }
        if let Err((_, error)) = cx.request_managed(
            context,
            None,
            Method::Get,
            url,
            None,
            Pending::Trade(request),
        ) {
            self.trading.inflight = false;
            self.trade_finish(cx, error.venue_error());
        }
    }
    fn trade_read_finished(&mut self, cx: &mut Cx<'_, Pending>, context: &Context) {
        if self
            .trading
            .active
            .as_ref()
            .is_some_and(|job| job.plan.is_none())
        {
            let preflight = &self.trading.active.as_ref().unwrap().preflight;
            if let Err(error) = cx.finish_preflight_call(preflight, context) {
                self.trade_finish(cx, error.venue_error());
                return;
            }
            self.trading.active.as_mut().unwrap().live = None;
        }
    }
    fn trade_refusal(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        context: &Context,
        code: u64,
        venue: &str,
        message: &str,
    ) -> bool {
        match Self::record_refusal(cx, context, code, venue, message) {
            Ok(()) => true,
            Err(error) => {
                self.trade_finish(cx, error.venue_error());
                false
            }
        }
    }

    /// `venue` is the venue's own text, journaled as the venue message; `message` is
    /// what the user is shown.
    pub(crate) fn record_refusal(
        cx: &mut Cx<'_, Pending>,
        context: &Context,
        code: u64,
        venue: &str,
        message: &str,
    ) -> Result<(), safe_cex_engine::request_context::Error> {
        let table = CodeTable {
            rows: &[Row {
                key: Key::Range(0, i64::MAX),
                verdict: Verdict::Refused(ErrorKind::Rejected),
                only: None,
            }],
            success: &[],
            status: &[],
            unlisted: Verdict::Unknown(None),
        };
        let native = Native {
            code: NativeCode::Int(code as i64),
            message: venue,
        };
        cx.classify_write(context, &table, Some(&native), message)
            .and_then(|fact| {
                cx.http_write_fact(
                    context,
                    WriteFact::Failed {
                        fact,
                        known_effects: false,
                    },
                    None,
                )
            })
            .map(|_| ())
    }

    /// The next job once no other is active. While some are parked, a cancel that no close or stop was
    /// queued before (`Trading::next_cancel`) goes first, then one whose next order may go, then the one that waits longest; other commands wait for them all.
    fn trade_wake_next(&mut self, cx: &mut Cx<'_, Pending>) {
        let trading = &self.trading;
        if trading.aside.is_some() || trading.active.is_some() {
            return;
        }
        let next = if trading.parked.is_empty() {
            trading.queue.front()
        } else {
            trading.next_cancel().map(|at| &trading.queue[at])
        };
        if let Some(job) = next {
            let _ = cx.request_preflight_ready(&job.preflight);
        } else if !trading.parked.is_empty() {
            let mut parked = trading.parked.iter();
            let at = parked.position(|parked| parked.job.may_go_on());
            self.trade_unpark(cx, at.unwrap_or(0));
        }
    }
    pub(crate) fn trade_preflight_ready(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        preflight: &Preflight,
    ) {
        self.settle_retired_trades(cx);
        if self.trading.active.is_none() {
            let trading = &mut self.trading;
            let mut queue = trading.queue.iter();
            let at = queue.position(|job| job.preflight.owner() == preflight.owner());
            let goes = at.filter(|at| {
                *at == 0 && trading.parked.is_empty() || Some(*at) == trading.next_cancel()
            });
            let Some(at) = goes else {
                let _ = cx.park_preflight_for(preflight, None);
                return;
            };
            trading.active = trading.queue.remove(at);
        }
        if !self
            .trading
            .active
            .as_ref()
            .is_some_and(|job| job.preflight.owner() == preflight.owner())
        {
            let _ = cx.park_preflight_for(preflight, None);
            return;
        }
        if std::mem::take(&mut self.trading.waiting_limits) {
            if self.limits_standard() {
                self.trade_finish(cx, not_sent(TIER_MESSAGE));
                return;
            }
            self.trading.active.as_mut().unwrap().builder_stage = 1;
        }
        if std::mem::take(&mut self.trading.setting_wait) && self.setting_unread(cx) {
            self.refuse_unread_setting(cx);
            return;
        }
        if let Some(wait) = self.trading.position_wait.take()
            && wait.confirmed != Some(true)
        {
            self.trade_finish(cx, not_sent("Lighter account snapshot could not confirm reduce-only exposure; order was not sent"));
            return;
        }
        self.trade_kick(cx);
    }
    pub(crate) fn trade_plan_ready(&mut self, cx: &mut Cx<'_, Pending>, plan: &Plan) {
        self.settle_retired_trades(cx);
        let owns = |parked: &Parked| {
            (parked.job.plan.as_ref()).is_some_and(|own| own.owner() == plan.owner())
        };
        if self.trade_attend_to(cx, owns, |own, cx| own.trade_plan_ready(cx, plan)) {
            return;
        }
        let Some(job) = self.trading.active.as_mut().filter(|job| {
            job.plan
                .as_ref()
                .is_some_and(|own| own.owner() == plan.owner())
        }) else {
            return;
        };
        if job.sweep.is_some() && job.condition.take().is_some() {
            job.waiting_plan = false;
            self.sweep_finish(cx, None);
            return;
        }
        if let Some(outcome) = job.proof.as_mut().and_then(|proof| proof.outcome.take()) {
            job.condition = None;
            job.waiting_plan = false;
            if let Err(error) = outcome {
                // The proof stays for the journal: its live and unresolved orders.
                self.trade_finish(cx, error);
            } else if let Some(wait) = self.trading.position_wait.take()
                && wait.confirmed != Some(true)
            {
                self.trading.active.as_mut().unwrap().proof = None;
                self.trade_finish(cx, not_sent("Lighter account snapshot could not confirm reduce-only exposure; order was not sent"));
            } else {
                self.trading.active.as_mut().unwrap().proof = None;
                self.trade_kick(cx);
            }
            return;
        }
        if job.settled {
            // A released settled Plan has no bound left: every path seals it.
            job.condition = None;
            job.waiting_plan = false;
            if !job.group_proven() {
                self.trade_group_unconfirmed(cx);
                return;
            }
            if let Some(stopped) = job.stopped.clone() {
                self.trade_finish(cx, stopped);
                return;
            }
            let job = self.trading.active.take().unwrap();
            let plan = job.plan.clone().unwrap();
            if cx
                .done_plan(&plan, serde_json::to_string(&job.ids).unwrap())
                .is_err()
            {
                self.trading.active = Some(job);
                self.trade_group_unconfirmed(cx);
                return;
            }
            self.trade_wake_next(cx);
            return;
        }
        job.slot = cx
            .plan_slots(plan)
            .ok()
            .and_then(|slots| slots.into_iter().next());
        job.waiting_plan = false;
        job.condition = None;
        if let Some(wait) = self.trading.position_wait.take()
            && wait.confirmed != Some(true)
        {
            self.trade_finish(cx, not_sent("Lighter account snapshot could not confirm reduce-only exposure; order was not sent"));
            return;
        }
        self.trade_kick(cx);
    }
}

impl Lighter {
    pub(crate) fn trade_retired(
        &mut self,
        owner: &safe_cex_engine::request_context::HttpOwnerRetirement,
    ) -> Option<Preflight> {
        self.trading
            .queue
            .retain(|job| !owner.matches_preflight(&job.preflight));
        // One that waits for its proof has nothing on its way.
        self.trading
            .parked
            .retain(|parked| !owner.matches_preflight(&parked.job.preflight));
        if self
            .trading
            .active
            .as_ref()
            .is_some_and(|job| owner.matches_preflight(&job.preflight))
        {
            let job = self.trading.active.take().unwrap();
            if let Some(effect) = job.effect {
                if matches!(effect, Effect::Modify)
                    && let Some(old) = job.amend.as_ref()
                {
                    let captured = job.protection.as_ref().map(|edit| &edit.original);
                    self.record_modify(&old.id, captured);
                }
                self.trading.retired_effects.push(effect);
            }
            self.trading.inflight = false;
            self.trading.waiting_limits = false;
            self.trading.position_wait = None;
            self.trading.setting_wait = false;
            let trading = &mut self.trading;
            if trading.parked.is_empty() {
                return trading.queue.front().map(|job| job.preflight.clone());
            }
            if let Some(at) = trading.next_cancel() {
                return Some(trading.queue[at].preflight.clone());
            }
            let Parked { job, timer } = trading.parked.remove(0);
            trading.active = Some(job);
            trading.proof_timer = timer;
        }
        None
    }
    pub(crate) fn restore_retired_trades(&mut self, frame_fed: bool) -> bool {
        let effects = std::mem::take(&mut self.trading.retired_effects);
        let refresh = !effects.is_empty();
        for effect in effects {
            self.trading.next_nonce.invalidate();
            // Frame-fed settings come from the data source, which reconciles them.
            if let Effect::Setting { symbol, .. } = effect
                && !frame_fed
            {
                self.account_setting_write(&symbol);
                self.trading
                    .uncertain_settings
                    .insert(symbol.clone(), self.account_setting_epoch(&symbol));
            }
        }
        refresh
    }
    pub(crate) fn settle_retired_trades(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.restore_retired_trades(cx.frame_fed()) {
            self.refresh_account(cx);
            self.refresh_orders(cx);
        }
    }
    pub(crate) fn trade_error(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        error: VenueError,
    ) {
        if let Request::Reference(read) = request {
            self.trade_reference_rejected(cx, *read, error.outcome(Outcome::NotSent));
            return;
        }
        if self.trading.active.is_none() {
            return;
        }
        self.trading.inflight = false;
        let kind = &request;
        let error = if matches!(kind, Request::CancelProof | Request::RestoreProof) {
            uncertain(format!(
                "Lighter didn’t confirm your protection: {}. Check your open orders before adding protection.",
                error.message
            ))
        } else {
            error
        };
        match request {
            Request::Submit(submission) => {
                if error.outcome != Some(Outcome::NotSent) {
                    self.submission_uncertain(cx, &submission.effect);
                }
                if self.sweep_failed(cx, &error, false) {
                    return;
                }
            }
            Request::Nonce if self.sweep_retry_nonce(cx) => return,
            _ => {}
        }
        self.trade_finish(cx, error);
    }
}

impl Lighter {
    pub(crate) fn trade_condition_expired(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        owner: &safe_cex_engine::request_context::ConditionOwner,
        error: VenueError,
    ) {
        let matches = self.trading.active.as_ref().is_some_and(|job| match owner {
            safe_cex_engine::request_context::ConditionOwner::Preflight(preflight) => {
                preflight.owner() == job.preflight.owner()
            }
            safe_cex_engine::request_context::ConditionOwner::Plan(plan) => job
                .plan
                .as_ref()
                .is_some_and(|own| own.owner() == plan.owner()),
        });
        if !matches {
            let safe_cex_engine::request_context::ConditionOwner::Plan(plan) = owner else {
                return;
            };
            let owns = |parked: &Parked| {
                (parked.job.plan.as_ref()).is_some_and(|own| own.owner() == plan.owner())
            };
            self.trade_attend_to(cx, owns, |own, cx| {
                own.trade_condition_expired(cx, owner, error);
            });
            return;
        }
        if self.sweep_ended(cx, &error) {
            return;
        }
        if let Some(proof) = self
            .trading
            .active
            .as_ref()
            .and_then(|job| job.proof.as_ref())
        {
            let proven = proof.outcome.is_some();
            self.trading.active.as_mut().unwrap().condition = None;
            if !proven {
                // The unproven transaction may yet fail without consuming its nonce.
                self.trading.doubt_nonce();
            }
            self.refresh_orders(cx);
            let job = self.trading.active.as_ref().unwrap();
            let error = if proven && self.trading.position_wait.is_none() && job.asked > 0 {
                // Cancels kept its next order waiting too long.
                let unsent = job.unsent();
                let placed = job.asked - unsent;
                safe_cex_engine::stopped_early(placed, job.asked, unsent, "time ran out")
            } else if proven {
                // Only a held reduce-only position read outlives a concluded proof.
                not_sent("Lighter account read timed out; reduce-only order was not sent")
            } else {
                uncertain(format!(
                    "Lighter accepted the transaction but did not confirm the order within {} seconds",
                    placement::PROOF_BOUND_MS / 1_000
                ))
            };
            self.trade_finish(cx, error);
        } else if self.trading.active.as_ref().is_some_and(|job| job.settled) {
            self.trading.active.as_mut().unwrap().condition = None;
            self.trade_group_unconfirmed(cx);
        } else if self.trading.setting_wait {
            self.refuse_unread_setting(cx);
        } else {
            self.trade_finish(cx, error);
        }
    }
}

// Rule 5 (Sam, 2026-11-20): display wording only; outcome and no-retry checks stay.
#[cfg(test)]
mod client_index_parity_tests {
    use super::*;
    use safe_cex_engine::test_support::{ProbeVenue, seeded_engine};

    #[test]
    fn client_index_maximum_is_reserved_once_then_exhaustion_never_wraps() {
        let mut venue = Lighter::new(crate::Options::default());
        venue.trading.next_id = MAX_CLIENT_INDEX - 1;
        let mut engine = seeded_engine(ProbeVenue::new(venue, |venue, cx| {
            assert_eq!(venue.mint_id(cx), Ok(MAX_CLIENT_INDEX));
            assert_eq!(
                venue.mint_id(cx).unwrap_err(),
                "Lighter client order index namespace exhausted."
            );
            assert_eq!(venue.trading.next_id, MAX_CLIENT_INDEX);
            assert!(venue.mint_id(cx).is_err());
            assert_eq!(venue.trading.next_id, MAX_CLIENT_INDEX);
        }));
        engine.start(1000.);
        assert!(!engine.drain_actions().any(|action| matches!(
            action,
            safe_cex_engine::Action::Http(_) | safe_cex_engine::Action::Sign { .. }
        )));
    }

    #[test]
    fn a_zero_timestamp_and_entropy_candidate_still_reserves_positive_indices() {
        let entropy = safe_cex_engine::entropy::Entropy::new(
            Box::new(|bytes| {
                bytes.fill(0);
                Ok(())
            }),
            Box::new(|bytes| {
                bytes.fill(0);
                Ok(())
            }),
        );
        let venue = Lighter::new(crate::Options::default());
        let mut engine = safe_cex_engine::Engine::new(
            ProbeVenue::new(venue, |venue, cx| {
                assert_eq!(venue.mint_id(cx), Ok(1));
                assert_eq!(venue.mint_id(cx), Ok(2));
            }),
            Some(entropy),
        )
        .unwrap();
        engine.start(0.);
    }

    #[test]
    fn each_reservation_reconsiders_the_current_timestamp_candidate() {
        let mut venue = Lighter::new(crate::Options::default());
        venue.trading.next_id = 7;
        let mut engine = seeded_engine(ProbeVenue::new(venue, |venue, cx| {
            let first = venue.mint_id(cx).unwrap();
            assert!((170_000_000_000_000..=170_000_000_000_099).contains(&first));
            let next = venue.mint_id(cx).unwrap();
            assert!(next > first && next <= MAX_CLIENT_INDEX);
        }));
        engine.start(1_700_000_000_000.);
    }
}

// Rule 5 (#3726): preserve current and retained guidance in inner write formatting.
#[cfg(test)]
mod notification_guard_tests {
    use super::*;
    #[test]
    fn guided_inner_write_text_stays_unchanged() {
        for message in [
            "The exchange reply didn’t confirm this change. Check your open orders before trying again.",
            "This change is unknown. Check Open Orders",
        ] {
            assert_eq!(protection_unknown_text(message), message);
        }
    }
    #[test]
    fn unguided_inner_write_text_keeps_one_action() {
        let message = protection_unknown_text("lost write");
        assert!(message.contains("lost write"));
        assert_eq!(message.matches("Check your open orders").count(), 1);
    }
}
