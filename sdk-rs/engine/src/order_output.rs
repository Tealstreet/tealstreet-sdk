//! Public Order quantity and trigger projection, before packed-frame publication.
use crate::model::{Market, Order, OrderStatus, OrderType, StopTriggerType};
use crate::wire::{self, FrameWriter, section};

fn finite(value: Option<f64>) -> Option<f64> {
    value.filter(|v| v.is_finite())
}

fn subtract(a: f64, b: f64) -> f64 {
    let factor = 10f64.powi(crate::num::decimals(a).max(crate::num::decimals(b)) as i32);
    crate::num::round_half_up((a - b) * factor) / factor
}

fn divide(a: f64, b: f64) -> f64 {
    let digits = crate::num::decimals(a).max(crate::num::decimals(b)).max(8);
    let factor = 10f64.powi(digits as i32);
    crate::num::round_half_up((a / b) * factor) / factor
}

/// An order's remaining size as apps show it: coins. On an inverse market these units hold contracts,
/// worth a fixed amount of the quote currency each, so they are divided by the order's price here, as
/// Bybit, Bitget and OKX do in their adapters. The contracts stay in the native column (TEAL-1640).
pub(crate) fn remaining_in_coins(order: &Order, market: Option<&Market>, units: u32) -> f64 {
    let native = finite(
        order
            .extra
            .as_ref()
            .and_then(|extra| extra.remaining_native),
    );
    match (native, market) {
        (Some(native), Some(market))
            if matches!(units, 1 | 4) && market.is_inverse == Some(true) && order.price > 0. =>
        {
            let size = market.contract_size.filter(|size| *size > 0.).unwrap_or(1.);
            crate::num::round_half_up(native * size / order.price * 1e8) / 1e8
        }
        _ => order.remaining,
    }
}

/// Exact venue extras win. Derived values use native market metadata once, here.
fn extras(order: &Order, market: Option<&Market>, units: u32) -> [Option<f64>; 4] {
    let extra = order.extra.as_ref();
    let native = finite(extra.and_then(|v| v.remaining_native));
    let fill = finite(extra.and_then(|v| v.filled_in_placement_units));
    let mut leaves = native;
    let mut placement_fill = fill;
    let mut notional = None;
    let inverse = market.is_some_and(|m| m.is_inverse == Some(true));
    let size = market.map(|m| m.contract_size.filter(|s| *s > 0.).unwrap_or(1.));
    let regular = matches!(order.kind, OrderType::Limit | OrderType::Market);
    match units {
        3 => {
            if let Some(native) = native {
                notional = inverse.then(|| native * size.unwrap_or(1.));
                if placement_fill.is_none() && regular && order.amount >= native {
                    placement_fill = Some(subtract(order.amount, native));
                }
            } else if !inverse && let Some(size) = size {
                leaves = Some(divide(order.remaining, size));
                if placement_fill.is_none() && regular {
                    placement_fill = Some(divide(order.filled, size));
                }
            }
        }
        _ => {
            if inverse && let Some(native) = native {
                notional = Some(
                    native
                        * if matches!(units, 1 | 4) {
                            size.unwrap_or(1.)
                        } else {
                            1.
                        },
                );
            } else if units == 2 && native.is_none() {
                leaves = Some(subtract(order.amount, order.filled).max(0.));
            }
        }
    }
    if units == 1
        && let Some(size) = size
    {
        leaves = native.or_else(|| Some(divide(order.remaining, size)));
        placement_fill = fill.or_else(|| (!inverse).then(|| divide(order.filled, size)));
    }
    [
        finite(leaves),
        finite(placement_fill),
        finite(extra.and_then(|v| v.remaining_notional)).or(finite(notional)),
        finite(extra.and_then(|v| v.conditional_order_price)),
    ]
}

fn triggers(order: &Order) -> (Option<StopTriggerType>, Option<StopTriggerType>) {
    let extra = order.extra.as_ref();
    let tp = extra.and_then(|e| e.tp_trigger_type).or_else(|| {
        (order.kind == OrderType::TakeProfit)
            .then_some(order.trigger_type)
            .flatten()
    });
    let sl = extra.and_then(|e| e.sl_trigger_type).or_else(|| {
        matches!(
            order.kind,
            OrderType::StopLoss | OrderType::TrailingStopLoss
        )
        .then_some(order.trigger_type)
        .flatten()
    });
    (tp, sl)
}

