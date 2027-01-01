//! A stop that stands by itself moves by placing the new one first: reduce-only stops rest side by side on ApeX, so the
//! position is never left without one (TEAL-1158). README "Moving a stop".
use super::*;
use safe_cex_engine::cover::End;
use safe_cex_engine::stop_move::SHOWN_WAIT_MS;

const LOOK_MS: u32 = 250;

/// One call of a move; its stage says which order it is about.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Call {
    Place,
    Cancel,
    Read,
}
#[derive(Clone, Copy, PartialEq)]
enum Stage {
    Placing,
    /// The new stop was read as resting: the old one is being cancelled.
    Clearing,
}
/// What the account stream last said about the new stop, beside the reads.
#[derive(Clone, Copy, PartialEq)]
enum Seen {
    Waiting,
    /// Its price was reached and it is not filled whole: it can still end without closing anything.
    Working,
    Whole,
    Ended,
}
pub(super) struct StopMove {
    old: StopGuard,
    new: String,
    stage: Stage,
    since: f64,
    /// ApeX refused the cancel, which can mean that the order just ended: it is read before this is told.
    refused: bool,
    seen: Seen,
}
impl StopMove {
    pub(super) fn new(old: StopGuard) -> Box<Self> {
        Box::new(Self {
            old,
            new: String::new(),
            stage: Stage::Placing,
            since: 0.0,
            refused: false,
            seen: Seen::Waiting,
        })
    }
    /// The order the stage is about.
    pub(super) fn about(&self) -> &str {
        match self.stage {
            Stage::Clearing => &self.old.order.id,
            _ => &self.new,
        }
    }
    /// A row of the account stream, judged as the read judges it. An end is final: a late row changes nothing.
    fn note(&mut self, row: &crate::private_wire::OrderRow<'_>) {
        if self.new != row.id || matches!(self.seen, Seen::Whole | Seen::Ended) {
            return;
        }
        self.seen = match row.status.as_ref() {
            "FILLED" => Seen::Whole,
            "CANCELED" | "EXPIRED" => Seen::Ended,
            "OPEN" => Seen::Working,
            _ if row.cum_success_fill_size.unwrap_or(0.0) > 0.0 => Seen::Working,
            _ => self.seen,
        };
    }
    /// Why the old stop must not be cancelled any more.
    fn keeps_old(&self) -> Option<&'static str> {
        match self.seen {
            Seen::Ended => Some("ended"),
            Seen::Working => Some("was reached and has not closed everything yet"),
            Seen::Waiting | Seen::Whole => None,
        }
    }
    /// The last check before a write leaves.
    pub(super) fn veto(
        &self,
        call: Call,
        store: &safe_cex_engine::Store,
        now: f64,
    ) -> Result<(), VenueError> {
        match (call, self.stage) {
            (Call::Place, _) => self.old.validate(store, now),
            (Call::Cancel, Stage::Clearing) => match self.keeps_old() {
                Some(why) => Err(not_sent(format!(
                    "The new {} stop at {} {why}, so the old one at {} was kept",
                    self.old.order.symbol, self.old.trigger, self.old.order.price
                ))),
                None => Ok(()),
            },
            _ => Ok(()),
        }
    }
    fn step(&self, call: Call) -> Step {
        let id = vec![pair("id", self.about())];
        let request = match call {
            Call::Read => sign::Request::get("/v3/order", id),
            _ => sign::Request::form("/v3/delete-order", id),
        };
        Step::Write(request, Accepted::Move(call), vec![], vec![])
    }
    fn enter(&mut self, stage: Stage, now: f64) -> Step {
        (self.stage, self.since, self.refused) = (stage, now, false);
        self.step(Call::Cancel)
    }
    /// What the trader has when the answer to the present call stays unknown.
    pub(super) fn unconfirmed(&self) -> String {
        let (symbol, from, to) = (
            &self.old.order.symbol,
            self.old.order.price,
            self.old.trigger,
        );
        match self.stage {
            Stage::Placing => format!(
                "Moving your {symbol} stop wasn’t confirmed. The old stop at {from} was kept, and the new one at {to} may still be open too. Check your open orders."
            ),
            Stage::Clearing => format!(
                "Moving your {symbol} stop wasn’t confirmed. The new stop at {to} is open, and the old one at {from} may still be open too. Check your open orders."
            ),
        }
    }
    fn not_moved(&self, store: &safe_cex_engine::Store, reason: &str) -> VenueError {
        let (symbol, from) = (&self.old.order.symbol, self.old.order.price);
        let open = (store.order(&self.old.order.id))
            .is_some_and(|order| order.status == OrderStatus::Open);
        let old = match open {
            true => "is still in place",
            false => "is no longer listed",
        };
        let text = format!(
            "Your {symbol} stop was not moved, and the old stop at {from} {old} ({reason})"
        );
        told(match open {
            true => text,
            false => format!("{text}. Check your position and your open orders."),
        })
    }
}
/// A new stop that waits for its price. `OPEN` is no proof: its price was reached, and it can end unfilled.
fn waits(row: &crate::private_wire::OrderRow<'_>) -> bool {
    row.status == "UNTRIGGERED" && row.cum_success_fill_size.unwrap_or(0.0) == 0.0
}
fn told(text: String) -> VenueError {
    VenueError {
        presents: true,
        ..VenueError::new(text).kind(ErrorKind::Rejected)
    }
}

