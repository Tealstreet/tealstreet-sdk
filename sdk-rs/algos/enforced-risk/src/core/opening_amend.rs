//! TS: decideOpeningAmend. Project the row and its identity-keyed hooks before judging an amend.

use super::budget::{listed_committed_loss, search_stop_tick};
use super::decide::{not_enforced_market, refusal_message, size_text, solve_available_size};
use super::exposure::{
    conversion_ready, costs_ready, is_partly_stopped, is_working_opening_order, listed_size_of,
    model_trade, side_of_order, side_position, valid_price, valid_size, waiting_entry_stops,
};
use super::{EPSILON, LOSS_EPSILON, ModelOptions};
use crate::attached_legs::is_waiting_entry_leg;
use crate::messages::{
    AmendAdjusted, EmptyParams, MessageInfo, OpeningAmendCappedParams, OpeningAmendRefusedParams,
    risk_message,
};
use crate::settings::AccountPolicy;
use crate::types::*;
use safe_cex_num::{math_max, math_min};
use std::rc::Rc;

fn project_opening_amend(
    book: &Book,
    row: &Rc<Order>,
    native_size: f64,
    price: f64,
    limit_price: Option<f64>,
    old_fill: Option<Fill>,
    filled: f64,
) -> Book {
    let mut projected = Order {
        price,
        filled,
        ..Order::clone(row)
    };
    if let Some(limit) = limit_price {
        projected
            .extra
            .get_or_insert_with(OrderExtra::default)
            .conditional_order_price = Some(limit);
    }
    let projected = Rc::new(projected);
    let original = row.clone();
    let mapped = projected.clone();
    let of = Rc::new(move |order: &Rc<Order>| {
        if Rc::ptr_eq(order, &mapped) {
            original.clone()
        } else {
            order.clone()
        }
    });
    macro_rules! hook {
        ($field:ident) => {
            book.$field.as_ref().map(|inner| {
                let inner = inner.clone();
                let of = of.clone();
                Rc::new(move |order: &Rc<Order>| inner(&of(order))) as OrderHook<_>
            })
        };
    }
    let inner = book.native_remaining.clone();
    let moved = projected.clone();
    let native_remaining = Rc::new(move |order: &Rc<Order>| {
        if Rc::ptr_eq(order, &moved) {
            native_size
        } else {
            inner(order)
        }
    });
    let worst_fill_of = if book.worst_fill_of.is_some() || old_fill.is_some() {
        let inner = book.worst_fill_of.clone();
        let moved = projected.clone();
        let of = of.clone();
        Some(Rc::new(move |order: &Rc<Order>| {
            if Rc::ptr_eq(order, &moved) && old_fill.is_some() {
                old_fill.clone()
            } else {
                inner.as_ref().and_then(|inner| inner(&of(order)))
            }
        }) as OrderHook<Option<Fill>>)
    } else {
        None
    };
    Book {
        orders: book
            .orders
            .iter()
            .map(|order| {
                if Rc::ptr_eq(order, row) {
                    projected.clone()
                } else {
                    order.clone()
                }
            })
            .collect(),
        native_remaining,
        entry_stop_replacement_of: hook!(entry_stop_replacement_of),
        bracket_stop_of: hook!(bracket_stop_of),
        known_stops_of: hook!(known_stops_of),
        bracket_unread_of: hook!(bracket_unread_of),
        worst_fill_of,
        ..book.clone()
    }
}

fn entry_fill_of(order: &Order) -> Fill {
    let limit = if !matches!(order.order_type, OrderType::Limit | OrderType::Market) {
        order
            .extra
            .as_ref()
            .and_then(|extra| extra.conditional_order_price)
    } else {
        None
    };
    match limit.filter(|price| valid_price(Some(*price))) {
        Some(price) => Fill {
            price,
            market_filled: false,
        },
        None => Fill {
            price: order.price,
            market_filled: order.order_type != OrderType::Limit,
        },
    }
}

