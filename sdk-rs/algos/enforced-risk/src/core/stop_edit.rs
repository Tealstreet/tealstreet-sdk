//! TS: decideStopEdit. Captured old terms, strict walks, exact-world fallback and rule B.

use super::budget::{
    exact_closer_committed_loss, listed_committed_loss, max_loss_stop_price, stopped_loss,
};
use super::decide::{
    describe_entry, listed, not_enforced_market, per_side, refusal_message, unbounded_trade_warning,
};
use super::entry_stop::*;
use super::exact::{
    ExactBudget, ExactOptions, ExactScope, ExactWorld, affine_most, exact_venue_worlds,
};
use super::exposure::{
    WORKING_STOP, conversion_ready, costs_ready, covers_every_entry, entry_of_stop, entry_side_of,
    is_working_opening_order, model_trade, side_position, valid_price, valid_size,
    waiting_entry_stops,
};
use super::{
    BeyondCause, EPSILON, EntrySet, EntrySource, LOSS_EPSILON, ModelOptions, SidePosition,
    StopOverride, TradeModel,
};
use crate::attached_legs::is_waiting_entry_leg;
use crate::messages::*;
use crate::settings::{AccountPolicy, EnforcedPolicy};
use crate::types::*;
use safe_cex_num::round_to_nearest_multiple;
use safe_cex_num::{js_number_string, math_max, math_min};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

const PAST_MARKET_TEXT: &str = "A stop moved past the market closes the trade and goes through.";
const STOP_NOT_FOUND_TEXT: &str =
    "That stop is not a working stop loss on this trade, so its risk cannot be measured.";
const LOWERING_WAY_OUT: &str =
    "Cancel this side's resting entries first, or move the stop past the market.";

#[derive(Clone, Copy, PartialEq)]
enum SizeChange {
    Same,
    Larger,
    Smaller,
    Unknown,
}

fn size_change(edit: &StopEdit) -> SizeChange {
    match (edit.from_native_size, edit.to_native_size) {
        (None, None) | (Some(StopSize::Whole), Some(StopSize::Whole)) => SizeChange::Same,
        (_, Some(StopSize::Whole)) => SizeChange::Larger,
        (_, Some(StopSize::Native(to))) if !to.is_finite() || to < 0.0 => SizeChange::Unknown,
        (Some(StopSize::Whole), Some(StopSize::Native(_))) => SizeChange::Smaller,
        (Some(StopSize::Native(from)), Some(StopSize::Native(to)))
            if from.is_finite() && from >= 0.0 =>
        {
            if to > from {
                SizeChange::Larger
            } else if to < from {
                SizeChange::Smaller
            } else {
                SizeChange::Same
            }
        }
        _ => SizeChange::Unknown,
    }
}

fn allow() -> StopEditDecision {
    StopEditDecision::Allow(StopEditAllow::default())
}
fn snap(price: f64, native_size: Option<f64>) -> StopEditDecision {
    StopEditDecision::Snap(StopEditSnap {
        price,
        native_size,
        warning: None,
    })
}
fn refusal(
    reason: StopEditRefusal,
    max_loss_price: Option<f64>,
    message_info: MessageInfo,
    message: impl Into<String>,
    entries: Option<Vec<UnknownBracketEntry>>,
) -> StopEditDecision {
    StopEditDecision::Refuse(StopEditRefuse {
        reason,
        max_loss_price,
        message_info: Some(message_info),
        message: message.into(),
        warning: None,
        unknown_bracket_entries: entries.filter(|entries| !entries.is_empty()),
    })
}

fn risk_refusal(reason: StopEditRefusal, entries: Option<&[UnknownBracketEntry]>) -> Message {
    let risk = match reason {
        StopEditRefusal::OverRisked => Refusal::OverRisked,
        StopEditRefusal::ExceedsMaxLoss => Refusal::ExceedsMaxLoss,
        StopEditRefusal::NoPrice => Refusal::NoPrice,
        StopEditRefusal::UnknownSize => Refusal::UnknownSize,
        StopEditRefusal::InvalidFeeOrBuffer => Refusal::InvalidFeeOrBuffer,
        StopEditRefusal::PastMarket => Refusal::PastMarket,
        StopEditRefusal::UnknownBracket => Refusal::UnknownBracket,
        StopEditRefusal::BeyondLastStop => Refusal::BeyondLastStop,
        _ => unreachable!("stop-specific refusals have their own message"),
    };
    refusal_message(risk, entries, false)
}

fn refuse_edit(
    reason: StopEditRefusal,
    why: Message,
    change: SizeChange,
    lowers: bool,
    closer_works: bool,
) -> StopEditDecision {
    let larger = change == SizeChange::Larger;
    let smaller = change == SizeChange::Smaller;
    let (action, recovery, prefix, suffix) = if lowers {
        let recovery = matches!(
            reason,
            StopEditRefusal::InvalidFeeOrBuffer | StopEditRefusal::StopNotFound
        );
        (
            if larger {
                StopAction::MakeLarger
            } else {
                StopAction::Move
            },
            if recovery {
                Recovery::CancelOrPastMarket
            } else {
                Recovery::None
            },
            if larger {
                "Stop not made larger."
            } else {
                "Stop not moved."
            },
            if recovery {
                format!(" {LOWERING_WAY_OUT}")
            } else {
                String::new()
            },
        )
    } else {
        (
            if smaller {
                StopAction::MakeSmaller
            } else {
                StopAction::MoveFarther
            },
            if !closer_works {
                Recovery::None
            } else if smaller {
                Recovery::LargerOrCloser
            } else {
                Recovery::Closer
            },
            if smaller {
                "Stop not made smaller."
            } else {
                "Stop not moved farther."
            },
            if !closer_works {
                String::new()
            } else if smaller {
                " A larger stop, or moving it closer, still works.".to_string()
            } else {
                format!(" {STOP_CLOSER_STILL_WORKS}")
            },
        )
    };
    refusal(
        reason,
        None,
        MessageInfo::StopEditRefused(StopEditRefusedParams {
            action,
            why: Box::new(why.message_info),
            recovery,
        }),
        format!("{prefix} {}{suffix}", why.message),
        None,
    )
}

fn has_working_entries(book: &Book, side: PositionSide) -> bool {
    let side = entry_side_of(side);
    book.orders.iter().any(|row| {
        is_working_opening_order(row, side, book.leg_of.as_ref())
            && (book.native_remaining)(row) != 0.0
    }) || book
        .extra_entries
        .iter()
        .flatten()
        .any(|entry| entry.side == side && !entry.close_only && entry.native_size != 0.0)
}

fn close_by_stop(book: &Book, side: PositionSide) -> StopEditDecision {
    let entries = cancellable_entries(book, side);
    if entries.is_empty() {
        return allow();
    }
    let plural = entries.len() > 1;
    let message = format!(
        "Past the market this stop fires at once. The resting {} {} may then fill without it. Cancel {} if the trade is done.",
        if plural { "entries" } else { "entry" },
        listed(&entries.iter().map(describe_entry).collect::<Vec<_>>()),
        if plural { "them" } else { "it" }
    );
    StopEditDecision::Allow(StopEditAllow {
        warning: Some(Warning {
            message,
            message_info: Some(MessageInfo::StopCloseWarning(EntriesParams {
                entries: entries.clone(),
            })),
            entries,
        }),
    })
}

fn bound_before(model: &TradeModel, unbounded: f64) -> f64 {
    if model.worlds_unpriced
        || !(model.override_stop_priced || model.override_stop_protects_nothing)
    {
        f64::NEG_INFINITY
    } else if model.venue_floor == f64::INFINITY {
        unbounded
    } else {
        math_min(model.venue_floor, model.committed_loss)
    }
}

fn stop_override(edit: &StopEdit, before: bool, price: f64) -> StopOverride {
    StopOverride {
        order_id: edit.order_id.clone(),
        price,
        native_size: if before {
            edit.from_native_size
        } else {
            edit.to_native_size
        },
    }
}

type StopDataGap = (StopEditRefusal, Option<Vec<UnknownBracketEntry>>);

