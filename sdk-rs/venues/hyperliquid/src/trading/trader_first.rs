//! The trader's own actions go ahead of a grid's waiting writes. A grid can queue dozens at
//! once, and Hyperliquid takes about three writes a second.
//!
//! What has not left yet is as good as not asked for: a trader's action that goes first has the
//! same effect as one that came a moment earlier, which a grid must handle anyway.
use super::*;
use safe_cex_engine::Store;
use safe_cex_engine::client_order_id::GRID_MARKER;

/// How long after a write a grid's next one still leaves the turn to a trader's action that
/// waits for an answer. A longer wait is for a lost answer, which must not hold up a grid's stops.
pub(super) const TURN_MS: f64 = 1_000.;

/// Whether a grid sent this command: placements of its own, or a cancel of its own orders that
/// it asks for itself. The trader cancelling a grid's order is the trader's own action.
pub(super) fn from_grid(store: &Store, command: &Command) -> bool {
    let own = |id: Option<&str>| id.is_some_and(|id| id.starts_with(GRID_MARKER));
    match command {
        Command::PlaceOrders { orders, .. } => {
            !orders.is_empty() && orders.iter().all(|o| own(o.client_order_id.as_deref()))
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
    /// Queues a job: the trader's own ahead of every waiting grid write, in the order asked.
    pub(super) fn queue_trade(&mut self, job: Job) {
        let queue = &mut self.trading.queue;
        let behind = if job.grid {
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
}
