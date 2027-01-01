//! A plain cancel HL answers "Order was never placed, already canceled, or filled" proves only
//! that the order is no longer open. Its own final status says whether it was cancelled or
//! filled. Until it does, the cancel's outcome is unknown, so a caller never places a filled
//! order again (TEAL-1262).
use super::*;
use safe_cex_engine::error::{already_filled, closed_unconfirmed};
use safe_cex_engine::request_context::PendingCancel;
use safe_cex_engine::write_plan::{AppliedEffect, ElementResult};

const RETRY_MS: f64 = 200.;

pub(crate) struct GoneCheck {
    check: AmendRead,
    timer: TimerId,
    rows: Vec<Gone>,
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
    /// The order's row in the cancel's write.
    row: usize,
    retry: Option<TimerId>,
    ended: Option<Ended>,
}
#[derive(Clone, Copy)]
enum Ended {
    Cancelled,
    /// Filled, with `(filled, size)` when its final status gives them.
    Filled(Option<(f64, f64)>),
    /// A trigger order that fired: nothing says what its execution filled.
    Triggered,
    Unread,
}

impl Job {
    /// Whether this cancel must prove its own gone orders. An amend, a stop move, a protection
    /// job and a cancel ending the entry it covers read theirs themselves.
    pub(super) fn plain_cancel(&self) -> bool {
        self.amend_source.is_none()
            && self.stop_move.is_none()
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
        let ids: Vec<String> = missed.iter().map(|(_, order)| order.id.clone()).collect();
        job.gone = Some(GoneCheck {
            check,
            timer: cx.set_timer(AMEND_READ_MS),
            rows: missed
                .into_iter()
                .map(|(row, order)| Gone {
                    order,
                    row,
                    retry: None,
                    ended: None,
                })
                .collect(),
            receipt,
            error: None,
        });
        for id in ids {
            self.read_cancel_check(cx, &id, check);
        }
        true
    }
    /// One gone order's final status: `(status, original size, unfilled size)`.
    pub(crate) fn cancel_check_read(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        id: &str,
        check: AmendRead,
        read: Result<(&str, f64, f64), &str>,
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
            .find(|row| row.order.id == id && row.ended.is_none())
        else {
            return;
        };
        let ended = match read {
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
            self.settle_gone(cx);
            return true;
        }
        let check = gone.check;
        let Some(row) = gone.rows.iter_mut().find(|row| row.retry == Some(timer)) else {
            return false;
        };
        row.retry = None;
        let id = row.order.id.clone();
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
        if gone.rows.iter().any(|row| row.ended.is_none()) {
            return;
        }
        cx.clear_timer(gone.timer);
        let mut errors = Vec::new();
        for row in &gone.rows {
            let error = match row.ended {
                Some(Ended::Filled(amount)) => already_filled(&row.order.symbol, amount),
                Some(Ended::Triggered) => closed_unconfirmed(&row.order.symbol, SAID, true),
                Some(Ended::Unread) | None => closed_unconfirmed(&row.order.symbol, SAID, false),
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
