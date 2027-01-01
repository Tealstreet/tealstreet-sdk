//! A write waiting for its answer does not hold up protection (TEAL-1370). A job that is waiting
//! gives up the active place, and a stop, a target, a close or a cancel that needs nothing from it
//! goes out beside it. Whatever arrives for a job first brings that job back to the active place.
use super::*;
use safe_cex_engine::Store;
use safe_cex_engine::client_order_id::is_from_grid;

/// Jobs under way at once: one ordinary and three that passed it. With the setting slot that is
/// five writes, one short of the six connections a browser opens to one host.
const MOST: usize = 4;

/// A job under way that is not in the active place, with everything only it waits on.
pub(super) struct Beside {
    pub(super) job: Job,
    inflight: bool,
    builder_wait: Option<TimerId>,
    amend_wait: Option<(TimerId, AmendRead)>,
    amend_retry: Option<(TimerId, String, AmendRead)>,
    amend_unknowns: usize,
    amend_issuing: bool,
    gone_receipt: Option<safe_cex_engine::request_context::PendingCancel>,
}
impl Beside {
    fn waits_on(&self, timer: TimerId) -> bool {
        self.builder_wait == Some(timer)
            || self.amend_wait.is_some_and(|(own, _)| own == timer)
            || matches!(&self.amend_retry, Some((own, _, _)) if *own == timer)
            || self.job.custody.as_ref().is_some_and(|c| c.times(timer))
            || (self.job.gone.as_ref()).is_some_and(|gone| gone.waits_on(timer))
    }
}

impl Trading {
    /// Empties the active place, keeping what its job waits on.
    pub(super) fn set_aside(&mut self) -> Option<Beside> {
        let job = self.active.take()?;
        Some(Beside {
            job,
            inflight: std::mem::take(&mut self.inflight),
            builder_wait: self.builder_wait.take(),
            amend_wait: self.amend_wait.take(),
            amend_retry: self.amend_retry.take(),
            amend_unknowns: std::mem::take(&mut self.amend_unknowns),
            amend_issuing: std::mem::take(&mut self.amend_issuing),
            gone_receipt: self.gone_receipt.take(),
        })
    }
    pub(super) fn put_back(&mut self, beside: Beside) {
        self.active = Some(beside.job);
        self.inflight = beside.inflight;
        self.builder_wait = beside.builder_wait;
        self.amend_wait = beside.amend_wait;
        self.amend_retry = beside.amend_retry;
        self.amend_unknowns = beside.amend_unknowns;
        self.amend_issuing = beside.amend_issuing;
        self.gone_receipt = beside.gone_receipt;
    }
    /// Makes the matching job the active one; without a match the active place keeps its job.
    fn bring_back(&mut self, wanted: impl Fn(&Beside) -> bool) -> bool {
        let Some(index) = self.beside.iter().position(wanted) else {
            return false;
        };
        let found = self.beside.swap_remove(index);
        let current = self.set_aside();
        self.beside.extend(current);
        self.put_back(found);
        true
    }
    pub(super) fn bring_job(&mut self, wanted: impl Fn(&Job) -> bool) -> bool {
        self.bring_back(|beside| wanted(&beside.job))
    }
    pub(super) fn bring_amend(&mut self, amend: AmendRead) {
        self.bring_back(|beside| beside.amend_wait.is_some_and(|(_, own)| own == amend));
    }
    pub(super) fn bring_timer(&mut self, timer: TimerId) {
        self.bring_back(|beside| beside.waits_on(timer));
    }
    /// Every job under way, the active one first.
    pub(super) fn under_way(&self) -> impl Iterator<Item = &Job> {
        (self.active.iter()).chain(self.beside.iter().map(|beside| &beside.job))
    }
    /// Every job there is, but for a sent leverage or margin change.
    pub(super) fn jobs(&self) -> impl Iterator<Item = &Job> {
        self.under_way().chain(&self.queue)
    }
    pub(super) fn jobs_mut(&mut self) -> impl Iterator<Item = &mut Job> {
        (self.active.iter_mut())
            .chain(self.beside.iter_mut().map(|beside| &mut beside.job))
            .chain(&mut self.queue)
    }
    pub(crate) fn builder_waits(&self) -> bool {
        self.builder_wait.is_some() || self.beside.iter().any(|own| own.builder_wait.is_some())
    }
    /// The active job can do nothing until an answer arrives.
    fn waiting(&self) -> bool {
        self.inflight
            || self.builder_wait.is_some()
            || self.amend_wait.is_some()
            || self.active.as_ref().is_some_and(|job| {
                job.gone.is_some() && job.custody.as_ref().is_some_and(custody::Custody::parked)
            })
    }
}

