//! A write waiting for its answer does not hold up protection (TEAL-1370). A job that is waiting
//! gives up the active place, and a stop, a target, a close or a cancel that needs nothing from it
//! goes out beside it. Whatever arrives for a job first brings that job back to the active place.
use super::*;
use safe_cex_engine::Store;
use safe_cex_engine::beside::{Kind, MOST, Work};

// `MOST` and the setting slot make five writes, one short of the six connections a browser opens
// to one host.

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
    /// What the shared rules have to know of it (`safe_cex_engine::beside`): everything it sent or
    /// still has to send. Hyperliquid clips a reduce-only order itself.
    fn work(&self, closes: Closes<'_>, store: &Store) -> Work {
        let mut work = Work::new(if self.only_closes(closes) {
            Kind::Closes
        } else if self.cover.is_some()
            || (self.replacing_stop.is_some() && self.orders().all(closes))
        {
            Kind::Moves
        } else if self.amend_source.is_none()
            && matches!(self.steps.front(), Some(Step::Cancel(_)))
            && self.steps.len() == 1
        {
            Kind::Cancels
        } else {
            Kind::Ordinary
        });
        work.holds = self.cover.is_some();
        for order in self.orders() {
            let closes = closes(order);
            work.places(order, closes, closes);
        }
        let (placed, cancelled) = self.written();
        placed.iter().for_each(|order| work.sent(order, store));
        (self.cancels().chain(cancelled)).for_each(|order| work.touches(order));
        (self.amend_source.iter()).for_each(|id| work.names(id.as_str()));
        (self.replacing_stop.iter().map(|(symbol, ..)| symbol))
            .chain(&self.replacing_order)
            .for_each(|symbol| work.market(symbol));
        if let Some(cover) = &self.cover {
            cover.symbols().for_each(|symbol| work.market(symbol));
            cover.named().for_each(|id| work.names(id));
        }
        work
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
    fn work(&self, store: &Store, job: &Job) -> Work {
        job.work(&|order| self.sent_reduce_only(order), store)
    }
    /// Whether this may share the unsent action of the active job, past every job beside it.
    pub(super) fn may_join_beside(&self, store: &Store, job: &Job) -> bool {
        let beside: Vec<Work> = (self.trading.beside.iter())
            .map(|other| self.work(store, &other.job))
            .collect();
        beside.is_empty() || (self.work(store, job)).may_pass(beside.iter(), store, false)
    }
    /// Takes the first job that may go out beside the others. Hyperliquid's writes leave a set
    /// gap apart, so one that would only wait for that gap stays queued, where closes still join.
    fn next_beside(&mut self, cx: &mut Cx<'_, Pending>) -> Option<Job> {
        let free = MOST.saturating_sub(self.trading.under_way().count());
        if free == 0 {
            return None;
        }
        let held = self.held_jobs();
        let under_way: Vec<Work> = (self.trading.under_way())
            .map(|job| self.work(cx.store, job))
            .collect();
        let queue: Vec<Work> = (self.trading.queue.iter())
            .map(|job| self.work(cx.store, job))
            .collect();
        let turn = self.trading.sent_at + trader_first::TURN_MS;
        let mut kept = false;
        let mut again = f64::MAX;
        let due = (0..held.len()).find(|index| {
            let job = &self.trading.queue[*index];
            let may = job.first_stop() && {
                let mut stop = queue[*index].clone();
                // On spot no order is marked as one that only closes; it still is a stop.
                if stop.kind == Kind::Ordinary {
                    stop.kind = Kind::Moves;
                }
                stop.may_pass(under_way.iter(), cx.store, false)
            };
            if may && cx.now < job.stop_due() {
                again = again.min(job.stop_due());
            }
            may && self.stop_is_due(&held, *index)
        });
        let index = due.or_else(|| {
            (0..held.len()).find(|index| {
                let before = (queue.iter().zip(&held).take(*index))
                    .filter_map(|(other, held)| (!held).then_some(other));
                // The last free place is the trader's.
                if self.trading.queue[*index].grid && free == 1
                    || held[*index]
                    || !queue[*index].may_pass(under_way.iter().chain(before), cx.store, false)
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
