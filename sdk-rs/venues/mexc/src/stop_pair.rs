//! One MEXC stop order can hold a stop loss and a take profit, "triggerSide" 0 until one of them
//! triggers (`stoporder/list/orders`). It shows as two rows, `<order>__stop_loss` and
//! `<order>__take_profit`, both of the one order behind them (TEAL-1549).
use crate::account::Scope;
use crate::trading::protection::alias;
use crate::wire::OrderRow;
use crate::{MexcFutures, Pending};
use safe_cex_engine::error::CANCEL_LINKED;
use safe_cex_engine::model::{Order, OrderExtra, OrderStatus, OrderType};
use safe_cex_engine::{Cx, num};

/// The row IDs one order can have: its own, or its two sides'.
pub(crate) fn rows_of(id: &str) -> [String; 3] {
    let native = alias(id).0;
    [
        native.to_owned(),
        format!("{native}__stop_loss"),
        format!("{native}__take_profit"),
    ]
}

/// Whether `id` names one side of an order that holds both.
pub(crate) fn is_side(id: &str) -> bool {
    alias(id).1.is_some()
}

/// `raw` with the price and size of a side it does not name, as the store has them. MEXC sends 0
/// for a side an order does not have: one left out says nothing, and was never removed.
fn sides_kept<'a>(cx: &Cx<'_, Pending>, raw: &OrderRow<'a>) -> OrderRow<'a> {
    let mut raw = raw.clone();
    let id = if raw.id.is_empty() {
        &raw.order_id
    } else {
        &raw.id
    };
    let rows = rows_of(id);
    let known = |kind: OrderType| {
        (rows.iter().filter_map(|row| cx.store.order(row)))
            .find(|order| order.kind == kind && order.status == OrderStatus::Open)
    };
    let size = |order: &Order| {
        order
            .extra
            .as_ref()
            .and_then(|extra| extra.remaining_native)
    };
    if raw.stop_loss_price.is_none()
        && let Some(stop) = known(OrderType::StopLoss)
    {
        raw.stop_loss_price = Some(stop.price);
        raw.stop_loss_vol = raw.stop_loss_vol.or(size(stop));
    }
    if raw.take_profit_price.is_none()
        && let Some(take) = known(OrderType::TakeProfit)
    {
        raw.take_profit_price = Some(take.price);
        raw.take_profit_vol = raw.take_profit_vol.or(size(take));
    }
    raw
}

impl MexcFutures {
    /// `map_order`, with a stop order that holds two prices as its two sides.
    pub(crate) fn map_rows(
        &self,
        cx: &Cx<'_, Pending>,
        raw: &OrderRow<'_>,
        scope: Scope,
    ) -> Option<Vec<Order>> {
        let completed = (scope == Scope::Stop).then(|| sides_kept(cx, raw));
        let raw = completed.as_ref().unwrap_or(raw);
        let order = self.map_order(cx, raw, scope)?;
        let held = |price: Option<f64>| price.filter(|price| *price > 0.0);
        let (Scope::Stop, Some(stop_loss), Some(take_profit)) = (
            scope,
            held(raw.stop_loss_price),
            held(raw.take_profit_price),
        ) else {
            return Some(vec![order]);
        };
        let contract = (cx.store.market(&order.symbol))
            .and_then(|market| market.contract_size)
            .unwrap_or(1.0);
        let side = |kind: OrderType, price: f64, own_size: Option<f64>| {
            let take = kind == OrderType::TakeProfit;
            let id = format!(
                "{}__{}",
                order.id,
                if take { "take_profit" } else { "stop_loss" }
            );
            let mut row = order.clone();
            let source = (order.extra.as_ref()).and_then(|extra| {
                if take {
                    extra.tp_trigger_type
                } else {
                    extra.sl_trigger_type
                }
            });
            row.trigger_type =
                source.or_else(|| cx.store.order(&id).and_then(|known| known.trigger_type));
            row.id = id;
            row.parent_id = Some(order.id.clone());
            row.kind = kind;
            row.price = price;
            // The two sides can have sizes of their own; a whole-position order has none.
            if let Some(size) = own_size.filter(|size| *size > 0.0 && order.amount > 0.0) {
                row.amount = size * contract;
                row.remaining = row.amount;
                row.extra
                    .get_or_insert_with(OrderExtra::default)
                    .remaining_native = Some(size);
            }
            // Executed: one side triggered, and the order ended with it.
            if order.status == OrderStatus::Closed
                && raw.trigger_side == if take { 2.0 } else { 1.0 }
            {
                row.status = OrderStatus::Canceled;
            }
            row
        };
        Some(vec![
            side(OrderType::StopLoss, stop_loss, raw.stop_loss_vol),
            side(OrderType::TakeProfit, take_profit, raw.take_profit_vol),
        ])
    }