/// Only what was proven to rest beside another: a reduce-only stop that stands by itself and is untouched, sent as one
/// order.
pub(super) fn moves_first(stop: &StopGuard, filled: f64, orders: usize) -> bool {
    stop.order.kind == OrderType::StopLoss
        && stop.parent.is_none()
        && stop.closes.is_some()
        && filled == 0.0
        && orders == 1
}
/// The replacement's placement as the move's own.
pub(super) fn placement(step: Step) -> Step {
    match step {
        Step::Write(request, Accepted::Place, receipts, contracts) => {
            Step::Write(request, Accepted::Move(Call::Place), receipts, contracts)
        }
        step => step,
    }
}

impl ApexOmni {
    pub(crate) fn note_moving(&mut self, row: &crate::private_wire::OrderRow<'_>) {
        if let Some(moving) = (self.trading.active.as_mut()).and_then(|job| job.moving.as_mut()) {
            moving.note(row);
        }
    }

    /// ApeX took a write; `placed` is the new stop's ID. Neither answer proves anything: the order is read.
    pub(super) fn move_written(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        delivery: &Request,
        placed: Option<String>,
    ) {
        let Some(mut job) = self.trading.active.take() else {
            return;
        };
        if let Some(moving) = job.moving.as_mut() {
            // The old stop stays listed until the read proves that it has ended.
            if let Some(id) = placed {
                moving.new.clone_from(&id);
                moving.since = cx.now;
                job.ids.push(id);
            }
            job.steps.push_back(moving.step(Call::Read));
        }
        self.part_go_on(cx, delivery, job, Ok(()), true, Some(CONFIRM_MS));
    }

    pub(super) fn move_cancel_refused(&mut self, cx: &mut Cx<'_, Pending>, delivery: &Request) {
        let Some(mut job) = self.trading.active.take() else {
            return;
        };
        if let Some(moving) = job.moving.as_mut() {
            moving.refused = true;
            job.steps.push_back(moving.step(Call::Read));
        }
        self.part_go_on(cx, delivery, job, Ok(()), true, Some(CONFIRM_MS));
    }

