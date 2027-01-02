//! WOO holds a side's whole-position stop and take profit in one algo. A missing leg is already
//! listed there, inactive, so adding it is one edit that a fresh read confirms: nothing is cancelled.
//!
//! Dropping one leg switches it off the same way; only an algo with no leg left on is cancelled.
//!
//! Changing a resting leg's trigger source cancels the algo and places the wanted legs. Placing
//! waits for WOO's read to prove the cancel, and a refusal puts the old legs back once. No write of unknown outcome is ever resent.
use super::{
    Algo, AlgoChild, AlgoReceipt, Pending, Step, algo_receipts, answer_failure, json, leg_edit,
    native_id, not_sent, positive,
};
use crate::Woo;
use crate::account::{OrderRow, terminal};
use safe_cex_engine::error::{Protection, restore_unconfirmed_text, stop_gone_text, with_detail};
use safe_cex_engine::model::{OrderSide, OrderType};
use safe_cex_engine::{Cx, Method, Outcome, Response, VenueError, num};

/// With the re-read delay, well inside the 5 s Auto SL waits for a stop to come back.
const READS: u8 = 8;
const REREAD_MS: f64 = 250.0;

#[derive(Clone, PartialEq)]
pub(super) struct Leg {
    pub kind: OrderType,
    pub price: f64,
    pub source: &'static str,
}
#[derive(Clone)]
pub(super) enum Change {
    Add(Leg),
    /// The caller cancelled this leg; the others stay wanted.
    Drop(OrderType),
}
#[derive(Clone)]
pub(super) enum Phase {
    /// Reads the algo for the inactive leg's ID.
    Find(u8),
    /// Activates the leg with this ID.
    Edit(String),
    /// Reads until the leg shows; an edit of unknown outcome brings its error.
    Check(String, Option<String>, u8),
    /// Switches the leg with this ID off.
    Off(String),
    /// Reads until the leg is off; an edit of unknown outcome brings its error.
    CheckOff(String, Option<String>, u8),
    /// WOO refused to switch off the last leg that is on: reads that no other leg is.
    Last(String, VenueError, u8),
    Cancel,
    Prove(u8),
    Place,
    /// The refusal that made the old legs go back.
    PutBack(VenueError),
    ReadBack(VenueError, String, u8),
}
#[derive(Clone)]
pub(super) struct Swap {
    pub symbol: String,
    pub native: String,
    pub side: OrderSide,
    pub position_side: Option<&'static str>,
    pub broker: &'static str,
    pub root: String,
    /// Every leg under `root`: our rows, until the proof read says what WOO held.
    pub old: Vec<Leg>,
    pub change: Change,
    pub phase: Phase,
}
pub(super) enum Answer<'a> {
    Reply(&'a Response<'a>),
    Lost(&'a str),
    Unsent(VenueError),
}

/// One positional algo holding `legs`, all closing by `side`.
pub(super) fn positional_body(
    symbol: &str,
    side: OrderSide,
    position_side: Option<&'static str>,
    broker: &'static str,
    client_order_id: Option<u64>,
    legs: &[Leg],
) -> Result<String, String> {
    let children = legs
        .iter()
        .map(|leg| AlgoChild {
            algo_type: if leg.kind == OrderType::TakeProfit {
                "TAKE_PROFIT"
            } else {
                "STOP_LOSS"
            },
            kind: "CLOSE_POSITION",
            trigger_price_type: leg.source,
            side: super::side(side),
            trigger_price: num::format(leg.price),
            reduce_only: true,
            position_side,
        })
        .collect();
    json(&Algo {
        symbol,
        kind: None,
        algo_type: "POSITIONAL_TP_SL",
        side: None,
        quantity: None,
        trigger_price: None,
        trigger_price_type: None,
        callback_value: None,
        reduce_only: true,
        position_side,
        child_orders: Some(children),
        broker_id: broker,
        client_order_id,
    })
}

