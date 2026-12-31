//! TS: safe-cex `utils/risk.ts`'s loss-direction walk (`walkLossDirection`, `LossWalkOrder`,
//! `LossWalkStep`, `isFullStop`). Structure only, no pricing; the gate prices its slices itself.

use std::rc::Rc;

use safe_cex_num::math_min;
use serde::{Deserialize, Serialize};

use crate::types::{Order, OrderType};

/// TS: LossWalkOrder (`Pick<Order, 'type' | 'price' | 'amount' | 'filled' | 'remaining' |
/// 'reduceOnly'>`). The TS generic `T extends LossWalkOrder` is this trait; `Rc<T>` forwards so a
/// walk over shared items keeps their identity in its steps.
pub trait LossWalkOrder {
    fn order_type(&self) -> OrderType;
    fn price(&self) -> f64;
    fn amount(&self) -> f64;
    fn filled(&self) -> f64;
    fn remaining(&self) -> f64;
    fn reduce_only(&self) -> bool;
}

impl LossWalkOrder for Order {
    fn order_type(&self) -> OrderType {
        self.order_type
    }
    fn price(&self) -> f64 {
        self.price
    }
    fn amount(&self) -> f64 {
        self.amount
    }
    fn filled(&self) -> f64 {
        self.filled
    }
    fn remaining(&self) -> f64 {
        self.remaining
    }
    fn reduce_only(&self) -> bool {
        self.reduce_only
    }
}

impl<T: LossWalkOrder + ?Sized> LossWalkOrder for Rc<T> {
    fn order_type(&self) -> OrderType {
        (**self).order_type()
    }
    fn price(&self) -> f64 {
        (**self).price()
    }
    fn amount(&self) -> f64 {
        (**self).amount()
    }
    fn filled(&self) -> f64 {
        (**self).filled()
    }
    fn remaining(&self) -> f64 {
        (**self).remaining()
    }
    fn reduce_only(&self) -> bool {
        (**self).reduce_only()
    }
}

/// `LossWalkStep.kind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LossWalkStepKind {
    Entry,
    PartialStop,
    FullStop,
}

/// TS: LossWalkStep.
#[derive(Clone, Debug, PartialEq)]
pub struct LossWalkStep<T> {
    pub order: T,
    /// A limit adds size; a full or trailing stop closes the rest and ends the walk; any other trigger closes a slice.
    pub kind: LossWalkStepKind,
    /// Size-weighted average entry when price reaches this order.
    pub entry_before: f64,
    pub size_before: f64,
    /// Size closed at this order's price; 0 for an entry.
    pub realized: f64,
    pub size_after: f64,
}

/// `walkLossDirection`'s `start`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LossWalkStart {
    pub size: f64,
    pub entry_price: f64,
}

/// TS: isFullStop.
pub fn is_full_stop<T: LossWalkOrder + ?Sized>(order: &T) -> bool {
    order.order_type() != OrderType::Limit
        && (order.amount() == 0.0 || order.filled() + order.remaining() == 0.0)
}

/// TS: walkLossDirection. Orders in the order price reaches them; `size_of` defaults to `remaining`.
pub fn walk_loss_direction<T: LossWalkOrder + Clone>(
    start: LossWalkStart,
    orders_in_loss_direction: &[T],
    size_of: Option<&dyn Fn(&T) -> f64>,
) -> Vec<LossWalkStep<T>> {
    let mut steps = Vec::new();
    let mut size = start.size;
    let mut entry = start.entry_price;
    for order in orders_in_loss_direction {
        let order_size = match size_of {
            Some(size_of) => size_of(order),
            None => order.remaining(),
        };
        if is_full_stop(order) || order.order_type() == OrderType::TrailingStopLoss {
            steps.push(LossWalkStep {
                order: order.clone(),
                kind: LossWalkStepKind::FullStop,
                entry_before: entry,
                size_before: size,
                realized: size,
                size_after: 0.0,
            });
            break;
        }
        if order.order_type() == OrderType::Limit {
            let size_after = size + order_size;
            steps.push(LossWalkStep {
                order: order.clone(),
                kind: LossWalkStepKind::Entry,
                entry_before: entry,
                size_before: size,
                realized: 0.0,
                size_after,
            });
            entry = (order_size * order.price() + size * entry) / (size + order_size);
            size = size_after;
            if size < 0.0 {
                break;
            }
            continue;
        }
        // a non-reduce-only trigger can flip the position, so it takes its whole size
        let realized = math_min(size, order_size);
        let size_after = size
            - if order.reduce_only() {
                realized
            } else {
                order_size
            };
        steps.push(LossWalkStep {
            order: order.clone(),
            kind: LossWalkStepKind::PartialStop,
            entry_before: entry,
            size_before: size,
            realized,
            size_after,
        });
        size = size_after;
        if size <= 0.0 {
            break;
        }
    }
    steps
}