fn worse_fill_of(side: PositionSide, buffer_bps: f64, a: &Fill, b: &Fill) -> Fill {
    let sign = if side == PositionSide::Long {
        1.0
    } else {
        -1.0
    };
    let cost = |fill: &Fill| {
        sign * fill.price
            * (1.0
                + if fill.market_filled {
                    sign * buffer_bps / 10_000.0
                } else {
                    0.0
                })
    };
    if cost(b) > cost(a) {
        b.clone()
    } else {
        a.clone()
    }
}

fn refusal(
    reason: OpeningAmendRefusal,
    fitting_price: Option<f64>,
    entries: Option<&[UnknownBracketEntry]>,
) -> OpeningAmendDecision {
    let why = match reason {
        OpeningAmendRefusal::Amend(OpeningAmendOrderRefusal::NotOpeningOrder) => risk_message(
            MessageInfo::OpeningAmendNotOpening(EmptyParams {}),
            "This order isn't a new entry, so it can't be changed as one.".to_string(),
        ),
        OpeningAmendRefusal::Amend(OpeningAmendOrderRefusal::OrderNotFound) => risk_message(
            MessageInfo::OpeningAmendOrderNotFound(EmptyParams {}),
            "The order is not in the book. Refresh the orders and retry.".to_string(),
        ),
        OpeningAmendRefusal::Amend(OpeningAmendOrderRefusal::StopCoversLess) => risk_message(
            MessageInfo::OpeningAmendStopSize(EmptyParams {}),
            "We can’t confirm that this order’s stop loss would cover the new size. Cancel it and place a new order instead.".to_string(),
        ),
        OpeningAmendRefusal::Risk(Refusal::ExceedsMaxLoss) => risk_message(
            MessageInfo::OpeningAmendOver(EmptyParams {}),
            "It would take the trade past the max loss.".to_string(),
        ),
        OpeningAmendRefusal::Risk(reason) => refusal_message(reason, entries, false),
    };
    let suffix = fitting_price
        .map(|price| format!(" The farthest price that fits is {}.", size_text(price)))
        .unwrap_or_default();
    OpeningAmendDecision::Refuse(OpeningAmendRefuse {
        reason,
        fitting_price,
        unknown_bracket_entries: entries
            .filter(|entries| !entries.is_empty())
            .map(<[_]>::to_vec),
        message: format!("Order not changed. {}{suffix}", why.message),
        message_info: MessageInfo::OpeningAmendRefused(OpeningAmendRefusedParams {
            why: Box::new(why.message_info),
            fitting_price,
        }),
    })
}

/// `book` with the stops of waiting entries, but for `kept`'s, read as any other stop; `None` where it lists none.
fn with_entry_stops_unattached(book: &Book, kept: Option<&Rc<Order>>) -> Option<Book> {
    let mut rows: Vec<(Rc<Order>, Rc<Order>)> = Vec::new();
    let orders: Vec<Rc<Order>> = book
        .orders
        .iter()
        .enumerate()
        .map(|(i, order)| {
            let is_kept =
                kept.is_some_and(|entry| is_waiting_entry_leg(order, std::slice::from_ref(entry)));
            if is_kept || !is_waiting_entry_leg(order, &book.orders) {
                return order.clone();
            }
            let row = Rc::new(Order {
                id: format!("unattached:{i}"),
                parent_id: None,
                ..Order::clone(order)
            });
            rows.push((row.clone(), order.clone()));
            row
        })
        .collect();
    if rows.is_empty() {
        return None;
    }
    let of = Rc::new(move |order: &Rc<Order>| {
        rows.iter()
            .find(|(row, _)| Rc::ptr_eq(row, order))
            .map_or_else(|| order.clone(), |(_, original)| original.clone())
    });
    let leg_of = book.leg_of.as_ref().map(|leg_of| {
        let (leg_of, of) = (leg_of.clone(), of.clone());
        Rc::new(move |order: &Rc<Order>| leg_of(&of(order))) as OrderHook<_>
    });
    let remaining = book.native_remaining.clone();
    Some(Book {
        orders,
        native_remaining: Rc::new(move |order: &Rc<Order>| remaining(&of(order))),
        leg_of,
        ..book.clone()
    })
}

