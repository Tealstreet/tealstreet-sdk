//! TS: enforcedRiskAttachedLegs.ts. Bybit reports an entry's attached stop or take profit as its own
//! row (`<entry>__stop_loss`), not reduce-only, with no `stopLoss` on the entry (TEAL-563/564). A leg
//! only closes its entry's fill, so a host folds it into its entry's bracket instead of counting it
//! as an opening. `parentId` alone does not make a leg (Coinbase, WOO set it on every row).

use std::collections::BTreeMap;
use std::rc::Rc;

use safe_cex_num::{math_max, math_min};

use crate::core::exposure::is_working_opening_order;
use crate::types::{
    Order, OrderHook, OrderSide, OrderStatus, OrderStopScope, OrderType, PositionSide, PtrKey,
};

const LEG_TYPES: [OrderType; 2] = [OrderType::StopLoss, OrderType::TakeProfit];
/// The core's `WORKING_STOP`: a leg being cancelled protects nothing, so it gives its entry no level.
const WORKING_LEG: [OrderStatus; 3] = [
    OrderStatus::Open,
    OrderStatus::Creating,
    OrderStatus::Updating,
];

fn is_child_row(order: &Order) -> bool {
    order
        .parent_id
        .as_ref()
        .is_some_and(|parent| *parent != order.id)
}

/// TS: attachedLegEntry. The entry `order` is attached to in `orders`, if it is an attached leg there.
pub fn attached_leg_entry(order: &Order, orders: &[Rc<Order>]) -> Option<Rc<Order>> {
    if !is_child_row(order)
        || order.reduce_only
        || order.close == Some(true)
        || !LEG_TYPES.contains(&order.order_type)
    {
        return None;
    }
    let entry = orders
        .iter()
        .find(|row| Some(&row.id) == order.parent_id.as_ref())?;
    if is_child_row(entry) || entry.symbol != order.symbol || entry.side == order.side {
        return None;
    }
    let same_size =
        (order.amount - entry.amount).abs() <= math_max(order.amount, entry.amount) * 1e-9;
    same_size.then(|| Rc::clone(entry))
}

/// TS: isWaitingEntryLeg. The stop or take profit of an entry still waiting in `orders`, or whose cancel is unanswered:
/// it closes only what that entry fills, so it is never the open position's own. KuCoin and Bitunix name the entry only
/// in the leg's id. A child row that is not reduce-only may guard a partly filled entry, unless it is the SDK's copy of
/// the entry's own fields. A row marked standalone is the position's, though it still names a just-filled entry.
pub fn is_waiting_entry_leg(order: &Order, orders: &[Rc<Order>]) -> bool {
    let scope = order.extra.as_ref().and_then(|extra| extra.stop_scope);
    if !LEG_TYPES.contains(&order.order_type) || scope == Some(OrderStopScope::Standalone) {
        return false;
    }
    let entry_id = if is_child_row(order) {
        order.parent_id.as_deref()
    } else {
        order
            .id
            .rsplit_once("__")
            .map(|(id, _)| id)
            .filter(|id| !id.is_empty())
    };
    let Some(entry_id) = entry_id else {
        return false;
    };
    let entry_copy = matches!(
        order.id.strip_prefix(entry_id),
        Some("__stop_loss" | "__take_profit")
    );
    if !order.reduce_only && !entry_copy {
        return false;
    }
    orders
        .iter()
        .find(|row| row.id == entry_id)
        .is_some_and(|entry| {
            !is_child_row(entry)
                && matches!(
                    entry.status,
                    OrderStatus::Open
                        | OrderStatus::Creating
                        | OrderStatus::Updating
                        | OrderStatus::Canceling
                )
                && entry.symbol == order.symbol
                && entry.side != order.side
                && !entry.reduce_only
                && entry.close != Some(true)
        })
}