/// Tells whether an order is sent as reduce-only: `Hyperliquid::sent_reduce_only`.
pub(super) type Closes<'a> = &'a dyn Fn(&PlaceOrderOpts) -> bool;

fn is_trigger(order: &PlaceOrderOpts) -> bool {
    matches!(order.kind, OrderType::StopLoss | OrderType::TakeProfit)
}

impl Job {
    /// A new order for this job's position, or the end of one: never a changed order.
    pub(super) fn only_closes(&self, closes: Closes<'_>) -> bool {
        self.amend_source.is_none()
            && self.cover.is_none()
            && !self.steps.is_empty()
            && self.steps.iter().all(|step| match step {
                Step::Place(order) => closes(order),
                Step::Places(orders) => orders.iter().all(closes),
                _ => false,
            })
    }
    /// Whether nothing this still has to send could open or grow a position.
    fn protects(&self, closes: Closes<'_>) -> bool {
        (self.replacing_stop.is_some() && self.orders().all(closes))
            || self.cover.is_some()
            || self.only_closes(closes)
            || (self.amend_source.is_none()
                && matches!(self.steps.front(), Some(Step::Cancel(_)))
                && self.steps.len() == 1)
    }
    pub(super) fn orders(&self) -> impl Iterator<Item = &PlaceOrderOpts> {
        self.steps.iter().flat_map(|step| match step {
            Step::Place(order) => std::slice::from_ref(order),
            Step::Places(orders) => orders.as_slice(),
            Step::Modify { opts, .. } => std::slice::from_ref(&**opts),
            _ => &[],
        })
    }
    fn cancels(&self) -> impl Iterator<Item = &Order> {
        self.steps.iter().flat_map(|step| match step {
            Step::Cancel(orders) => orders.as_slice(),
            Step::Modify { source, .. } => std::slice::from_ref(&**source),
            _ => &[],
        })
    }
    /// The orders its last sent write named, whether it placed or cancelled them.
    fn written(&self) -> (Vec<&Order>, &[Order]) {
        match &self.write {
            Some(Effect::Place(records)) => (records.iter().map(|r| &r.order).collect(), &[]),
            Some(Effect::Modify { source, record, .. }) => {
                (vec![&record.order], std::slice::from_ref(&**source))
            }
            Some(Effect::Cancel(orders)) => (vec![], orders),
            _ => (vec![], &[]),
        }
    }
    /// Whether anything it sent or still has to send is about this market.
    fn concerns(&self, symbol: &str) -> bool {
        let (placed, cancelled) = self.written();
        self.orders().any(|order| order.symbol == symbol)
            || self.cancels().any(|order| order.symbol == symbol)
            || placed.iter().any(|order| order.symbol == symbol)
            || cancelled.iter().any(|order| order.symbol == symbol)
            || (self.replacing_stop.as_ref()).is_some_and(|(own, _, _)| own == symbol)
            || self.replacing_order.as_deref() == Some(symbol)
            || (self.cover.as_ref()).is_some_and(|cover| cover.symbols().any(|own| own == symbol))
    }
    fn names(&self, id: &str) -> bool {
        let (placed, cancelled) = self.written();
        self.references(id)
            || placed
                .into_iter()
                .chain(cancelled)
                .any(|order| order.id == id || order.client_order_id.as_deref() == Some(id))
    }
    /// Whether it placed, or still will, an order this could be a second copy of: one of this kind
    /// on this side of the market. A grid's stop is never such a copy. The grid sends a second one
    /// only on purpose, when the first has no answer and one too many does less harm than none
    /// (lead, 2026-12-30).
    fn places_like(&self, order: &PlaceOrderOpts) -> bool {
        let grids = order.client_order_id.as_deref().is_some_and(is_from_grid);
        if order.kind == OrderType::StopLoss && grids {
            return false;
        }
        let (placed, _) = self.written();
        self.orders().any(|own| {
            own.symbol == order.symbol && own.side == order.side && own.kind == order.kind
        }) || placed.iter().any(|own| {
            own.symbol == order.symbol && own.side == order.side && asked_kind(own) == order.kind
        })
    }
    /// Whether this may go out while `other`, asked for first, is unanswered or still waits.
    /// In one market only a stop, a target or a close may, and only for a position that is
    /// already shown. A like order without a proven outcome could make this a second copy.
    fn passes(&self, other: &Self, store: &Store, closes: Closes<'_>) -> bool {
        let ids = (self.amend_source.as_deref().into_iter())
            .chain(self.orders().filter_map(|o| o.client_order_id.as_deref()))
            .chain(self.cancels().map(|o| o.id.as_str()))
            .chain((self.cancels()).filter_map(|o| o.client_order_id.as_deref()));
        if ids.into_iter().any(|id| other.names(id)) {
            return false;
        }
        if self.only_closes(closes) {
            return self.orders().all(|order| {
                !other.concerns(&order.symbol)
                    || (other.cover.is_none()
                        && !other.places_like(order)
                        && closes_shown(store, order))
            });
        }
        !(self.orders().map(|order| &order.symbol))
            .chain(self.cancels().map(|order| &order.symbol))
            .chain(self.replacing_stop.iter().map(|(symbol, _, _)| symbol))
            .any(|symbol| other.concerns(symbol))
            && (self.cover.as_ref())
                .is_none_or(|cover| cover.symbols().all(|symbol| !other.concerns(symbol)))
    }
}

