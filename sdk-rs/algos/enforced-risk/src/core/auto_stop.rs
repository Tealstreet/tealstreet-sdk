//! TS: enforcedRisk.ts, from `AUTO_STOP_ORDER_ID` through `autoStopOpening`: auto stop loss's one
//! stop price per side (TEAL-517), its book and its capped opening (TEAL-621).

use std::cell::RefCell;
use std::rc::Rc;

use safe_cex_num::{
    math_max, math_min, math_round, round_down_to_multiple, round_to_nearest_multiple,
    round_to_nearest_multiple_down, round_up_to_multiple,
};

use super::budget::{first_tick_past, search_stop_tick, ungoverned_market};
use super::decide::{decide_with_bracket_only, exposure_of, scale_legs};
use super::exposure::{
    conversion_ready, costs_ready, covers_every_entry, entry_side_of, is_working_opening_order,
    model_trade, side_position, sum_sizes, valid_or_undefined, valid_price,
};
use super::{EPSILON, LOSS_EPSILON, ModelOptions, SidePosition};
use crate::settings::AccountPolicy;
use crate::types::{
    AutoStopAt, AutoStopBlock, AutoStopBlockKind, AutoStopNone, AutoStopNoneReason,
    AutoStopOpening, AutoStopOpeningAt, AutoStopOpeningOptions, AutoStopOptions, AutoStopOrRefused,
    AutoStopRefused, Book, BracketEntry, Candidate, Decision, EntryHook, GateMode, HostFn, Leg,
    Order, OrderExtra, OrderHook, OrderSide, OrderStatus, OrderStopScope, OrderType, OwnsStop,
    PositionSide, Refusal, ReservationRef, WorkingEntry,
};

/// The order id `autoStopPrice` gives the whole-position stop it walks when the side has none yet.
pub const AUTO_STOP_ORDER_ID: &str = "enforced-risk-auto-stop";

/// How far short of liquidation the auto stop stays, in basis points of the liquidation price.
pub const DEFAULT_AUTO_STOP_LIQUIDATION_BUFFER_BPS: f64 = 50.0;

/// The farthest auto stop from the reference price, as an adverse move in basis points.
pub const AUTO_STOP_MAX_ADVERSE_MOVE_BPS: f64 = 7_500.0;

/// The stop a host's tighten places for the part of an open position its sized stops leave uncovered.
pub const AUTO_STOP_REMAINDER_ORDER_ID: &str = "enforced-risk-auto-stop-remainder";

/// The most `autoStopOpening` probes.
pub(crate) const MAX_AUTO_STOP_CAP_PROBES: usize = 32;

/// Gate refusals that are the trade's own lack of room, checked like a `noFit` (TEAL-621).
pub(crate) const TRADE_ROOM_REFUSALS: [Refusal; 4] = [
    Refusal::OverRisked,
    Refusal::NoStop,
    Refusal::NotFullyStopped,
    Refusal::NeedsAttachedStop,
];

/// `searchAutoStop`'s result: a `none` may carry the search's `nearest` tick (TS: NoFitAt), which
/// stays inside the core, and what blocked a nearer stop (TEAL-736), which does not.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum SearchedAutoStop {
    Price(AutoStopAt),
    None {
        reason: AutoStopNoneReason,
        nearest: Option<f64>,
        blocked_by: Option<AutoStopBlock>,
        /// The add floor's percent when it set `nearest` (TS: NoFitAt.minStopDistancePct).
        min_stop_distance_percent: Option<f64>,
    },
    Refused(AutoStopRefused),
}

impl SearchedAutoStop {
    fn none(reason: AutoStopNoneReason) -> Self {
        SearchedAutoStop::None {
            reason,
            nearest: None,
            blocked_by: None,
            min_stop_distance_percent: None,
        }
    }

    fn blocked_by(&self) -> Option<AutoStopBlock> {
        match self {
            SearchedAutoStop::None { blocked_by, .. } => blocked_by.clone(),
            _ => None,
        }
    }
}

fn blocked_none(
    reason: AutoStopNoneReason,
    blocked_by: Option<AutoStopBlock>,
) -> AutoStopOrRefused {
    AutoStopOrRefused::None(AutoStopNone {
        reason,
        blocked_by,
        min_stop_distance_percent: None,
    })
}

fn with_legs(options: &AutoStopOpeningOptions, legs: Option<Vec<Leg>>) -> AutoStopOptions {
    AutoStopOptions {
        stop_order_id: options.stop_order_id.clone(),
        candidate_legs: legs,
        candidate: options.candidate.clone(),
        liquidation_price: options.liquidation_price,
        liquidation_buffer_bps: options.liquidation_buffer_bps,
        owns_stop: options.owns_stop.clone(),
        owns_entry_bracket: options.owns_entry_bracket.clone(),
    }
}

/// `{ side: entrySide, ...options.candidate, legs }`.
fn candidate_of(options: &AutoStopOptions, entry_side: OrderSide, legs: Vec<Leg>) -> Candidate {
    match &options.candidate {
        Some(head) => Candidate {
            side: head.side,
            legs,
            own_stop: false,
            reduce_only: head.reduce_only,
            closes_position: head.closes_position,
            position_side: head.position_side,
            attached_stop: None,
        },
        None => Candidate {
            side: entry_side,
            legs,
            own_stop: false,
            reduce_only: None,
            closes_position: None,
            position_side: None,
            attached_stop: None,
        },
    }
}

/// TS: autoStopPrice. TS default: `options` `{}`.
pub fn auto_stop_price(
    book: &Book,
    side: PositionSide,
    options: &AutoStopOptions,
) -> AutoStopOrRefused {
    let stop_order_id = options.stop_order_id.as_deref();
    if let Some((book, owns_stop)) =
        owned_stop_limits_as_market(book, side, stop_order_id, options.owns_stop.as_ref())
    {
        let options = AutoStopOptions {
            owns_stop,
            ..options.clone()
        };
        return match auto_stop_price(&book, side, &options) {
            AutoStopOrRefused::Price(_) => blocked_none(AutoStopNoneReason::StopLimit, None),
            answer => answer,
        };
    }
    with_no_fit_reason(
        book,
        side,
        options,
        search_auto_stop(book, side, options, false, false, true),
    )
}