/// Enforced risk for a resting opening row's price or remaining-size amend, and for a larger order also with its stop
/// row read as any other stop: it passes only where both allow it, at the terms both do (TEAL-1404).
pub fn decide_opening_amend(
    book: &Book,
    amend: &OpeningAmend,
    mode: AmendMode,
) -> OpeningAmendDecision {
    let decision = decide_opening_amend_modelled(book, amend, mode);
    let row = book.orders.iter().find(|row| row.id == amend.order_id);
    let Some(row) = row.filter(|&row| amend.to_native_size > (book.native_remaining)(row)) else {
        return decision;
    };
    if matches!(decision, OpeningAmendDecision::Refuse(_)) {
        return decision;
    }
    let Some(unattached) = with_entry_stops_unattached(book, None) else {
        return decision;
    };
    let strict = decide_opening_amend_modelled(&unattached, amend, mode);
    if matches!(strict, OpeningAmendDecision::Refuse(_)) {
        // where it passes with only its own stop row believed, that stop is what is not confirmed: say so
        let is_own_stop = with_entry_stops_unattached(book, Some(row)).is_none_or(|others| {
            !matches!(
                decide_opening_amend_modelled(&others, amend, mode),
                OpeningAmendDecision::Refuse(_)
            )
        });
        return if is_own_stop {
            refusal(
                OpeningAmendRefusal::Amend(OpeningAmendOrderRefusal::StopCoversLess),
                None,
                None,
            )
        } else {
            strict
        };
    }
    match (decision, strict) {
        (OpeningAmendDecision::Allow, strict) => strict,
        (decision, OpeningAmendDecision::Allow) => decision,
        (OpeningAmendDecision::Cap(decision), OpeningAmendDecision::Cap(strict))
            if strict.adjusted == decision.adjusted =>
        {
            let moved = |cap: &OpeningAmendCap| (cap.price - row.price).abs();
            let is_tighter = match strict.adjusted {
                AmendAdjusted::Size => strict.native_size < decision.native_size,
                AmendAdjusted::Price => moved(&strict) < moved(&decision),
            };
            OpeningAmendDecision::Cap(if is_tighter { strict } else { decision })
        }
        _ => refusal(
            OpeningAmendRefusal::Risk(Refusal::ExceedsMaxLoss),
            None,
            None,
        ),
    }
}