fn fired(row: &OrderRow<'_>) -> bool {
    row.is_triggered == Some(true)
        || row.total_executed.is_some_and(|n| n > 0.0)
        || matches!(&*row.algo_status, "FILLED" | "PARTIAL_FILLED")
        || row.children.iter().flatten().any(fired)
}
fn leg_kind(row: &OrderRow<'_>) -> Option<OrderType> {
    match &*row.algo_type {
        "STOP_LOSS" => Some(OrderType::StopLoss),
        "TAKE_PROFIT" => Some(OrderType::TakeProfit),
        _ => None,
    }
}
/// The working or finished leg of that kind, unless WOO lists it without having it.
fn leg_row<'r, 'a>(row: &'r OrderRow<'a>, kind: OrderType) -> Option<&'r OrderRow<'a>> {
    (row.children.iter().flatten())
        .find(|leg| leg_kind(leg) == Some(kind) && leg.trigger_price.is_some_and(positive))
}
/// The legs as WOO holds them; `None` when any is unreadable.
fn held(row: &OrderRow<'_>) -> Option<Vec<Leg>> {
    let mut legs = Vec::new();
    // A cancelled algo still lists which legs were on.
    let on = |leg: &&OrderRow<'_>| leg.is_activated != Some(false);
    for child in row.children.iter().flatten().filter(on) {
        legs.push(Leg {
            kind: leg_kind(child)?,
            price: child.trigger_price.filter(|p| positive(*p))?,
            source: match &*child.trigger_price_type {
                "MARK_PRICE" => "MARK_PRICE",
                "MARKET_PRICE" => "MARKET_PRICE",
                _ => return None,
            },
        });
    }
    stop_first(&mut legs);
    (!legs.is_empty()).then_some(legs)
}
/// The order every pair is sent in.
pub(super) fn stop_first(legs: &mut [Leg]) {
    if let [first, _] = legs
        && first.kind == OrderType::TakeProfit
    {
        legs.reverse();
    }
}
fn name(kind: OrderType) -> &'static str {
    if kind == OrderType::TakeProfit {
        "take profit"
    } else {
        "stop"
    }
}

