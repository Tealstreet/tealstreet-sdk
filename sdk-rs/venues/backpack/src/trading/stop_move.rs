//! A stop moves by placing the new one first: Backpack rests two reduce-only stops for one
//! position side by side, and removes one left behind once the position closes (TEAL-1158).
use super::*;
use safe_cex_engine::request_context::PendingPlacement;
use safe_cex_engine::stop_move::{
    Stage, closed_while_moving, not_moved, old_not_cancelled, unconfirmed,
};

pub(super) struct StopMove {
    pub(super) old: Order,
    /// Our client ID on the new stop: what an unclear answer is looked up by.
    pub(super) client: u32,
    pub(super) to: f64,
    pub(super) stage: Stage,
    /// A success answer that named no order ID, until the read finds it by client ID.
    pub(super) pending: Option<PendingPlacement>,
}

/// A market stop-loss that has not triggered. Take profits and trigger-limits were not proven
/// to rest side by side, so they still cancel first and are put back if refused.
pub(super) fn moves_stop_first(old: &Order, execution_limit: bool) -> bool {
    old.kind == OrderType::StopLoss && !execution_limit && old.reduce_only && old.filled == 0.0
}

impl StopMove {
    pub(super) fn unconfirmed(&self) -> String {
        unconfirmed(&self.old.symbol, self.old.price, self.to, self.stage)
    }

    /// The position this stop guards is proven closed.
    fn flat(&self, store: &safe_cex_engine::Store) -> bool {
        store.loaded().positions
            && !store.positions().iter().any(|p| {
                p.symbol == self.old.symbol
                    && p.contracts > 0.
                    && ((p.side == PositionSide::Long && self.old.side == OrderSide::Sell)
                        || (p.side == PositionSide::Short && self.old.side == OrderSide::Buy))
            })
    }

    /// What the trader is told when a step of the move fails, and whether the venue's own
    /// reason follows it.
    fn explain(&self, store: &safe_cex_engine::Store, error: &VenueError) -> (String, bool) {
        let (symbol, from) = (&self.old.symbol, self.old.price);
        // Backpack removes a stop left on a closed position itself, whatever either answer was.
        if self.flat(store) {
            return (closed_while_moving(symbol), false);
        }
        let definite = matches!(error.outcome, Some(Outcome::Rejected | Outcome::NotSent));
        match (self.stage, definite) {
            (Stage::Placing, true) => (not_moved(symbol, from), true),
            (Stage::Clearing, true) => (old_not_cancelled(symbol, from, self.to), true),
            _ => (self.unconfirmed(), false),
        }
    }
}

impl Backpack {
    /// After the new stop's answer named its order ID: cancel the old one.
    pub(super) fn clear_old_stop(job: &mut Job) {
        let Some(moving) = job.stop_move.as_mut() else {
            return;
        };
        if moving.stage != Stage::Placing {
            return;
        }
        moving.stage = Stage::Clearing;
        let cancel = Step::Cancel {
            symbol: moving.old.symbol.clone(),
            id: moving.old.id.clone(),
            optional: false,
            link: None,
        };
        append_step(job, cancel);
    }

    /// Continues the move's serial Plan with its next call, or finishes it.
    pub(super) fn continue_stop_move(&mut self, cx: &mut Cx<'_, Pending>, request: &Request) {
        let managed = request.managed.as_ref().expect("a streamed move");
        let job = self
            .trading
            .jobs
            .get(&request.command)
            .expect("an active move");
        if let Some(next) = job.steps.get(job.next) {
            match cx.continue_serial_plan(
                &managed.plan,
                &managed.slot,
                &managed.context,
                serial_call(next),
            ) {
                Ok(_) => self.run_trade(cx, request.command),
                Err(reason) => {
                    let _ = cx.fail_plan(&managed.plan, reason.venue_error());
                }
            }
            return;
        }
        let _ = cx.finish_plan_call(&managed.plan, &managed.slot, &managed.context);
        let _ = cx.done_plan(&managed.plan, serde_json::to_string(&job.ids).unwrap());
    }

    /// The open-orders read after an unclear answer: the new stop is looked up by our client ID.
    pub(super) fn stop_move_lookup(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        found: Option<String>,
    ) {
        let job = self
            .trading
            .jobs
            .get_mut(&request.command)
            .expect("an active move");
        let Some(id) = found else {
            let error =
                VenueError::new("Backpack did not list the new stop").outcome(Outcome::Unknown);
            return self.stop_move_failed(cx, request, error, true);
        };
        let moving = job.stop_move.as_mut().expect("a stop move");
        let client = moving.client;
        if let Some(receipt) = moving.pending.take()
            && cx
                .resolve_placement_identity(receipt, vec![id.clone()])
                .is_err()
        {
            let error = VenueError::new("Backpack's answer for the new stop is no longer current")
                .outcome(Outcome::Unknown);
            return self.stop_move_failed(cx, request, error, true);
        }
        self.trading.links.remember(&id, Some(client));
        let job = self.trading.jobs.get_mut(&request.command).unwrap();
        job.ids.push(id);
        Self::clear_old_stop(job);
        self.continue_stop_move(cx, &request);
    }

    /// A success answer that names no order ID proves nothing either way: it is held pending and
    /// the new stop looked up by our client ID. True when the move took the answer over.
    pub(super) fn stop_move_pending(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: &Request,
    ) -> bool {
        let (Some(managed), Some(job)) = (
            request.managed.as_ref(),
            self.trading.jobs.get_mut(&request.command),
        ) else {
            return false;
        };
        let Some(moving) = job.stop_move.as_mut().filter(|m| m.stage == Stage::Placing) else {
            return false;
        };
        if !request.step.places() {
            return false;
        }
        let Ok(receipt) = cx.http_pending_placement(&managed.context) else {
            return false;
        };
        moving.pending = Some(receipt);
        let next = Step::OpenOrders {
            symbol: moving.old.symbol.clone(),
        };
        let call = serial_call(&next);
        if cx
            .continue_serial_plan(&managed.plan, &managed.slot, &managed.context, call)
            .is_err()
        {
            let mut error = VenueError::new(moving.unconfirmed()).outcome(Outcome::Unknown);
            error.presents = true;
            let _ = cx.finish_plan_call(&managed.plan, &managed.slot, &managed.context);
            let _ = cx.fail_plan(&managed.plan, job.write_plan.attach(error));
            return true;
        }
        append_step(job, next);
        self.run_trade(cx, request.command);
        true
    }

    /// A step of the move failed. Nothing is ever sent again.
    pub(super) fn stop_move_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        error: VenueError,
        data: bool,
    ) {
        let managed = request.managed.as_ref().expect("a streamed move");
        let job = self
            .trading
            .jobs
            .get_mut(&request.command)
            .expect("an active move");
        record_failure(&mut job.write_plan, &job.elements[request.write], &error);
        let moving = job.stop_move.as_ref().expect("a stop move");
        let (message, detail) = moving.explain(cx.store, &error);
        let mut error = error;
        error.message = if detail {
            format!("{message} ({})", error.message)
        } else {
            message
        };
        error.presents = true;
        if data {
            let _ = cx.finish_plan_call(&managed.plan, &managed.slot, &managed.context);
        }
        let error = job.write_plan.attach(error.partial_ids(&job.ids));
        if data && error.outcome == Some(Outcome::Unknown) {
            let event = crate::unknown_telemetry::event(request.command, &error);
            cx.event(event.level, event.code, event.message, event.fields);
        }
        let _ = cx.fail_plan(&managed.plan, error);
    }
}
