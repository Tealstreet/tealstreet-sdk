//! TS: enforcedRisk.ts, from `EnforcedRiskBudget` through `searchStopTick`: the budget read, the
//! listed committed loss, the venue floor and the max-loss stop search.

use std::rc::Rc;

use safe_cex_num::{
    math_max, math_max_of, math_min, math_round, round_down_to_multiple, round_to_nearest_multiple,
    round_up_to_multiple,
};

use super::auto_stop::auto_stop_opening;
use super::decide::decide_with_bracket;
use super::exact::exact_venue_worlds;
use super::exposure::{
    conversion_ready, costs_ready, entry_side_of, model_trade, side_position, valid_price,
};
use super::{LOSS_EPSILON, ModelOptions, SidePosition, StopOverride, TradeModel};
use crate::settings::{AccountPolicy, EnforcedPolicy};
use crate::types::{
    AssumedFill, AutoStopOpening, AutoStopOpeningOptions, Book, Budget, Candidate, Decision, Leg,
    Market, Order, PositionSide, StopSize,
};

/// `ctx.market.isSpot || ctx.market.option`: a market the mode does not govern.
pub(crate) fn ungoverned_market(market: &Market) -> bool {
    market.is_spot == Some(true) || market.option.as_ref().is_some_and(json_truthy)
}

fn json_truthy(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Null => false,
        serde_json::Value::Bool(flag) => *flag,
        serde_json::Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0),
        serde_json::Value::String(text) => !text.is_empty(),
        _ => true,
    }
}

/// TS: readEnforcedRiskBudget. Null when the mode does not govern the account, the market is not
/// enforced, or the inputs are not ready. `auto_stop`: the available size `autoStopOpening` sends.
pub fn read_enforced_risk_budget(
    book: &Book,
    side: PositionSide,
    assumed_fill: Option<&AssumedFill>,
    auto_stop: Option<&AutoStopOpeningOptions>,
) -> Option<Budget> {
    let AccountPolicy::Enforced(policy) = &book.policy else {
        return None;
    };
    let ctx = &book.ctx;
    if ungoverned_market(&ctx.market) {
        return None;
    }
    if !book.positions_loaded || !valid_price(book.reference_price) || !conversion_ready(ctx) {
        return None;
    }
    if !costs_ready(ctx, policy) {
        return None;
    }
    let position = side_position(book, side)?;
    let model = model_trade(book, side, policy, &position, &ModelOptions::default());
    if model.unknown.is_some() {
        return None;
    }
    let without_entries = model_trade(
        book,
        side,
        policy,
        &position,
        &ModelOptions {
            without_working_entries: true,
            ..ModelOptions::default()
        },
    );
    let committed_loss = listed_committed_loss(book, side, policy, &position, &model, None);
    let bounded = committed_loss.is_finite();
    let mut available_size = None;
    let mut available_size_is_lower_bound = None;
    if let Some(fill) = assumed_fill.filter(|fill| valid_price(Some(fill.price))) {
        let probe = book.lot_step.unwrap_or(1.0) * 1e9;
        let leg = Leg {
            price: fill.price,
            native_size: probe,
            market_filled: fill.market_filled,
            trigger: fill.trigger,
        };
        if let Some(options) = auto_stop {
            match auto_stop_opening(book, side, std::slice::from_ref(&leg), options) {
                AutoStopOpening::Price(at) => {
                    available_size = Some(at.sent_size);
                    available_size_is_lower_bound = Some(at.sent_size >= probe);
                }
                _ => {
                    available_size = Some(0.0);
                    available_size_is_lower_bound = Some(false);
                }
            }
        } else {
            let candidate = Candidate {
                side: entry_side_of(side),
                legs: vec![leg],
                reduce_only: None,
                closes_position: None,
                position_side: Some(side),
                attached_stop: None,
            };
            let decision =
                decide_with_bracket(book, &candidate, crate::types::GateMode::Cap, false).decision;
            available_size = Some(match &decision {
                Decision::Cap(cap) => cap.available_size,
                Decision::Fits(_) => probe,
                _ => 0.0,
            });
            available_size_is_lower_bound = Some(matches!(decision, Decision::Fits(_)));
        }
    }
    let resting_entries_risk = if bounded && without_entries.committed_loss.is_finite() {
        if committed_loss == model.committed_loss {
            committed_loss - without_entries.committed_loss
        } else {
            math_max(0.0, committed_loss - without_entries.committed_loss)
        }
    } else {
        0.0
    };
    Some(Budget {
        side,
        stop_state: model.stop_state,
        committed_loss,
        max_loss: model.max_loss,
        remaining: model.max_loss - committed_loss,
        over_by: if bounded {
            math_max(0.0, committed_loss - model.max_loss)
        } else {
            0.0
        },
        resting_entries_risk,
        // bounded in every listed world, no entry fills past the last stop in any
        entries_beyond_last_stop: if bounded {
            0
        } else {
            model.entries_beyond_last_stop
        },
        warning: if bounded {
            None
        } else {
            super::decide::unbounded_trade_warning(&model, book, side, true, None)
        },
        slices: model.slices,
        available_size,
        available_size_is_lower_bound,
    })
}