fn decide_opening_amend_modelled(
    book: &Book,
    amend: &OpeningAmend,
    mode: AmendMode,
) -> OpeningAmendDecision {
    let AccountPolicy::Enforced(policy) = &book.policy else {
        return OpeningAmendDecision::Allow;
    };
    if not_enforced_market(&book.ctx.market) {
        return OpeningAmendDecision::Allow;
    }
    let refuse = |reason| refusal(OpeningAmendRefusal::Risk(reason), None, None);
    let Some(row) = book.orders.iter().find(|row| row.id == amend.order_id) else {
        return refusal(
            OpeningAmendRefusal::Amend(OpeningAmendOrderRefusal::OrderNotFound),
            None,
            None,
        );
    };
    if !is_working_opening_order(row, row.side, None) {
        return refusal(
            OpeningAmendRefusal::Amend(OpeningAmendOrderRefusal::NotOpeningOrder),
            None,
            None,
        );
    }
    let OpeningAmend {
        to_price,
        to_native_size,
        ..
    } = *amend;
    if !(to_native_size.is_finite() && to_native_size >= 0.0) {
        return refuse(Refusal::UnknownSize);
    }
    let from_size = (book.native_remaining)(row);
    let triggered = !matches!(row.order_type, OrderType::Limit | OrderType::Market);
    let from_limit = triggered
        .then(|| {
            row.extra
                .as_ref()
                .and_then(|extra| extra.conditional_order_price)
        })
        .flatten()
        .filter(|limit| valid_price(Some(*limit)));
    if from_limit.is_some() && amend.to_limit_price.is_none() {
        return refuse(Refusal::NoPrice);
    }
    let limit_price = if triggered && amend.to_limit_price != from_limit {
        amend.to_limit_price
    } else {
        None
    };
    let same_price = to_price == row.price && limit_price.is_none();
    if same_price && from_size.is_finite() && to_native_size <= from_size {
        return OpeningAmendDecision::Allow;
    }
    if !book.positions_loaded {
        return refuse(Refusal::PositionsNotLoaded);
    }
    if !valid_size(Some(from_size)) && from_size != 0.0 {
        return refuse(Refusal::UnknownSize);
    }
    if !valid_price(Some(to_price))
        || !valid_price(Some(row.price))
        || limit_price.is_some_and(|price| !valid_price(Some(price)))
        || !valid_price(book.reference_price)
        || !conversion_ready(&book.ctx)
    {
        return refuse(Refusal::NoPrice);
    }
    if !costs_ready(&book.ctx, policy) {
        return refuse(Refusal::InvalidFeeOrBuffer);
    }
    let side = side_of_order(row.side);
    let Some(position) = side_position(book, side) else {
        return refuse(Refusal::UnknownSize);
    };
    // a stop that is an order of its own keeps its size, and part of it may belong to what already filled (TEAL-1404)
    // where its own stop follows it after a part fill too, that stop is read as if nothing had filled
    let filled = if amend.stop_follows_part_fill {
        0.0
    } else {
        row.filled
    };
    let judged = Rc::new(Order {
        filled,
        ..Order::clone(row)
    });
    let stops: Vec<_> = waiting_entry_stops(book)
        .into_iter()
        .filter(|stop| is_waiting_entry_leg(stop, std::slice::from_ref(row)))
        .collect();
    let stop_size = listed_size_of(book, &judged, &stops, None);
    // once part has filled, size 0 is the whole position's only where the exchange marks it so or the host knows it
    let is_whole = stop_size == Some(f64::INFINITY)
        && (amend.stop_follows_part_fill || stops.iter().all(|stop| stop.close == Some(true)));
    if to_native_size > from_size
        && (is_partly_stopped(stop_size, to_native_size)
            || (stop_size.is_some() && row.filled > 0.0 && !is_whole))
    {
        return refusal(
            OpeningAmendRefusal::Amend(OpeningAmendOrderRefusal::StopCoversLess),
            None,
            None,
        );
    }
    let from_fill = entry_fill_of(row);
    let prior_worst = book.worst_fill_of.as_ref().and_then(|of| of(row));
    let gap_fill = |price| {
        let mut moved = Order {
            price,
            ..Order::clone(row)
        };
        moved
            .extra
            .get_or_insert_with(OrderExtra::default)
            .conditional_order_price = limit_price.or(from_limit);
        let to = entry_fill_of(&moved);
        let worse = worse_fill_of(side, policy.buffer_bps, &to, &from_fill);
        let sign = if side == PositionSide::Long {
            1.0
        } else {
            -1.0
        };
        let cost = |fill: &Fill| {
            sign * fill.price
                * (1.0
                    + if fill.market_filled {
                        sign * policy.buffer_bps / 10_000.0
                    } else {
                        0.0
                    })
        };
        if from_size > 0.0 && cost(&from_fill) > cost(&to) {
            Some(
                prior_worst
                    .as_ref()
                    .map(|prior| worse_fill_of(side, policy.buffer_bps, prior, &worse))
                    .unwrap_or(worse),
            )
        } else {
            prior_worst.clone()
        }
    };
    let project_at = |size, price| {
        project_opening_amend(book, row, size, price, limit_price, gap_fill(price), filled)
    };
    let model_at = |size, price| {
        model_trade(
            &project_at(size, price),
            side,
            policy,
            &position,
            &ModelOptions::default(),
        )
    };
    let before = model_trade(book, side, policy, &position, &ModelOptions::default());
    if let Some(unknown) = before.unknown {
        return refusal(
            OpeningAmendRefusal::Risk(unknown.into()),
            None,
            before.unknown_bracket_entries.as_deref(),
        );
    }
    let before_loss = listed_committed_loss(book, side, policy, &position, &before, None);
    let venue_before = if before_loss < before.committed_loss {
        before_loss
    } else if before.worlds_unpriced {
        f64::NEG_INFINITY
    } else {
        math_min(before.venue_floor, before.committed_loss)
    };
    let ceiling = math_max(
        before.max_loss,
        if before.committed_loss.is_finite() {
            venue_before
        } else {
            0.0
        },
    );
    let fits_at = |size, price| {
        let model = model_at(size, price);
        model.unknown.is_none()
            && model.committed_loss.is_finite()
            && model.committed_loss <= ceiling + LOSS_EPSILON
    };
    let asked = model_at(to_native_size, to_price);
    if let Some(unknown) = asked.unknown {
        return refusal(
            OpeningAmendRefusal::Risk(unknown.into()),
            None,
            asked.unknown_bracket_entries.as_deref(),
        );
    }
    if asked.committed_loss.is_finite() && asked.committed_loss <= ceiling + LOSS_EPSILON {
        return OpeningAmendDecision::Allow;
    }
    let asked_loss = listed_committed_loss(
        &project_at(to_native_size, to_price),
        side,
        policy,
        &position,
        &asked,
        None,
    );
    if asked_loss.is_finite() && asked_loss <= ceiling + LOSS_EPSILON {
        return OpeningAmendDecision::Allow;
    }
    let over_risked = before_loss > before.max_loss + LOSS_EPSILON;
    let reason = if over_risked {
        Refusal::OverRisked
    } else if asked.committed_loss.is_finite() {
        Refusal::ExceedsMaxLoss
    } else if asked.entries_beyond_last_stop > 0 {
        Refusal::BeyondLastStop
    } else {
        Refusal::NotFullyStopped
    };
    let capped = book
        .lot_step
        .filter(|lot| valid_price(Some(*lot)))
        .and_then(|lot| {
            if over_risked || to_native_size <= from_size {
                return None;
            }
            let without = model_at(0.0, to_price);
            if without.unknown.is_some() || !without.committed_loss.is_finite() {
                return None;
            }
            let size = solve_available_size(
                to_native_size,
                lot,
                without.max_loss,
                without.committed_loss,
                &|size| model_at(size, to_price),
            );
            (size >= lot - EPSILON && size > from_size + EPSILON).then_some(size)
        });
    let cap = |adjusted, size, price, text| {
        let model = model_at(size, price);
        OpeningAmendDecision::Cap(OpeningAmendCap {
            adjusted,
            price,
            native_size: size,
            committed_loss: model.committed_loss,
            max_loss: model.max_loss,
            message: text,
            message_info: MessageInfo::OpeningAmendCapped(OpeningAmendCappedParams {
                adjusted,
                native_size: size,
                price,
                requested_native_size: to_native_size,
                requested_price: to_price,
            }),
        })
    };
    if let Some(size) = capped {
        return cap(
            AmendAdjusted::Size,
            size,
            to_price,
            format!(
                "Size capped from {} to {} to stay within the max loss.",
                size_text(to_native_size),
                size_text(size)
            ),
        );
    }
    if same_price || limit_price.is_some() || over_risked {
        return refuse(reason);
    }
    let tick = book.ctx.market.precision.price;
    let down = to_price < row.price;
    let searched = valid_price(Some(tick))
        .then(|| {
            search_stop_tick(
                row.price,
                to_price,
                tick,
                down,
                &|price| fits_at(to_native_size, price),
                false,
            )
        })
        .flatten();
    let fitting = searched.filter(|price| {
        if down {
            *price < row.price
        } else {
            *price > row.price
        }
    });
    if let Some(price) = fitting
        && mode == AmendMode::Snap
    {
        return cap(
            AmendAdjusted::Price,
            to_native_size,
            price,
            format!(
                "Price moved to {}, the farthest that stays within the max loss.",
                size_text(price)
            ),
        );
    }
    refusal(OpeningAmendRefusal::Risk(reason), fitting, None)
}
