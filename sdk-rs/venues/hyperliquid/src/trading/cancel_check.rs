//! A plain cancel HL answers "Order was never placed, already canceled, or filled" proves only
//! that the order is no longer open. Its own final status says whether it was cancelled or
//! filled. Until it does, the cancel's outcome is unknown, so a caller never places a filled
//! order again (TEAL-1262).
//!
//! An edit ends the order under its ID as "canceled" and rests it under a new one. A cancel by
//! client ID follows it, unless the edit left the client ID out. So a cancel that found nothing
//! reads the open orders before it says "cancelled" (TEAL-1596).
use super::*;
use crate::wire::{OrderRow, OrderUpdate};
use safe_cex_engine::error::{already_filled, closed_unconfirmed};
use safe_cex_engine::request_context::PendingCancel;
use safe_cex_engine::write_plan::{AppliedEffect, ElementResult};

const RETRY_MS: f64 = 200.;
/// The longest a cancel waits for the open orders.
pub(super) const LIST_MS: f64 = 2_000.;

pub(crate) struct GoneCheck {
    check: AmendRead,
    timer: TimerId,
    rows: Vec<Gone>,
    /// The dexes whose open orders are still to answer, once they are asked for.
    lists: Option<Vec<String>>,
    receipt: Option<PendingCancel>,
    /// Why the cancel fails, once every row is settled. A parked plan ends from its callback.
    error: Option<VenueError>,
}
impl GoneCheck {
    pub(super) fn waits_on(&self, timer: TimerId) -> bool {
        self.timer == timer || self.rows.iter().any(|row| row.retry == Some(timer))
    }
    pub(super) fn take_error(&mut self) -> Option<VenueError> {
        self.error.take()
    }
}
struct Gone {
    order: Order,
    /// What its status is read by: the ID the cancel named.
    named: String,
    /// What an order that replaced it would look like, until the open orders rule that out.
    trace: Option<Trace>,
    /// The order's row in the cancel's write.
    row: usize,
    retry: Option<TimerId>,
    /// The last answer was that there is no such order.
    never_known: bool,
    ended: Option<Ended>,
}
struct Trace {
    dex: String,
    coin: String,
    side: String,
    oid: u64,
    cloid: Option<String>,
    ended_at: f64,
}
impl Trace {
    /// Whether this open order may be the cancelled one after an edit, or proves the list old. An
    /// edit ends the old ID and rests the new one in the same block, so at one time.
    fn may_be(&self, row: &OrderRow<'_>) -> bool {
        // An edit keeps the client ID or leaves it out. One with another client ID is another order,
        // such as an algo's next one in the same block.
        let (own, other) = (self.cloid.as_deref(), row.cloid.as_deref());
        let named = own == other || own.is_none() || other.is_none();
        let same = row.coin == self.coin
            && row.side == self.side
            && row.oid > self.oid
            && named
            && (row.timestamp == self.ended_at || (row.timestamp > self.ended_at && own == other));
        let child = |raw: &&serde_json::value::RawValue| {
            serde_json::from_str::<OrderRow>(raw.get()).is_ok_and(|row| self.may_be(&row))
        };
        same || row.oid == self.oid || row.children.iter().flatten().any(child)
    }
}
#[derive(Clone, Copy)]
enum Ended {
    Cancelled,
    /// Ended under its ID, and another order may be the same one after an edit.
    Edited,
    /// Ended under its ID, and the open orders did not answer.
    Unlisted,
    /// Filled, with `(filled, size)` when its final status gives them.
    Filled(Option<(f64, f64)>),
    /// A trigger order that fired: nothing says what its execution filled.
    Triggered,
    Unread,
}

impl Job {
    /// Whether this cancel must prove its own gone orders. An amend, a protection
    /// job and a cancel ending the entry it covers read theirs themselves.
    pub(super) fn plain_cancel(&self) -> bool {
        // A stop move cancels last, and must know that the old stop is gone.
        if self.stop_move.is_some() {
            return true;
        }
        self.amend_source.is_none()
            && self.protection.is_none()
            && !self.cover.as_ref().is_some_and(|cover| cover.ends_entry())
    }
    /// Whether the check may hold the job: the engine takes no later write once it settles.
    pub(super) fn checks_gone(&self) -> bool {
        self.plain_cancel() && self.cover.as_ref().is_none_or(|cover| cover.finishing())
    }
    /// The settled check's failure, for the caller that ends the job with it.
    pub(super) fn take_gone_error(&mut self) -> Option<VenueError> {
        self.gone.as_mut()?.take_error()
    }
}