/// TS: withNoFitReason. A `noFit` names whose it is (TEAL-608); `nearest` is dropped.
pub(crate) fn with_no_fit_reason(
    book: &Book,
    side: PositionSide,
    options: &AutoStopOptions,
    result: SearchedAutoStop,
) -> AutoStopOrRefused {
    let own_room = match &result {
        SearchedAutoStop::None { reason, .. } => *reason == AutoStopNoneReason::NoFit,
        SearchedAutoStop::Refused(refused) => TRADE_ROOM_REFUSALS.contains(&refused.reason),
        SearchedAutoStop::Price(_) => false,
    };
    // a search's `nearest` stays inside the core
    let blocked_by = result.blocked_by();
    let bare = match result {
        SearchedAutoStop::Price(at) => AutoStopOrRefused::Price(at),
        SearchedAutoStop::None {
            reason, blocked_by, ..
        } => blocked_none(reason, blocked_by),
        SearchedAutoStop::Refused(refused) => AutoStopOrRefused::Refused(AutoStopRefused {
            min_stop_distance_percent: None,
            ..refused
        }),
    };
    if !own_room {
        return bare;
    }
    if options
        .candidate_legs
        .as_ref()
        .is_none_or(|legs| legs.is_empty())
    {
        return blocked_none(AutoStopNoneReason::PastMaxLoss, blocked_by);
    }
    // whether the trade alone has room, not where its stop is: its nearest tick settles it
    let alone_options = AutoStopOptions {
        candidate_legs: None,
        ..options.clone()
    };
    match search_auto_stop(book, side, &alone_options, true, false, true) {
        SearchedAutoStop::None {
            reason: AutoStopNoneReason::NoFit,
            blocked_by,
            ..
        } => blocked_none(AutoStopNoneReason::PastMaxLoss, blocked_by),
        _ => bare,
    }
}

/// JS `Map`/`Set` number keys: SameValueZero.
fn same_key(a: f64, b: f64) -> bool {
    a == b || (a.is_nan() && b.is_nan())
}

/// TS: autoStopAddFloor. The stop price and percent of Auto SL's add floor on `side`, where it lies past
/// the market tick.
pub fn auto_stop_add_floor(book: &Book, side: PositionSide) -> Option<(f64, f64)> {
    let AccountPolicy::Enforced(policy) = &book.policy else {
        return None;
    };
    let reference = book
        .reference_price
        .filter(|price| valid_price(Some(*price)))?;
    let tick = book.ctx.market.precision.price;
    if !valid_price(Some(tick)) || side_position(book, side)?.native_size <= 0.0 {
        return None;
    }
    let percent = policy.min_stop_distance_percent();
    let distance = reference * (percent / 100.0);
    let is_long = side == PositionSide::Long;
    let bound = if is_long {
        reference - distance
    } else {
        reference + distance
    };
    let nearest = round_to_nearest_multiple(bound, tick);
    let tolerance = math_min(tick / 8.0, 2.0 * f64::EPSILON * math_max(reference, bound));
    // A decimal floor on the grid can land a couple of floating-point steps off it.
    let rounded = if is_long {
        round_down_to_multiple(bound, tick)
    } else {
        round_up_to_multiple(bound, tick)
    };
    let price = if (nearest - bound).abs() <= tolerance {
        nearest
    } else if is_long && rounded > bound {
        first_tick_past(rounded, tick, true)
    } else {
        rounded
    };
    let market_tick = first_tick_past(reference, tick, side == PositionSide::Long);
    let binds = match side {
        PositionSide::Long => price < market_tick,
        PositionSide::Short => price > market_tick,
    };
    binds.then_some((price, percent))
}

/// From searchAutoStop. Every price an entry on `side` may fill or activate at: the working opening
/// orders (a stop-limit's limit too), the extra entries that open, and `legs`. The host's floor
/// check walks these same entries (TEAL-858).
pub(crate) fn auto_stop_entry_prices(book: &Book, side: PositionSide, legs: &[Leg]) -> Vec<f64> {
    let entry_side = entry_side_of(side);
    let mut entry_prices: Vec<f64> = Vec::new();
    for order in &book.orders {
        if !is_working_opening_order(order, entry_side, book.leg_of.as_ref())
            || (book.native_remaining)(order) == 0.0
        {
            continue;
        }
        entry_prices.push(order.price);
        let limit = order
            .extra
            .as_ref()
            .and_then(|extra| extra.conditional_order_price);
        if order.order_type != OrderType::Limit
            && order.order_type != OrderType::Market
            && valid_price(limit)
        {
            entry_prices.extend(limit);
        }
    }
    for entry in book.extra_entries.iter().flatten() {
        if entry.side != entry_side || entry.close_only || entry.native_size == 0.0 {
            continue;
        }
        entry_prices.push(entry.price);
        entry_prices.extend(entry.trigger);
    }
    for leg in legs {
        entry_prices.push(leg.price);
        entry_prices.extend(leg.trigger);
    }
    entry_prices
}

/// From searchAutoStop. The deepest of `entry_prices` and the reference.
fn auto_stop_deepest_entry(entry_prices: &[f64], reference: f64, is_long: bool) -> f64 {
    entry_prices.iter().fold(reference, |deep, &price| {
        if is_long {
            math_min(deep, price)
        } else {
            math_max(deep, price)
        }
    })
}

/// From searchAutoStop. The nearest stop that strands no entry: one tick past the deepest of
/// `entry_prices` and the reference.
pub(crate) fn auto_stop_entry_bound(
    entry_prices: &[f64],
    reference: f64,
    tick: f64,
    is_long: bool,
) -> f64 {
    let deepest = auto_stop_deepest_entry(entry_prices, reference, is_long);
    first_tick_past(deepest, tick, is_long)
}