    /// A message about one order: its rows replace those it had before. An order can gain or
    /// lose a side on MEXC, and a message that ends it need not name its prices.
    pub(crate) fn apply_rows(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        rows: Vec<Order>,
        scope: Scope,
        revision: u64,
    ) {
        if let (Scope::Stop, Some(first)) = (scope, rows.first()) {
            let ended = first.status != OrderStatus::Open;
            let family = rows_of(&first.id);
            if !ended
                && family
                    .iter()
                    .any(|id| self.account.terminal.contains_key(id))
            {
                return;
            }
            let status = first.status;
            for id in family
                .iter()
                .filter(|id| rows.iter().all(|row| row.id != **id))
            {
                let Some(mut old) = cx.store.order(id).cloned() else {
                    continue;
                };
                self.account.order_updates.insert(id.clone(), revision);
                self.account.placed.remove(id);
                if ended {
                    if old.status == OrderStatus::Open {
                        old.status = status;
                        self.apply_order(cx, old, scope, revision);
                    }
                } else {
                    cx.store.remove_orders(&[id.as_str()]);
                }
            }
        }
        for row in rows {
            self.apply_order(cx, row, scope, revision);
        }
    }

    /// Every listed row of the orders `ids` name: MEXC ends them together.
    pub(crate) fn listed_rows(&self, cx: &Cx<'_, Pending>, ids: &[String]) -> Vec<String> {
        let mut rows: Vec<String> = Vec::new();
        for id in ids {
            for row in rows_of(id) {
                if cx.store.order(&row).is_some() && !rows.contains(&row) {
                    rows.push(row);
                }
            }
        }
        rows
    }

    /// Why a cancel that names one side of an order but not the other is not sent. It names every
    /// side left out: "cancel anyway" then ends all of them.
    pub(crate) fn other_side_kept(&self, cx: &Cx<'_, Pending>, ids: &[String]) -> Option<String> {
        let others: Vec<&Order> = (ids.iter().filter(|id| is_side(id)))
            .filter_map(|id| {
                (rows_of(id).iter().filter(|row| !ids.contains(row)))
                    .filter_map(|row| cx.store.order(row))
                    .find(|row| is_side(&row.id) && row.status == OrderStatus::Open)
            })
            .collect();
        let name = |order: &Order| {
            let leg = if order.kind == OrderType::TakeProfit {
                "take profit"
            } else {
                "stop loss"
            };
            format!("{leg} at {}", num::format(order.price))
        };
        Some(match others.as_slice() {
            [] => return None,
            [other] if ids.len() == 1 => format!(
                "This order was not cancelled. MEXC keeps it in one order with your {}, {CANCEL_LINKED} both. To cancel both, cancel them together or use Cancel all, which cancels every order on this coin",
                name(other)
            ),
            others => {
                let names: Vec<_> = (others.iter())
                    .map(|other| format!("your {} {}", other.symbol, name(other)))
                    .collect();
                format!(
                    "None of these {} orders was cancelled. MEXC keeps {} in one order with another that you did not select: {}, {CANCEL_LINKED} both. Select those too, or use Cancel all, which cancels every order on a coin",
                    ids.len(),
                    if others.len() == 1 {
                        "one of them"
                    } else {
                        "some of them"
                    },
                    names.join(", ")
                )
            }
        })
    }
}