/// A market order is sent, and so recorded, as an IOC limit; nothing else is sent as IOC.
fn asked_kind(sent: &Order) -> OrderType {
    if sent.kind == OrderType::Limit && sent.time_in_force == Some(TimeInForce::ImmediateOrCancel) {
        OrderType::Market
    } else {
        sent.kind
    }
}

/// The store shows a position this order closes and, for a plain close, one at least as large:
/// more than that could only come from the write without an answer.
fn closes_shown(store: &Store, order: &PlaceOrderOpts) -> bool {
    store.loaded().positions
        && store.positions().iter().any(|position| {
            position.symbol == order.symbol
                && position.contracts > 0.
                && (position.side == PositionSide::Long) == (order.side == OrderSide::Sell)
                && (is_trigger(order) || order.amount <= position.contracts * (1. + 1e-9))
        })
}

impl Hyperliquid {
    /// Runs the active job on, then sends what may go out beside a job that now waits.
    pub(crate) fn pump_trades(&mut self, cx: &mut Cx<'_, Pending>) {
        self.trading.looked_at = cx.now;
        loop {
            self.pump_active(cx);
            if self.trading.settling || !self.trading.waiting() {
                return;
            }
            let Some(next) = self.next_beside(cx) else {
                return;
            };
            let waiting = self.trading.set_aside();
            self.trading.beside.extend(waiting);
            self.trading.active = Some(next);
        }
    }
    /// The next job for an empty active place.
    pub(super) fn next_trade(&mut self, cx: &mut Cx<'_, Pending>) -> Option<Job> {
        self.read_next_setting(cx);
        if self.trading.beside.is_empty() {
            // A grid's write stays queued until it can leave: what the trader asks for until
            // then goes first.
            if self.grid_next() && self.waits_for_gap(cx) {
                return None;
            }
            self.take_next_trade()
        } else {
            self.next_beside(cx)
        }
    }
    /// Which queued jobs cannot go yet whatever is under way.
    pub(super) fn held_jobs(&self) -> Vec<bool> {
        let queue = &self.trading.queue;
        (queue.iter().enumerate())
            .map(|(index, job)| {
                job.waiting()
                    || queue.iter().take(index).any(|older| job.follows(older))
                    || self.setting_holds(job, queue.iter().take(index))
            })
            .collect()
    }
    /// Whether this queued job may go out beside the jobs under way, past those queued before it.
    pub(super) fn may_go_beside(&self, store: &Store, held: &[bool], index: usize) -> bool {
        let queue = &self.trading.queue;
        let job = &queue[index];
        let closes = |order: &PlaceOrderOpts| self.sent_reduce_only(order);
        !held[index]
            && job.protects(&closes)
            && (self.trading.under_way()).all(|other| job.passes(other, store, &closes))
            && (queue.iter().zip(held).take(index))
                .all(|(other, held)| *held || job.passes(other, store, &closes))
    }
    /// Whether this may share the unsent action of the active job, past every job beside it.
    pub(super) fn may_join_beside(&self, store: &Store, job: &Job) -> bool {
        let closes = |order: &PlaceOrderOpts| self.sent_reduce_only(order);
        self.trading.beside.is_empty()
            || (job.protects(&closes)
                && (self.trading.beside.iter()).all(|other| job.passes(&other.job, store, &closes)))
    }
    /// Takes the first job that may go out beside the others. Hyperliquid's writes leave a set
    /// gap apart, so one that would only wait for that gap stays queued, where closes still join.
    fn next_beside(&mut self, cx: &mut Cx<'_, Pending>) -> Option<Job> {
        let free = MOST.saturating_sub(self.trading.under_way().count());
        if free == 0 {
            return None;
        }
        let held = self.held_jobs();
        let turn = self.trading.sent_at + trader_first::TURN_MS;
        let mut kept = false;
        let mut again = f64::MAX;
        let due = (0..held.len()).find(|index| {
            let job = &self.trading.queue[*index];
            let closes = |order: &PlaceOrderOpts| self.sent_reduce_only(order);
            let may = job.first_stop()
                && (self.trading.under_way()).all(|other| job.passes(other, cx.store, &closes));
            if may && cx.now < job.stop_due() {
                again = again.min(job.stop_due());
            }
            may && self.stop_is_due(&held, *index)
        });
        let index = due.or_else(|| {
            (0..held.len()).find(|index| {
                // The last free place is the trader's.
                if self.trading.queue[*index].grid && free == 1
                    || !self.may_go_beside(cx.store, &held, *index)
                {
                    return false;
                }
                let keep = cx.now < turn && self.trader_waits(&held, *index);
                kept |= keep;
                !keep
            })
        });
        let Some(index) = index else {
            if kept {
                again = again.min(turn);
            }
            if again < f64::MAX {
                self.look_again(cx, again);
            }
            return None;
        };
        if self.waits_for_gap(cx) {
            return None;
        }
        self.take_queued(index)
    }
    /// What is left of the gap Hyperliquid's writes leave apart.
    pub(super) fn gap_left(&self, now: f64) -> f64 {
        self.trading.sent_at + PACING.minimum_gap_ms - now
    }
    /// Whether nothing can leave yet. The queue is then looked at again once it can.
    pub(super) fn waits_for_gap(&mut self, cx: &mut Cx<'_, Pending>) -> bool {
        let gap = self.gap_left(cx.now);
        if gap > 0. {
            self.look_again(cx, cx.now + gap);
        }
        gap > 0.
    }
    /// Looks at the queue again at `due`, or earlier when that was already asked for.
    fn look_again(&mut self, cx: &mut Cx<'_, Pending>, due: f64) {
        if let Some((timer, at)) = self.trading.beside_timer {
            if at <= due {
                return;
            }
            cx.clear_timer(timer);
        }
        self.trading.beside_timer = Some((cx.set_timer(due - cx.now), due));
    }
    /// The gap is over: what was held back for it may go now.
    pub(super) fn beside_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) -> bool {
        let due = (self.trading.beside_timer).is_some_and(|(own, _)| own == timer);
        if due {
            self.trading.beside_timer = None;
            self.pump_beside(cx);
        }
        due
    }
    /// Looks at the queue again without touching an active job that has work under way.
    pub(super) fn pump_beside(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.trading.active.is_none() || self.trading.waiting() {
            self.pump_trades(cx);
        }
    }
    /// The engine ended a job here without a word to the venue, so there was no turn to look on.
    pub(crate) fn resume_after_retirement(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.trading.retired_unstamped
            && (self.trading.waiting() || !self.trading.beside.is_empty())
        {
            self.pump_beside(cx);
        } else if self.trading.active.is_none()
            && self.trading.beside.is_empty()
            && self.trading.beside_timer.is_none()
            && self.grid_next()
        {
            self.pump_trades(cx);
        }
    }
}