/// TS: searchAutoStop. TS defaults: `nearestOnly` false, `fromNear` false, `applyAddFloor` true.
// ports JS `!(a > b)`, which NaN satisfies
#[allow(clippy::neg_cmp_op_on_partial_ord)]
pub(crate) fn search_auto_stop(
    book: &Book,
    side: PositionSide,
    options: &AutoStopOptions,
    nearest_only: bool,
    from_near: bool,
    apply_add_floor: bool,
) -> SearchedAutoStop {
    use AutoStopNoneReason as Reason;
    let ctx = &book.ctx;
    let policy = match &book.policy {
        AccountPolicy::Enforced(policy) if !ungoverned_market(&ctx.market) => policy,
        _ => return SearchedAutoStop::none(Reason::NotEnforced),
    };
    if !book.positions_loaded || !valid_price(book.reference_price) || !conversion_ready(ctx) {
        return SearchedAutoStop::none(Reason::Unknown);
    }
    if !costs_ready(ctx, policy) {
        return SearchedAutoStop::none(Reason::Unknown);
    }
    let position = side_position(book, side);
    let tick = ctx.market.precision.price;
    let Some(position) = position.filter(|_| valid_price(Some(tick))) else {
        return SearchedAutoStop::none(Reason::Unknown);
    };
    let reference = book.reference_price.unwrap_or(f64::NAN);
    let is_long = side == PositionSide::Long;
    let entry_side = entry_side_of(side);
    let legs: &[Leg] = options.candidate_legs.as_deref().unwrap_or(&[]);
    // every price an entry on the side may fill or activate at
    let entry_prices = auto_stop_entry_prices(book, side, legs);
    if position.native_size <= 0.0 && entry_prices.is_empty() {
        return SearchedAutoStop::none(Reason::Flat);
    }
    if entry_prices.iter().any(|price| !valid_price(Some(*price))) {
        return SearchedAutoStop::none(Reason::Unknown);
    }
    let stop_order_id = options.stop_order_id.as_deref();
    let open = position.native_size > 0.0;
    // An opening is priced by the gate's own decision on `autoStopBook` (TEAL-621); with no order,
    // the walk prices the world the maintainer keeps: one whole stop at the price, every bracket there.
    let candidate = (!legs.is_empty()).then(|| candidate_of(options, entry_side, legs.to_vec()));
    if let Some(candidate) = &candidate {
        let exposure = exposure_of(book, candidate);
        // an order that only closes needs no stop of its own: it is not priced (the gate sends it)
        if !exposure.unknown && !(exposure.opening_size > 0.0) {
            return SearchedAutoStop::none(Reason::Flat);
        }
    }
    let decisions: RefCell<Vec<(f64, Decision)>> = RefCell::new(Vec::new());
    let unknown_at: RefCell<Vec<f64>> = RefCell::new(Vec::new());
    let fits_with = |price: f64, owners: &AutoStopOptions| -> (bool, Option<Decision>, bool) {
        if let Some(candidate) = &candidate {
            let priced = Candidate {
                attached_stop: Some(price),
                ..candidate.clone()
            };
            let decision = decide_with_bracket_only(
                &auto_stop_book(book, side, price, owners),
                &priced,
                GateMode::Cap,
                true,
            )
            .decision;
            let fits = matches!(decision, Decision::Allow { .. } | Decision::Fits(_));
            return (fits, Some(decision), false);
        }
        let model = model_trade(
            &auto_stop_held(
                book,
                side,
                price,
                stop_order_id,
                open,
                owners.owns_stop.as_ref(),
            ),
            side,
            policy,
            &position,
            &ModelOptions {
                entry_brackets_at: Some(price),
                entry_brackets_for: owners.owns_entry_bracket.clone(),
                ..ModelOptions::default()
            },
        );
        let fits = covers_every_entry(&model)
            && model.committed_loss.is_finite()
            && model.committed_loss <= model.max_loss + LOSS_EPSILON;
        (fits, None, model.unknown.is_some())
    };
    let fits_at = |price: f64| -> bool {
        let (fits, decision, unknown) = fits_with(price, options);
        if let Some(decision) = decision {
            let mut decisions = decisions.borrow_mut();
            match decisions.iter_mut().find(|(at, _)| same_key(*at, price)) {
                Some(row) => row.1 = decision,
                None => decisions.push((price, decision)),
            }
        }
        if unknown {
            let mut unknown_at = unknown_at.borrow_mut();
            if !unknown_at.iter().any(|at| same_key(*at, price)) {
                unknown_at.push(price);
            }
        }
        fits
    };
    let entry_bound = auto_stop_entry_bound(&entry_prices, reference, tick, is_long);
    // nearer to the market is nearer on both sides: a long's stop is higher, a short's lower
    let past = |at: f64, bound: f64| if is_long { at < bound } else { at > bound };
    let binding_floor = candidate
        .is_some()
        .then(|| apply_add_floor.then(|| auto_stop_add_floor(book, side)))
        .flatten()
        .flatten()
        .filter(|(floor, _)| past(*floor, entry_bound));
    let near = binding_floor.map_or(entry_bound, |(floor, _)| floor);
    // The bound is named only where it is what binds (reviews of NX #11708 and #4348): with every
    // stop and every entry bracket on the side at the nearest tick, the trader's and the ones the
    // tighten cannot move (a partly filled or unread entry) too, it still loses more than the max.
    // Where that fits, a stop or bracket left where it rests binds.
    let fits_with_every_bracket = |price: f64| -> bool {
        let Some(candidate) = &candidate else {
            return fits_with(price, &AutoStopOptions::default()).0;
        };
        let priced = Candidate {
            attached_stop: Some(price),
            ..candidate.clone()
        };
        let mut diagnostic = book.clone();
        diagnostic.extra_entries = book.extra_entries.as_ref().map(|entries| {
            entries
                .iter()
                .map(|entry| {
                    let brackets: Vec<f64> = entry
                        .stop
                        .flatten()
                        .into_iter()
                        .chain(entry.known_stops.clone().unwrap_or_default())
                        .filter(|stop| valid_price(Some(*stop)))
                        .collect();
                    let looser = brackets.is_empty()
                        || entry.bracket_unread
                        || brackets.iter().any(|stop| {
                            if is_long {
                                *stop < price
                            } else {
                                *stop > price
                            }
                        });
                    if entry.side == entry_side && !entry.close_only && looser {
                        Rc::new(WorkingEntry {
                            stop: Some(Some(price)),
                            known_stops: Some(vec![price]),
                            bracket_unread: false,
                            ..WorkingEntry::clone(entry)
                        })
                    } else {
                        entry.clone()
                    }
                })
                .collect()
        });
        diagnostic.reservation_of = book.reservation_of.clone().map(|inner| {
            let projected = diagnostic.extra_entries.clone().unwrap_or_default();
            let originals = book.extra_entries.clone().unwrap_or_default();
            Rc::new(move |entry: &Rc<WorkingEntry>| {
                let original = projected
                    .iter()
                    .position(|row| Rc::ptr_eq(row, entry))
                    .and_then(|index| originals.get(index))
                    .unwrap_or(entry);
                inner(original)
            }) as EntryHook<Option<ReservationRef>>
        });
        let decision = decide_with_bracket_only(
            &auto_stop_book_with(&diagnostic, side, price, &AutoStopOptions::default(), true),
            &priced,
            GateMode::Cap,
            true,
        )
        .decision;
        // An unpriceable diagnostic cannot identify the binding price.
        !matches!(decision, Decision::Refuse(ref refused) if refused.reason == Refusal::ExceedsMaxLoss)
    };
    let blocked_at = |at: f64| -> Option<AutoStopBlock> {
        // under a binding add floor the nearest tick is the floor's, not the market's or an entry's
        if binding_floor.is_some() || at != near || fits_with_every_bracket(at) {
            return None;
        }
        let deepest = auto_stop_deepest_entry(&entry_prices, reference, is_long);
        Some(AutoStopBlock {
            kind: if deepest == reference {
                AutoStopBlockKind::Market
            } else {
                AutoStopBlockKind::Entry
            },
            price: deepest,
        })
    };
    // Only the price that decides the answer names why nothing fit; a gate refusal no size changes
    // is returned as the gate's, so the host shows the gate's own message and actions.
    let failed = |at: f64| -> SearchedAutoStop {
        let decisions = decisions.borrow();
        let decision = decisions
            .iter()
            .find(|(price, _)| same_key(*price, at))
            .map(|(_, decision)| decision);
        if let Some(Decision::Refuse(refuse)) = decision
            && refuse.reason != Refusal::ExceedsMaxLoss
        {
            // the binding floor rides inside the core (TEAL-844), only at its own price: a clamped
            // price may fail too
            return SearchedAutoStop::Refused(AutoStopRefused {
                price: at,
                reason: refuse.reason,
                min_stop_distance_percent: binding_floor
                    .filter(|(floor, _)| *floor == at)
                    .map(|(_, percent)| percent),
            });
        }
        if unknown_at.borrow().iter().any(|price| same_key(*price, at)) {
            return SearchedAutoStop::none(Reason::Unknown);
        }
        SearchedAutoStop::None {
            reason: Reason::NoFit,
            nearest: Some(at),
            blocked_by: blocked_at(at),
            min_stop_distance_percent: binding_floor.map(|(_, percent)| percent),
        }
    };
    // a floor that rounds to no price still names itself (TEAL-844), without a tick to stand at
    if binding_floor.is_some() && !valid_price(Some(near)) {
        return SearchedAutoStop::None {
            reason: Reason::NoFit,
            nearest: None,
            blocked_by: None,
            min_stop_distance_percent: binding_floor.map(|(_, percent)| percent),
        };
    }
    // rounded toward the market, so the far bound is itself a tick
    let far = if is_long {
        tick
    } else {
        round_down_to_multiple(reference * 100.0, tick)
    };
    let found = if nearest_only {
        fits_at(near).then_some(near)
    } else {
        search_stop_tick(near, far, tick, is_long, &fits_at, from_near)
    };
    let Some(found) = found else {
        return failed(near);
    };
    let mut price = found;
    let mut clamped_by_liquidation = false;
    let liquidation = match (&candidate, options.liquidation_price) {
        (Some(candidate), Some(liquidation)) if open && valid_price(Some(liquidation)) => Some(
            liquidation_after(book, candidate, &position, liquidation, is_long),
        ),
        _ => options.liquidation_price,
    };
    if let Some(liquidation) = liquidation.filter(|&at| open && valid_price(Some(at))) {
        let buffer = options
            .liquidation_buffer_bps
            .unwrap_or(DEFAULT_AUTO_STOP_LIQUIDATION_BUFFER_BPS)
            / 10_000.0;
        // the nearest tick that stays the buffer short of liquidation, toward the market
        let bound = if is_long {
            round_up_to_multiple(liquidation * (1.0 + buffer), tick)
        } else {
            round_down_to_multiple(liquidation * (1.0 - buffer), tick)
        };
        if past(price, bound) {
            if past(near, bound) {
                return SearchedAutoStop::none(Reason::Liquidation);
            }
            price = bound;
            clamped_by_liquidation = true;
        }
    }
    // Sentry F9H: a max loss larger than the trade can lose sends the search to its far bound, which
    // every venue refuses; an entry resting past the band needs its stop one tick past the deepest.
    let learned = book
        .auto_stop_max_adverse_move_bps
        .and_then(|bps| if is_long { bps.long } else { bps.short });
    let band = auto_stop_venue_band(reference, tick, is_long, learned);
    let band_bound = if past(near, band) { near } else { band };
    let mut clamped_by_venue_band = false;
    if past(price, band_bound) {
        price = band_bound;
        clamped_by_venue_band = true;
        // the band, not liquidation, sets the price
        clamped_by_liquidation = false;
    }
    if price != found && !fits_at(price) {
        return failed(price);
    }
    SearchedAutoStop::Price(AutoStopAt {
        price,
        clamped_by_liquidation,
        clamped_by_venue_band,
    })
}

