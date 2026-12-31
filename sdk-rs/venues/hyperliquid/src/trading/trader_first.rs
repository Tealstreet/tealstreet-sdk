//! The trader's own actions go ahead of a grid's waiting writes. A grid can queue dozens at
//! once, and Hyperliquid takes about three writes a second.
//!
//! What has not left yet is as good as not asked for: a trader's action that goes first has the
//! same effect as one that came a moment earlier, which a grid must handle anyway.
use super::*;
use safe_cex_engine::Store;
use safe_cex_engine::client_order_id::{GRID_FIRST_STOP, GRID_MARKER, is_from_grid};

/// How long after a write a grid's next one still leaves the turn to a trader's action that
/// waits for an answer. A longer wait is for a lost answer, which must not hold up a grid's stops.
pub(super) const TURN_MS: f64 = 1_000.;

/// How long a grid's stop for something that has no stop yet lets the trader's actions go first,
/// so a script that never stops sending cannot keep it waiting. It then gets the next write,
/// and the trader's actions the one after it.
const STOP_WAIT_MS: f64 = 1_000.;

impl Job {
    /// A grid's stop for something that has no stop yet.
    pub(super) fn first_stop(&self) -> bool {
        self.grid
            && matches!(self.steps.front(), Some(Step::Place(_) | Step::Places(_)))
            && self.orders().all(|order| {
                (order.client_order_id.as_deref()).is_some_and(|id| id.starts_with(GRID_FIRST_STOP))
            })
    }
    /// A grid's stop, for the first time or a larger one.
    fn grid_stop(&self) -> bool {
        self.grid
            && matches!(self.steps.front(), Some(Step::Place(_) | Step::Places(_)))
            && self.orders().all(|order| order.kind == OrderType::StopLoss)
    }
    /// Whether a grid's stop may leave before this waiting write: a grid's own cancel or resting
    /// order. Not a market close, which protects more, nor a cancel that is still working out
    /// what its own stop must cover.
    fn lets_a_stop_by(&self) -> bool {
        self.grid
            && self.cover.is_none()
            && self.orders().all(|order| order.kind == OrderType::Limit)
    }
    pub(super) fn stop_due(&self) -> f64 {
        self.asked_at + STOP_WAIT_MS
    }
}

/// Whether a grid sent this command: placements of its own, or a cancel of its own orders that
/// it asks for itself. The trader cancelling a grid's order is the trader's own action, and so is
/// an order whose ID only looks like a grid's. No client can set `own_orders`.
pub(super) fn from_grid(store: &Store, command: &Command) -> bool {
    let own = |id: Option<&str>| id.is_some_and(|id| id.starts_with(GRID_MARKER));
    match command {
        Command::PlaceOrders { orders, .. } => {
            !orders.is_empty()
                && orders
                    .iter()
                    .all(|o| (o.client_order_id.as_deref()).is_some_and(is_from_grid))
        }
        Command::CancelOrdersWithSymbols {
            orders,
            own_orders: true,
            ..
        } => {
            !orders.is_empty()
                && (orders.iter()).all(|named| {
                    own(Some(&named.id))
                        || (store.order(&named.id))
                            .is_some_and(|order| own(order.client_order_id.as_deref()))
                })
        }
        _ => false,
    }
}

impl Hyperliquid {
    /// Queues a job: the trader's own ahead of every waiting grid write, in the order asked. A
    /// grid's stop goes ahead of what that and other grids only tidy up, as each of those writes
    /// would leave its fills without one for another 334 ms.
    pub(super) fn queue_trade(&mut self, job: Job) {
        let queue = &mut self.trading.queue;
        let behind = if job.grid_stop() {
            queue
                .iter()
                .rev()
                .take_while(|own| own.lets_a_stop_by())
                .count()
        } else if job.grid {
            0
        } else {
            queue.iter().rev().take_while(|own| own.grid).count()
        };
        queue.insert(queue.len() - behind, job);
    }
    /// Whether the job whose turn is next is a grid's.
    pub(super) fn grid_next(&self) -> bool {
        (self.next_in_queue()).is_some_and(|index| self.trading.queue[index].grid)
    }
    /// Whether this queued job is a grid's and a trader's action before it only waits its turn.
    pub(super) fn trader_waits(&self, held: &[bool], index: usize) -> bool {
        let queue = &self.trading.queue;
        queue[index].grid
            && (queue.iter().zip(held).take(index)).any(|(older, held)| !older.grid && !held)
    }
    /// Whether this queued job is a grid's stop that has let the trader's actions go first long
    /// enough. It passes everything that has not left, but not a cancel that is still working
    /// out what its own stop must cover.
    pub(super) fn stop_is_due(&self, held: &[bool], index: usize) -> bool {
        let queue = &self.trading.queue;
        let job = &queue[index];
        !self.trading.stop_had_turn
            && !held[index]
            && job.first_stop()
            && self.trading.looked_at >= job.stop_due()
            && (queue.iter().zip(held)).any(|(other, held)| !other.grid && !held)
            && queue.iter().take(index).all(|older| {
                (older.cover.as_ref()).is_none_or(|cover| {
                    (cover.symbols()).all(|symbol| job.orders().all(|own| own.symbol != symbol))
                })
            })
    }
    pub(super) fn take_queued(&mut self, index: usize) -> Option<Job> {
        let held = self.held_jobs();
        self.trading.stop_had_turn = self.stop_is_due(&held, index)
            || self.trading.stop_had_turn && self.trading.queue[index].grid;
        self.trading.queue.remove(index)
    }
    /// The trader cancels an order that a grid is already cancelling. That cancel is then the
    /// trader's own: if it still waits, it goes ahead of the grid's other writes.
    pub(crate) fn share_cancel(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        running: CommandId,
        asked: &Command,
    ) -> bool {
        if from_grid(cx.store, asked) {
            return false;
        }
        let Some(job) = (self.trading.jobs_mut()).find(|job| job.command == running) else {
            return false;
        };
        if !job.grid && !job.shared_cancel {
            return false;
        }
        job.shared_cancel = true;
        job.grid = false;
        if let Command::CancelOrdersWithoutStop { ids, .. } = asked {
            // Still the trader's choice, though the grid's cancel is the one that is sent.
            for id in ids {
                let order = self.cancel_target(cx, id).map(|order| order.id.clone());
                self.account.without_stop.extend(order);
            }
        }
        if let Some(index) = (self.trading.queue.iter()).position(|job| job.command == running) {
            let job = self.trading.queue.remove(index).unwrap();
            self.queue_trade(job);
            self.pump_beside(cx);
        }
        true
    }
}