fn data_gap(
    book: &Book,
    side: PositionSide,
    policy: &EnforcedPolicy,
    edit: &StopEdit,
) -> Result<(SidePosition, TradeModel), StopDataGap> {
    let gap = |reason| Err((reason, None));
    if !book.positions_loaded {
        return gap(StopEditRefusal::UnknownSize);
    }
    if !valid_price(book.reference_price) || !conversion_ready(&book.ctx) {
        return gap(StopEditRefusal::NoPrice);
    }
    if !costs_ready(&book.ctx, policy) {
        return gap(StopEditRefusal::InvalidFeeOrBuffer);
    }
    let Some(position) = side_position(book, side) else {
        return gap(StopEditRefusal::UnknownSize);
    };
    let before = model_trade(
        book,
        side,
        policy,
        &position,
        &ModelOptions {
            stop_override: Some(stop_override(edit, true, edit.from_price)),
            ..ModelOptions::default()
        },
    );
    if let Some(unknown) = before.unknown {
        Err((unknown.into(), before.unknown_bracket_entries))
    } else {
        Ok((position, before))
    }
}

fn memo_walks<'a>(
    walk: impl Fn(&[EntrySource]) -> TradeModel + 'a,
) -> impl Fn(&[EntrySource]) -> TradeModel + 'a {
    let cache: RefCell<Vec<(EntrySet, TradeModel)>> = RefCell::new(Vec::new());
    move |excluded| {
        if let Some((_, model)) = cache.borrow().iter().find(|(key, _)| {
            key.len() == excluded.len() && key.iter().all(|source| excluded.contains(source))
        }) {
            return model.clone();
        }
        let model = walk(excluded);
        cache.borrow_mut().push((excluded.to_vec(), model.clone()));
        model
    }
}

fn union(a: &[EntrySource], b: &[EntrySource]) -> EntrySet {
    let mut joined = a.to_vec();
    for source in b {
        if !joined.contains(source) {
            joined.push(source.clone());
        }
    }
    joined
}
fn sources(causes: &[Rc<BeyondCause>]) -> EntrySet {
    let mut out = Vec::new();
    for cause in causes {
        if !out.contains(&cause.source) {
            out.push(cause.source.clone());
        }
    }
    out
}
fn limit_of(book: &Book, edit: &StopEdit) -> Option<f64> {
    book.orders
        .iter()
        .find(|row| row.id == edit.order_id)
        .and_then(|row| row.extra.as_ref())
        .and_then(|extra| extra.conditional_order_price)
}

fn covering_stop_price(
    edit: &StopEdit,
    side: PositionSide,
    tick: f64,
    covered_at: &dyn Fn(f64) -> bool,
    book: &Book,
) -> Option<f64> {
    if !valid_price(Some(tick)) {
        return None;
    }
    let is_long = side == PositionSide::Long;
    let low = math_min(edit.from_price, edit.to_price);
    let high = math_max(edit.from_price, edit.to_price);
    let mut events = vec![low, high, book.reference_price.unwrap_or(f64::NAN)];
    for row in &book.orders {
        events.extend([
            row.price,
            row.stop_loss.unwrap_or(f64::NAN),
            row.extra
                .as_ref()
                .and_then(|extra| extra.conditional_order_price)
                .unwrap_or(f64::NAN),
        ]);
        if let Some(worst) = book.worst_fill_of.as_ref().and_then(|of| of(row)) {
            events.push(worst.price);
        }
        if let Some(Some(stop)) = book.bracket_stop_of.as_ref().and_then(|of| of(row)) {
            events.push(stop);
        }
        events.extend(
            book.known_stops_of
                .as_ref()
                .and_then(|of| of(row))
                .unwrap_or_default(),
        );
    }
    for entry in book.extra_entries.iter().flatten() {
        events.extend([
            entry.price,
            entry.trigger.unwrap_or(f64::NAN),
            entry.stop.flatten().unwrap_or(f64::NAN),
            entry.latest_rest.unwrap_or(f64::NAN),
            entry
                .worst_fill
                .as_ref()
                .map(|fill| fill.price)
                .unwrap_or(f64::NAN),
        ]);
        events.extend(entry.known_stops.iter().flatten().copied());
    }
    for record in [book.planned_stops.as_ref(), Some(&book.farthest_brackets)]
        .into_iter()
        .flatten()
    {
        events.extend([record.long, record.short].into_iter().flatten());
    }
    if let Some(limit) = limit_of(book, edit).filter(|limit| valid_price(Some(*limit)))
        && let AccountPolicy::Enforced(policy) = &book.policy
    {
        events
            .push(limit / (1.0 + if is_long { -1.0 } else { 1.0 } * policy.buffer_bps / 10_000.0));
    }
    let first = (low / tick + EPSILON).floor() + 1.0;
    let last = (high / tick - EPSILON).ceil() - 1.0;
    if first > last {
        return None;
    }
    let mut cuts = vec![first, last];
    for event in events {
        if !event.is_finite() || event < low || event > high {
            continue;
        }
        for k in [(event / tick).floor(), (event / tick).ceil()] {
            for at in [k - 1.0, k, k + 1.0] {
                if at >= first && at <= last && !cuts.contains(&at) {
                    cuts.push(at);
                }
            }
        }
    }
    cuts.sort_by(|a, b| super::js_comparator_order(if is_long { b - a } else { a - b }));
    let price_at = |k| round_to_nearest_multiple(k * tick, tick);
    for (i, near) in cuts.iter().copied().enumerate() {
        if covered_at(price_at(near)) {
            return Some(price_at(near));
        }
        let Some(far) = cuts.get(i + 1).copied() else {
            continue;
        };
        if (far - near).abs() <= 1.0 || !covered_at(price_at(far)) {
            continue;
        }
        let mut failed = near;
        let mut passed = far;
        while (failed - passed).abs() > 1.0 {
            let mid = ((failed + passed) / 2.0).floor();
            if covered_at(price_at(mid)) {
                passed = mid;
            } else {
                failed = mid;
            }
        }
        let price = price_at(passed);
        if covered_at(price) {
            return Some(price);
        }
    }
    None
}

fn exact_key(world: &ExactWorld, common: &[String]) -> String {
    let scopes: Vec<_> = world
        .scopes
        .iter()
        .map(|(entry, scope)| {
            let scope = match scope {
                ExactScope::PerOrder => serde_json::Value::String("perOrder".into()),
                ExactScope::Full {
                    replaces,
                    keeps_partials,
                } => {
                    let mut ids: Vec<_> = replaces
                        .iter()
                        .filter(|id| common.contains(id))
                        .cloned()
                        .collect();
                    ids.sort();
                    serde_json::json!([keeps_partials, ids])
                }
            };
            serde_json::json!([entry, scope])
        })
        .collect();
    serde_json::json!([
        world.kept,
        world.order,
        scopes,
        match world.drop {
            super::exact::ExactDrop::None => "none",
            super::exact::ExactDrop::Position => "position",
            super::exact::ExactDrop::All => "all",
        }
    ])
    .to_string()
}

/// TS `exactlyAdmits`. A bounded world past the max loss passes where each outcome after is matched by some outcome of
/// the same world before that loses at least as much over its own fills; different outcomes may match different ones.
fn exactly_admits(book: &Book, side: PositionSide, edit: &StopEdit, budget: &ExactBudget) -> bool {
    let AccountPolicy::Enforced(policy) = &book.policy else {
        return false;
    };
    if !book.positions_loaded
        || !valid_price(book.reference_price)
        || !conversion_ready(&book.ctx)
        || !costs_ready(&book.ctx, policy)
        || !valid_price(Some(edit.to_price))
        || !valid_price(Some(edit.from_price))
    {
        return false;
    }
    let Some(position) = side_position(book, side) else {
        return false;
    };
    let was = exact_venue_worlds(
        book,
        side,
        policy,
        &position,
        ExactOptions {
            stop_override: Some(&stop_override(edit, true, edit.from_price)),
            budget: Some(budget),
            closer_terms: same_size_closer(side, edit),
            ..ExactOptions::default()
        },
    );
    let now = exact_venue_worlds(
        book,
        side,
        policy,
        &position,
        ExactOptions {
            stop_override: Some(&stop_override(edit, false, edit.to_price)),
            budget: Some(budget),
            closer_terms: same_size_closer(side, edit),
            ..ExactOptions::default()
        },
    );
    let Some(now) = now else {
        return false;
    };
    let Some(was) = was else {
        return !now.worlds.is_empty()
            && now
                .worlds
                .iter()
                .all(|world| world.loss <= now.max_loss + LOSS_EPSILON);
    };
    let size = size_change(edit);
    let farther = if side == PositionSide::Long {
        edit.to_price < edit.from_price
    } else {
        edit.to_price > edit.from_price
    };
    let closer = if side == PositionSide::Long {
        edit.to_price > edit.from_price
    } else {
        edit.to_price < edit.from_price
    };
    let lowers = if size == SizeChange::Larger {
        !farther
    } else {
        size == SizeChange::Same && closer
    };
    let common: Vec<_> = was
        .sized
        .iter()
        .filter(|id| now.sized.contains(id))
        .cloned()
        .collect();
    let mut before: BTreeMap<String, Vec<&ExactWorld>> = BTreeMap::new();
    for world in &was.worlds {
        before
            .entry(exact_key(world, &common))
            .or_default()
            .push(world);
    }
    let max_loss = math_min(was.max_loss, now.max_loss);
    now.worlds.iter().all(|world| {
        let Some(paired) = before.get(&exact_key(world, &common)) else {
            return false;
        };
        if world.loss.is_finite() {
            if world.loss <= max_loss + LOSS_EPSILON {
                return true;
            }
            return paired.iter().all(|old| {
                old.loss == f64::INFINITY
                    || world.leaves.iter().all(|leaf| {
                        old.leaves.iter().any(|was| {
                            (was.fills.is_none() || was.fills == leaf.fills)
                                && affine_most(
                                    &leaf
                                        .total
                                        .iter()
                                        .zip(&was.total)
                                        .map(|(value, was)| value - was)
                                        .collect::<Vec<_>>(),
                                    leaf.fills.as_deref(),
                                ) <= LOSS_EPSILON
                        })
                    })
            });
        }
        lowers
            && !world.partial
            && paired.iter().all(|old| {
                old.loss == f64::INFINITY
                    && !old.partial
                    && world.stranded.iter().all(|(lot, size)| {
                        *size
                            <= old
                                .stranded
                                .iter()
                                .find(|(id, _)| id == lot)
                                .map(|(_, size)| *size)
                                .unwrap_or(0.0)
                                + EPSILON
                    })
            })
            && world.closed
                <= math_max(
                    max_loss,
                    paired
                        .iter()
                        .fold(f64::INFINITY, |loss, old| math_min(loss, old.closed)),
                ) + LOSS_EPSILON
    })
}