impl Swap {
    /// The leg a message about lost protection names: the stop, wherever there was one.
    fn guard(&self) -> OrderType {
        if self.old.iter().any(|leg| leg.kind == OrderType::StopLoss) {
            OrderType::StopLoss
        } else {
            OrderType::TakeProfit
        }
    }
    fn wanted(&self) -> Vec<Leg> {
        let (kind, added) = match &self.change {
            Change::Add(leg) => (leg.kind, Some(leg.clone())),
            Change::Drop(kind) => (*kind, None),
        };
        let kept = self.old.iter().filter(|leg| leg.kind != kind).cloned();
        let mut legs: Vec<Leg> = kept.chain(added).collect();
        stop_first(&mut legs);
        legs
    }
    /// The ID to edit: the inactive leg, or one another client added on the same source.
    fn slot(&self, row: &OrderRow<'_>) -> Option<String> {
        let Change::Add(new) = &self.change else {
            return None;
        };
        (row.children.iter().flatten())
            .find(|leg| {
                leg_kind(leg) == Some(new.kind)
                    && (leg.inactive() || leg.trigger_price_type == new.source)
            })
            .map(|leg| leg.algo_order_id.clone())
            .filter(|id| native_id(id))
    }
    /// Whether WOO holds the added leg as asked beside the `kept` ones, or it already fired.
    fn shows(&self, row: &OrderRow<'_>, id: &str, kept: bool) -> bool {
        let Change::Add(new) = &self.change else {
            return false;
        };
        leg_row(row, new.kind).is_some_and(|leg| {
            leg.algo_order_id == id
                && leg.trigger_price == Some(new.price)
                && leg.trigger_price_type == new.source
                && (fired(leg) || kept && !fired(row) && terminal(&row.algo_status).is_none())
        })
    }
    /// Whether WOO lists the leg with this ID as off; `None` when the row doesn't say.
    fn off(row: &OrderRow<'_>, id: &str) -> Option<bool> {
        (row.children.iter().flatten())
            .find(|leg| leg.algo_order_id == id)
            .and_then(|leg| leg.is_activated)
            .map(|on| !on)
    }
    /// Whether WOO lists the other leg, and as off.
    fn other_off(row: &OrderRow<'_>, id: &str) -> bool {
        let mut others = (row.children.iter().flatten())
            .filter(|leg| leg.algo_order_id != id)
            .peekable();
        others.peek().is_some() && others.all(|leg| leg.is_activated == Some(false))
    }
    /// The algo ended while one leg was being switched off: the other went with it, unless it was off.
    /// It is not placed again, since another device may have cancelled both on purpose.
    fn ended_whole(&self, row: &OrderRow<'_>, id: &str) -> Next {
        let kept = self.old.iter().find(|leg| leg.kind != self.target());
        match kept {
            Some(kept) if !Swap::other_off(row, id) => {
                let (kept, dropped) = (kept.kind, name(self.target()));
                let why = format!("{} was cancelled together with its {dropped}", name(kept));
                let text = self.at_risk(kept, &why);
                Next::Fail(ended(text, VenueError::new(""), Protection::Unprotected))
            }
            _ => Next::Done,
        }
    }
    /// No other leg is on, so nothing is placed again unless the cancel's read shows one.
    fn alone(&mut self) -> Phase {
        let target = self.target();
        self.old.retain(|leg| leg.kind == target);
        Phase::Cancel
    }
    fn gone(&self, unknown: bool) -> String {
        stop_gone_text(&self.symbol, self.side, self.guard(), unknown)
    }
    /// Names what fired; WOO's row may not say which of a pair did.
    fn triggered(&self, row: &OrderRow<'_>) -> VenueError {
        let mut legs = row.children.iter().flatten().filter(|leg| fired(leg));
        let what = match (legs.next().and_then(leg_kind), legs.next()) {
            (Some(kind), None) => name(kind),
            _ if self.old.len() < 2 => name(self.guard()),
            _ => "stop or take profit",
        };
        let placed = match &self.change {
            Change::Add(_) => ", so nothing was placed",
            Change::Drop(_) => "",
        };
        VenueError::new(format!(
            "Your {} {what} triggered while it was being changed{placed}. Check your open orders and positions before trying again.",
            self.symbol
        ))
    }
    /// `missing` is the leg the position may lack.
    fn at_risk(&self, missing: OrderType, why: &str) -> String {
        let position = if self.side == OrderSide::Sell {
            "long"
        } else {
            "short"
        };
        let risk = if missing == OrderType::StopLoss {
            "be unprotected"
        } else {
            "have no take profit"
        };
        format!(
            "Your {} {position} position may {risk}: its {why}. Check your open orders before adding protection.",
            self.symbol
        )
    }
    fn unconfirmed_cancel(&self, lost: Option<&str>) -> VenueError {
        let text = format!(
            "Your {} {}’s cancellation wasn’t confirmed. Check your open orders before trying again.",
            self.symbol,
            name(self.target())
        );
        VenueError::new(with_detail(&text, lost.unwrap_or_default())).outcome(Outcome::Unknown)
    }
    fn unproven(&self) -> VenueError {
        if self.wanted().is_empty() {
            return VenueError::new(format!(
                "Your {} {}’s cancellation wasn’t confirmed, and WOO may still hold the order that kept it. Check your open orders before trying again.",
                self.symbol,
                name(self.target())
            ))
            .outcome(Outcome::Unknown);
        }
        let what = name(self.guard());
        let why = format!("{what}’s cancellation wasn’t confirmed, so nothing was placed");
        VenueError::new(self.at_risk(self.guard(), &why)).outcome(Outcome::Unknown)
    }
    /// The leg being changed.
    fn target(&self) -> OrderType {
        match &self.change {
            Change::Add(leg) => leg.kind,
            Change::Drop(kind) => *kind,
        }
    }
    fn unfound(&self) -> VenueError {
        not_sent(format!(
            "Your {} {} wasn’t placed: WOO didn’t show where it goes beside your {}. Nothing was changed, so you can try again.",
            self.symbol,
            name(self.target()),
            name(self.guard())
        ))
    }
    fn closed(&self) -> VenueError {
        VenueError::new(format!(
            "Your {} {} is no longer open, so your {} wasn’t placed. Check your open orders and positions before trying again.",
            self.symbol,
            name(self.guard()),
            name(self.target())
        ))
    }
    /// A refused edit changes nothing.
    fn kept(&self, mut declined: VenueError) -> VenueError {
        let (symbol, target) = (&self.symbol, name(self.target()));
        let text = match &self.change {
            Change::Add(_) => format!(
                "Your {symbol} {target} wasn’t placed, and your {} is still in place",
                name(self.guard())
            ),
            Change::Drop(_) => {
                format!("Your {symbol} {target} wasn’t cancelled, and nothing was changed")
            }
        };
        declined.message = with_detail(&text, &declined.message);
        declined
    }
    /// The edit was sent and no read showed the leg; `kept` says the last one showed the other.
    fn unconfirmed_edit(&self, kept: bool, lost: Option<&str>) -> VenueError {
        let (new, old) = (self.target(), self.guard());
        let (missing, rest) = if kept {
            (new, "but its")
        } else {
            (OrderType::StopLoss, "and WOO didn’t show its")
        };
        let tail = if kept { " is still in place" } else { "" };
        let why = format!("{} wasn’t confirmed, {rest} {}{tail}", name(new), name(old));
        let text = self.at_risk(missing, &why);
        VenueError::new(with_detail(&text, lost.unwrap_or_default())).outcome(Outcome::Unknown)
    }
    fn restored(&self, declined: VenueError) -> VenueError {
        let old = if self.old.len() > 1 {
            "stop and take profit are"
        } else if self.guard() == OrderType::StopLoss {
            "stop is"
        } else {
            "take profit is"
        };
        let text = format!(
            "Your {} {} wasn’t placed, and your {old} back in place unchanged",
            self.symbol,
            name(self.target())
        );
        ended(
            with_detail(&text, &declined.message),
            declined,
            Protection::Restored,
        )
    }
    fn unconfirmed_restore(&self, declined: &VenueError) -> VenueError {
        VenueError::new(restore_unconfirmed_text(
            &self.gone(false),
            &self.gone(true),
            &declined.message,
        ))
        .outcome(Outcome::Unknown)
    }
    pub(super) fn write(&self) -> bool {
        matches!(
            self.phase,
            Phase::Edit(_) | Phase::Off(_) | Phase::Cancel | Phase::Place | Phase::PutBack(_)
        )
    }
    /// The writes a journal lists: the edit, or the cancel and the placement.
    pub(super) fn elements(&self) -> usize {
        if matches!(self.phase, Phase::Find(_)) {
            1
        } else {
            2
        }
    }
    pub(super) fn http(&self) -> Result<(Method, String, Option<String>), String> {
        let place = |legs: &[Leg]| {
            positional_body(
                &self.native,
                self.side,
                self.position_side,
                self.broker,
                None,
                legs,
            )
            .map(|body| (Method::Post, "/v3/algo/order".into(), Some(body)))
        };
        let algo = |root: &str| format!("/v3/algo/order/{root}");
        Ok(match &self.phase {
            Phase::Cancel => (Method::Delete, algo(&self.root), None),
            Phase::Find(_)
            | Phase::Check(..)
            | Phase::CheckOff(..)
            | Phase::Last(..)
            | Phase::Prove(_) => (Method::Get, algo(&self.root), None),
            Phase::Edit(id) => {
                let Change::Add(leg) = &self.change else {
                    return Err("WOO edits only an added leg".into());
                };
                let price = Some(num::format(leg.price));
                let body = leg_edit(id, price, Some(leg.source), None, None)?;
                (Method::Put, algo(&self.root), Some(body))
            }
            Phase::Off(id) => {
                let body = leg_edit(id, None, None, None, Some(false))?;
                (Method::Put, algo(&self.root), Some(body))
            }
            Phase::ReadBack(_, root, _) => (Method::Get, algo(root), None),
            Phase::Place => place(&self.wanted())?,
            Phase::PutBack(_) => place(&self.old)?,
        })
    }
}
/// A proven end: its words and `protection` say what became of the old legs.
fn ended(message: String, mut error: VenueError, protection: Protection) -> VenueError {
    error.message = message;
    error.outcome = None;
    error.protection = Some(protection);
    error
}