/// A row predicate a helper returns (TS returns the closure).
pub(crate) type OrderPredicate<'a> = Box<dyn Fn(&Rc<Order>) -> bool + 'a>;

/// TS: autoStopOwns. The maintainer's world: which rows are auto stop loss's own stops.
pub(crate) fn auto_stop_owns<'a>(
    book: &'a Book,
    side: PositionSide,
    stop_order_id: Option<&'a str>,
    owns_stop: Option<&'a OwnsStop>,
) -> OrderPredicate<'a> {
    let is_long = side == PositionSide::Long;
    let exit_side = if is_long {
        OrderSide::Sell
    } else {
        OrderSide::Buy
    };
    let reference = book.reference_price.unwrap_or(f64::NAN);
    Box::new(move |order: &Rc<Order>| {
        stop_order_id.is_some_and(|id| order.id == id)
            || (order.side == exit_side
                && order.order_type != OrderType::Limit
                && order.order_type != OrderType::Market
                && (order.reduce_only || order.close == Some(true) || order.amount == 0.0)
                && !(valid_price(Some(order.price))
                    && !(if is_long {
                        order.price < reference
                    } else {
                        order.price > reference
                    }))
                && owns_stop.is_none_or(|owns| (owns.0)(order)))
    })
}

/// TS: ownedStopLimitsAsMarket. The book once auto stop loss's own stop-limits are market stops at
/// their triggers, with `owns_stop` asked about the rows they replaced; `None` where the side holds none.
fn owned_stop_limits_as_market(
    book: &Book,
    side: PositionSide,
    stop_order_id: Option<&str>,
    owns_stop: Option<&OwnsStop>,
) -> Option<(Book, Option<OwnsStop>)> {
    let owned = auto_stop_owns(book, side, stop_order_id, owns_stop);
    let mut originals: Vec<(Rc<Order>, Rc<Order>)> = Vec::new();
    let orders = book
        .orders
        .iter()
        .map(|order| {
            let extra = order
                .extra
                .as_ref()
                .filter(|extra| valid_price(extra.conditional_order_price) && owned(order));
            let Some(extra) = extra else {
                return order.clone();
            };
            let market = Rc::new(Order {
                extra: Some(OrderExtra {
                    conditional_order_price: None,
                    ..extra.clone()
                }),
                ..Order::clone(order)
            });
            originals.push((market.clone(), order.clone()));
            market
        })
        .collect();
    if originals.is_empty() {
        return None;
    }
    let owns_stop = owns_stop.map(|owns| {
        let owns = owns.0.clone();
        let originals = originals.clone();
        HostFn(Rc::new(move |order: &Order| {
            let original = originals
                .iter()
                .find(|(market, _)| std::ptr::eq(Rc::as_ptr(market), order));
            owns(original.map_or(order, |(_, original)| original))
        }) as Rc<dyn Fn(&Order) -> bool>)
    });
    let book = Book {
        orders,
        ..hooks_by_row(book, &original_of(originals))
    };
    Some((book, owns_stop))
}