pub(crate) fn write<'a>(
    orders: &'a [Order],
    market: impl Fn(&str) -> Option<&'a Market>,
    market_ref: impl Fn(&str) -> u32,
    units: u32,
    w: &mut FrameWriter<'a>,
) {
    w.begin_revision(section::ORDERS, 1);
    w.u32(orders.len() as u32);
    for order in orders {
        let refs = [
            w.string(&order.id),
            w.optional_string(order.client_order_id.as_deref()),
            w.optional_string(order.parent_id.as_deref()),
        ];
        w.u32s(refs);
    }
    w.u32s(orders.iter().map(|o| market_ref(&o.symbol)));
    w.u32s(orders.iter().map(|o| {
        wire::order_enums(
            o.status,
            o.kind,
            o.side,
            o.reduce_only,
            o.close,
            o.time_in_force,
            o.trigger_type,
            o.extra.as_ref().and_then(|e| e.reject_reason),
        )
    }));
    w.pad();
    let columns: [fn(&Order) -> f64; 3] = [|o| o.price, |o| o.amount, |o| o.filled];
    for column in columns {
        w.f64s(orders.iter().map(column));
    }
    w.f64s(
        orders
            .iter()
            .map(|o| remaining_in_coins(o, market(&o.symbol), units)),
    );
    let columns: [fn(&Order) -> f64; 3] = [
        |o| o.last_update,
        |o| o.take_profit.unwrap_or(f64::NAN),
        |o| o.stop_loss.unwrap_or(f64::NAN),
    ];
    for column in columns {
        w.f64s(orders.iter().map(column));
    }
    let projected: Vec<_> = orders
        .iter()
        .map(|o| extras(o, market(&o.symbol), units))
        .collect();
    for column in 0..4 {
        w.f64s(projected.iter().map(|row| row[column].unwrap_or(f64::NAN)));
    }
    // Entries with a working stop-loss leg in this table: a frame saying "no stop" (which
    // may be an older one) must not contradict a leg only a census removes (TEAL-963).
    let stopped: std::collections::HashSet<&str> = orders
        .iter()
        .filter(|o| {
            o.kind == OrderType::StopLoss
                && !matches!(o.status, OrderStatus::Closed | OrderStatus::Canceled)
        })
        .filter_map(|o| o.parent_id.as_deref())
        .collect();
    w.u32s(orders.iter().map(|order| {
        use crate::model::order_trigger_word as word;
        let (tp, sl) = triggers(order);
        let trigger = |value: Option<StopTriggerType>| value.map_or(0, |v| v as u32 + 1);
        let flag = |set: fn(&crate::model::OrderExtra) -> bool, bit| {
            if order.extra.as_ref().is_some_and(set) {
                bit
            } else {
                0
            }
        };
        trigger(tp)
            | (trigger(sl) << word::SL_SHIFT)
            | word::scope_word(order.extra.as_ref().and_then(|extra| extra.stop_scope))
            | word::position_side_word(order.extra.as_ref().and_then(|extra| extra.position_side))
            | flag(|e| e.native_algo, word::NATIVE_ALGO)
            | flag(|e| e.taken, word::TAKEN)
            // A stop-loss price or working leg outranks a stale absence claim.
            | if order.stop_loss.is_none() && !stopped.contains(order.id.as_str()) {
                flag(|e| e.stop_loss_absent, word::STOP_LOSS_ABSENT)
            } else {
                0
            }
    }));
    for order in orders {
        let symbol = w.string(&order.symbol);
        w.u32(symbol);
    }
    w.end();
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_quantity_arithmetic_preserves_decimal_lots() {
        assert_eq!(divide(0.3, 0.1), 3.);
        assert_eq!(subtract(0.3, 0.1), 0.2);
    }

    /// TEAL-1640: 5 contracts of 100 dollars at 50,000 are 0.01 coins.
    #[test]
    fn an_inverse_order_shows_what_is_left_in_coins() {
        let market = |inverse: bool, size: f64| -> Market {
            serde_json::from_value(serde_json::json!({
                "id": "M", "symbol": "M", "base": "BTC", "quote": "USD", "active": true,
                "isInverse": inverse, "contractSize": size,
                "precision": {"amount": 1, "price": 1},
                "limits": {"amount": {"min": 1, "max": 100}, "leverage": {"min": 1, "max": 10}}
            }))
            .unwrap()
        };
        let mut order = crate::model::CancelOrderRef {
            id: "1".into(),
            symbol: "M".into(),
        }
        .limit_stand_in();
        (order.price, order.amount, order.remaining) = (50_000., 5., 5.);
        order.extra = Some(crate::model::OrderExtra {
            remaining_native: Some(5.),
            ..Default::default()
        });
        let shown = |order: &Order, market: &Market, units: u32| {
            remaining_in_coins(order, Some(market), units)
        };
        assert_eq!(shown(&order, &market(true, 100.), 4), 0.01);
        assert_eq!(shown(&order, &market(true, 1.), 1), 0.0001);
        // already coins: linear markets, and venues whose adapter converts
        assert_eq!(shown(&order, &market(false, 100.), 4), 5.);
        assert_eq!(shown(&order, &market(true, 100.), 2), 5.);
        assert_eq!(shown(&order, &market(true, 100.), 3), 5.);
        // no price, or no exact count: as the venue has it
        order.price = 0.;
        assert_eq!(shown(&order, &market(true, 100.), 4), 5.);
        (order.price, order.extra) = (50_000., None);
        assert_eq!(shown(&order, &market(true, 100.), 4), 5.);
    }
}