enum Next {
    Go(Phase),
    Reread(Phase),
    Fail(VenueError),
    Done,
}

impl Woo {
    pub(super) fn swap_answer(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        mut swap: Box<Swap>,
        answer: Answer<'_>,
    ) {
        let only = matches!(&answer, Answer::Reply(response) if super::only_active_leg(response));
        let payload = match answer {
            Answer::Reply(response) => payload(response),
            Answer::Lost(error) => Err(VenueError::new(error)
                .kind(safe_cex_engine::ErrorKind::Network)
                .outcome(Outcome::Unknown)),
            Answer::Unsent(error) => Err(error.outcome(Outcome::NotSent)),
        };
        let written = swap.write() && payload.is_ok();
        let checking = matches!(
            swap.phase,
            Phase::Check(..) | Phase::CheckOff(..) | Phase::Last(..)
        );
        let next = self.swap_decide(&mut swap, payload, only);
        if written || checking && !matches!(next, Next::Reread(_)) {
            cx.store.invalidate_order_snapshots();
            self.account_refresh(cx);
        }
        let Some(job) = self.trading.active.as_mut() else {
            return;
        };
        match next {
            Next::Go(phase) => {
                swap.phase = phase;
                job.steps.push_front(Step::Swap(swap));
            }
            Next::Reread(phase) => {
                swap.phase = phase;
                job.steps.push_front(Step::Swap(swap));
                self.trading.timer = Some(cx.set_timer(REREAD_MS));
            }
            Next::Done => (),
            Next::Fail(mut error) => {
                error.presents = true;
                // The words say it all; a journal reads as "1 change applied, 1 not sent".
                if error.protection.is_some() && job.steps.is_empty() && job.ids.is_empty() {
                    job.split_report = None;
                }
                self.trade_abort(cx, error);
            }
        }
    }
    /// `only`: WOO refused to switch off the last leg that is on.
    fn swap_decide(
        &mut self,
        swap: &mut Swap,
        payload: Result<Reply<'_>, VenueError>,
        only: bool,
    ) -> Next {
        let refused = |error: &VenueError| {
            matches!(error.outcome, Some(Outcome::Rejected | Outcome::NotSent))
        };
        match std::mem::replace(&mut swap.phase, Phase::Cancel) {
            Phase::Find(read) => {
                let row = payload.ok().and_then(|reply| reply.row(&swap.root));
                let slot = row.as_ref().and_then(|row| swap.slot(row));
                match (row, slot) {
                    (Some(row), _) if fired(&row) => {
                        Next::Fail(swap.triggered(&row).outcome(Outcome::NotSent))
                    }
                    (Some(row), _) if terminal(&row.algo_status).is_some() => {
                        Next::Fail(swap.closed().outcome(Outcome::NotSent))
                    }
                    (_, Some(id)) => Next::Go(Phase::Edit(id)),
                    _ if read + 1 < READS => Next::Reread(Phase::Find(read + 1)),
                    _ => Next::Fail(swap.unfound()),
                }
            }
            Phase::Edit(id) => match payload {
                Err(error) if refused(&error) => Next::Fail(swap.kept(error)),
                // Accepted or unknown, only the read says whether the leg is there.
                answer => Next::Go(Phase::Check(id, answer.err().map(|e| e.message), 0)),
            },
            Phase::Check(id, lost, read) => {
                let row = payload.ok().and_then(|reply| reply.row(&swap.root));
                let kept = row.as_ref().is_some_and(|row| {
                    let mut old = swap.old.iter();
                    old.all(|leg| leg_row(row, leg.kind).is_some())
                });
                match row {
                    Some(row) if swap.shows(&row, &id, kept) => {
                        self.swap_placed(vec![id]);
                        Next::Done
                    }
                    Some(row) if fired(&row) => Next::Fail(swap.triggered(&row)),
                    Some(row) if terminal(&row.algo_status).is_some() => Next::Fail(swap.closed()),
                    _ if read + 1 < READS => Next::Reread(Phase::Check(id, lost, read + 1)),
                    _ => Next::Fail(swap.unconfirmed_edit(kept, lost.as_deref())),
                }
            }
            Phase::Off(id) if only => {
                let refusal = payload.err();
                let refusal = refusal.unwrap_or_else(|| swap.unconfirmed_cancel(None));
                Next::Go(Phase::Last(id, refusal, 0))
            }
            Phase::Off(id) => match payload {
                Err(error) if refused(&error) => Next::Fail(swap.kept(error)),
                answer => Next::Go(Phase::CheckOff(id, answer.err().map(|e| e.message), 0)),
            },
            Phase::CheckOff(id, lost, read) => {
                match payload.ok().and_then(|reply| reply.row(&swap.root)) {
                    Some(row) if fired(&row) => Next::Fail(swap.triggered(&row)),
                    Some(row) if terminal(&row.algo_status).is_some() => {
                        self.swap_dropped();
                        swap.ended_whole(&row, &id)
                    }
                    Some(row) if Swap::off(&row, &id) == Some(true) => {
                        self.swap_dropped();
                        // Cancelled at the same moment, both legs are off and the empty algo stays.
                        if Swap::other_off(&row, &id) {
                            Next::Go(swap.alone())
                        } else {
                            Next::Done
                        }
                    }
                    _ if read + 1 < READS => Next::Reread(Phase::CheckOff(id, lost, read + 1)),
                    _ => Next::Fail(swap.unconfirmed_cancel(lost.as_deref())),
                }
            }
            Phase::Last(id, refusal, read) => {
                match payload.ok().and_then(|reply| reply.row(&swap.root)) {
                    Some(row) if fired(&row) => Next::Fail(swap.triggered(&row)),
                    Some(row) if terminal(&row.algo_status).is_some() => {
                        swap.ended_whole(&row, &id)
                    }
                    Some(row) if Swap::other_off(&row, &id) => Next::Go(swap.alone()),
                    None if read + 1 < READS => Next::Reread(Phase::Last(id, refusal, read + 1)),
                    // Another leg is on, or no read says: the refusal changed nothing.
                    _ => Next::Fail(swap.kept(refusal)),
                }
            }
            Phase::Cancel => match payload {
                // Another device may have cancelled the algo already: the read tells.
                Err(error) if refused(&error) && swap.wanted().is_empty() => {
                    Next::Go(Phase::Prove(0))
                }
                Err(error) if refused(&error) => Next::Fail(error),
                // Accepted or unknown, only the read says whether it is gone.
                _ => Next::Go(Phase::Prove(0)),
            },
            Phase::Prove(read) => {
                let row = payload.ok().and_then(|reply| reply.row(&swap.root));
                match row {
                    Some(row) if fired(&row) => Next::Fail(swap.triggered(&row)),
                    Some(row) if row.algo_status == "CANCELLED" => {
                        self.swap_effect(swap);
                        if let Some(legs) = held(&row) {
                            swap.old = legs;
                            if let Change::Drop(kind) = swap.change {
                                swap.old.retain(|leg| leg.kind != kind);
                            }
                        }
                        if swap.wanted().is_empty() {
                            Next::Done
                        } else {
                            Next::Go(Phase::Place)
                        }
                    }
                    _ if read + 1 < READS => Next::Reread(Phase::Prove(read + 1)),
                    _ => Next::Fail(swap.unproven()),
                }
            }
            Phase::Place => match payload.and_then(Reply::placed) {
                Ok(rows) => {
                    if matches!(swap.change, Change::Add(_)) {
                        self.swap_placed(rows.into_iter().map(|row| row.order_id).collect());
                    }
                    Next::Done
                }
                Err(error) if refused(&error) => Next::Go(Phase::PutBack(error)),
                Err(error) => {
                    let text = with_detail(&swap.gone(true), &error.message);
                    let mut error = error.outcome(Outcome::Unknown);
                    error.message = text;
                    Next::Fail(error)
                }
            },
            Phase::PutBack(declined) => match payload.and_then(Reply::placed) {
                Ok(rows) => match rows.iter().find(|row| row.algo_type == "POSITIONAL_TP_SL") {
                    Some(row) => Next::Go(Phase::ReadBack(declined, row.order_id.clone(), 0)),
                    None => Next::Fail(swap.unconfirmed_restore(&declined)),
                },
                Err(error) if refused(&error) => {
                    let text = with_detail(&swap.gone(false), &declined.message);
                    Next::Fail(ended(text, declined, Protection::Unprotected))
                }
                Err(_) => Next::Fail(swap.unconfirmed_restore(&declined)),
            },
            Phase::ReadBack(declined, root, read) => {
                let row = payload.ok().and_then(|reply| reply.row(&root));
                match row {
                    Some(row)
                        if row.algo_status == "NEW"
                            && !fired(&row)
                            && held(&row).as_ref() == Some(&swap.old) =>
                    {
                        match swap.change {
                            Change::Add(_) => Next::Fail(swap.restored(declined)),
                            // The leg that stays rests again, and the dropped one is gone.
                            Change::Drop(_) => Next::Done,
                        }
                    }
                    _ if read + 1 < READS => {
                        Next::Reread(Phase::ReadBack(declined, root, read + 1))
                    }
                    _ => Next::Fail(swap.unconfirmed_restore(&declined)),
                }
            }
        }
    }
    fn swap_placed(&mut self, ids: Vec<String>) {
        if let Some(job) = self.trading.active.as_mut() {
            if let Some(report) = job.split_report.as_mut() {
                report.placed(&ids);
            }
            job.ids.extend(ids);
        }
    }
    /// The leg is off, so a later failure cannot mean nothing happened. The algo itself still rests.
    fn swap_dropped(&mut self) {
        if let Some(job) = self.trading.active.as_mut() {
            job.effective = true;
        }
    }
    /// The cancel is proven, so a later failure cannot mean nothing happened.
    fn swap_effect(&mut self, swap: &Swap) {
        if let Some(job) = self.trading.active.as_mut() {
            job.effective = true;
            if let Some(report) = job.split_report.as_mut() {
                report.canceled(&swap.root);
            }
        }
    }
}

/// An accepted answer's `data`.
struct Reply<'a>(Option<&'a str>);
impl<'a> Reply<'a> {
    fn row(self, root: &str) -> Option<OrderRow<'a>> {
        serde_json::from_str::<OrderRow<'a>>(self.0?)
            .ok()
            .filter(|row| row.algo_order_id == root)
    }
    fn placed(self) -> Result<Vec<AlgoReceipt>, VenueError> {
        algo_receipts(self.0.unwrap_or_default())
            .map_err(|error| VenueError::new(error).outcome(Outcome::Unknown))
    }
}
fn payload<'a>(response: &Response<'a>) -> Result<Reply<'a>, VenueError> {
    let envelope = super::accepted(response).map_err(|error| {
        let error = answer_failure(response, error);
        // Another whole-position order rests, so the side may still be protected.
        if super::second_positional(response) {
            return error.outcome(Outcome::Unknown);
        }
        error
    })?;
    if super::nested_refusal(&envelope) {
        return Err(VenueError::new(super::NOT_ACCEPTED).outcome(Outcome::Rejected));
    }
    Ok(Reply(envelope.payload().ok()))
}