/// TS: autoStopHeld.
pub(crate) fn auto_stop_held(
    book: &Book,
    side: PositionSide,
    price: f64,
    stop_order_id: Option<&str>,
    open: bool,
    owns_stop: Option<&OwnsStop>,
) -> Book {
    let owned = auto_stop_owns(book, side, stop_order_id, owns_stop);
    let is_long = side == PositionSide::Long;
    let mut orders: Vec<Rc<Order>> = book
        .orders
        .iter()
        .filter(|order| !owned(order))
        .cloned()
        .collect();
    // flat, no whole-position stop can rest: each entry's own stop at the price is what the venue holds
    let planned_stops = if open {
        orders.push(Rc::new(Order {
            id: stop_order_id.unwrap_or(AUTO_STOP_ORDER_ID).to_string(),
            parent_id: None,
            status: OrderStatus::Open,
            symbol: book.ctx.market.symbol.clone(),
            order_type: OrderType::StopLoss,
            side: if is_long {
                OrderSide::Sell
            } else {
                OrderSide::Buy
            },
            price,
            amount: 0.0,
            filled: 0.0,
            remaining: 0.0,
            reduce_only: true,
            close: Some(true),
            client_order_id: None,
            last_update: 0.0,
            take_profit: None,
            stop_loss: None,
            extra: None,
        }));
        book.planned_stops
    } else {
        let mut planned = book.planned_stops.unwrap_or_default();
        if is_long {
            planned.long = Some(price);
        } else {
            planned.short = Some(price);
        }
        Some(planned)
    };
    Book {
        orders,
        planned_stops,
        ..book.clone()
    }
}

/// TS: autoStopVenueBand. The farthest tick an auto stop may sit at.
pub(crate) fn auto_stop_venue_band(
    reference: f64,
    tick: f64,
    is_long: bool,
    learned_bps: Option<f64>,
) -> f64 {
    let bps = match learned_bps {
        Some(bps) if bps > 0.0 && bps < AUTO_STOP_MAX_ADVERSE_MOVE_BPS => bps,
        _ => AUTO_STOP_MAX_ADVERSE_MOVE_BPS,
    };
    let adverse = bps / 10_000.0;
    if is_long {
        round_up_to_multiple(reference * (1.0 - adverse), tick)
    } else {
        round_down_to_multiple(reference * (1.0 + adverse), tick)
    }
}

/// TS: guardsSide. A protective stop guarding `side`.
pub(crate) fn guards_side(order: &Order, side: PositionSide) -> bool {
    order.status == OrderStatus::Open
        && (order.order_type == OrderType::StopLoss
            || order.order_type == OrderType::TrailingStopLoss)
        && (order.reduce_only
            || order.close == Some(true)
            || order.amount == 0.0
            || order.parent_id.is_some())
        && order.side
            == if side == PositionSide::Long {
                OrderSide::Sell
            } else {
                OrderSide::Buy
            }
}

/// TS: autoStopEntryBracketMovable. Whether the host's tighten moves a resting entry's own bracket
/// with its stops (TEAL-736): unfilled, its attached stop shown on its row and read, and carrying
/// only one: after a hand edit the row can be the edit's own ghost. A host pricing an entry at the
/// stop the tighten moved it to asks this.
pub fn auto_stop_entry_bracket_movable(
    book: &Book,
    _side: PositionSide,
    order: &Rc<Order>,
) -> bool {
    let known = book.known_stops_of.as_ref().and_then(|of| of(order));
    let one_bracket =
        known.is_none_or(|stops| stops.windows(2).all(|pair| same_key(pair[0], pair[1])));
    if valid_or_undefined(order.stop_loss).is_none()
        || !one_bracket
        || book.bracket_stop_of.as_ref().map(|of| of(order)) == Some(Some(None))
        || book.bracket_unread_of.as_ref().is_some_and(|of| of(order))
        || book
            .worst_fill_of
            .as_ref()
            .is_some_and(|of| of(order).is_some())
    {
        return false;
    }
    order.filled == 0.0
}

/// TS: movesEntryBracket. A movable entry bracket whose shown, reserved or known stop is looser
/// than `price`.
fn moves_entry_bracket(book: &Book, side: PositionSide, price: f64, order: &Rc<Order>) -> bool {
    if !auto_stop_entry_bracket_movable(book, side, order) {
        return false;
    }
    let reserved = book.bracket_stop_of.as_ref().and_then(|of| of(order));
    let known = book
        .known_stops_of
        .as_ref()
        .and_then(|of| of(order))
        .unwrap_or_default();
    valid_or_undefined(order.stop_loss)
        .into_iter()
        .chain(reserved.flatten())
        .chain(known)
        .any(|stop| {
            valid_price(Some(stop))
                && if side == PositionSide::Long {
                    stop < price
                } else {
                    stop > price
                }
        })
}

/// TS: bracketLooserOrUnshown. An entry bracket the blame check moves: none shown or read, one maybe
/// removed, or one looser than `price`.
fn bracket_looser_or_unshown(
    book: &Book,
    side: PositionSide,
    price: f64,
    order: &Rc<Order>,
) -> bool {
    let reserved = book.bracket_stop_of.as_ref().and_then(|of| of(order));
    let known = book
        .known_stops_of
        .as_ref()
        .and_then(|of| of(order))
        .unwrap_or_default();
    let brackets: Vec<f64> = valid_or_undefined(order.stop_loss)
        .into_iter()
        .chain(reserved.flatten())
        .chain(known)
        .filter(|stop| valid_price(Some(*stop)))
        .collect();
    brackets.is_empty()
        || reserved == Some(None)
        || book.bracket_unread_of.as_ref().is_some_and(|of| of(order))
        || brackets.iter().any(|stop| {
            if side == PositionSide::Long {
                *stop < price
            } else {
                *stop > price
            }
        })
}

type OriginalOf = Rc<dyn Fn(&Rc<Order>) -> Rc<Order>>;

/// A hook the book lacks stays absent: some readers branch on whether the host supplied one.
fn remapped<T: 'static>(
    hook: &Option<OrderHook<T>>,
    original: &OriginalOf,
) -> Option<OrderHook<T>> {
    hook.clone().map(|hook| {
        let original = original.clone();
        Rc::new(move |order: &Rc<Order>| hook(&original(order))) as OrderHook<T>
    })
}

fn original_of(originals: Vec<(Rc<Order>, Rc<Order>)>) -> OriginalOf {
    Rc::new(move |order: &Rc<Order>| {
        originals
            .iter()
            .find(|(moved, _)| Rc::ptr_eq(moved, order))
            .map_or_else(|| order.clone(), |(_, original)| original.clone())
    })
}

/// TS: hooksByRow. The book with its row hooks asked, for a copied row, about the row it replaced.
fn hooks_by_row(book: &Book, original: &OriginalOf) -> Book {
    let native_remaining = {
        let inner = book.native_remaining.clone();
        let original = original.clone();
        Rc::new(move |order: &Rc<Order>| inner(&original(order))) as OrderHook<f64>
    };
    Book {
        native_remaining,
        bracket_stop_of: remapped(&book.bracket_stop_of, original),
        known_stops_of: remapped(&book.known_stops_of, original),
        bracket_unread_of: remapped(&book.bracket_unread_of, original),
        worst_fill_of: remapped(&book.worst_fill_of, original),
        entry_stop_replacement_of: remapped(&book.entry_stop_replacement_of, original),
        leg_of: remapped(&book.leg_of, original),
        ..book.clone()
    }
}

