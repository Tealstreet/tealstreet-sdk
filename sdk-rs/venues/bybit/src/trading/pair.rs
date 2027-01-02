//! The stop and the take profit one fill created (TEAL-1550). Bybit ends both when either is
//! cancelled, and no amend parts them (live 2027-01-01). So before one is cancelled, the one
//! that stays is added again as an order of its own; the cancel then ends only the old two.
use super::{BybitLinear, Call, Planned, Step};
use crate::Pending;
use safe_cex_engine::cancel_split::CancelGroup;
use safe_cex_engine::model::{Order, OrderStatus, OrderType};
use safe_cex_engine::{CommandId, Cx};

pub(super) fn name(kind: OrderType) -> &'static str {
    names(kind).0
}

/// Why an order dragged across the price is unchanged: what it should become was not set.
pub(super) fn not_added(symbol: &str, was: OrderType, unknown: bool) -> String {
    let (this, other) = names(was);
    if unknown {
        format!(
            "Your {symbol} {this} was not cancelled, because Bybit didn’t confirm the new {other}, which may still be open. Check your open orders."
        )
    } else {
        format!("Your {symbol} {this} is unchanged, because the new {other} was not set.")
    }
}

/// The new one is set and the old one could not be cancelled: both stay.
pub(super) fn old_one_stays(order: &Order, unknown: bool) -> String {
    let (this, other) = names(order.kind);
    let symbol = &order.symbol;
    if unknown {
        format!(
            "Your new {symbol} {other} is set, but Bybit didn’t confirm that the old {this} is cancelled. It may still be open. Check your open orders."
        )
    } else {
        format!(
            "Your new {symbol} {other} is set, but Bybit didn’t cancel the old {this}, which may still be open. Check your open orders and cancel the one you don’t want."
        )
    }
}

/// The new one is set, and Bybit answered that the old one was no longer there to cancel.
pub(super) fn old_one_ended(symbol: &str, was: OrderType) -> String {
    let (this, other) = names(was);
    format!(
        "Your old {symbol} {this} already triggered or was cancelled before this edit was done. The new {other} may still be open. Check your position and cancel the new {other} if you don’t need it."
    )
}

/// Bybit refused to change the order in place.
pub(super) fn unchanged(order: &Order) -> String {
    format!("Your {} {} is unchanged.", order.symbol, name(order.kind))
}

/// What an order of `kind` is called, and the other half of its pair.
fn names(kind: OrderType) -> (&'static str, &'static str) {
    if kind == OrderType::TakeProfit {
        ("take profit", "stop")
    } else {
        ("stop", "take profit")
    }
}

/// Why the other half was not cancelled: the order that should stay (`kind`) was not added again.
pub(super) fn not_kept(symbol: &str, kind: OrderType, unknown: bool) -> String {
    let (stays, goes) = names(kind);
    if unknown {
        format!(
            "Your {symbol} {goes} was not cancelled. Bybit would have removed the {stays} with it, and it didn’t confirm a new {stays}. Check your open orders for a second {stays}."
        )
    } else {
        format!(
            "Your {symbol} {goes} was not cancelled. Bybit would have removed the {stays} with it, and it refused a new {stays}. Both orders are unchanged."
        )
    }
}

impl BybitLinear {
    /// Bybit's cancel answer names every order it ended. One that should have stayed and was
    /// not added again is told at once.
    pub(super) fn tell_ended_unasked(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        ended: &[String],
    ) {
        for id in ended {
            if self.trading.kept_pairs.remove(id) {
                continue;
            }
            let Some(order) = cx.store.order(id).filter(|order| self.partial_stop(order)) else {
                continue;
            };
            let (this, other) = names(order.kind);
            let text = format!(
                "Bybit removed your {} {this} together with its {other}. Check your position and add the {this} again.",
                order.symbol
            );
            cx.command_error(command, text);
        }
    }

    pub(super) fn paired_edit_refusal(&self, order: &Order) -> String {
        let (this, other) = names(order.kind);
        format!(
            "Your {} {this} is unchanged. Bybit ties it to your {other}, and this change would remove both. Cancel the {other} first, then change the {this}.",
            order.symbol
        )
    }

    /// Whether Bybit may end `other` with `order`. Its rows never say so: two of one fill have
    /// the same size and creation time. An unknown time counts as a match, because a second
    /// order costs less than a missing stop.
    fn may_be_paired(&self, order: &Order, other: &Order) -> bool {
        let account = self.account_of(&order.symbol);
        let created = |order: &Order| account.created.get(&order.id);
        !self.variant.is_hyro()
            && order.id != other.id
            && order.symbol == other.symbol
            && order.side == other.side
            && order.kind != other.kind
            && order.amount == other.amount
            && self.partial_stop(order)
            && self.partial_stop(other)
            && ![order, other]
                .iter()
                .any(|o| account.trailing_profit.contains(&o.id))
            && match (created(order), created(other)) {
                (Some(a), Some(b)) => a == b,
                _ => true,
            }
    }

    /// The open orders Bybit may end together with `order`.
    pub(crate) fn paired_with(&self, cx: &Cx<'_, Pending>, order: &Order) -> Vec<Order> {
        cx.store
            .orders()
            .iter()
            .filter(|other| other.status == OrderStatus::Open && self.may_be_paired(order, other))
            .cloned()
            .collect()
    }

    /// Adds again, each as its own order, what a cancel of `orders` would end beside them.
    /// These steps come first, and one that fails leaves the cancel unsent.
    pub(super) fn keep_paired(&self, cx: &Cx<'_, Pending>, orders: &[Order]) -> Vec<Step> {
        let mut kept: Vec<Order> = Vec::new();
        for order in orders {
            for other in self.paired_with(cx, order) {
                if orders.iter().chain(&kept).all(|known| known.id != other.id) {
                    kept.push(other);
                }
            }
        }
        kept.iter()
            .map(|order| {
                let limit = order
                    .extra
                    .as_ref()
                    .and_then(|extra| extra.conditional_order_price);
                let (body, _) = self.trading_stop_body(
                    cx,
                    order,
                    order.kind,
                    order.price,
                    order.trigger_type,
                    order.amount - order.filled,
                    limit,
                );
                Step {
                    delay_ms: 0.0,
                    requests: vec![Planned {
                        receipts: Vec::new(),
                        path: "/v5/position/trading-stop",
                        body,
                        call: Call::KeepPaired {
                            // A position's stop or take profit only ever closes it.
                            order: Box::new(Order {
                                reduce_only: true,
                                ..order.clone()
                            }),
                        },
                    }],
                }
            })
            .collect()
    }

    /// Both halves of a pair share one part of a split cancel, so neither is taken for the one
    /// that stays; other pairs get parts of their own, so one refusal holds back only its pair.
    pub(super) fn pair_group(&self, order: &Order) -> Option<CancelGroup> {
        (!self.variant.is_hyro() && self.partial_stop(order)).then(|| {
            let of_pair = order
                .symbol
                .bytes()
                .chain(order.amount.to_bits().to_le_bytes())
                .chain([order.side as u8])
                .fold(0u8, |key, byte| key.rotate_left(3) ^ byte);
            CancelGroup {
                key: 0x80 | of_pair,
                max: usize::MAX,
                one_symbol: true,
            }
        })
    }
}
