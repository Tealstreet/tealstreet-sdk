//! A stop moves by placing the new one first: whole stops (TEAL-1182) and sized reduce-only ones
//! rest side by side, so the position is never left without one while it moves.
use super::*;
use safe_cex_engine::stop_move::{SHOWN_WAIT_MS, names};

/// Starts every message about a move whose end is unknown; the final formatter keeps those.
pub(super) const UNCONFIRMED: &str = "Moving your";
const LOOK_MS: f64 = 250.0;
/// Looks between two order reads.
const READ_EVERY: u32 = 10;

pub(super) struct StopMove {
    old: Order,
    new: String,
    to: f64,
    stage: Stage,
    wait: Option<Wait>,
}
#[derive(Clone, Copy, PartialEq)]
enum Stage {
    Placing,
    /// The new stop is listed: the old one is being cancelled.
    Clearing,
    /// The side was proven flat: both stops are being cancelled.
    Flat,
}
struct Wait {
    timer: TimerId,
    until: f64,
    looks: u32,
    /// The first position read issued after the position looked closed.
    flat_read: Option<u32>,
}
impl StopMove {
    pub(super) fn waiting(&self) -> bool {
        self.wait.is_some()
    }
    pub(super) fn placing(&self) -> bool {
        self.stage == Stage::Placing
    }
    pub(super) fn waits_on(&self, timer: TimerId) -> bool {
        self.wait.as_ref().is_some_and(|wait| wait.timer == timer)
    }
    /// What is told when the old stop was not found and may rest under another order ID.
    pub(super) fn maybe_open(&self) -> VenueError {
        told(self.unconfirmed())
    }
    pub(super) fn end_wait(&mut self) -> Option<TimerId> {
        self.wait.take().map(|wait| wait.timer)
    }
    fn listed<'a>(&self, store: &'a safe_cex_engine::Store) -> Option<&'a Order> {
        store.orders().iter().find(|order| {
            names(
                std::slice::from_ref(&self.new),
                &order.id,
                order.client_order_id.as_deref(),
            ) && order.id != self.new
                && order.symbol == self.old.symbol
                && order.side == self.old.side
                && order.kind == self.old.kind
                && (order.amount == 0.) == (self.old.amount == 0.)
                && order.status == OrderStatus::Open
        })
    }
    /// The last word before a cancel leaves: it never removes the only stop of an open position.
    pub(super) fn cancel_veto(&self, store: &safe_cex_engine::Store) -> Result<(), VenueError> {
        match self.stage {
            Stage::Flat
                if !store.loaded().positions || protective::closes_position(store, &self.old) =>
            {
                Err(not_sent(
                    "Hyperliquid position is open again; its stops were kept",
                ))
            }
            Stage::Clearing if self.listed(store).is_none() => Err(not_sent(
                "The new Hyperliquid stop is no longer listed; the old stop was kept",
            )),
            _ => Ok(()),
        }
    }
    /// Tells the trader which stops they have, beside the venue's reason where it gave one.
    pub(super) fn explain(
        &self,
        store: &safe_cex_engine::Store,
        error: &mut VenueError,
    ) -> Option<String> {
        if error.presents {
            return None;
        }
        let (symbol, from) = (&self.old.symbol, self.old.price);
        let unsent = error.outcome == Some(Outcome::NotSent);
        let refused = error.outcome == Some(Outcome::Rejected)
            && error.kind != Some(ErrorKind::RateLimited)
            && custody::known_protective_refusal(&error.message);
        match self.stage {
            Stage::Placing if unsent => return None,
            Stage::Placing if refused => {
                return Some(format!(
                    "Your {symbol} stop was not moved, and the old stop at {from} is still in place."
                ));
            }
            Stage::Clearing if unsent && self.listed(store).is_none() => {
                return Some(format!("The old {symbol} stop at {from} was kept."));
            }
            // The cancel never left: say so plainly. "may still be open" keeps NX's order-risk toast
            // up, and stays true if the old stop fired meanwhile.
            Stage::Clearing if unsent => {
                let to = self.to;
                return Some(format!(
                    "The new {symbol} stop at {to} is open, and the old one at {from} was not cancelled, so it may still be open too. Cancel it from your open orders."
                ));
            }
            _ => {}
        }
        error.message = self.unconfirmed();
        error.presents = true;
        None
    }
    fn unconfirmed(&self) -> String {
        let (symbol, from, to) = (&self.old.symbol, self.old.price, self.to);
        let stops = match self.stage {
            Stage::Placing => {
                format!(
                    "The old stop at {from} was kept, and the new one at {to} may still be open too."
                )
            }
            Stage::Clearing => {
                format!(
                    "The new stop at {to} is open, and the old one at {from} may still be open too."
                )
            }
            Stage::Flat => {
                format!("The position closed, and its stops at {from} and {to} may still be open.")
            }
        };
        format!("{UNCONFIRMED} {symbol} stop wasn’t confirmed. {stops} Check your open orders.")
    }
}