/// TS: autoStopMoves. The stops the host's tighten moves: its whole stop, and every other one
/// `ownsStop` accepts unless it is the attached stop of an entry, working or reserved, that keeps
/// its own bracket (TEAL-693).
fn auto_stop_moves(book: &Book, options: &AutoStopOptions, order: &Order) -> bool {
    if options.stop_order_id.as_deref() == Some(order.id.as_str()) {
        return true;
    }
    if options
        .owns_stop
        .as_ref()
        .is_some_and(|owns| !(owns.0)(order))
    {
        return false;
    }
    let (Some(owns), Some(parent_id)) = (
        options.owns_entry_bracket.as_ref(),
        order.parent_id.as_ref().filter(|id| **id != order.id),
    ) else {
        return true;
    };
    // an entry and its reserved layers share its id: one refused keeps the bracket
    let mut entries = book.extra_entries.iter().flatten();
    book.orders
        .iter()
        .all(|entry| entry.id != *parent_id || (owns.0)(BracketEntry::Order(entry)))
        && entries.all(|entry| {
            entry.id.as_ref() != Some(parent_id) || (owns.0)(BracketEntry::Entry(entry))
        })
}

/// TS: autoStopTightened.
pub(crate) fn auto_stop_tightened(
    book: &Book,
    side: PositionSide,
    price: f64,
    options: &AutoStopOptions,
    every_entry: bool,
) -> Book {
    let owns_entry_bracket = options.owns_entry_bracket.as_ref();
    let is_long = side == PositionSide::Long;
    let looser = |order: &Order| {
        !valid_price(Some(order.price))
            || if is_long {
                order.price < price
            } else {
                order.price > price
            }
    };
    let symbol = &book.ctx.market.symbol;
    let entry_side = entry_side_of(side);
    // each moved row answers the book's hooks as the row it replaced, its moved bracket aside
    let mut originals: Vec<(Rc<Order>, Rc<Order>)> = Vec::new();
    let mut moved_entries: Vec<Rc<Order>> = Vec::new();
    let orders = book
        .orders
        .iter()
        .map(|order| {
            if &order.symbol != symbol {
                return order.clone();
            }
            if guards_side(order, side) && looser(order) && auto_stop_moves(book, options, order) {
                let moved = Rc::new(Order {
                    price,
                    ..Order::clone(order)
                });
                originals.push((moved.clone(), order.clone()));
                return moved;
            }
            if !is_working_opening_order(order, entry_side, book.leg_of.as_ref()) {
                return order.clone();
            }
            let moves = if every_entry {
                bracket_looser_or_unshown(book, side, price, order)
            } else {
                !owns_entry_bracket.is_some_and(|owns| !(owns.0)(BracketEntry::Order(order)))
                    && moves_entry_bracket(book, side, price, order)
            };
            if !moves {
                return order.clone();
            }
            let moved = Rc::new(Order {
                stop_loss: Some(price),
                ..Order::clone(order)
            });
            originals.push((moved.clone(), order.clone()));
            moved_entries.push(moved.clone());
            moved
        })
        .collect();
    if originals.is_empty() {
        return book.clone();
    }
    let original = original_of(originals);
    let moved_entries = Rc::new(moved_entries);
    let is_moved_entry = {
        let moved_entries = moved_entries.clone();
        move |order: &Rc<Order>| moved_entries.iter().any(|moved| Rc::ptr_eq(moved, order))
    };
    let bracket_stop_of =
        (book.bracket_stop_of.is_some() || !moved_entries.is_empty()).then(|| {
            let inner = book.bracket_stop_of.clone();
            let original = original.clone();
            let is_moved_entry = is_moved_entry.clone();
            Rc::new(move |order: &Rc<Order>| {
                if is_moved_entry(order) {
                    Some(Some(price))
                } else {
                    inner.as_ref().and_then(|of| of(&original(order)))
                }
            }) as OrderHook<Option<Option<f64>>>
        });
    let bracket_unread_of = book.bracket_unread_of.clone().map(|inner| {
        let original = original.clone();
        let is_moved_entry = is_moved_entry.clone();
        Rc::new(move |order: &Rc<Order>| !is_moved_entry(order) && inner(&original(order)))
            as OrderHook<bool>
    });
    let known_stops_of = (book.known_stops_of.is_some() || !moved_entries.is_empty()).then(|| {
        let inner = book.known_stops_of.clone();
        let original = original.clone();
        Rc::new(move |order: &Rc<Order>| {
            if is_moved_entry(order) {
                Some(vec![price])
            } else {
                inner.as_ref().and_then(|of| of(&original(order)))
            }
        }) as OrderHook<Option<Vec<f64>>>
    });
    Book {
        orders,
        bracket_stop_of,
        known_stops_of,
        bracket_unread_of,
        ..hooks_by_row(book, &original)
    }
}

/// TS: autoStopBook. The book an opening is priced on once the host's tighten has landed (TEAL-621).
/// Only the stops `options` say the host owns move; the trader's stay where they rest (TEAL-693).
pub fn auto_stop_book(
    book: &Book,
    side: PositionSide,
    price: f64,
    options: &AutoStopOptions,
) -> Book {
    auto_stop_book_with(book, side, price, options, false)
}

/// TS: autoStopBookWith.
// ports JS `!(a > b)`, which NaN satisfies
#[allow(clippy::neg_cmp_op_on_partial_ord)]
fn auto_stop_book_with(
    book: &Book,
    side: PositionSide,
    price: f64,
    options: &AutoStopOptions,
    every_entry: bool,
) -> Book {
    let tightened = auto_stop_tightened(book, side, price, options, every_entry);
    let Some(position) = side_position(book, side).filter(|position| position.native_size > 0.0)
    else {
        return tightened;
    };
    let symbol = &book.ctx.market.symbol;
    let standalone: Vec<&Rc<Order>> = tightened
        .orders
        .iter()
        .filter(|order| &order.symbol == symbol && guards_side(order, side) && !order.is_attached())
        .collect();
    // the host stops the rest only beside sized position stops (its gap stop); anything else the
    // gate judges as it stands
    if standalone.is_empty()
        || !standalone.iter().all(|order| {
            order
                .extra
                .as_ref()
                .and_then(|extra| extra.stop_scope)
                .is_some_and(|scope| scope == OrderStopScope::Position)
                && order.close != Some(true)
                && order.amount != 0.0
        })
    {
        return tightened;
    }
    let mut covered = 0.0;
    for order in &standalone {
        let size = (tightened.native_remaining)(order);
        // an unreadable size is left to the gate, which refuses it as unknown
        if !(size.is_finite() && size >= 0.0) {
            return tightened;
        }
        covered += size;
    }
    let rest = position.native_size - covered;
    if !(rest > EPSILON) {
        return tightened;
    }
    let remainder = Rc::new(Order {
        id: AUTO_STOP_REMAINDER_ORDER_ID.to_string(),
        parent_id: None,
        status: OrderStatus::Open,
        symbol: book.ctx.market.symbol.clone(),
        order_type: OrderType::StopLoss,
        side: if side == PositionSide::Long {
            OrderSide::Sell
        } else {
            OrderSide::Buy
        },
        price,
        amount: rest,
        filled: 0.0,
        remaining: rest,
        reduce_only: true,
        close: None,
        client_order_id: None,
        last_update: 0.0,
        take_profit: None,
        stop_loss: None,
        // it goes with the position, as the host's gap stop does
        extra: Some(OrderExtra {
            stop_scope: Some(OrderStopScope::Position),
            conditional_order_price: None,
            filled_in_placement_units: None,
        }),
    });
    let mut orders = tightened.orders.clone();
    orders.push(remainder);
    let inner = tightened.native_remaining.clone();
    Book {
        orders,
        native_remaining: Rc::new(move |order: &Rc<Order>| {
            if order.id == AUTO_STOP_REMAINDER_ORDER_ID {
                rest
            } else {
                inner(order)
            }
        }),
        ..tightened
    }
}