/// HL's words stay in the message: readers matching them still see the order ended.
pub(super) const SAID: &str = "Hyperliquid: Order was never placed, already canceled, or filled";

/// Hyperliquid has no such order. Right after an edit it can say so for half a second.
pub(crate) const NEVER_KNOWN: &str = "Hyperliquid does not know the order";
pub(super) const MAYBE_OPEN: &str = " order may still be open: ";
/// An order that may rest under a new ID. The app keeps "may still be open" on screen.
pub(super) fn maybe_open(symbol: &str, edited: bool) -> VenueError {
    let text = if edited {
        format!(
            "Your {symbol}{MAYBE_OPEN}it looks like it was changed in another window or device just before the cancel. Check Open Orders and cancel it there."
        )
    } else {
        format!(
            "Your {symbol}{MAYBE_OPEN}Hyperliquid did not confirm the cancel. Check Open Orders and your fills."
        )
    };
    let mut error = unproven(text);
    error.presents = true;
    error
}

impl Hyperliquid {
    /// Holds a plain cancel whose orders HL called already gone until their final status is
    /// read. `true` once the job waits on those reads, or has ended.
    pub(super) fn check_gone_cancels(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        context: &safe_cex_engine::request_context::Context,
        missed: Vec<(usize, Order)>,
    ) -> bool {
        if missed.is_empty() {
            return false;
        }
        // Entries still to protect need this plan, so these orders are told as unproven instead.
        if let Some(job) = self.trading.active.as_mut()
            && !job.checks_gone()
            && let Some(cover) = job.cover.as_mut()
        {
            for (row, order) in &missed {
                let error = closed_unconfirmed(&order.symbol, SAID, false);
                let own = Box::new(error.clone());
                (job.journal).revise_last(*row, ElementResult::Unknown { error: own });
                cover.ended_first(error);
            }
            return false;
        }
        if let Err(error) = self.settle_trade_write(cx, context, AMEND_READ_MS) {
            self.finish_trade(cx, Err(error));
            return true;
        }
        let receipt = self.trading.gone_receipt.take();
        let Some(job) = self.trading.active.as_mut() else {
            return true;
        };
        let check = AmendRead {
            owner: job.custody.as_ref().unwrap().owner(),
            deadline: cx.now + AMEND_READ_MS,
        };
        let by_cloid = job.cancel_by_cloid;
        let named = |order: &Order| {
            let cloid = order.client_order_id.clone().filter(|_| by_cloid);
            cloid.unwrap_or_else(|| order.id.clone())
        };
        let ids: Vec<String> = missed.iter().map(|(_, order)| named(order)).collect();
        job.gone = Some(GoneCheck {
            check,
            timer: cx.set_timer(AMEND_READ_MS),
            rows: missed
                .into_iter()
                .map(|(row, order)| Gone {
                    named: named(&order),
                    trace: None,
                    order,
                    row,
                    retry: None,
                    never_known: false,
                    ended: None,
                })
                .collect(),
            lists: None,
            receipt,
            error: None,
        });
        for id in ids {
            self.read_cancel_check(cx, &id, check);
        }
        true
    }
    /// One gone order's final status.
    pub(crate) fn cancel_check_read(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        id: &str,
        check: AmendRead,
        read: Result<&OrderUpdate<'_>, &str>,
    ) {
        (self.trading).bring_job(|job| job.gone.as_ref().is_some_and(|gone| gone.check == check));
        let Some(gone) = self
            .trading
            .active
            .as_mut()
            .and_then(|job| job.gone.as_mut())
            .filter(|gone| gone.check == check && gone.error.is_none())
        else {
            return;
        };
        let Some(row) = gone
            .rows
            .iter_mut()
            .find(|row| row.named == id && row.ended.is_none())
        else {
            return;
        };
        row.never_known = read.as_ref().is_err_and(|error| *error == NEVER_KNOWN);
        let status = read.map(|read| (read.status.as_ref(), read.order.orig_sz, read.order.sz));
        let ended = match status {
            Ok(("filled", orig, open)) => {
                let known = orig.is_finite() && orig > 0. && open == 0.;
                Ended::Filled(known.then_some((orig, orig)))
            }
            Ok(("triggered", ..)) => Ended::Triggered,
            Ok((status, ..)) if crate::account::terminal(status) => Ended::Cancelled,
            // Still called open, or unread: ask again while the bound allows.
            _ if cx.now + RETRY_MS < check.deadline => {
                let wait = match read {
                    Err(error) if error.contains("HTTP 429") => AMEND_RETRY_MS,
                    _ => RETRY_MS,
                };
                row.retry = Some(cx.set_timer(wait));
                return;
            }
            _ => Ended::Unread,
        };
        row.ended = Some(ended);
        if let (Ended::Cancelled, Ok(read)) = (ended, read) {
            row.trace = Some(Trace {
                dex: cx
                    .store
                    .market(&row.order.symbol)
                    .and_then(|market| market.id.split_once(':'))
                    .map_or_else(String::new, |(dex, _)| dex.to_owned()),
                coin: read.order.coin.to_string(),
                side: read.order.side.to_string(),
                oid: read.order.oid,
                cloid: read.order.cloid.as_deref().map(str::to_owned),
                ended_at: read.status_timestamp,
            });
        }
        self.settle_gone(cx);
    }
    /// Once every order has ended, reads the open orders of those an edit may have renumbered.
    /// `true` while it waits for them.
    fn list_edited(&mut self, cx: &mut Cx<'_, Pending>) -> bool {
        let Some(gone) = self
            .trading
            .active
            .as_mut()
            .and_then(|job| job.gone.as_mut())
        else {
            return false;
        };
        if let Some(lists) = &gone.lists {
            return !lists.is_empty();
        }
        let mut dexes: Vec<String> = Vec::new();
        for trace in gone.rows.iter().filter_map(|row| row.trace.as_ref()) {
            if !dexes.contains(&trace.dex) {
                dexes.push(trace.dex.clone());
            }
        }
        gone.lists = Some(dexes.clone());
        if dexes.is_empty() {
            return false;
        }
        let check = gone.check;
        cx.clear_timer(gone.timer);
        gone.timer = cx.set_timer(LIST_MS.min((check.deadline - cx.now).max(0.)));
        for dex in dexes {
            self.read_cancel_list(cx, dex, check);
        }
        true
    }
    /// The open orders on `dex`, or `None` when they are not known.
    pub(crate) fn cancel_list_read(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        dex: &str,
        check: AmendRead,
        rows: Option<&[OrderRow<'_>]>,
    ) {
        (self.trading).bring_job(|job| job.gone.as_ref().is_some_and(|gone| gone.check == check));
        let Some(gone) = self
            .trading
            .active
            .as_mut()
            .and_then(|job| job.gone.as_mut())
            .filter(|gone| gone.check == check && gone.error.is_none())
        else {
            return;
        };
        let Some(lists) = gone.lists.as_mut() else {
            return;
        };
        let Some(at) = lists.iter().position(|waiting| waiting == dex) else {
            return;
        };
        lists.swap_remove(at);
        for row in &mut gone.rows {
            let Some(trace) = row.trace.take_if(|trace| trace.dex == dex) else {
                continue;
            };
            match rows {
                Some(rows) if rows.iter().any(|open| trace.may_be(open)) => {
                    row.ended = Some(Ended::Edited);
                }
                Some(_) => {}
                None => row.ended = Some(Ended::Unlisted),
            }
        }
        self.settle_gone(cx);
    }
    /// The check's bound or one of its retries. `true` when the timer was the check's.
    pub(super) fn gone_check_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) -> bool {
        let Some(gone) = self
            .trading
            .active
            .as_mut()
            .and_then(|job| job.gone.as_mut())
            .filter(|gone| gone.error.is_none())
        else {
            return false;
        };
        if gone.timer == timer {
            for row in gone.rows.iter_mut().filter(|row| row.ended.is_none()) {
                if let Some(retry) = row.retry.take() {
                    cx.clear_timer(retry);
                }
                row.ended = Some(Ended::Unread);
            }
            for row in &mut gone.rows {
                if row.trace.take().is_some() {
                    row.ended = Some(Ended::Unlisted);
                }
            }
            gone.lists = Some(Vec::new());
            self.settle_gone(cx);
            return true;
        }
        let check = gone.check;
        let Some(row) = gone.rows.iter_mut().find(|row| row.retry == Some(timer)) else {
            return false;
        };
        row.retry = None;
        let id = row.named.clone();
        self.read_cancel_check(cx, &id, check);
        true
    }
    fn settle_gone(&mut self, cx: &mut Cx<'_, Pending>) {
        let Some(job) = self.trading.active.as_mut() else {
            return;
        };
        let Some(gone) = job.gone.as_mut() else {
            return;
        };
        if gone.rows.iter().any(|row| row.ended.is_none()) || self.list_edited(cx) {
            return;
        }
        let Some(job) = self.trading.active.as_mut() else {
            return;
        };
        let Some(gone) = job.gone.as_mut() else {
            return;
        };
        cx.clear_timer(gone.timer);
        let mut errors = Vec::new();
        // Whether it fired or was cancelled, an old stop that is gone leaves the move done.
        let moving = job.stop_move.as_ref().map(stop_move::StopMove::maybe_open);
        for row in &gone.rows {
            let ended = match row.ended {
                Some(Ended::Filled(_) | Ended::Triggered) if moving.is_some() => {
                    Some(Ended::Cancelled)
                }
                ended => ended,
            };
            let error = match ended {
                Some(Ended::Edited | Ended::Unlisted | Ended::Unread) | None
                    if moving.is_some() =>
                {
                    moving.clone().unwrap()
                }
                Some(Ended::Filled(amount)) => already_filled(&row.order.symbol, amount),
                Some(Ended::Edited) => maybe_open(&row.order.symbol, true),
                Some(Ended::Unlisted) => maybe_open(&row.order.symbol, false),
                Some(Ended::Unread) | None if row.never_known => {
                    closed_unconfirmed(&row.order.symbol, SAID, false)
                }
                // Nothing was read, so it is not called closed.
                Some(Ended::Unread) | None => maybe_open(&row.order.symbol, false),
                Some(Ended::Triggered) => closed_unconfirmed(&row.order.symbol, SAID, true),
                Some(Ended::Cancelled) => {
                    let cancelled = ElementResult::Applied {
                        effect: AppliedEffect::Cancel,
                        target_order_id: Some(row.order.id.clone()),
                        position_key: None,
                    };
                    job.journal.revise_last(row.row, cancelled);
                    continue;
                }
            };
            let result = if error.outcome == Some(Outcome::Unknown) {
                ElementResult::Unknown {
                    error: Box::new(error.clone()),
                }
            } else {
                ElementResult::NotSent {
                    error: Some(Box::new(error.clone())),
                }
            };
            job.journal.revise_last(row.row, result);
            errors.push(error);
        }
        // An unconfirmed fill outranks a known one: the caller must not place again either way.
        errors.sort_by_key(|error| error.outcome != Some(Outcome::Unknown));
        let mut failure = errors.first().cloned();
        if let Some(error) = &mut failure {
            error.message = errors
                .iter()
                .map(|error| error.message.as_str())
                .collect::<Vec<_>>()
                .join(" ");
        }
        // The engine decides the outcome from the write itself. Its receipt is settled only by
        // proof about every order; otherwise it stays pending, which is Unknown.
        let any_cancelled = job
            .journal
            .row_outcomes()
            .iter()
            .any(|row| matches!(row.result, ElementResult::Applied { .. }));
        let settled = match (gone.receipt.take(), &failure) {
            (Some(receipt), None) => cx.confirm_pending_cancel(receipt),
            (Some(receipt), Some(error))
                if error.outcome == Some(Outcome::Rejected) && !any_cancelled =>
            {
                cx.reject_pending_cancel(receipt, error.clone())
            }
            _ => Ok(()),
        };
        gone.error = match settled {
            Ok(()) => failure,
            Err(error) => Some(error.venue_error()),
        };
        self.release_trade_builder(cx);
    }
}