fn told(message: String) -> VenueError {
    VenueError {
        presents: true,
        ..unproven(message)
    }
}

/// The one rule for which edit places the new stop before the old one goes: a whole-position stop
/// that stays one, or an untouched sized one that can only close. Take profits were not proven to
/// rest side by side, and two stops that are not reduce-only could both open.
pub(crate) fn moves_stop_first(order: &Order, target: OrderType, amount: Option<f64>) -> bool {
    order.kind == OrderType::StopLoss
        && target == OrderType::StopLoss
        && if order.amount == 0. {
            amount.is_none_or(|amount| amount == 0.)
        } else {
            order.reduce_only && order.filled == 0. && amount.is_none_or(|amount| amount > 0.)
        }
}

impl Hyperliquid {
    /// The refusal for a stop edit that is not made in place, while another order is unconfirmed.
    pub(super) fn cancels_stop_while_held(&self, cx: &Cx<'_, Pending>) -> Option<VenueError> {
        let job = self.trading.active.as_ref()?;
        let Some(Step::Cancel(orders)) = job.steps.front() else {
            return None;
        };
        let old = orders
            .first()
            .filter(|_| job.protection.is_some() && !job.effective)?;
        cx.stop_edit_held(&old.symbol, old.kind, true)
    }
    /// Turns a proven stop's cancel-then-place into place-then-cancel, before either is sent.
    pub(super) fn place_stop_first(&mut self) {
        let Some(job) = self.trading.active.as_mut() else {
            return;
        };
        let first =
            (job.protection.as_ref()).is_some_and(|amend| amend.moves_stop_first(job.amend_total));
        if !first || job.effective || job.stop_move.is_some() {
            return;
        }
        let Some(Step::Cancel(orders)) = job.steps.front() else {
            return;
        };
        let (Some(old), Some(Step::Place(opts))) = (orders.first().cloned(), job.steps.get(1))
        else {
            return;
        };
        let Some(new) = opts.client_order_id.clone() else {
            return;
        };
        job.stop_move = Some(StopMove {
            old,
            new,
            to: opts.price.unwrap_or(0.),
            stage: Stage::Placing,
            wait: None,
        });
        job.steps.pop_front();
        job.journal = write_plan::Journal::new(&job.steps);
    }
    /// The new stop was accepted, which proves nothing rests: step aside until a list shows it,
    /// so other trades go on meanwhile. True once it has.
    pub(super) fn await_new_stop(&mut self, cx: &mut Cx<'_, Pending>) -> bool {
        if !self.trading.active.as_ref().is_some_and(|job| {
            job.effective && job.stop_move.as_ref().is_some_and(StopMove::placing)
        }) {
            return false;
        }
        if let Err(error) = self.park_trade_builder(cx) {
            self.finish_trade(cx, Err(error));
            return true;
        }
        let mut job = self.trading.active.take().unwrap();
        job.stop_move.as_mut().unwrap().wait = Some(Wait {
            timer: cx.set_timer(LOOK_MS),
            until: cx.now + SHOWN_WAIT_MS,
            looks: 0,
            flat_read: None,
        });
        let symbol = job.stop_move.as_ref().unwrap().old.symbol.clone();
        self.trading.queue.push_front(job);
        self.read_orders_for_write(cx, &symbol);
        true
    }
    pub(super) fn look_for_new_stop(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) {
        let Some(index) = self.trading.queue.iter().position(|job| {
            job.stop_move
                .as_ref()
                .is_some_and(|moving| moving.waits_on(timer))
        }) else {
            return;
        };
        let mut job = self.trading.queue.remove(index).unwrap();
        let filled = job.amend_filled;
        let moving = job.stop_move.as_mut().unwrap();
        let mut wait = moving.wait.take().unwrap();
        wait.looks += 1;
        let shown = moving.listed(cx.store).cloned();
        let closed = cx.store.loaded().positions
            && (filled || !protective::closes_position(cx.store, &moving.old));
        let mut open = !closed && cx.store.loaded().positions;
        let mut flat = false;
        if closed || wait.flat_read.is_some() {
            let ask = wait.flat_read.is_none() || wait.looks.is_multiple_of(READ_EVERY);
            let read = *wait
                .flat_read
                .get_or_insert_with(|| self.next_state_read(cx, &moving.old.symbol));
            if self.state_read_committed(cx, &moving.old.symbol, read) {
                flat = !protective::closes_position(cx.store, &moving.old);
                open = !flat;
            } else {
                open = false;
                if ask {
                    self.read_state_of(cx, &moving.old.symbol);
                }
            }
        }
        if let Some(new) = shown.filter(|_| open || flat) {
            // A sized stop can close only part of the position: the new one stays for the rest.
            let listed = cx.store.order(&moving.old.id);
            if filled && !flat && listed.is_none_or(|old| old.status != OrderStatus::Open) {
                let (symbol, from, to) = (&moving.old.symbol, moving.old.price, moving.to);
                let error = told(format!(
                    "Your {symbol} stop at {from} was reached while it was moving. The new one at {to} stays for what is left of the position."
                ));
                let error = error.partial_ids(&job.ids);
                self.finish_trade_owner(cx, &job, Err(error), UnknownReporter::Venue);
                self.pump_trades(cx);
                return;
            }
            let mut cancels = vec![
                cx.store
                    .order(&moving.old.id)
                    .unwrap_or(&moving.old)
                    .clone(),
            ];
            moving.stage = Stage::Clearing;
            if flat {
                moving.stage = Stage::Flat;
                cancels.push(new);
            }
            job.steps.push_back(Step::Cancel(cancels));
            self.trading.queue.push_front(job);
            self.pump_trades(cx);
            return;
        }
        if cx.now < wait.until {
            wait.timer = cx.set_timer(LOOK_MS);
            if wait.looks.is_multiple_of(READ_EVERY) {
                self.read_orders_for_write(cx, &moving.old.symbol);
            }
            moving.wait = Some(wait);
            self.trading.queue.insert(index, job);
            return;
        }
        let error = told(moving.unconfirmed()).partial_ids(&job.ids);
        self.finish_trade_owner(cx, &job, Err(error), UnknownReporter::Venue);
        self.pump_trades(cx);
    }
    /// The cancel landed on a side proven flat: the move itself did not happen.
    pub(super) fn stop_move_outcome(job: &Job) -> Result<(), VenueError> {
        match &job.stop_move {
            Some(moving) if moving.stage == Stage::Flat => Err(told(format!(
                "Your {} position closed while its stop was moving, so its stops were removed.",
                moving.old.symbol
            ))),
            _ => Ok(()),
        }
    }
}