fn exact_farthest_stop(
    book: &Book,
    side: PositionSide,
    edit: &StopEdit,
    decision: &StopEditDecision,
) -> Option<f64> {
    if size_change(edit) != SizeChange::Same
        || !valid_price(Some(edit.from_price))
        || !valid_price(Some(edit.to_price))
    {
        return None;
    }
    if matches!(decision, StopEditDecision::Refuse(refuse) if refuse.reason == StopEditRefusal::BeyondLastStop)
    {
        return None;
    }
    let is_long = side == PositionSide::Long;
    if !(if is_long {
        edit.to_price < edit.from_price
    } else {
        edit.to_price > edit.from_price
    }) {
        return None;
    }
    let tick = book.ctx.market.precision.price;
    if !valid_price(Some(tick)) {
        return None;
    }
    let strict = match decision {
        StopEditDecision::Snap(snap) => snap.price,
        StopEditDecision::Refuse(refuse) => refuse.max_loss_price.unwrap_or(edit.from_price),
        _ => return None,
    };
    let price_at = |ticks| {
        round_to_nearest_multiple(
            strict + if is_long { -1.0 } else { 1.0 } * ticks * tick,
            tick,
        )
    };
    let budget = ExactBudget::fresh();
    // past a stop-limit's kept limit the stop protects nothing and the edit refuses, though the listing may admit it
    // there (TEAL-493)
    let limit = limit_of(book, edit).filter(|price| valid_price(Some(*price)));
    let past_limit = |price: f64| {
        limit.is_some_and(|limit| {
            if is_long {
                limit > price
            } else {
                limit < price
            }
        })
    };
    let mut lo = 0.0;
    let mut hi = ((edit.to_price - strict).abs() / tick - EPSILON).floor();
    while lo < hi && budget.steps.get() > 0 {
        let mid = ((lo + hi) / 2.0).ceil();
        if !past_limit(price_at(mid))
            && exactly_admits(
                book,
                side,
                &StopEdit {
                    to_price: price_at(mid),
                    ..edit.clone()
                },
                &budget,
            )
        {
            lo = mid;
        } else {
            hi = mid - 1.0;
        }
    }
    (lo > 0.0).then(|| price_at(lo))
}