/// TS: followsItsEntry. Whether `stop` is the SDK's row for a stop that is part of `entry` itself, not an order of its
/// own: its id is made from the entry's and it names the entry as its parent. A new size of the entry is then the stop's
/// too. A reduce-only one is proven to follow only until the entry starts to fill.
pub fn follows_its_entry(stop: &Order, entry: &Order) -> bool {
    stop.parent_id.as_ref() == Some(&entry.id)
        && matches!(
            stop.id.strip_prefix(entry.id.as_str()),
            Some("__stop_loss" | "__sl")
        )
        && (!stop.reduce_only || entry.filled == 0.0)
}

/// TS: isWorkingOpeningRow. The core's working opening order, never an entry's attached leg.
/// `leg_of` is the book's hedge-leg reader, for a host walking the book as the core does.
pub fn is_working_opening_row(
    order: &Rc<Order>,
    side: OrderSide,
    orders: &[Rc<Order>],
    leg_of: Option<&OrderHook<Option<PositionSide>>>,
) -> bool {
    attached_leg_entry(order, orders).is_none() && is_working_opening_order(order, side, leg_of)
}

fn known_level(value: Option<f64>) -> bool {
    value.is_some_and(|value| value.is_finite() && value > 0.0)
}

#[derive(Default)]
struct Level {
    stop_loss: Option<f64>,
    take_profit: Option<f64>,
}

/// A buy entry's farther stop is the lower, a sell's the higher.
fn farther(side: OrderSide, a: f64, b: f64) -> f64 {
    if side == OrderSide::Buy {
        math_min(a, b)
    } else {
        math_max(a, b)
    }
}

/// TS: foldAttachedLegs. Each attached leg removed and its trigger given to its entry as `stopLoss` /
/// `takeProfit`; unchanged rows keep their `Rc`, a patched row is a fresh one.
pub fn fold_attached_legs(orders: &[Rc<Order>]) -> Vec<Rc<Order>> {
    let mut levels: BTreeMap<String, Level> = BTreeMap::new();
    let mut legs: Vec<PtrKey> = Vec::new();
    for leg in orders {
        let Some(entry) = attached_leg_entry(leg, orders) else {
            continue;
        };
        let key = PtrKey::of(leg);
        if !legs.contains(&key) {
            legs.push(key);
        }
        if !WORKING_LEG.contains(&leg.status) || !known_level(Some(leg.price)) {
            continue;
        }
        let level = levels.entry(entry.id.clone()).or_default();
        if leg.order_type == OrderType::StopLoss {
            level.stop_loss = Some(match level.stop_loss {
                None => leg.price,
                Some(stop) => farther(entry.side, stop, leg.price),
            });
        } else {
            level.take_profit = Some(leg.price);
        }
    }
    if legs.is_empty() {
        return orders.to_vec();
    }
    orders
        .iter()
        .filter(|order| !legs.contains(&PtrKey::of(order)))
        .map(|order| {
            let Some(level) = levels.get(&order.id) else {
                return Rc::clone(order);
            };
            // only known levels are written: a present but undefined `stopLoss` tells the core the entry has no stop
            let mut stop_loss = None;
            let mut take_profit = None;
            if let Some(level_stop) = level.stop_loss {
                let own = order.stop_loss;
                let stop = match own {
                    Some(own) if known_level(Some(own)) => farther(order.side, own, level_stop),
                    _ => level_stop,
                };
                if own.is_none_or(|own| own != stop) {
                    stop_loss = Some(stop);
                }
            }
            if let Some(level_take_profit) = level.take_profit
                && !known_level(order.take_profit)
            {
                take_profit = Some(level_take_profit);
            }
            if stop_loss.is_none() && take_profit.is_none() {
                return Rc::clone(order);
            }
            let mut patched = (**order).clone();
            if stop_loss.is_some() {
                patched.stop_loss = stop_loss;
            }
            if take_profit.is_some() {
                patched.take_profit = take_profit;
            }
            Rc::new(patched)
        })
        .collect()
}