/// TS: withStopAt. The book with one stop row at new terms (a fresh `Rc` for the moved row).
// ports JS `!(a > b)`, which NaN satisfies
#[allow(clippy::neg_cmp_op_on_partial_ord)]
pub(crate) fn with_stop_at(book: &Book, stop: &StopOverride) -> Option<Book> {
    let original = book.orders.iter().find(|order| order.id == stop.order_id)?;
    if let Some(StopSize::Native(size)) = stop.native_size
        && !(size > 0.0)
    {
        return None;
    }
    let mut moved = Order {
        price: stop.price,
        ..Order::clone(original)
    };
    match stop.native_size {
        Some(StopSize::Whole) => moved.amount = 0.0,
        Some(StopSize::Native(size)) => {
            moved.close = Some(false);
            moved.amount = size;
        }
        None => {}
    }
    let moved = Rc::new(moved);
    let orders = book
        .orders
        .iter()
        .map(|order| {
            if Rc::ptr_eq(order, original) {
                moved.clone()
            } else {
                order.clone()
            }
        })
        .collect();
    let inner = book.native_remaining.clone();
    let original = original.clone();
    let native_size = stop.native_size;
    Some(Book {
        orders,
        native_remaining: Rc::new(move |order: &Rc<Order>| {
            if !Rc::ptr_eq(order, &moved) {
                inner(order)
            } else if let Some(StopSize::Native(size)) = native_size {
                size
            } else {
                inner(&original)
            }
        }),
        ..book.clone()
    })
}

/// TS: listedCommittedLoss. The committed loss the gate's decisions act on (TEAL-525).
pub(crate) fn listed_committed_loss(
    book: &Book,
    side: PositionSide,
    policy: &EnforcedPolicy,
    position: &SidePosition,
    model: &TradeModel,
    stop_override: Option<&StopOverride>,
) -> f64 {
    if model.committed_loss <= model.max_loss + LOSS_EPSILON {
        return model.committed_loss;
    }
    // the book as it stands once the edit lands, as the budget will read it (PR #4291 round 7)
    let landed = match stop_override {
        None => book.clone(),
        Some(stop) => match with_stop_at(book, stop) {
            Some(landed) => landed,
            None => return model.committed_loss,
        },
    };
    let Some(exact) = exact_venue_worlds(&landed, side, policy, position, None, None, None) else {
        return model.committed_loss;
    };
    if exact.worlds.is_empty() {
        return model.committed_loss;
    }
    let worst = math_max_of(exact.worlds.iter().map(|world| world.loss));
    if worst < model.committed_loss {
        worst
    } else {
        model.committed_loss
    }
}

/// TS: readEnforcedRiskVenueFloor. The trade's venue floor as the book stands; null when unmodelled.
pub fn read_enforced_risk_venue_floor(book: &Book, side: PositionSide) -> Option<f64> {
    let AccountPolicy::Enforced(policy) = &book.policy else {
        return None;
    };
    if !book.positions_loaded || !valid_price(book.reference_price) {
        return None;
    }
    if !conversion_ready(&book.ctx) || !costs_ready(&book.ctx, policy) {
        return None;
    }
    let position = side_position(book, side)?;
    let model = model_trade(book, side, policy, &position, &ModelOptions::default());
    if model.unknown.is_some() {
        None
    } else {
        Some(model.venue_floor)
    }
}