    /// A write failed, and is never sent again.
    pub(super) fn move_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        delivery: &Request,
        mut error: VenueError,
        unknown: bool,
    ) {
        let Some(job) = self.trading.active.take() else {
            return;
        };
        let unsent = error.outcome == Some(Outcome::NotSent);
        if let Some(moving) = job.moving.as_ref() {
            if unknown {
                error.message = moving.unconfirmed();
            } else if moving.stage == Stage::Placing && !unsent {
                error.message = moving.not_moved(cx.store, &error.message).message;
            } else if moving.stage != Stage::Placing && moving.keeps_old().is_none() {
                // Only a cancel that never left comes here: a refused one is read.
                error.message = moving.unconfirmed();
            }
            error.presents = true;
        }
        if !job.ids.is_empty() {
            error = error.partial_ids(&job.ids);
        }
        self.trading.active = Some(job);
        if unknown {
            self.emit_native_unknown(cx, delivery, &error, false);
        }
        let Some(job) = self.trading.active.take() else {
            return;
        };
        self.part_go_on(cx, delivery, job, Err(error), !unknown && !unsent, None);
    }

    /// The answer to a read; `None` when none came.
    pub(super) fn move_read(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        delivery: &Request,
        response: Option<Response<'_>>,
    ) {
        let Some(mut job) = self.trading.active.take() else {
            return;
        };
        let answered = response.is_some();
        let Some(mut moving) = job.moving.take() else {
            return;
        };
        let row = (response.as_ref())
            .filter(|response| (200..300).contains(&response.status))
            .and_then(|response| filled_part::one(response.body))
            .filter(|row| row.id == moving.about());
        let whole = row.as_ref().is_some_and(|row| row.status == "FILLED");
        let (from, to) = (moving.old.order.price, moving.old.trigger);
        let symbol = &moving.old.order.symbol;
        let mut again = None;
        let went = match (moving.stage, row.as_ref().and_then(filled_part::end)) {
            (Stage::Placing, _) if whole || row.as_ref().is_some_and(waits) => {
                if whole {
                    moving.seen = Seen::Whole;
                }
                job.steps.push_back(moving.enter(Stage::Clearing, cx.now));
                Ok(())
            }
            // Without a whole fill the old stop still has something to protect.
            (Stage::Placing, Some(End::Fired { closed })) if closed.unwrap_or(0.0) > 0.0 => {
                Err(moving.not_moved(
                    cx.store,
                    "the new one was reached at once and closed only part of it",
                ))
            }
            (Stage::Placing, Some(_)) => {
                Err(moving.not_moved(cx.store, "ApeX removed the new one"))
            }
            (Stage::Clearing, Some(end)) => {
                if !whole {
                    self.note_cancel(cx, &[moving.about().to_owned()]);
                }
                let fired = matches!(end, End::Fired { closed } if closed.unwrap_or(0.0) > 0.0);
                match moving.seen {
                    Seen::Whole | Seen::Ended if fired => Err(told(format!(
                        "Your {symbol} stop at {from} was reached while it was moving, and the new one at {to} has ended too. If any of the position is left, it may have no stop. Check your position."
                    ))),
                    // The new one stays for what is left of the position; ApeX ends it once that is closed.
                    _ if fired => Err(told(format!(
                        "Your {symbol} stop at {from} was reached while it was moving. The new one at {to} stays for what is left of the position."
                    ))),
                    Seen::Ended => Err(told(format!(
                        "Your old {symbol} stop at {from} was cancelled, and the new one at {to} ended meanwhile. Your position may have no stop. Check it now."
                    ))),
                    _ => Ok(()),
                }
            }
            _ if moving.refused && row.as_ref().is_some_and(filled_part::rests) => {
                Err(told(format!(
                    "The new {symbol} stop at {to} is open. ApeX refused to cancel the old one at {from}: it was not cancelled, so it is still open too. Cancel it from your open orders."
                )))
            }
            _ if cx.now - moving.since < SHOWN_WAIT_MS => {
                job.steps.push_back(moving.step(Call::Read));
                again = Some(LOOK_MS);
                Ok(())
            }
            _ => Err(VenueError {
                presents: true,
                ..unknown(moving.unconfirmed())
            }),
        };
        let went = went.map_err(|error| error.partial_ids(&job.ids));
        job.moving = Some(moving);
        let unproven = (went.as_ref().err())
            .filter(|error| error.outcome == Some(Outcome::Unknown))
            .cloned();
        self.trading.active = Some(job);
        if let Some(error) = unproven {
            self.emit_native_unknown(cx, delivery, &error, true);
        }
        let Some(job) = self.trading.active.take() else {
            return;
        };
        self.part_go_on(cx, delivery, job, went, answered, again);
    }
}