fn exact_smallest_stop(
    book: &Book,
    side: PositionSide,
    edit: &StopEdit,
    decision: &StopEditDecision,
) -> Option<f64> {
    if size_change(edit) != SizeChange::Smaller {
        return None;
    }
    let Some(StopSize::Native(to)) = edit.to_native_size else {
        return None;
    };
    if !matches!(decision, StopEditDecision::Refuse(refuse) if refuse.reason != StopEditRefusal::BeyondLastStop)
    {
        return None;
    }
    let lot = book.lot_step.filter(|lot| valid_size(Some(*lot)))?;
    let position = side_position(book, side)?;
    let budget = ExactBudget::fresh();
    let size_of = |k| round_to_nearest_multiple(k * lot, lot);
    let admits = |k| {
        exactly_admits(
            book,
            side,
            &StopEdit {
                to_native_size: Some(StopSize::Native(size_of(k))),
                ..edit.clone()
            },
            &budget,
        )
    };
    let mut lo = math_max(0.0, (to / lot - 1e-9).ceil()) - 1.0;
    let mut hi = match edit.from_native_size {
        Some(StopSize::Native(from)) => (from / lot + 1e-9).floor() - 1.0,
        _ => math_max(
            math_max(lo + 1.0, (position.native_size / lot - 1e-9).ceil()),
            1.0,
        ),
    };
    if hi <= lo || !admits(hi) {
        if matches!(edit.from_native_size, Some(StopSize::Native(_))) {
            return None;
        }
        let mut found = false;
        for _ in 0..8 {
            if budget.steps.get() <= 0 || found {
                break;
            }
            hi *= 2.0;
            found = admits(hi);
        }
        if !found {
            return None;
        }
    }
    while hi - lo > 1.0 && budget.steps.get() > 0 {
        let mid = ((lo + hi) / 2.0).floor();
        if admits(mid) {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    Some(size_of(hi))
}

fn smallest_stop_size(
    book: &Book,
    side: PositionSide,
    policy: &EnforcedPolicy,
    position: &SidePosition,
    edit: &StopEdit,
    fits: &dyn Fn(&TradeModel) -> bool,
) -> Option<f64> {
    let lot = book.lot_step.filter(|lot| valid_size(Some(*lot)))?;
    let Some(StopSize::Native(to)) = edit.to_native_size else {
        return None;
    };
    let size_of = |k| round_to_nearest_multiple(k * lot, lot);
    let fits_at = |k| {
        fits(&model_trade(
            book,
            side,
            policy,
            position,
            &ModelOptions {
                stop_override: Some(StopOverride {
                    native_size: Some(StopSize::Native(size_of(k))),
                    ..stop_override(edit, false, edit.to_price)
                }),
                ..ModelOptions::default()
            },
        ))
    };
    let mut low = math_max(0.0, (to / lot - 1e-9).ceil());
    let mut high;
    if let Some(StopSize::Native(from)) = edit.from_native_size {
        high = (from / lot + 1e-9).floor();
        if high < low || !fits_at(high) {
            return None;
        }
    } else {
        high = math_max(
            math_max(low, (position.native_size / lot - 1e-9).ceil()),
            1.0,
        );
        for _ in 0..64 {
            if fits_at(high) {
                break;
            }
            high *= 2.0;
        }
        if !fits_at(high) {
            return None;
        }
    }
    if fits_at(low) {
        return Some(size_of(low));
    }
    while high - low > 1.0 {
        let mid = ((low + high) / 2.0).floor();
        if fits_at(mid) {
            high = mid;
        } else {
            low = mid;
        }
    }
    Some(size_of(high))
}

fn entry_fill_ranges(book: &Book, side: PositionSide) -> Option<Vec<(f64, f64)>> {
    let entry_side = entry_side_of(side);
    let mut terms = Vec::new();
    for row in &book.orders {
        if !is_working_opening_order(row, entry_side, book.leg_of.as_ref())
            || (book.native_remaining)(row) == 0.0
        {
            continue;
        }
        let triggered = !matches!(row.order_type, OrderType::Limit | OrderType::Market);
        let limit = if triggered {
            row.extra
                .as_ref()
                .and_then(|extra| extra.conditional_order_price)
        } else {
            None
        };
        let has_limit = valid_price(limit);
        terms.push((
            if has_limit { limit.unwrap() } else { row.price },
            row.order_type != OrderType::Limit && !has_limit,
            triggered.then_some(row.price),
            book.worst_fill_of.as_ref().and_then(|of| of(row)),
            None,
        ));
    }
    for entry in book.extra_entries.iter().flatten() {
        if entry.side == entry_side
            && !entry.close_only
            && !entry.filled
            && entry.native_size != 0.0
        {
            terms.push((
                entry.price,
                entry.market_filled,
                entry.trigger,
                entry.worst_fill.clone(),
                entry.latest_rest,
            ));
        }
    }
    let mut ranges = Vec::new();
    for (price, market, trigger, worst, latest) in terms {
        let mut places = Vec::new();
        if let Some(trigger) = trigger {
            if !valid_price(Some(trigger)) {
                return None;
            }
            places.push(trigger);
        }
        if valid_price(Some(price)) {
            if !market || trigger.is_some() {
                places.push(price);
            }
        } else if !market {
            return None;
        }
        if let Some(worst) = worst {
            if !valid_price(Some(worst.price)) {
                return None;
            }
            if !worst.market_filled {
                places.push(worst.price);
            }
        }
        if let Some(latest) = latest {
            if latest.is_nan() || (latest.is_finite() && latest <= 0.0) {
                return None;
            }
            if latest.is_finite() {
                places.push(latest);
            }
        }
        if !places.is_empty() {
            ranges.push((
                places.iter().copied().fold(f64::INFINITY, math_min),
                places.iter().copied().fold(f64::NEG_INFINITY, math_max),
            ));
        }
    }
    Some(ranges)
}

fn is_stop_closer(
    book: &Book,
    side: PositionSide,
    policy: &EnforcedPolicy,
    edit: &StopEdit,
) -> bool {
    let is_long = side == PositionSide::Long;
    if size_change(edit) != SizeChange::Same
        || !valid_price(Some(edit.from_price))
        || !valid_price(Some(edit.to_price))
        || !(if is_long {
            edit.to_price > edit.from_price
        } else {
            edit.to_price < edit.from_price
        })
    {
        return false;
    }
    let Some(stop) = book.orders.iter().find(|row| row.id == edit.order_id) else {
        return false;
    };
    if stop.side == entry_side_of(side)
        || matches!(stop.order_type, OrderType::Limit | OrderType::Market)
        || !WORKING_STOP.contains(&stop.status)
        || !(stop.reduce_only || stop.close == Some(true) || stop.amount == 0.0)
    {
        return false;
    }
    if let Some(limit) = limit_of(book, edit).filter(|limit| valid_price(Some(*limit))) {
        let Some(reference) = book
            .reference_price
            .filter(|reference| valid_price(Some(*reference)))
        else {
            return false;
        };
        if !(if is_long {
            edit.to_price < reference
        } else {
            edit.to_price > reference
        }) {
            return false;
        }
        let buffer = if policy.buffer_bps.is_finite() && policy.buffer_bps > 0.0 {
            policy.buffer_bps / 10_000.0
        } else {
            0.0
        };
        let exit = edit.to_price * if is_long { 1.0 - buffer } else { 1.0 + buffer };
        if if is_long {
            limit < exit || limit > edit.to_price
        } else {
            limit > exit || limit < edit.to_price
        } {
            return false;
        }
    }
    entry_fill_ranges(book, side).is_some_and(|ranges| {
        !ranges.iter().any(|(low, high)| {
            if is_long {
                *high > edit.from_price && *low <= edit.to_price
            } else {
                *low < edit.from_price && *high >= edit.to_price
            }
        })
    })
}

struct StopContext<'a> {
    book: &'a Book,
    side: PositionSide,
    policy: &'a EnforcedPolicy,
    position: &'a SidePosition,
    before: &'a TradeModel,
    edit: &'a StopEdit,
}
type PriceWalk<'a> = &'a dyn Fn(f64, &[EntrySource]) -> TradeModel;

struct Judged {
    rest: TradeModel,
    fresh: Vec<Rc<BeyondCause>>,
    strands: bool,
    fits: bool,
}

fn late_entries_text(entries: &[UnknownBracketEntry], nearest: Option<f64>) -> String {
    let resting: Vec<_> = entries
        .iter()
        .filter(|entry| !entry.filled)
        .map(describe_entry)
        .collect();
    let fills: Vec<_> = entries
        .iter()
        .filter(|entry| entry.filled)
        .map(describe_entry)
        .collect();
    let pronoun = |count| if count == 1 { "it" } else { "them" };
    let mut text = Vec::new();
    if !resting.is_empty() {
        text.push(format!("The resting {} {} would fill after this stop closes the trade, and only a farther stop closes {}. Cancel {} first.",if resting.len()==1 { "entry" } else { "entries" },listed(&resting),pronoun(resting.len()),pronoun(resting.len())));
    }
    if !fills.is_empty() {
        text.push(format!("The {} {}, not in the position yet, may open after this stop closes the trade. Retry when the position updates.",if fills.len()==1 { "fill" } else { "fills" },listed(&fills)));
    }
    if let Some(nearest) = nearest {
        text.push(format!(
            "The nearest stop within the max loss is {}.",
            js_number_string(nearest)
        ));
    }
    text.join(" ")
}

fn lowering_stop_edit(
    ctx: &StopContext<'_>,
    mode: AmendMode,
    walk_at: PriceWalk<'_>,
) -> StopEditDecision {
    let StopContext {
        book,
        side,
        policy,
        position,
        before,
        edit,
    } = *ctx;
    let larger = size_change(edit) == SizeChange::Larger;
    let walk_from = memo_walks(|excluded| {
        if excluded.is_empty() {
            before.clone()
        } else {
            model_trade(
                book,
                side,
                policy,
                position,
                &ModelOptions {
                    stop_override: Some(stop_override(edit, true, edit.from_price)),
                    exclude_entries: Some(excluded.to_vec()),
                    ..ModelOptions::default()
                },
            )
        }
    });
    let alone_was: Vec<_> = walk_alone(before, &walk_from, None).collect();
    let already = stranded_alone(&alone_was);
    let recorded = per_side(Some(&book.farthest_brackets), side);
    let may_carry = |cause: &BeyondCause| {
        let Some(recorded) = recorded.filter(|at| valid_price(Some(*at))) else {
            return false;
        };
        let (price, trigger) = match &cause.source {
            EntrySource::Order(row) => {
                let triggered = !matches!(row.order_type, OrderType::Limit | OrderType::Market);
                let limit = row
                    .extra
                    .as_ref()
                    .and_then(|extra| extra.conditional_order_price)
                    .filter(|price| valid_price(Some(*price)));
                (
                    if triggered {
                        limit.unwrap_or(row.price)
                    } else {
                        row.price
                    },
                    triggered.then_some(row.price),
                )
            }
            EntrySource::Entry(entry) => (entry.price, entry.trigger),
        };
        let past = |at| {
            if side == PositionSide::Long {
                recorded < at
            } else {
                recorded > at
            }
        };
        past(price) && trigger.is_none_or(past)
    };
    let unread: EntrySet = already
        .iter()
        .filter(|cause| {
            (cause.bracket_unread
                || (cause.stop != Some(None) && !valid_price(cause.stop.flatten())))
                && may_carry(cause)
        })
        .map(|cause| cause.source.clone())
        .collect();
    let stranded: EntrySet = already
        .iter()
        .filter(|cause| !unread.contains(&cause.source))
        .map(|cause| cause.source.clone())
        .collect();
    let carrying_cache = RefCell::new(Vec::<(f64, EntrySet, TradeModel)>::new());
    let rest_at = |price, excluded: &[EntrySource]| {
        if unread.is_empty() {
            return walk_at(price, excluded);
        }
        if let Some((_, _, model)) = carrying_cache.borrow().iter().find(|(at, key, _)| {
            *at == price
                && key.len() == excluded.len()
                && key.iter().all(|source| excluded.contains(source))
        }) {
            return model.clone();
        }
        let model = model_trade(
            book,
            side,
            policy,
            position,
            &ModelOptions {
                stop_override: Some(stop_override(edit, false, price)),
                exclude_entries: (!excluded.is_empty()).then(|| excluded.to_vec()),
                unread_brackets_at: Some(unread.clone()),
                ..ModelOptions::default()
            },
        );
        carrying_cache
            .borrow_mut()
            .push((price, excluded.to_vec(), model.clone()));
        model
    };
    let carried_from = memo_walks(|excluded| {
        model_trade(
            book,
            side,
            policy,
            position,
            &ModelOptions {
                stop_override: Some(stop_override(edit, true, edit.from_price)),
                exclude_entries: (!excluded.is_empty()).then(|| excluded.to_vec()),
                unread_brackets_at: Some(unread.clone()),
                ..ModelOptions::default()
            },
        )
    });
    let rest_from = |excluded: &[EntrySource]| {
        if unread.is_empty() {
            walk_from(excluded)
        } else {
            carried_from(excluded)
        }
    };
    let is_long = before.side == PositionSide::Long;
    let limit = limit_of(book, edit).filter(|limit| valid_price(Some(*limit)));
    let crosses_no_fill = |price, at: &TradeModel| {
        let exit = price
            * if is_long {
                1.0 - policy.buffer_bps / 10_000.0
            } else {
                1.0 + policy.buffer_bps / 10_000.0
            };
        size_change(edit) == SizeChange::Same
            && before.override_stop_priced
            && at.override_stop_priced
            && at.unknown.is_none()
            && !limit.is_some_and(|limit| if is_long { limit < exit } else { limit > exit })
            && !before.entry_fills.iter().flatten().any(|(own, latest)| {
                let low = math_min(*own, *latest);
                let high = math_max(*own, *latest);
                if is_long {
                    high > edit.from_price && low <= price
                } else {
                    low < edit.from_price && high >= price
                }
            })
    };
    let judge = |price, cancelled: &[EntrySource], fits_only| {
        let all = walk_at(price, cancelled);
        if crosses_no_fill(price, &all) {
            return Judged {
                rest: all,
                fresh: Vec::new(),
                strands: false,
                fits: true,
            };
        }
        let set_aside = union(&stranded, cancelled);
        let rest = rest_at(price, &set_aside);
        let rest_was = rest_from(&set_aside);
        let mut worlds = vec![(rest.clone(), rest_was)];
        if !unread.is_empty() {
            let absent = union(&set_aside, &unread);
            worlds.push((walk_at(price, &absent), walk_from(&absent)));
        }
        let known = all.unknown.is_none()
            && worlds
                .iter()
                .all(|(now, _)| now.unknown.is_none() && now.override_stop_priced);
        let within_loss = worlds.iter().all(|(now, was)| {
            if now.committed_loss.is_finite() {
                now.committed_loss
                    <= math_max(now.max_loss, bound_before(was, f64::INFINITY)) + LOSS_EPSILON
            } else {
                now.stop_state == StopState::Partially
                    && (was.stop_state == StopState::Partially
                        || (was.stop_state == StopState::None
                            && was.override_stop_protects_nothing))
                    && was.venue_floor == f64::INFINITY
                    && covers_every_entry(now)
                    && stopped_loss(now).is_finite()
                    && stopped_loss(was).is_finite()
                    && stopped_loss(now) <= math_max(now.max_loss, stopped_loss(was)) + LOSS_EPSILON
            }
        });
        let unnamed = worlds
            .iter()
            .any(|(now, was)| covers_every_entry(was) && !covers_every_entry(now));
        let refused = || Judged {
            rest: rest.clone(),
            fresh: Vec::new(),
            strands: true,
            fits: false,
        };
        if fits_only && (!known || !within_loss || unnamed) {
            return refused();
        }
        let was = walk_from(cancelled);
        let mut rest_fresh = Vec::<Rc<BeyondCause>>::new();
        if known {
            for (now, before) in &worlds {
                for cause in newly_beyond(before, now, &already, None, None, false) {
                    if !rest_fresh.iter().any(|other| other.source == cause.source) {
                        rest_fresh.push(cause);
                    }
                }
            }
        }
        if fits_only
            && (!rest_fresh.is_empty()
                || !newly_beyond(&was, &all, &already, None, None, false).is_empty())
        {
            return refused();
        }
        let keep = |cause: &BeyondCause| !cancelled.contains(&cause.source);
        let walk = |excluded: &[EntrySource]| walk_at(price, excluded);
        let mut fresh = if known {
            newly_beyond(
                &was,
                &all,
                &already,
                None,
                Some(AloneWalks {
                    was: &alone_was,
                    now: walk_alone(before, &walk, Some(&keep)),
                }),
                fits_only,
            )
        } else {
            Vec::new()
        };
        if known {
            fresh.extend(rest_fresh);
        }
        let strands = !known || !fresh.is_empty() || unnamed;
        Judged {
            rest,
            fresh,
            strands,
            fits: !strands && within_loss,
        }
    };
    let after = judge(edit.to_price, &[], false);
    if let Some(unknown) = after.rest.unknown {
        let reason = unknown.into();
        let entries = after.rest.unknown_bracket_entries.as_deref();
        return with_entries(
            refuse_edit(
                reason,
                risk_refusal(reason, entries),
                size_change(edit),
                true,
                false,
            ),
            entries,
        );
    }
    if after.fits {
        return allow();
    }
    let search_budget = ExactBudget::fresh();
    let nearest = covering_stop_price(
        edit,
        side,
        book.ctx.market.precision.price,
        &|price| {
            let at = walk_at(price, &[]);
            at.override_stop_priced
                && at.unknown.is_none()
                && (judge(price, &[], true).fits
                    || exactly_admits(
                        book,
                        side,
                        &StopEdit {
                            to_price: price,
                            ..edit.clone()
                        },
                        &search_budget,
                    ))
        },
        book,
    );
    if let Some(nearest) = nearest
        && mode == AmendMode::Snap
    {
        return snap(nearest, None);
    }
    let prefix = if larger {
        "Stop not made larger"
    } else {
        "Stop not moved"
    };
    if after.strands {
        let mut found = Vec::<Rc<BeyondCause>>::new();
        for _ in 0..8 {
            let cancelled = sources(&found);
            let at = judge(edit.to_price, &cancelled, false);
            if !at.strands {
                break;
            }
            let aside = union(&stranded, &cancelled);
            let mut fresh = at.fresh;
            fresh.extend(
                entries_to_clear(&|excluded| rest_at(edit.to_price, excluded), &aside)
                    .unwrap_or_default(),
            );
            if !unread.is_empty() {
                fresh.extend(
                    entries_to_clear(
                        &|excluded| walk_at(edit.to_price, excluded),
                        &union(&aside, &unread),
                    )
                    .unwrap_or_default(),
                );
            }
            let mut unique = Vec::<Rc<BeyondCause>>::new();
            for cause in fresh {
                if !cancelled.contains(&cause.source)
                    && !unique.iter().any(|other| other.source == cause.source)
                {
                    unique.push(cause);
                }
            }
            if unique.is_empty() {
                break;
            }
            found.extend(unique);
        }
        let clears = |cancelled: &[EntrySource]| !judge(edit.to_price, cancelled, false).strands;
        let named = if clears(&sources(&found)) {
            minimal_cancel(&found, &[], &clears)
        } else {
            found
        };
        let entries: Vec<_> = named.iter().map(|cause| (*cause.named).clone()).collect();
        let cancel = !named.is_empty() && judge(edit.to_price, &sources(&named), true).fits;
        let suffix = if cancel || nearest.is_some() {
            String::new()
        } else {
            format!(" {PAST_MARKET_TEXT}")
        };
        return refusal(
            StopEditRefusal::BeyondLastStop,
            None,
            MessageInfo::StopEntriesStranded(StopEntriesStrandedParams {
                action: if larger {
                    StopAction::MakeLarger
                } else {
                    StopAction::Move
                },
                entries: Some(entries.clone()),
                covering: nearest,
                cancel,
                past_market: !cancel && nearest.is_none(),
            }),
            format!(
                "{prefix}. {}{suffix}",
                stranded_entries_text(Some(&entries), nearest, cancel)
            ),
            Some(entries),
        );
    }
    let fits_without = |cancelled: &[EntrySource]| judge(edit.to_price, cancelled, true).fits;
    let others: Vec<_> = after
        .rest
        .resting
        .iter()
        .flatten()
        .filter(|cause| !stranded.contains(&cause.source) && may_rest(book, cause))
        .cloned()
        .collect();
    let late: Vec<_> = if fits_without(&sources(&others)) {
        minimal_cancel(&others, &[], &fits_without)
            .iter()
            .map(|cause| (*cause.named).clone())
            .collect()
    } else {
        Vec::new()
    };
    let text = if !late.is_empty() || nearest.is_some() {
        late_entries_text(&late, nearest)
    } else {
        PAST_MARKET_TEXT.to_string()
    };
    refusal(
        StopEditRefusal::ExceedsMaxLoss,
        nearest,
        MessageInfo::StopLoweringExceedsMaxLoss(StopLoweringExceedsMaxLossParams {
            action: if larger {
                LoweringAction::MakeLarger
            } else {
                LoweringAction::Move
            },
            entries: late.clone(),
            nearest,
        }),
        format!("{prefix}: that price risks more than the max loss. {text}"),
        Some(late),
    )
}

fn modelled(book: &Book, side: PositionSide, edit: &StopEdit, mode: AmendMode) -> StopEditDecision {
    let AccountPolicy::Enforced(policy) = &book.policy else {
        return allow();
    };
    if not_enforced_market(&book.ctx.market) {
        return allow();
    }
    let (from, to) = (edit.from_price, edit.to_price);
    if !valid_price(Some(to)) {
        return refusal(
            StopEditRefusal::NoPrice,
            None,
            MessageInfo::StopNewPriceUnreadable(EmptyParams {}),
            "Stop not moved: the new stop price cannot be read.",
            None,
        );
    }
    let change = size_change(edit);
    if change == SizeChange::Unknown {
        return refusal(
            StopEditRefusal::UnknownSize,
            None,
            MessageInfo::StopSizeUnreadable(EmptyParams {}),
            "Stop not resized: its size cannot be read. A larger stop, or moving it closer, still works.",
            None,
        );
    }
    if change == SizeChange::Larger
        && edit.to_native_size != Some(StopSize::Whole)
        && edit.reduce_only != Some(true)
    {
        return refusal(
            StopEditRefusal::NotReduceOnly,
            None,
            MessageInfo::StopLargerNotReduceOnly(EmptyParams {}),
            "Stop not made larger: it is not reduce-only, so the extra size could open a position. Moving it closer still works.",
            None,
        );
    }
    let is_long = side == PositionSide::Long;
    let limit = limit_of(book, edit).filter(|price| valid_price(Some(*price)));
    let rests_past_market = limit
        .zip(book.reference_price.filter(|at| valid_price(Some(*at))))
        .is_some_and(|(limit, reference)| {
            if is_long {
                limit > reference
            } else {
                limit < reference
            }
        });
    let at_market = book
        .reference_price
        .filter(|at| valid_price(Some(*at)))
        .is_some_and(|reference| {
            if is_long {
                to >= reference
            } else {
                to <= reference
            }
        });
    if change != SizeChange::Smaller && !rests_past_market && at_market {
        return close_by_stop(book, side);
    }
    if !valid_price(Some(from)) {
        return refusal(
            StopEditRefusal::NoPrice,
            None,
            MessageInfo::StopCurrentPriceUnreadable(EmptyParams {}),
            "Stop not moved: the stop's current price cannot be read.",
            None,
        );
    }
    let farther = if is_long { to < from } else { to > from };
    let closer = if is_long { to > from } else { to < from };
    let lowers = if change == SizeChange::Larger {
        !farther
    } else {
        change == SizeChange::Same && closer
    };
    // The edit keeps the limit (TEAL-493). A stop-limit on the wrong side of it at both triggers protects nothing before
    // or after, in every venue world as in the walk, so the edit changes no risk. A stop past the market fires there,
    // where a limit beyond it is wrong-side.
    let wrong_side_at = |trigger: f64| {
        rests_past_market
            || limit.is_some_and(|limit| {
                if is_long {
                    limit > trigger
                } else {
                    limit < trigger
                }
            })
    };
    if lowers && wrong_side_at(from) && wrong_side_at(to) {
        return allow();
    }
    let entries_on_side = has_working_entries(book, side);
    if lowers && !entries_on_side && limit.is_none() {
        return allow();
    }
    let limit_only = lowers && !entries_on_side;
    let refuse = |reason, why| refuse_edit(reason, why, change, lowers, !entries_on_side);
    if change == SizeChange::Smaller && at_market {
        return refusal(
            StopEditRefusal::PastMarket,
            None,
            MessageInfo::StopSmallerPastMarket(EmptyParams {}),
            "Stop not made smaller: past the market it fires at once, and what it would leave unstopped cannot be measured. Keep its size there, or make it smaller on the loss side of the market.",
            None,
        );
    }
    let (position, before) = match data_gap(book, side, policy, edit) {
        Ok(gap) => gap,
        Err((reason, entries)) => {
            if limit_only {
                return allow();
            }
            return with_entries(
                refuse(reason, risk_refusal(reason, entries.as_deref())),
                entries.as_deref(),
            );
        }
    };
    let listed_before = || {
        listed_committed_loss(
            book,
            side,
            policy,
            &position,
            &before,
            Some(&stop_override(edit, true, from)),
        )
    };
    let cache = RefCell::new(Vec::<(f64, EntrySet, TradeModel)>::new());
    let walk_at = |price, excluded: &[EntrySource]| {
        if let Some((_, _, model)) = cache.borrow().iter().find(|(at, key, _)| {
            *at == price
                && key.len() == excluded.len()
                && key.iter().all(|source| excluded.contains(source))
        }) {
            return model.clone();
        }
        let model = model_trade(
            book,
            side,
            policy,
            &position,
            &ModelOptions {
                stop_override: Some(stop_override(edit, false, price)),
                exclude_entries: (!excluded.is_empty()).then(|| excluded.to_vec()),
                ..ModelOptions::default()
            },
        );
        cache
            .borrow_mut()
            .push((price, excluded.to_vec(), model.clone()));
        model
    };
    let after = walk_at(to, &[]);
    if limit_only && (!after.override_stop_priced || after.unknown.is_some()) {
        return allow();
    }
    if !after.override_stop_priced {
        if rests_past_market {
            let limit = limit.unwrap();
            return refusal(
                StopEditRefusal::StopNotFound,
                None,
                MessageInfo::StopLimitPastMarket(LimitParams { limit }),
                format!(
                    "Stop not moved. Its limit at {} is past the market: fired, it would rest unfilled and close nothing.",
                    js_number_string(limit)
                ),
                None,
            );
        }
        if !lowers
            && let Some(limit) =
                limit.filter(|limit| if is_long { *limit > to } else { *limit < to })
        {
            let strict = max_loss_stop_price(book, side, &edit.order_id, edit.to_native_size);
            let strict_passes = strict.is_some_and(|strict| {
                farther
                    && (if is_long {
                        strict < from
                    } else {
                        strict > from
                    })
                    && matches!(
                        with_fallback(
                            book,
                            side,
                            &StopEdit {
                                to_price: strict,
                                ..edit.clone()
                            },
                            AmendMode::Refuse
                        ),
                        StopEditDecision::Allow(_)
                    )
            });
            let fitting = if strict_passes {
                strict
            } else if !farther || !(if is_long { limit < from } else { limit > from }) {
                None
            } else if matches!(
                with_fallback(
                    book,
                    side,
                    &StopEdit {
                        to_price: limit,
                        ..edit.clone()
                    },
                    AmendMode::Refuse
                ),
                StopEditDecision::Allow(_)
            ) {
                Some(limit)
            } else {
                exact_farthest_stop(
                    book,
                    side,
                    &StopEdit {
                        to_price: limit,
                        ..edit.clone()
                    },
                    &StopEditDecision::Refuse(StopEditRefuse {
                        reason: StopEditRefusal::ExceedsMaxLoss,
                        max_loss_price: None,
                        message: String::new(),
                        warning: None,
                        message_info: None,
                        unknown_bracket_entries: None,
                    }),
                )
            };
            if let Some(fitting) = fitting {
                if mode == AmendMode::Snap {
                    return snap(fitting, None);
                }
                return refusal(
                    StopEditRefusal::StopNotFound,
                    Some(fitting),
                    MessageInfo::StopLimitExceeded(StopLimitExceededParams {
                        limit,
                        farthest: fitting,
                    }),
                    format!(
                        "Stop not moved farther: past its limit at {} it would never fill. The farthest stop within the max loss is {}.",
                        js_number_string(limit),
                        js_number_string(fitting)
                    ),
                    None,
                );
            }
            return refuse(
                StopEditRefusal::StopNotFound,
                risk_message(
                    MessageInfo::StopPastLimit(LimitParams { limit }),
                    format!(
                        "Past its limit at {} it would never fill.",
                        js_number_string(limit)
                    ),
                ),
            );
        }
        return refuse(
            StopEditRefusal::StopNotFound,
            risk_message(
                MessageInfo::StopMissing(EmptyParams {}),
                STOP_NOT_FOUND_TEXT.to_string(),
            ),
        );
    }
    if let Some(unknown) = after.unknown
        && change != SizeChange::Smaller
    {
        let entries = after.unknown_bracket_entries.as_deref();
        let reason = unknown.into();
        return with_entries(refuse(reason, risk_refusal(reason, entries)), entries);
    }
    if lowers {
        return lowering_stop_edit(
            &StopContext {
                book,
                side,
                policy,
                position: &position,
                before: &before,
                edit,
            },
            mode,
            &walk_at,
        );
    }
    if change != SizeChange::Smaller && !covers_every_entry(&after) {
        let causes = entries_to_clear(&|excluded| walk_at(to, excluded), &[]);
        let entries = causes.as_ref().map(|causes| {
            causes
                .iter()
                .map(|cause| (*cause.named).clone())
                .collect::<Vec<_>>()
        });
        let cancel = causes.as_ref().is_some_and(|causes| {
            !causes.is_empty()
                && causes.iter().all(|cause| !cause.named.filled)
                && matches!(
                    with_fallback(
                        &without_entries(book, causes),
                        side,
                        edit,
                        AmendMode::Refuse
                    ),
                    StopEditDecision::Allow(_)
                )
        });
        return refusal(
            StopEditRefusal::BeyondLastStop,
            None,
            MessageInfo::StopEntriesStranded(StopEntriesStrandedParams {
                action: StopAction::MoveFarther,
                entries: entries.clone(),
                covering: None,
                cancel,
                past_market: false,
            }),
            format!(
                "Stop not moved farther. {}",
                stranded_entries_text(entries.as_deref(), None, cancel)
            ),
            entries,
        );
    }
    if change == SizeChange::Smaller {
        let bound = if before.override_stop_priced {
            bound_before(&before, f64::NEG_INFINITY)
        } else {
            f64::NEG_INFINITY
        };
        let fits = |model: &TradeModel| {
            model.unknown.is_none()
                && model.override_stop_priced
                && model.committed_loss <= math_max(model.max_loss, bound) + LOSS_EPSILON
        };
        if fits(&after) {
            return allow();
        }
        if !matches!(
            before
                .committed_loss
                .partial_cmp(&(before.max_loss + LOSS_EPSILON)),
            Some(std::cmp::Ordering::Less | std::cmp::Ordering::Equal)
        ) && listed_before() > before.max_loss + LOSS_EPSILON
        {
            return refuse(
                StopEditRefusal::OverRisked,
                risk_refusal(StopEditRefusal::OverRisked, None),
            );
        }
        let size = smallest_stop_size(book, side, policy, &position, edit, &fits);
        if let Some(size) = size
            && mode == AmendMode::Snap
        {
            return snap(to, Some(size));
        }
        let message=size.map(|size| format!("Stop not made smaller: that size risks more than the max loss. The smallest stop within it is {}.",js_number_string(size))).unwrap_or_else(|| "Stop not made smaller: that size risks more than the max loss.".into());
        return refusal(
            StopEditRefusal::ExceedsMaxLoss,
            None,
            MessageInfo::StopSizeExceedsMaxLoss(SmallestParams { smallest: size }),
            message,
            None,
        );
    }
    let before_loss = stopped_loss(&before);
    let surely_unbounded = before.venue_floor == f64::INFINITY && !before.worlds_unpriced;
    let left_unbounded = surely_unbounded && !after.committed_loss.is_finite();
    let bound = bound_before(
        &before,
        if before_loss.is_finite() {
            before_loss
        } else {
            f64::NEG_INFINITY
        },
    );
    // a waiting entry's own stop is in no slice of the stopped part, so moved farther there it always adds loss (TEAL-1404)
    let adds_unseen = farther
        && left_unbounded
        && book
            .orders
            .iter()
            .any(|order| order.id == edit.order_id && is_waiting_entry_leg(order, &book.orders));
    if !adds_unseen
        && (surely_unbounded || after.committed_loss.is_finite())
        && stopped_loss(&after).is_finite()
        && stopped_loss(&after)
            <= (if left_unbounded {
                bound
            } else {
                math_max(after.max_loss, bound)
            }) + LOSS_EPSILON
    {
        return allow();
    }
    if left_unbounded
        || (before_loss > before.max_loss + LOSS_EPSILON
            && listed_before() > before.max_loss + LOSS_EPSILON)
    {
        return refuse(
            StopEditRefusal::OverRisked,
            risk_refusal(StopEditRefusal::OverRisked, None),
        );
    }
    let fitting =
        max_loss_stop_price(book, side, &edit.order_id, edit.to_native_size).filter(|fitting| {
            // never past a stop-limit's kept limit, where it protects nothing and the edit refuses (TEAL-493)
            let at = walk_at(*fitting, &[]);
            at.override_stop_priced && covers_every_entry(&at) && at.committed_loss.is_finite()
        });
    if let Some(fitting) = fitting
        && mode == AmendMode::Snap
    {
        return snap(fitting, None);
    }
    price_refusal(fitting)
}

fn price_refusal(fitting: Option<f64>) -> StopEditDecision {
    let message = match fitting {
        Some(price) => format!(
            "Stop not moved: that price risks more than the max loss. The farthest stop within it is {}.",
            js_number_string(price)
        ),
        None => "Stop not moved: that price risks more than the max loss.".into(),
    };
    refusal(
        StopEditRefusal::ExceedsMaxLoss,
        fitting,
        MessageInfo::StopPriceExceedsMaxLoss(FarthestParams { farthest: fitting }),
        message,
        None,
    )
}
fn size_refusal(smallest: f64) -> StopEditDecision {
    refusal(
        StopEditRefusal::ExceedsMaxLoss,
        None,
        MessageInfo::StopSizeExceedsMaxLoss(SmallestParams {
            smallest: Some(smallest),
        }),
        format!(
            "Stop not made smaller: that size risks more than the max loss. The smallest stop within it is {}.",
            js_number_string(smallest)
        ),
        None,
    )
}
fn with_fallback(
    book: &Book,
    side: PositionSide,
    edit: &StopEdit,
    mode: AmendMode,
) -> StopEditDecision {
    let decision = modelled(book, side, edit, mode);
    if matches!(&decision, StopEditDecision::Snap(_))
        || matches!(&decision,StopEditDecision::Refuse(refuse) if matches!(refuse.reason,StopEditRefusal::BeyondLastStop|StopEditRefusal::ExceedsMaxLoss|StopEditRefusal::OverRisked))
    {
        if exactly_admits(book, side, edit, &ExactBudget::fresh()) {
            return allow();
        }
        let already_smallest = matches!(&decision,StopEditDecision::Refuse(refuse) if matches!(&refuse.message_info,Some(MessageInfo::StopSizeExceedsMaxLoss(params)) if params.smallest.is_some()));
        if !already_smallest
            && let Some(smallest) = exact_smallest_stop(book, side, edit, &decision)
        {
            return if mode == AmendMode::Snap {
                snap(edit.to_price, Some(smallest))
            } else {
                size_refusal(smallest)
            };
        }
        if let Some(farthest) = exact_farthest_stop(book, side, edit, &decision) {
            return if mode == AmendMode::Snap {
                snap(farthest, None)
            } else {
                price_refusal(Some(farthest))
            };
        }
    }
    if matches!(&decision,StopEditDecision::Refuse(refuse) if matches!(refuse.reason,StopEditRefusal::UnknownSize|StopEditRefusal::NoPrice|StopEditRefusal::InvalidFeeOrBuffer|StopEditRefusal::UnknownBracket|StopEditRefusal::PastMarket))
        && let AccountPolicy::Enforced(policy) = &book.policy
        && is_stop_closer(book, side, policy, edit)
    {
        return allow();
    }
    if matches!(&decision, StopEditDecision::Refuse(refuse) if refuse.reason == StopEditRefusal::PastMarket)
        && same_size_closer(side, edit)
        && exactly_admits(book, side, edit, &ExactBudget::fresh())
    {
        return allow();
    }
    decision
}

/// TS: namingStranded. A smaller stop refused over the loss names the entries it newly strands, where
/// cancelling them lets it through (TEAL-1089). Only the words change.
fn naming_stranded(
    book: &Book,
    side: PositionSide,
    edit: &StopEdit,
    decision: StopEditDecision,
) -> StopEditDecision {
    let AccountPolicy::Enforced(policy) = &book.policy else {
        return decision;
    };
    let over_loss = matches!(&decision, StopEditDecision::Refuse(refuse)
        if matches!(refuse.reason, StopEditRefusal::ExceedsMaxLoss | StopEditRefusal::OverRisked));
    if !over_loss || size_change(edit) != SizeChange::Smaller {
        return decision;
    }
    let Some(position) = side_position(book, side) else {
        return decision;
    };
    let stranded_at = |old: bool, price: f64| -> Vec<Rc<BeyondCause>> {
        let walk = |excluded: &[EntrySource]| {
            model_trade(
                book,
                side,
                policy,
                &position,
                &ModelOptions {
                    stop_override: Some(stop_override(edit, old, price)),
                    exclude_entries: (!excluded.is_empty()).then(|| excluded.to_vec()),
                    ..ModelOptions::default()
                },
            )
        };
        // the whole-position view may over-read an entry as beyond: one only it finds is not named
        let beyond = |model: &TradeModel| -> Vec<Rc<BeyondCause>> {
            let mut causes = model.beyond_causes.clone().unwrap_or_default();
            causes.retain(|cause| {
                model.beyond_by_view.iter().flatten().any(|(view, found)| {
                    !view.ends_with("wholePosition") && found_beyond(Some(found), cause)
                })
            });
            causes
        };
        let all = walk(&[]);
        let mut causes = beyond(&all);
        causes.extend(
            walk_alone(&all, &walk, None)
                .filter(|alone| found_beyond(Some(&beyond(&alone.model)), &alone.cause))
                .map(|alone| alone.cause),
        );
        causes
    };
    let mut after = stranded_at(false, edit.to_price);
    after.retain(|cause| may_rest(book, cause));
    if after.is_empty() {
        return decision;
    }
    let before = stranded_at(true, edit.from_price);
    let mut stranded = Vec::<Rc<BeyondCause>>::new();
    for cause in after {
        if !found_beyond(Some(&before), &cause) && !found_beyond(Some(&stranded), &cause) {
            stranded.push(cause);
        }
    }
    let clears = |cancelled: &[EntrySource]| {
        let causes: Vec<_> = stranded
            .iter()
            .filter(|cause| cancelled.contains(&cause.source))
            .cloned()
            .collect();
        let without = without_entries(book, &causes);
        matches!(
            with_fallback(&without, side, edit, AmendMode::Refuse),
            StopEditDecision::Allow(_)
        )
    };
    if stranded.is_empty() || !clears(&sources(&stranded)) {
        return decision;
    }
    let entries: Vec<_> = minimal_cancel(&stranded, &[], &clears)
        .iter()
        .map(|cause| (*cause.named).clone())
        .collect();
    refusal(
        StopEditRefusal::BeyondLastStop,
        None,
        MessageInfo::StopEntriesStranded(StopEntriesStrandedParams {
            action: StopAction::MakeSmaller,
            entries: Some(entries.clone()),
            covering: None,
            cancel: true,
            past_market: false,
        }),
        format!(
            "Stop not made smaller. {}",
            stranded_entries_text(Some(&entries), None, true)
        ),
        Some(entries),
    )
}

fn same_size_closer(side: PositionSide, edit: &StopEdit) -> bool {
    size_change(edit) == SizeChange::Same
        && if side == PositionSide::Long {
            edit.to_price > edit.from_price
        } else {
            edit.to_price < edit.from_price
        }
}

/// TS: entryStopEdit. An edit of a waiting entry's own stop, which closes what that entry fills and no more: refused
/// where it would close less of it than before, allowed where price and cover stay, and else judged by its price alone.
fn entry_stop_edit(
    book: &Book,
    side: PositionSide,
    edit: &StopEdit,
) -> Result<StopEdit, Box<StopEditDecision>> {
    let as_asked = || Ok(edit.clone());
    if !matches!(&book.policy, AccountPolicy::Enforced(_)) || not_enforced_market(&book.ctx.market)
    {
        return as_asked();
    }
    let stops = waiting_entry_stops(book);
    let Some(entry) = stops
        .iter()
        .find(|row| row.id == edit.order_id)
        .and_then(|stop| entry_of_stop(book, entry_side_of(side), stop))
    else {
        return as_asked();
    };
    let change = size_change(edit);
    if !valid_price(Some(edit.to_price))
        || change == SizeChange::Unknown
        || (change == SizeChange::Larger
            && edit.to_native_size != Some(StopSize::Whole)
            && edit.reduce_only != Some(true))
    {
        return as_asked();
    }
    if change == SizeChange::Smaller
        && let Some(StopSize::Native(to)) = edit.to_native_size
    {
        let from = match edit.from_native_size {
            Some(StopSize::Native(from)) => from,
            _ => f64::INFINITY,
        };
        let covered = math_min((book.native_remaining)(entry), from);
        if covered.is_nan() || to < covered - EPSILON {
            return Err(Box::new(refusal(
                StopEditRefusal::StopCoversLess,
                None,
                MessageInfo::StopSizeExceedsMaxLoss(SmallestParams {
                    smallest: Some(covered),
                }),
                format!(
                    "Stop not made smaller: that size risks more than the max loss. The smallest stop within it is {}.",
                    js_number_string(covered)
                ),
                None,
            )));
        }
    }
    if edit.to_price == edit.from_price {
        return Err(Box::new(allow()));
    }
    Ok(StopEdit {
        from_native_size: edit.to_native_size,
        ..edit.clone()
    })
}

/// Judge a stop edit from its captured old and new terms, and append the same warning as the budget.
pub fn decide_stop_edit(
    book: &Book,
    side: PositionSide,
    edit: &StopEdit,
    mode: AmendMode,
) -> StopEditDecision {
    let edit = &match entry_stop_edit(book, side, edit) {
        Ok(edit) => edit,
        Err(decision) => return *decision,
    };
    let mut decision = naming_stranded(book, side, edit, with_fallback(book, side, edit, mode));
    let AccountPolicy::Enforced(policy) = &book.policy else {
        return decision;
    };
    if not_enforced_market(&book.ctx.market)
        || !book.positions_loaded
        || !valid_price(book.reference_price)
        || !conversion_ready(&book.ctx)
        || !costs_ready(&book.ctx, policy)
    {
        return decision;
    }
    let Some(position) = side_position(book, side) else {
        return decision;
    };
    let (price, native_size) = match &decision {
        StopEditDecision::Refuse(_) => (edit.from_price, edit.from_native_size),
        StopEditDecision::Snap(snap) => (
            snap.price,
            snap.native_size
                .map(StopSize::Native)
                .or(edit.to_native_size),
        ),
        StopEditDecision::Allow(_) => (edit.to_price, edit.to_native_size),
    };
    let stop = StopOverride {
        order_id: edit.order_id.clone(),
        price,
        native_size,
    };
    let model = model_trade(
        book,
        side,
        policy,
        &position,
        &ModelOptions {
            stop_override: Some(stop.clone()),
            ..ModelOptions::default()
        },
    );
    if model.unknown.is_none()
        && !model.committed_loss.is_finite()
        && matches!(decision, StopEditDecision::Allow(_))
        && same_size_closer(side, edit)
        && exact_closer_committed_loss(book, side, policy, &position, Some(&stop)).is_some()
    {
        return decision;
    }
    if model.unknown.is_none()
        && listed_committed_loss(book, side, policy, &position, &model, Some(&stop)).is_finite()
    {
        return decision;
    }
    let Some(warning) = unbounded_trade_warning(&model, book, side, false, None) else {
        return decision;
    };
    match &mut decision {
        StopEditDecision::Refuse(refuse) => {
            refuse.message = format!("{} {}", refuse.message, warning.message);
            refuse.message_info = Some(MessageInfo::StopEditUnbounded(StopEditUnboundedParams {
                refusal: refuse.message_info.take().map(Box::new),
                entries: warning.entries.clone(),
                auto_stop: book.auto_stop_loss.then_some(Literal),
            }));
            refuse.warning = Some(warning);
        }
        StopEditDecision::Allow(allow) => {
            merge_warning(&mut allow.warning, warning, book.auto_stop_loss)
        }
        StopEditDecision::Snap(snap) => {
            merge_warning(&mut snap.warning, warning, book.auto_stop_loss)
        }
    }
    decision
}

fn merge_warning(current: &mut Option<Warning>, warning: Warning, auto_stop_loss: bool) {
    let Some(prior) = current.take() else {
        *current = Some(warning);
        return;
    };
    let mut entries = prior.entries.clone();
    entries.extend(
        warning
            .entries
            .iter()
            .filter(|entry| {
                !prior.entries.iter().any(|old| {
                    old.order_id == entry.order_id
                        && old.side == entry.side
                        && old.price == entry.price
                        && old.native_size == entry.native_size
                        && old.filled == entry.filled
                })
            })
            .cloned(),
    );
    *current = Some(Warning {
        message: format!("{} {}", prior.message, warning.message),
        message_info: Some(MessageInfo::UnboundedTrade(UnboundedTradeParams {
            entries: warning.entries,
            preceding: prior.message_info.map(Box::new),
            cancellable: None,
            auto_stop: auto_stop_loss.then_some(Literal),
        })),
        entries,
    });
}
