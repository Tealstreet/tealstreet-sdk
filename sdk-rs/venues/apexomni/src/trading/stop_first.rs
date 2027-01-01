//! A stop that stands by itself moves by placing the new one first: two reduce-only `STOP_MARKET` orders rest side by
//! side on ApeX, so the position is never left without one (TEAL-1158). README "Moving a stop".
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
    /// The old stop fired meanwhile, so what the new one would close is closed: it is being cancelled.
    Dropping,
}
pub(super) struct StopMove {
    old: StopGuard,
    new: String,
    stage: Stage,
    since: f64,
    /// ApeX refused the cancel, which can mean that the order just ended: it is read before this is told.
    refused: bool,
    /// The account stream said that the new stop has ended.
    new_ended: bool,
}
impl StopMove {
    pub(super) fn new(old: StopGuard) -> Box<Self> {
        Box::new(Self {
            old,
            new: String::new(),
            stage: Stage::Placing,
            since: 0.0,
            refused: false,
            new_ended: false,
        })
    }
    /// The order the stage is about.
    pub(super) fn about(&self) -> &str {
        match self.stage {
            Stage::Clearing => &self.old.order.id,
            _ => &self.new,
        }
    }
    pub(super) fn note_ended(&mut self, id: &str) {
        self.new_ended |= self.new == id;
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
            (Call::Cancel, Stage::Clearing) if self.new_ended => Err(not_sent(format!(
                "The new {} stop ended, so the old one at {} was kept",
                self.old.order.symbol, self.old.order.price
            ))),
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
            Stage::Dropping => format!(
                "Your {symbol} stop at {from} was reached while it was moving, and the new one at {to} may still be open. Check your open orders."
            ),
        }
    }
    fn not_moved(&self, reason: &str) -> VenueError {
        let (symbol, from) = (&self.old.order.symbol, self.old.order.price);
        let text = format!(
            "Your {symbol} stop was not moved, and the old stop at {from} is still in place"
        );
        told(match reason {
            "" => format!("{text}."),
            reason => format!("{text} ({reason})"),
        })
    }
}
fn told(text: String) -> VenueError {
    VenueError {
        presents: true,
        ..VenueError::new(text).kind(ErrorKind::Rejected)
    }
}

/// Only what was proven to rest beside another: a reduce-only `STOP_MARKET` that stands by itself and is untouched,
/// sent as one order.
pub(super) fn moves_first(
    stop: &StopGuard,
    filled: f64,
    market_trigger: bool,
    orders: usize,
) -> bool {
    stop.order.kind == OrderType::StopLoss
        && stop.parent.is_none()
        && stop.closes.is_some()
        && market_trigger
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
            match placed {
                Some(id) => {
                    moving.new.clone_from(&id);
                    moving.since = cx.now;
                    job.ids.push(id);
                }
                None => self.note_cancel(cx, &[moving.about().to_owned()]),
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
                error.message = moving.not_moved(&error.message).message;
            } else if moving.stage != Stage::Placing && !moving.new_ended {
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
        let rests = row.as_ref().is_some_and(filled_part::rests);
        // A stop that fired and found nobody to trade with closed nothing.
        let (ended, closed, whole) = match row.as_ref().and_then(filled_part::end) {
            Some(End::Fired { closed }) => {
                let closed = closed.unwrap_or(0.0) > 0.0;
                (true, closed, row.is_some_and(|row| row.status == "FILLED"))
            }
            Some(End::Cancelled) => (true, false, false),
            None => (false, false, false),
        };
        let mut again = None;
        let went = match moving.stage {
            Stage::Placing if rests || closed => {
                job.steps.push_back(moving.enter(Stage::Clearing, cx.now));
                Ok(())
            }
            Stage::Placing if ended => Err(moving.not_moved("ApeX removed the new one")),
            Stage::Clearing if whole => {
                job.steps.push_back(moving.enter(Stage::Dropping, cx.now));
                Ok(())
            }
            Stage::Clearing if ended => Ok(()),
            Stage::Dropping if ended => Err(told(format!(
                "Your {} stop at {} was reached while it was moving, so the new one at {} was removed.",
                moving.old.order.symbol, moving.old.order.price, moving.old.trigger
            ))),
            _ if rests && moving.refused => Err(told(moving.unconfirmed())),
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