/// TS: liquidationAfter. Where liquidation sits once the order's opening part fills.
// ports JS `!(a > b)`, which NaN satisfies
#[allow(clippy::neg_cmp_op_on_partial_ord)]
pub(crate) fn liquidation_after(
    book: &Book,
    candidate: &Candidate,
    position: &SidePosition,
    liquidation: f64,
    is_long: bool,
) -> f64 {
    let exposure = exposure_of(book, candidate);
    if exposure.unknown || !(exposure.opening_size > 0.0) {
        return liquidation;
    }
    let added = scale_legs(
        &candidate.legs,
        exposure.opening_size / sum_sizes(&candidate.legs),
    );
    let average_of = |lots: &[(f64, f64)]| {
        lots.iter()
            .fold(0.0, |total, (size, price)| total + size * price)
            / lots.iter().fold(0.0, |total, (size, _)| total + size)
    };
    let mut lots: Vec<(f64, f64)> = position
        .lots
        .iter()
        .map(|lot| (lot.size, lot.price))
        .collect();
    let before = average_of(&lots);
    lots.extend(added.iter().map(|leg| (leg.native_size, leg.price)));
    let after = average_of(&lots);
    if !valid_price(Some(before)) || !valid_price(Some(after)) {
        return liquidation;
    }
    let moved = after * (liquidation / before);
    if is_long {
        math_max(liquidation, moved)
    } else {
        math_min(liquidation, moved)
    }
}

#[cfg(test)]
#[path = "auto_stop_tests.rs"]
mod tests;

/// `autoStopOpening`'s probes: the largest size found and the legs it was priced with.
struct Sized {
    best: AutoStopAt,
    legs: Vec<Leg>,
}

