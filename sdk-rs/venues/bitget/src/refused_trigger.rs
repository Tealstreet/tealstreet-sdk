//! Trigger orders Bitget took and then refused as they fired (TEAL-1504). Neither state carries a
//! reason.
//!
//! - Unified account: `failed` on the `strategy-order` topic. Recorded 2027-01-01 on a closing
//!   `trigger` order without a position: `submitting`, then `failed`.
//! - Classic: `fail_execute` on `orders-algo`, from Bitget's docs, never recorded. `fail_trigger` is
//!   left out until one is seen.
use safe_cex_engine::model::{Order, OrderSide, OrderStatus, OrderType};
use safe_cex_engine::refused_trigger::{TriggerRefusal, message};
use safe_cex_engine::{Cx, VenueError};

use crate::account::{closes_only, first_text, plan_type, raw_status};
use crate::wire::OrderRow;
use crate::{BitgetFutures, Pending};

impl BitgetFutures {
    pub(crate) fn refused_as_it_fired(&self, channel: &str, raw: &OrderRow<'_>) -> bool {
        if self.account.uta {
            channel == "strategy-order" && raw_status(raw) == "failed"
        } else {
            matches!(channel, "orders-algo" | "ordersAlgo") && raw_status(raw) == "fail_execute"
        }
    }

    /// A unified `trigger` order is no order this crate lists: its row names neither a stop nor a
    /// target. It may still have been the only thing closing a position.
    pub(crate) fn unlisted_trigger(
        &self,
        cx: &Cx<'_, Pending>,
        raw: &mut OrderRow<'_>,
    ) -> Option<Order> {
        if raw.strategy_type != "trigger" {
            return None;
        }
        raw.order_type = "market".into();
        let order = self.map_order(cx, raw).ok()?.into_iter().next()?;
        Some(Order {
            kind: OrderType::Conditional,
            price: raw.trigger_price.0.unwrap_or(0.0),
            ..order
        })
    }

    /// `orders` are the row's own, before this frame ends them.
    pub(crate) fn tell_refused_trigger(
        &self,
        cx: &mut Cx<'_, Pending>,
        raw: &OrderRow<'_>,
        orders: &[Order],
    ) {
        let ended = |order: &Order| {
            self.order_terminal_now(&order.id, cx.now)
                || cx.store.order(&order.id).is_some_and(|stored| {
                    matches!(stored.status, OrderStatus::Closed | OrderStatus::Canceled)
                })
        };
        if orders.iter().all(ended)
            || (raw.u_time.0.or(raw.updated_time.0)).is_some_and(|at| !cx.is_fresh(at))
        {
            return;
        }
        let position = first_text(&[&raw.hold_side, &raw.pos_side]);
        let closes = if !raw.plan_type.is_empty() {
            // Classic names a closing hedge order by `tradeSide`; its `side` is the position's.
            matches!(
                plan_type(&raw.plan_type),
                Some("pos_loss" | "pos_profit" | "loss_plan" | "profit_plan" | "moving_plan")
            ) || raw.reduce_only.0
                || raw.trade_side.contains("close")
        } else if raw.strategy_type == "trigger" || cx.store.hedged() {
            closes_only(raw, cx.store.hedged())
        } else {
            true
        };
        let mut legs = orders.to_vec();
        if !raw.plan_type.is_empty() {
            // The legs of a Classic trigger entry come after the order itself.
            legs.truncate(1);
        }
        for leg in &mut legs {
            if matches!(leg.kind, OrderType::Limit | OrderType::Market) {
                leg.kind = OrderType::Conditional;
            }
            // The mapper reads every such row as closing.
            if !closes {
                match position {
                    "long" => leg.side = OrderSide::Buy,
                    "short" => leg.side = OrderSide::Sell,
                    _ => {}
                }
            }
        }
        let error =
            VenueError::new(message("Bitget", &legs, None, closes)).venue_message(raw_status(raw));
        cx.trigger_refused(&legs, None, closes, TriggerRefusal::Other, &error);
    }
}
