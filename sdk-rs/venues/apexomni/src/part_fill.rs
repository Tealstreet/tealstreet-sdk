//! Tells the trader once when part of an order with an attached stop has filled and the rest
//! keeps resting, unless something else already covers that part. README "Part fill warning".
use crate::{ApexOmni, Pending};
use safe_cex_engine::model::*;
use safe_cex_engine::{Cx, Level, TimerId, log::Value, log::code, num};
use std::collections::HashMap;

/// Time for the rest to fill too, or for Auto SL to place its stop.
const SETTLE_MS: f64 = 5000.0;
/// Steady small fills restart `SETTLE_MS`, but never past this from the first of them.
const LONGEST_MS: f64 = 15000.0;

/// What was judged of one resting order: its fill then, and whether the trader was told.
#[derive(Clone, Copy)]
struct Judged {
    filled: f64,
    told: bool,
}
#[derive(Default)]
pub(crate) struct PartFills {
    judged: HashMap<String, Judged>,
    due: HashMap<TimerId, Due>,
}
struct Due {
    order: String,
    /// The first fill this timer waits for.
    first: f64,
}

/// A resting order that filled in part, and the attached leg that matters most.
fn resting_part<'a>(store: &'a safe_cex_engine::Store, id: &str) -> Option<(&'a Order, OrderType)> {
    let live = |order: &&Order| matches!(order.status, OrderStatus::Open);
    let order = store.order(id).filter(live)?;
    if order.parent_id.is_some() || order.filled <= 0.0 || order.remaining <= 0.0 {
        return None;
    }
    let leg = |suffix: &str| store.order(&format!("{id}{suffix}")).is_some();
    if leg("__stop_loss") {
        Some((order, OrderType::StopLoss))
    } else if leg("__take_profit") {
        Some((order, OrderType::TakeProfit))
    } else {
        None
    }
}

/// How much of the order's filled part no separate order of `kind` covers.
fn uncovered(store: &safe_cex_engine::Store, order: &Order, kind: OrderType) -> f64 {
    let opens = if order.side == OrderSide::Buy {
        PositionSide::Long
    } else {
        PositionSide::Short
    };
    let held = store.positions().iter();
    let held = held
        .filter(|p| p.symbol == order.symbol && p.side == opens)
        .fold(0.0, |sum, p| sum + p.contracts.abs());
    let covers = store.orders().iter().filter(|other| {
        other.symbol == order.symbol
            && other.kind == kind
            && other.side != order.side
            && other.parent_id.is_none()
            && other.reduce_only
            && other.status == OrderStatus::Open
    });
    let covered = covers.fold(0.0, |sum, other| sum + other.remaining);
    crate::account::subtract(held, covered).min(order.filled)
}

impl ApexOmni {
    /// After any change of the orders: each new part fill is judged once it has settled.
    pub(crate) fn watch_part_fills(&mut self, cx: &mut Cx<'_, Pending>) {
        let store = &*cx.store;
        self.parts.judged.retain(|id, _| store.order(id).is_some());
        let fresh: Vec<_> = store
            .orders()
            .iter()
            .filter(|order| resting_part(store, &order.id).is_some())
            .filter(|order| {
                let judged = self.parts.judged.get(&order.id);
                judged.is_none_or(|judged| !judged.told && judged.filled != order.filled)
            })
            .map(|order| (order.id.clone(), order.filled))
            .collect();
        for (id, filled) in fresh {
            let judged = Judged {
                filled,
                told: false,
            };
            self.parts.judged.insert(id.clone(), judged);
            let waiting = self.parts.due.iter().find(|(_, due)| due.order == id);
            let first = match waiting.map(|(timer, due)| (*timer, due.first)) {
                Some((timer, first)) => {
                    cx.clear_timer(timer);
                    self.parts.due.remove(&timer);
                    first
                }
                None => cx.now,
            };
            let wait = SETTLE_MS.min(first + LONGEST_MS - cx.now).max(0.0);
            let due = Due { order: id, first };
            self.parts.due.insert(cx.set_timer(wait), due);
        }
    }

    pub(crate) fn part_fill_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) -> bool {
        let Some(due) = self.parts.due.remove(&timer) else {
            return false;
        };
        let id = due.order;
        // An edit or a stop for the filled part gives it one of its own.
        if self.trading.is_editing(&id) || self.trading.is_covering(&id) {
            let due = Due {
                order: id,
                first: cx.now,
            };
            self.parts.due.insert(cx.set_timer(SETTLE_MS), due);
            return true;
        }
        let Some((order, kind)) = resting_part(cx.store, &id) else {
            return true;
        };
        let Some(market) = cx.store.market(&order.symbol) else {
            return true;
        };
        let part = num::adjust(uncovered(cx.store, order, kind), market.precision.amount);
        if part <= 0.0 {
            return true;
        }
        let what = crate::trading::what(kind);
        let (symbol, part) = (
            order.symbol.clone(),
            format!("{} {}", num::format(part), market.base),
        );
        let message = format!(
            "{part} of your {symbol} order has filled, but ApeX only activates its {what} when the whole order has filled. Place a {what} for {part} now. If the rest fills too, ApeX’s own {what} covers the whole order and you can cancel this one."
        );
        if let Some(judged) = self.parts.judged.get_mut(&id) {
            judged.told = true;
        }
        let fields = vec![
            ("orderId", Value::from(id)),
            ("symbol", Value::from(symbol)),
        ];
        cx.event(Level::Warn, code::ORDER_PART_UNPROTECTED, message, fields);
        true
    }
}
