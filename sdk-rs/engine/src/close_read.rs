//! Closes and stops beside an order without an answer. The fence holds every new order on that
//! symbol until a complete order read, which may take long or never come. An order that can only
//! close needs no order read: a fresh position read says how much is open, so it goes out with no
//! more than that. The host reads, hands the answer to `Engine::positions_read` and sends again.
use crate::model::{Market, OrderType, PlaceOrderOpts, PositionSide};
use crate::order_locks::OrderLocks;
use crate::{Command, Store, num, order_minimum};
use serde::Deserialize;

/// How long a read speaks for what is open, from when it was asked for.
pub(crate) const FRESH_MS: f64 = 2_000.;
/// The unconfirmed order may be a close itself, so a second one could open the other side.
pub(crate) const EARLIER_CLOSE: &str =
    "Your earlier close isn’t confirmed yet. Check your open orders before closing again.";
pub(crate) const NOTHING_OPEN: &str =
    "There is nothing left to close on this position. Nothing was sent.";

/// A `readPositions` answer and when it was asked for, on the engine's clock.
pub(crate) struct PositionsRead {
    asked_at: f64,
    answer: Answer,
}

#[derive(Deserialize)]
struct Answer {
    /// Symbols the read could not represent: unknown, never flat.
    skipped: Vec<String>,
    open: Vec<Open>,
}

#[derive(Deserialize)]
struct Open {
    symbol: String,
    side: PositionSide,
    contracts: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Beside {
    /// Nothing new is known: the fence decides.
    Fenced,
    /// It only closes what is open, its size cut to that.
    Closes,
    EarlierClose,
    NothingOpen,
}

impl PositionsRead {
    pub(crate) fn parse(asked_at: f64, body: &str) -> Option<Self> {
        let answer = serde_json::from_str(body).ok()?;
        Some(Self { asked_at, answer })
    }

    /// What an order like `order` can close, in coins; `None` when this read cannot tell.
    fn open(&self, locks: &OrderLocks, order: &PlaceOrderOpts) -> Option<f64> {
        let symbol = &order.symbol;
        if self.answer.skipped.contains(symbol) || locks.wrote_after(symbol, self.asked_at) {
            return None;
        }
        let closes = match order.side {
            crate::model::OrderSide::Sell => PositionSide::Long,
            crate::model::OrderSide::Buy => PositionSide::Short,
        };
        let rows = self.answer.open.iter();
        Some(
            rows.filter(|row| row.symbol == *symbol && row.side == closes)
                .map(|row| row.contracts.abs())
                .sum(),
        )
    }
}

/// Whether the fence lets `command` by on what `read` says, cutting its orders to what is open.
// Out of line: one copy for every venue (wasm size budget).
#[inline(never)]
pub(crate) fn beside(
    store: &Store,
    locks: &OrderLocks,
    command: &mut Command,
    read: Option<&PositionsRead>,
    now: f64,
) -> Beside {
    let Command::PlaceOrders { command, orders } = command else {
        return Beside::Fenced;
    };
    let fresh = |read: &&PositionsRead| (0. ..=FRESH_MS).contains(&(now - read.asked_at));
    let Some(read) = read.filter(fresh) else {
        return Beside::Fenced;
    };
    if locks.contains(*command)
        || orders.iter().any(|order| order.reduce_only != Some(true))
        || !orders.iter().any(|order| locks.holds(&order.symbol))
    {
        return Beside::Fenced;
    }
    let mut sizes: Vec<f64> = Vec::with_capacity(orders.len());
    for order in orders.iter() {
        let market = store.market(&order.symbol);
        // An inverse order is sized from the position's value, which the read does not carry.
        let sized =
            |market: &&Market| market.is_spot != Some(true) && market.is_inverse != Some(true);
        let Some(market) = market.filter(sized) else {
            return Beside::Fenced;
        };
        let Some(open) = read.open(locks, order) else {
            return Beside::Fenced;
        };
        let mut open = order_minimum::per_contract(market, open);
        // A stop waits beside the closes; a market or limit order takes its part now.
        if trades_now(order) {
            if !locks.never_trades(&order.symbol, order.side) {
                return Beside::EarlierClose;
            }
            let taken: f64 = (orders.iter().zip(&sizes))
                .filter(|(other, _)| {
                    trades_now(other) && other.symbol == order.symbol && other.side == order.side
                })
                .map(|(_, size)| size)
                .sum();
            open = num::significant15(open - taken);
        }
        if open <= 0. {
            return Beside::NothingOpen;
        }
        // Zero is a whole-position stop's own size.
        sizes.push(order.amount.min(open));
    }
    for (order, size) in orders.iter_mut().zip(sizes) {
        order.amount = size;
    }
    Beside::Closes
}

fn trades_now(order: &PlaceOrderOpts) -> bool {
    matches!(order.kind, OrderType::Market | OrderType::Limit)
}

#[cfg(test)]
#[path = "close_read_tests.rs"]
mod tests;