/// TS: stoppedLoss. Partially stopped, R5 applies to the slices its stops close (§5.5).
pub(crate) fn stopped_loss(model: &TradeModel) -> f64 {
    if model.committed_loss.is_finite() || model.worlds_unpriced || model.flat_dropped_stops {
        model.committed_loss
    } else {
        model
            .slices
            .iter()
            .fold(0.0, |total, slice| total + slice.loss)
    }
}

/// TS: maxLossStopPrice. A trigger for `stopOrderId` that keeps committed loss within the max loss
/// (§5.6, row 19); null when none fits.
pub fn max_loss_stop_price(
    book: &Book,
    side: PositionSide,
    stop_order_id: &str,
    native_size: Option<StopSize>,
) -> Option<f64> {
    let AccountPolicy::Enforced(policy) = &book.policy else {
        return None;
    };
    if !valid_price(book.reference_price) || !conversion_ready(&book.ctx) {
        return None;
    }
    if !costs_ready(&book.ctx, policy) {
        return None;
    }
    let position = side_position(book, side)?;
    let tick = book.ctx.market.precision.price;
    let reference = book.reference_price.unwrap_or(f64::NAN);
    let is_long = side == PositionSide::Long;
    // the override replaces the book's copy of the stop's price, whichever price that copy holds
    let fits_at = |price: f64| {
        let model = model_trade(
            book,
            side,
            policy,
            &position,
            &ModelOptions {
                stop_override: Some(StopOverride {
                    order_id: stop_order_id.to_string(),
                    price,
                    native_size,
                }),
                ..ModelOptions::default()
            },
        );
        model.unknown.is_none()
            && model.override_stop_priced
            && stopped_loss(&model) <= model.max_loss + LOSS_EPSILON
    };
    let near = first_tick_past(reference, tick, is_long);
    // rounded toward the market, so the far bound is itself a tick
    let far = if is_long {
        tick
    } else {
        round_down_to_multiple(reference * 100.0, tick)
    };
    search_stop_tick(near, far, tick, is_long, &fits_at, false)
}

/// TS: firstTickPast. The first tick strictly on the stop's side of `price`.
pub(crate) fn first_tick_past(price: f64, tick: f64, is_long: bool) -> f64 {
    let nearest_long = round_down_to_multiple(price, tick);
    let nearest_short = round_up_to_multiple(price, tick);
    if is_long {
        if nearest_long < price {
            nearest_long
        } else {
            round_to_nearest_multiple(nearest_long - tick, tick)
        }
    } else if nearest_short > price {
        nearest_short
    } else {
        round_to_nearest_multiple(nearest_short + tick, tick)
    }
}

/// Round away from price even where JS-compatible step rounding snaps a near-tick value back.
pub(crate) fn minimum_stop_tick(reference: f64, tick: f64, is_long: bool, percent: f64) -> f64 {
    let distance = reference * percent / 100.0;
    let bound = if is_long {
        reference - distance
    } else {
        reference + distance
    };
    let rounded = if is_long {
        round_down_to_multiple(bound, tick)
    } else {
        round_up_to_multiple(bound, tick)
    };
    if is_long && rounded > bound {
        round_to_nearest_multiple(rounded - tick, tick)
    } else if !is_long && rounded < bound {
        round_to_nearest_multiple(rounded + tick, tick)
    } else {
        rounded
    }
}