/// TS: autoStopOpening. The auto stop price with the legs included, capped to the largest whole-lot
/// size that fits. TS default: `options` `{}`.
pub fn auto_stop_opening(
    book: &Book,
    side: PositionSide,
    legs: &[Leg],
    options: &AutoStopOpeningOptions,
) -> AutoStopOpening {
    // a size that fits once the stop-limit is cancelled makes cancelling it the action, not a smaller
    // order (TEAL-614)
    let stop_order_id = options.stop_order_id.as_deref();
    if let Some((book, owns_stop)) =
        owned_stop_limits_as_market(book, side, stop_order_id, options.owns_stop.as_ref())
    {
        let options = AutoStopOpeningOptions {
            owns_stop,
            ..options.clone()
        };
        return match auto_stop_opening(&book, side, legs, &options) {
            AutoStopOpening::Price(_) => AutoStopOpening::None(AutoStopNone {
                reason: AutoStopNoneReason::StopLimit,
                blocked_by: None,
                min_stop_distance_percent: None,
            }),
            answer => answer,
        };
    }
    let requested_size = legs.iter().fold(0.0, |total, leg| total + leg.native_size);
    // the probes only ask whether a size fits; why the whole order did not is named once, below
    let at =
        |candidate_legs: &[Leg], nearest_only: bool, from_near: bool, apply_add_floor: bool| {
            search_auto_stop(
                book,
                side,
                &with_legs(options, Some(candidate_legs.to_vec())),
                nearest_only,
                from_near,
                apply_add_floor,
            )
        };
    let raw = at(legs, false, false, true);
    let whole = with_no_fit_reason(
        book,
        side,
        &with_legs(options, Some(legs.to_vec())),
        raw.clone(),
    );
    let whole = match whole {
        AutoStopOrRefused::Price(found) => {
            return AutoStopOpening::Price(AutoStopOpeningAt {
                price: found.price,
                clamped_by_liquidation: found.clamped_by_liquidation,
                clamped_by_venue_band: found.clamped_by_venue_band,
                min_stop_distance_percent: None,
                legs: legs.to_vec(),
                requested_size,
                sent_size: requested_size,
            });
        }
        AutoStopOrRefused::None(none) => AutoStopOpening::None(none),
        AutoStopOrRefused::Refused(refused) => AutoStopOpening::Refused(refused),
    };
    // A one-way flip always sends its close (R3); only its opening part is sized. Where no opening
    // size fits, the gate decides the whole order at the nearest stop, which caps it to the close.
    let closing = if legs.is_empty() {
        0.0
    } else {
        let candidate = candidate_of(
            &with_legs(options, None),
            entry_side_of(side),
            legs.to_vec(),
        );
        let exposure = exposure_of(book, &candidate);
        if exposure.unknown {
            0.0
        } else {
            exposure.reducing_size
        }
    };
    let close_only = || -> AutoStopOpening {
        match &raw {
            SearchedAutoStop::Refused(refused) => AutoStopOpening::Refused(AutoStopRefused {
                min_stop_distance_percent: None,
                ..refused.clone()
            }),
            SearchedAutoStop::None {
                reason: AutoStopNoneReason::NoFit,
                nearest: Some(nearest),
                ..
            } => AutoStopOpening::Refused(AutoStopRefused {
                price: *nearest,
                reason: Refusal::ExceedsMaxLoss,
                min_stop_distance_percent: None,
            }),
            _ => whole.clone(),
        }
    };
    let whole_reason = match &whole {
        AutoStopOpening::None(none) => Some(none.reason),
        _ => None,
    };
    if whole_reason == Some(AutoStopNoneReason::PastMaxLoss) && closing > 0.0 {
        return close_only();
    }
    // the trade itself over its max loss at the binding add floor's own price: no size fits under
    // the floor (TEAL-844)
    let refused_floor = match (&whole, &raw) {
        (AutoStopOpening::Refused(_), SearchedAutoStop::Refused(refused))
            if TRADE_ROOM_REFUSALS.contains(&refused.reason) =>
        {
            refused.min_stop_distance_percent
        }
        _ => None,
    };
    // a trade past its max loss fits no size, so it is not searched
    if whole_reason != Some(AutoStopNoneReason::NoFit) && refused_floor.is_none() {
        return whole;
    }
    let lot_step = match book.lot_step {
        Some(lot_step) if valid_price(Some(lot_step)) && requested_size > 0.0 => lot_step,
        _ => return if closing > 0.0 { close_only() } else { whole },
    };
    let size_of = |lots: f64| round_to_nearest_multiple_down(lots * lot_step, lot_step);
    // every leg keeps at least one lot (never more than it asked for), so a fit only grows with
    // size (review of #4219)
    let scaled = |lots: f64| -> Vec<Leg> {
        let factor = size_of(lots) / requested_size;
        legs.iter()
            .map(|leg| Leg {
                native_size: math_min(
                    leg.native_size,
                    math_max(
                        lot_step,
                        round_to_nearest_multiple_down(leg.native_size * factor, lot_step),
                    ),
                ),
                ..leg.clone()
            })
            .collect()
    };
    // Where no size fits under the add floor, the answer names the floor if the smallest size fits
    // without it (TEAL-844).
    let smallest_fits_without_floor = || {
        matches!(
            at(&scaled(1.0), false, false, false),
            SearchedAutoStop::Price(_)
        )
    };
    if let Some(percent) = refused_floor {
        return match whole {
            AutoStopOpening::Refused(refused) if smallest_fits_without_floor() => {
                AutoStopOpening::Refused(AutoStopRefused {
                    min_stop_distance_percent: Some(percent),
                    ..refused
                })
            }
            whole => whole,
        };
    }
    // lo: the most lots known to fit (0 for none); hi: the most that might
    let floor_lots =
        math_round(round_to_nearest_multiple_down(requested_size, lot_step) / lot_step);
    // the closing part needs no stop, so every size up to it is known to go
    let from_lots = math_min(floor_lots, (closing / lot_step + 1e-9).floor());
    let to_lots = if size_of(floor_lots) < requested_size * (1.0 - 1e-9) {
        floor_lots
    } else {
        floor_lots - 1.0
    };
    let floor_percent = match raw {
        SearchedAutoStop::None {
            min_stop_distance_percent,
            ..
        } => min_stop_distance_percent,
        _ => None,
    };
    // The refusal promises even the smallest size fails: blame that size, not the full request. A
    // stuck bracket can refuse every size while a large request also exceeds the entry bound. The
    // add floor is named where it alone keeps that size out (TEAL-844); the market or an entry only
    // where it fails without the floor too.
    let smallest_no_fit = || {
        let smallest = scaled(1.0);
        let smallest_size = smallest
            .iter()
            .fold(0.0, |total, leg| total + leg.native_size);
        if floor_percent.is_none() && smallest_size >= requested_size * (1.0 - 1e-9) {
            return whole.clone();
        }
        let no_fit = |blocked_by, min_stop_distance_percent| {
            AutoStopOpening::None(AutoStopNone {
                reason: AutoStopNoneReason::NoFit,
                blocked_by,
                min_stop_distance_percent,
            })
        };
        let unfloored = at(&smallest, false, false, false);
        if floor_percent.is_some() && matches!(unfloored, SearchedAutoStop::Price(_)) {
            // the probe cap can end a search that missed a fitting size: the floor is named only
            // where one lot fails under it
            return match at(&smallest, false, false, true) {
                SearchedAutoStop::Price(_) => whole.clone(),
                _ => no_fit(None, floor_percent),
            };
        }
        let why = with_no_fit_reason(book, side, &with_legs(options, Some(smallest)), unfloored);
        let blocked_by = match why {
            AutoStopOrRefused::None(none) if none.reason == AutoStopNoneReason::NoFit => {
                none.blocked_by
            }
            _ => None,
        };
        no_fit(blocked_by, None)
    };
    let largest = |nearest_only: bool, apply_add_floor: bool| -> Option<Sized> {
        let mut lo = from_lots;
        let mut hi = to_lots;
        let mut best: Option<Sized> = None;
        // past the probe cap the best size found so far is sent: it fits, only it may not be the largest
        let mut probes = 0;
        while lo < hi && probes < MAX_AUTO_STOP_CAP_PROBES {
            let mid = ((lo + hi) / 2.0).ceil();
            let tried = scaled(mid);
            let result = if tried.iter().all(|leg| leg.native_size > 0.0) {
                Some(at(&tried, nearest_only, false, apply_add_floor))
            } else {
                None
            };
            if let Some(SearchedAutoStop::Price(found)) = result {
                lo = mid;
                best = Some(Sized {
                    best: found,
                    legs: tried,
                });
            } else {
                hi = mid - 1.0;
            }
            probes += 1;
        }
        best
    };
    // A size is probed at its nearest tick alone (SDK #4321 review), then the size found is searched
    // in full, out from that tick; where the two disagree every size is searched in full.
    let found = match largest(true, true) {
        None => None,
        Some(probed) => match at(&probed.legs, false, true, true) {
            SearchedAutoStop::Price(full) => Some(Sized {
                best: full,
                legs: probed.legs,
            }),
            _ => largest(false, true),
        },
    };
    let Some(Sized {
        mut best,
        legs: best_legs,
    }) = found
    else {
        return if closing > 0.0 {
            close_only()
        } else {
            smallest_no_fit()
        };
    };
    let mut min_stop_distance_percent = None;
    if let SearchedAutoStop::None {
        nearest: Some(nearest),
        min_stop_distance_percent: Some(floor_percent),
        ..
    } = raw
        && let SearchedAutoStop::Price(at_floor) = at(&best_legs, true, false, true)
        && at_floor.price == nearest
    {
        // A stricter stop bound can still admit the same number of whole lots.
        let unrestricted_legs = match at(legs, false, false, false) {
            SearchedAutoStop::Price(_) => legs.to_vec(),
            _ => largest(false, false).map_or_else(Vec::new, |sized| sized.legs),
        };
        let whole_lots = |candidate_legs: &[Leg]| {
            candidate_legs.iter().fold(0.0, |total, leg| {
                total
                    + math_round(
                        round_to_nearest_multiple_down(leg.native_size, lot_step) / lot_step,
                    )
            })
        };
        if whole_lots(&unrestricted_legs) > whole_lots(&best_legs) {
            min_stop_distance_percent = Some(floor_percent);
        }
        best = at_floor;
    }
    let sent_size = best_legs
        .iter()
        .fold(0.0, |total, leg| total + leg.native_size);
    AutoStopOpening::Price(AutoStopOpeningAt {
        price: best.price,
        clamped_by_liquidation: best.clamped_by_liquidation,
        clamped_by_venue_band: best.clamped_by_venue_band,
        min_stop_distance_percent,
        legs: best_legs,
        requested_size,
        sent_size,
    })
}