/// TS: searchStopTick. The farthest fitting tick from `near` toward `far`; null when `near` does not
/// fit. TS default: `fromNear` false.
// ports JS `!(a > b)`, which NaN satisfies
#[allow(clippy::neg_cmp_op_on_partial_ord)]
pub(crate) fn search_stop_tick(
    near_bound: f64,
    far_bound: f64,
    tick: f64,
    is_long: bool,
    fits_at: &dyn Fn(f64) -> bool,
    from_near: bool,
) -> Option<f64> {
    if !near_bound.is_finite()
        || !far_bound.is_finite()
        || !tick.is_finite()
        || tick <= 0.0
        || if is_long {
            far_bound > near_bound
        } else {
            far_bound < near_bound
        }
    {
        return None;
    }
    let fits_at = |price: f64| {
        price.is_finite()
            && price > 0.0
            && if is_long {
                price <= near_bound && price >= far_bound
            } else {
                price >= near_bound && price <= far_bound
            }
            && fits_at(price)
    };
    let mut near = near_bound;
    let mut far = far_bound;
    if !(near > 0.0) || !fits_at(near) {
        return None;
    }
    if from_near {
        // whole ticks out from `near`, doubling, until one does not fit; then bisect between them
        let ticks_to_far = math_round((far - near).abs() / tick);
        let at = |ticks: f64| {
            round_to_nearest_multiple(
                if is_long {
                    near_bound - ticks * tick
                } else {
                    near_bound + ticks * tick
                },
                tick,
            )
        };
        let mut fit = 0.0;
        let mut fail = -1.0;
        let mut step = 1.0;
        while fail < 0.0 {
            let ticks = math_min(fit + step, ticks_to_far);
            if fits_at(at(ticks)) {
                fit = ticks;
                if ticks == ticks_to_far {
                    return Some(at(ticks));
                }
            } else {
                fail = ticks;
            }
            step *= 2.0;
        }
        while fail - fit > 1.0 {
            let mid = ((fit + fail) / 2.0).floor();
            if fits_at(at(mid)) {
                fit = mid;
            } else {
                fail = mid;
            }
        }
        return Some(at(fit));
    }
    if fits_at(far) {
        return Some(far);
    }
    let mut i = 0;
    while i < 100 && (near - far).abs() > tick / 10.0 {
        let mid = (near + far) / 2.0;
        if fits_at(mid) {
            near = mid;
        } else {
            far = mid;
        }
        i += 1;
    }
    let mut price = if is_long {
        round_up_to_multiple(near, tick)
    } else {
        round_down_to_multiple(near, tick)
    };
    if !fits_at(price) {
        price = if is_long {
            round_up_to_multiple(price + tick, tick)
        } else {
            round_down_to_multiple(price - tick, tick)
        };
    }
    if !fits_at(price) {
        return None;
    }
    // rounding toward the market can step past the farthest fitting tick: take it when it fits too
    let farther =
        round_to_nearest_multiple(if is_long { price - tick } else { price + tick }, tick);
    Some(if farther > 0.0 && fits_at(farther) {
        farther
    } else {
        price
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minimum_tick_rounds_away_for_fine_coarse_and_fractional_steps() {
        for reference in [0.000012345, 1.2345, 100.0, 60_000.0] {
            for tick in [0.00000001, 0.0001, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 10.0] {
                for percent in [0.1, 0.5, 0.75, 99.0] {
                    for is_long in [false, true] {
                        let at = minimum_stop_tick(reference, tick, is_long, percent);
                        let distance = reference * percent / 100.0;
                        let bound = if is_long {
                            reference - distance
                        } else {
                            reference + distance
                        };
                        assert!(
                            if is_long { at <= bound } else { at >= bound },
                            "reference={reference}, tick={tick}, percent={percent}, long={is_long}, at={at}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn search_never_probes_or_returns_past_its_bounds() {
        for from_near in [false, true] {
            for is_long in [false, true] {
                let (near, far) = if is_long {
                    (99.5, 0.1)
                } else {
                    (100.5, 10_000.0)
                };
                let fits = |at: f64| {
                    assert!(if is_long {
                        at <= near && at >= far
                    } else {
                        at >= near && at <= far
                    });
                    if is_long {
                        at >= near - 0.05
                    } else {
                        at <= near + 0.05
                    }
                };
                assert_eq!(
                    search_stop_tick(near, far, 0.1, is_long, &fits, from_near),
                    Some(near)
                );
            }
        }
        assert_eq!(
            search_stop_tick(0.0, 0.1, 0.1, true, &|_| panic!("no positive tick"), false),
            None
        );
    }
}
