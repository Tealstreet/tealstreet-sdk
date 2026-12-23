//! TS: enforcedRisk.ts after `autoStopOpening` that the opening path still reaches: the cancel
//! helpers (`cancellableEntries` … `sameEntry`), the stranded-entry walks, and the entry-stop amend
//! gate, which `checkedEntryStopAdd` and `entryStopAdvice` run before advice names an add.

use std::rc::Rc;

use safe_cex_num::js_number_string;

use super::{BeyondCause, EntrySet, EntrySource, TradeModel};
use crate::messages::Message;
use crate::types::{
    Book, Candidate, EntryStopAmend, PositionSide, StopEditDecision, StopEditRefusal,
    UnknownBracketEntry, WorkingEntry,
};

use super::budget::{first_tick_past, listed_committed_loss};
use super::decide::{
    decide_with_bracket_only, fill_price_of, not_enforced_market, per_side, refusal_message,
    stop_tick_past_fill,
};
use super::exposure::{
    conversion_ready, costs_ready, covers_every_entry, entry_side_of, farther_of,
    is_working_opening_order, model_trade, side_position, valid_or_undefined, valid_price,
};
use super::{LOSS_EPSILON, ModelOptions, SidePosition};
use crate::messages::{
    CheckedAdviceParams, EmptyParams, EntriesParams, EntryStopAction, EntryStopRefusedParams,
    MessageInfo, risk_message,
};
use crate::settings::AccountPolicy;
use crate::types::{
    Decision, EntryStopReplacementScope, GateMode, Order, Refusal, StopEditAllow, StopEditRefuse,
};

pub(crate) const STOP_CLOSER_STILL_WORKS: &str = "Moving it closer still works.";

/// Entries past which a cancel list is not trimmed.
pub(crate) const MAX_TRIMMED_CANCELS: usize = 12;

/// TS: AloneWalk. A working entry the model holds, walked with every other entry cancelled.
#[derive(Clone, Debug)]
pub(crate) struct AloneWalk {
    pub(crate) cause: Rc<BeyondCause>,
    pub(crate) model: TradeModel,
}

/// `newlyBeyond`'s `alone`: `now` is lazy, as TS's iterable is, so a caller stopping early walks no more.
pub(crate) struct AloneWalks<'a> {
    pub(crate) was: &'a [AloneWalk],
    pub(crate) now: Box<dyn Iterator<Item = AloneWalk> + 'a>,
}

/// Whether two causes are the same entry (`newlyBeyond`'s `same`).
pub(crate) type SameCause<'a> = &'a dyn Fn(&BeyondCause, &BeyondCause) -> bool;

/// A walk of the trade with these entries cancelled (`(excluded) => TradeModel`).
pub(crate) type ExcludedWalk<'a> = &'a dyn Fn(&[EntrySource]) -> TradeModel;

/// TS: withEntries.
pub(crate) fn with_entries(
    decision: StopEditDecision,
    entries: Option<&[UnknownBracketEntry]>,
) -> StopEditDecision {
    match (decision, entries) {
        (StopEditDecision::Refuse(refuse), Some(entries))
            if refuse.reason == StopEditRefusal::UnknownBracket && !entries.is_empty() =>
        {
            StopEditDecision::Refuse(StopEditRefuse {
                unknown_bracket_entries: Some(entries.to_vec()),
                ..refuse
            })
        }
        (decision, _) => decision,
    }
}

/// TS: cancellableEntries. Every entry the trader can cancel on the side, once each.
pub(crate) fn cancellable_entries(book: &Book, side: PositionSide) -> Vec<UnknownBracketEntry> {
    use crate::types::{OrderStatus, OrderType};
    let entry_side = super::exposure::entry_side_of(side);
    let named_at = |order_id: Option<String>, side, price, native_size| UnknownBracketEntry {
        order_id,
        side,
        price,
        native_size,
        filled: false,
        add_stop_at: None,
        pending: false,
        cancelling: false,
    };
    let mut named: Vec<UnknownBracketEntry> = Vec::new();
    let mut cancelling: Vec<&str> = Vec::new();
    for order in &book.orders {
        if !super::exposure::is_working_opening_order(order, entry_side, book.leg_of.as_ref())
            || order.order_type == OrderType::Market
        {
            continue;
        }
        // a cancel already in flight needs no asking, for its row or its reservation
        if order.status == OrderStatus::Canceling {
            cancelling.push(&order.id);
            continue;
        }
        let native_size = (book.native_remaining)(order);
        if native_size != 0.0 {
            named.push(named_at(
                Some(order.id.clone()),
                order.side,
                order.price,
                native_size,
            ));
        }
    }
    let mut sends: Vec<String> = Vec::new();
    for entry in book.extra_entries.iter().flatten() {
        if entry.side != entry_side || entry.close_only || entry.native_size == 0.0 || entry.filled
        {
            continue;
        }
        if entry.market_filled && entry.trigger.is_none() {
            continue;
        }
        // an amend layer is its order's: named once with it, or not at all while its cancel is in flight
        let reservation = book.reservation_of.as_ref().and_then(|of| of(entry));
        let order_id = entry.id.clone().or_else(|| {
            reservation
                .as_ref()
                .and_then(|reservation| reservation.order_id.clone())
        });
        if let Some(id) = &order_id
            && (cancelling.contains(&id.as_str())
                || named
                    .iter()
                    .any(|other| other.order_id.as_ref() == Some(id)))
        {
            continue;
        }
        if let Some(reservation) = &reservation {
            if sends.contains(&reservation.send_id) {
                continue;
            }
            sends.push(reservation.send_id.clone());
        }
        named.push(named_at(
            order_id,
            entry.side,
            entry.trigger.unwrap_or(entry.price),
            entry.native_size,
        ));
    }
    named
}

/// TS: minimalCancel. `found` less every entry the others make unnecessary.
pub(crate) fn minimal_cancel(
    found: &[Rc<BeyondCause>],
    already: &[EntrySource],
    ok: &dyn Fn(&[EntrySource]) -> bool,
) -> Vec<Rc<BeyondCause>> {
    let mut kept = found.to_vec();
    if kept.len() > MAX_TRIMMED_CANCELS {
        return kept;
    }
    for i in (0..kept.len()).rev() {
        // `new Set([...already, ...others])`: insertion order, membership by identity
        let mut excluded: EntrySet = Vec::new();
        let others = kept
            .iter()
            .enumerate()
            .filter(|(j, _)| *j != i)
            .map(|(_, cause)| &cause.source);
        for source in already.iter().chain(others) {
            if !excluded.contains(source) {
                excluded.push(source.clone());
            }
        }
        if ok(&excluded) {
            kept.remove(i);
        }
    }
    kept
}

/// TS: entriesToClear. The entries to cancel, beside `already`, so nothing fills past the last stop.
/// TS default: `already` empty.
pub(crate) fn entries_to_clear(
    walk: ExcludedWalk<'_>,
    already: &[EntrySource],
) -> Option<Vec<Rc<BeyondCause>>> {
    let mut excluded: EntrySet = Vec::new();
    for source in already {
        if !excluded.contains(source) {
            excluded.push(source.clone());
        }
    }
    let mut found: Vec<Rc<BeyondCause>> = Vec::new();
    loop {
        let model = walk(&excluded);
        if model.unknown.is_some() {
            return None;
        }
        if covers_every_entry(&model) {
            break;
        }
        let fresh: Vec<Rc<BeyondCause>> = model
            .beyond_causes
            .iter()
            .flatten()
            .filter(|cause| !excluded.contains(&cause.source))
            .cloned()
            .collect();
        if fresh.is_empty() {
            return None;
        }
        for cause in fresh {
            if !excluded.contains(&cause.source) {
                excluded.push(cause.source.clone());
            }
            found.push(cause);
        }
    }
    Some(minimal_cancel(&found, already, &|excluded| {
        let model = walk(excluded);
        model.unknown.is_none() && covers_every_entry(&model)
    }))
}

/// TS: mayRest. A working entry the trader can cancel before it fills.
pub(crate) fn may_rest(book: &Book, cause: &BeyondCause) -> bool {
    match &cause.source {
        EntrySource::Entry(source) => {
            let extra = book
                .extra_entries
                .iter()
                .flatten()
                .find(|entry| Rc::ptr_eq(entry, source));
            // an entry the book does not hold reads as a row with no `type`, never a market one
            extra.is_none_or(|extra| {
                !extra.filled && !(extra.market_filled && extra.trigger.is_none())
            })
        }
        EntrySource::Order(order) => order.order_type != crate::types::OrderType::Market,
    }
}

/// TS: cancelledWith. What cancelling `sources` takes: each with every reserved entry sharing its id.
pub(crate) fn cancelled_with(
    entries: Option<&[Rc<WorkingEntry>]>,
    sources: &[EntrySource],
) -> EntrySet {
    let entries = entries.unwrap_or(&[]);
    let has = |entry: &Rc<WorkingEntry>| {
        sources
            .iter()
            .any(|source| matches!(source, EntrySource::Entry(e) if Rc::ptr_eq(e, entry)))
    };
    let ids: Vec<&String> = entries
        .iter()
        .filter(|entry| has(entry))
        .filter_map(|entry| entry.id.as_ref())
        .collect();
    if ids.is_empty() {
        return sources.to_vec();
    }
    let mut taken: EntrySet = Vec::new();
    let layers = entries
        .iter()
        .filter(|entry| entry.id.as_ref().is_some_and(|id| ids.contains(&id)))
        .map(|entry| EntrySource::Entry(entry.clone()));
    for source in sources.iter().cloned().chain(layers) {
        if !taken.contains(&source) {
            taken.push(source);
        }
    }
    taken
}

/// TS: withoutEntries. The book with `cancelled` cancelled, each with its order's other layers.
pub(crate) fn without_entries(book: &Book, cancelled: &[Rc<BeyondCause>]) -> Book {
    let mut causes: EntrySet = Vec::new();
    for cause in cancelled {
        if !causes.contains(&cause.source) {
            causes.push(cause.source.clone());
        }
    }
    let sources = cancelled_with(book.extra_entries.as_deref(), &causes);
    let mut without = book.clone();
    without.orders = book
        .orders
        .iter()
        .filter(|order| !sources.contains(&EntrySource::Order((*order).clone())))
        .cloned()
        .collect();
    without.extra_entries = book.extra_entries.as_ref().map(|entries| {
        entries
            .iter()
            .filter(|entry| !sources.contains(&EntrySource::Entry((*entry).clone())))
            .cloned()
            .collect()
    });
    without
}

/// TS: withoutCancelledRemainders. A cancel removes resting remainders, never fills or market sends.
pub(crate) fn without_cancelled_remainders(book: &Book, entries: &[Rc<BeyondCause>]) -> Book {
    let cancelled = without_entries(book, entries);
    let mut kept = cancelled.clone();
    kept.orders = book
        .orders
        .iter()
        .filter(|order| {
            cancelled.orders.iter().any(|left| Rc::ptr_eq(left, order))
                || book
                    .worst_fill_of
                    .as_ref()
                    .is_some_and(|worst_fill_of| worst_fill_of(order).is_some())
        })
        .cloned()
        .collect();
    kept.extra_entries = book.extra_entries.as_ref().map(|extra| {
        extra
            .iter()
            .filter(|entry| {
                cancelled
                    .extra_entries
                    .iter()
                    .flatten()
                    .any(|left| Rc::ptr_eq(left, entry))
                    || entry.worst_fill.is_some()
                    || entry.filled
                    || (entry.market_filled && entry.trigger.is_none())
            })
            .cloned()
            .collect()
    });
    kept
}

/// TS: cancellableNow. Whether cancelling its order now removes a named resting entry.
pub(crate) fn cancellable_now<'a>(
    book: &'a Book,
    side: PositionSide,
) -> Box<dyn Fn(&UnknownBracketEntry) -> bool + 'a> {
    let order_ids: Vec<String> = cancellable_entries(book, side)
        .into_iter()
        .filter_map(|entry| entry.order_id)
        .collect();
    Box::new(move |entry: &UnknownBracketEntry| {
        let Some(order_id) = &entry.order_id else {
            return false;
        };
        order_ids.contains(order_id)
            && !book.extra_entries.iter().flatten().any(|extra| {
                let extra_id = extra.id.clone().or_else(|| {
                    book.reservation_of
                        .as_ref()
                        .and_then(|of| of(extra))
                        .and_then(|reservation| reservation.order_id)
                });
                extra.market_filled
                    && extra.trigger.is_none()
                    && extra_id.as_ref() == Some(order_id)
                    && extra.price == entry.price
                    && extra.native_size == entry.native_size
            })
    })
}

/// TS: sameEntry. The same working entry in another read of the book.
pub(crate) fn same_entry(a: &UnknownBracketEntry, b: &UnknownBracketEntry) -> bool {
    if a.order_id.is_some() || b.order_id.is_some() {
        a.order_id == b.order_id
    } else {
        a.side == b.side
            && a.price == b.price
            && a.native_size == b.native_size
            && a.filled == b.filled
    }
}

/// TS: strandedEntriesText. TS default: `cancel` true.
pub(crate) fn stranded_entries_text(
    entries: Option<&[UnknownBracketEntry]>,
    covering: Option<f64>,
    cancel: bool,
) -> String {
    use super::decide::{describe_entry, listed, refusal_base_text};
    use crate::types::Refusal;
    let base = refusal_base_text(Refusal::BeyondLastStop);
    let entries = entries.unwrap_or(&[]);
    if entries.is_empty() {
        return match covering {
            None => base.to_string(),
            Some(covering) => format!(
                "{base} The nearest stop that keeps every entry covered is {}.",
                js_number_string(covering)
            ),
        };
    }
    let pronoun = |count: usize| if count == 1 { "it" } else { "them" };
    let resting: Vec<String> = entries
        .iter()
        .filter(|entry| !entry.filled)
        .map(describe_entry)
        .collect();
    let fills: Vec<String> = entries
        .iter()
        .filter(|entry| entry.filled)
        .map(describe_entry)
        .collect();
    let mut parts: Vec<String> = Vec::new();
    if !resting.is_empty() {
        parts.push(format!(
            "The resting {} {} would fill after the stops close the trade, with no stop loss to close {}.{}",
            if resting.len() == 1 { "entry" } else { "entries" },
            listed(&resting),
            pronoun(resting.len()),
            if cancel {
                format!(" Cancel {} first.", pronoun(resting.len()))
            } else {
                String::new()
            }
        ));
    }
    if !fills.is_empty() {
        parts.push(format!(
            "The {} {}, not in the position yet, may open after the stops close the trade, with no stop loss to close {}. Retry when the position updates.",
            if fills.len() == 1 { "fill" } else { "fills" },
            listed(&fills),
            pronoun(fills.len())
        ));
    }
    if let Some(covering) = covering {
        parts.push(format!(
            "The nearest stop that keeps {} covered is {}.",
            pronoun(entries.len()),
            js_number_string(covering)
        ));
    }
    parts.join(" ")
}

/// TS: surelyBeyond.
pub(crate) fn surely_beyond(model: &TradeModel) -> Vec<Rc<BeyondCause>> {
    if model.venue_floor != f64::INFINITY {
        return Vec::new();
    }
    model
        .beyond_by_view
        .iter()
        .flatten()
        .filter(|(view, _)| !view.ends_with("wholePosition"))
        .flat_map(|(_, causes)| causes.iter().cloned())
        .collect()
}

/// TS: walkAlone. Lazy, as TS's generator is. TS default: `keep` takes every cause.
pub(crate) fn walk_alone<'a>(
    model: &'a TradeModel,
    walk: ExcludedWalk<'a>,
    keep: Option<&'a dyn Fn(&BeyondCause) -> bool>,
) -> Box<dyn Iterator<Item = AloneWalk> + 'a> {
    let resting = model.resting.as_deref().unwrap_or(&[]);
    Box::new(
        resting
            .iter()
            .filter(move |cause| keep.is_none_or(|keep| keep(cause)))
            .map(move |cause| {
                let mut excluded: EntrySet = Vec::new();
                for other in resting {
                    if !Rc::ptr_eq(other, cause) && !excluded.contains(&other.source) {
                        excluded.push(other.source.clone());
                    }
                }
                AloneWalk {
                    cause: cause.clone(),
                    model: walk(&excluded),
                }
            }),
    )
}

/// TS: foundBeyond (by `source` identity).
pub(crate) fn found_beyond(causes: Option<&[Rc<BeyondCause>]>, cause: &BeyondCause) -> bool {
    causes
        .unwrap_or(&[])
        .iter()
        .any(|found| found.source == cause.source)
}

/// TS: strandedAlone.
pub(crate) fn stranded_alone(alone: &[AloneWalk]) -> Vec<Rc<BeyondCause>> {
    alone
        .iter()
        .filter(|walk| found_beyond(Some(&surely_beyond(&walk.model)), &walk.cause))
        .map(|walk| walk.cause.clone())
        .collect()
}

/// TS: newlyBeyond. TS defaults: `same` by `source` identity, `firstOnly` false.
pub(crate) fn newly_beyond(
    was: &TradeModel,
    now: &TradeModel,
    already: &[Rc<BeyondCause>],
    same: Option<SameCause<'_>>,
    alone: Option<AloneWalks<'_>>,
    first_only: bool,
) -> Vec<Rc<BeyondCause>> {
    let by_source = |a: &BeyondCause, b: &BeyondCause| a.source == b.source;
    let same: SameCause<'_> = same.unwrap_or(&by_source);
    let mut found: Vec<Rc<BeyondCause>> = Vec::new();
    if let Some(AloneWalks {
        was: alone_was,
        now: alone_now,
    }) = alone
    {
        for AloneWalk { cause, model } in alone_now {
            if already.iter().any(|old| same(old, &cause)) {
                continue;
            }
            let old = alone_was.iter().find(|walk| same(&walk.cause, &cause));
            let fresh = model.unknown.is_some()
                || old.is_some_and(|old| old.model.unknown.is_some())
                || model.beyond_by_view.iter().flatten().any(|(view, causes)| {
                    found_beyond(Some(causes), &cause)
                        && !old.is_some_and(|old| {
                            !old.model.flat_dropped_stops
                                && found_beyond(view_of(&old.model, view), &old.cause)
                        })
                });
            if fresh {
                found.push(cause);
            }
            if first_only && !found.is_empty() {
                return found;
            }
        }
    }
    for (view, causes) in now.beyond_by_view.iter().flatten() {
        // the whole-position view may over-read an entry as beyond; that never credits it as stranded already (round 3b)
        let credited = !view.ends_with("wholePosition") && !was.flat_dropped_stops;
        let was_view = if credited {
            view_of(was, view).unwrap_or(&[])
        } else {
            &[]
        };
        for cause in causes {
            if !already.iter().chain(was_view).any(|old| same(old, cause))
                && !found.iter().any(|seen| seen.source == cause.source)
            {
                found.push(cause.clone());
            }
        }
    }
    found
}

/// `model.beyondByView?.[view]`.
fn view_of<'a>(model: &'a TradeModel, view: &str) -> Option<&'a [Rc<BeyondCause>]> {
    model
        .beyond_by_view
        .as_ref()?
        .iter()
        .find(|(name, _)| name == view)
        .map(|(_, causes)| causes.as_slice())
}

/// `[...new Set([...values, value])]`: first occurrences, SameValueZero.
fn with_number(values: &[f64], value: f64) -> Vec<f64> {
    let mut kept: Vec<f64> = Vec::new();
    for value in values.iter().copied().chain([value]) {
        let seen = kept
            .iter()
            .any(|other| *other == value || (other.is_nan() && value.is_nan()));
        if !seen {
            kept.push(value);
        }
    }
    kept
}

/// TS: entryStopRefuser, uncurried (`entryStopRefuser(edit)(reason, why)`).
pub(crate) fn entry_stop_refuser(
    edit: &EntryStopAmend,
    reason: StopEditRefusal,
    why: &Message,
) -> StopEditDecision {
    let farther = valid_price(edit.from_stop);
    let (action, message) = if farther {
        (
            EntryStopAction::MoveFarther,
            format!(
                "Entry's stop loss not moved farther. {} {STOP_CLOSER_STILL_WORKS}",
                why.message
            ),
        )
    } else {
        (
            EntryStopAction::Add,
            format!("Entry's stop loss not added. {}", why.message),
        )
    };
    entry_stop_refused(reason, action, why, message)
}

fn entry_stop_refused(
    reason: StopEditRefusal,
    action: EntryStopAction,
    why: &Message,
    message: String,
) -> StopEditDecision {
    StopEditDecision::Refuse(StopEditRefuse {
        reason,
        max_loss_price: None,
        message,
        warning: None,
        message_info: Some(MessageInfo::EntryStopRefused(EntryStopRefusedParams {
            action,
            why: Box::new(why.message_info.clone()),
        })),
        unknown_bracket_entries: None,
    })
}

/// TS: refuseEntryStopMove. An entry's stop moved closer, refused.
pub(crate) fn refuse_entry_stop_move(reason: StopEditRefusal, why: &Message) -> StopEditDecision {
    entry_stop_refused(
        reason,
        EntryStopAction::Move,
        why,
        format!("Entry's stop loss not moved. {}", why.message),
    )
}

fn allow() -> StopEditDecision {
    StopEditDecision::Allow(StopEditAllow::default())
}

fn excluding(excluded: &[EntrySource]) -> ModelOptions {
    ModelOptions {
        exclude_entries: Some(excluded.to_vec()),
        ..ModelOptions::default()
    }
}

/// The order a working entry belongs to: its own id, or its reservation's.
fn entry_order_id(book: &Book, entry: &Rc<WorkingEntry>) -> Option<String> {
    entry.id.clone().or_else(|| {
        book.reservation_of
            .as_ref()
            .and_then(|reservation_of| reservation_of(entry))
            .and_then(|reservation| reservation.order_id)
    })
}

/// Maps a projected row back to the row it was copied from.
type OriginalOf = Rc<dyn Fn(&Rc<Order>) -> Rc<Order>>;

/// The `toStop === null` arm of `decideEntryStopAmendStrict`: a removal always refuses.
fn refuse_entry_stop_removal(
    before: &Book,
    side: PositionSide,
    edit: &EntryStopAmend,
) -> StopEditDecision {
    let long = side == PositionSide::Long;
    let entry_side = entry_side_of(side);
    let tick = before.ctx.market.precision.price;
    let nearer = match edit.from_stop {
        Some(from) if valid_price(Some(from)) && valid_price(Some(tick)) => {
            first_tick_past(from, tick, !long)
        }
        _ => f64::NAN,
    };
    let rows: Vec<Rc<Order>> = before
        .orders
        .iter()
        .filter(|order| {
            is_working_opening_order(order, entry_side, before.leg_of.as_ref())
                && match &edit.order_id {
                    Some(order_id) => &order.id == order_id,
                    None => {
                        let bracket = before
                            .bracket_stop_of
                            .as_ref()
                            .and_then(|bracket_stop_of| bracket_stop_of(order))
                            .flatten();
                        farther_of(
                            side,
                            valid_or_undefined(order.stop_loss),
                            valid_or_undefined(bracket),
                        ) == edit.from_stop
                    }
                }
        })
        .cloned()
        .collect();
    let extras: Vec<Rc<WorkingEntry>> = before
        .extra_entries
        .iter()
        .flatten()
        .filter(|entry| {
            entry.side == entry_side
                && !entry.filled
                && !entry.close_only
                && !(entry.market_filled && entry.trigger.is_none())
                && match &edit.order_id {
                    Some(order_id) => entry_order_id(before, entry).as_ref() == Some(order_id),
                    None => match (entry.stop, edit.from_stop) {
                        (None, None) => true,
                        (Some(Some(stop)), Some(from)) => stop == from,
                        _ => false,
                    },
                }
        })
        .cloned()
        .collect();
    let mut originals: Vec<(Rc<Order>, Rc<Order>)> = Vec::new();
    let orders: Vec<Rc<Order>> = before
        .orders
        .iter()
        .map(|order| {
            if !rows.iter().any(|row| Rc::ptr_eq(row, order)) {
                return order.clone();
            }
            let changed = Rc::new(Order {
                stop_loss: Some(nearer),
                ..(**order).clone()
            });
            originals.push((changed.clone(), order.clone()));
            changed
        })
        .collect();
    let mut original_extras: Vec<(Rc<WorkingEntry>, Rc<WorkingEntry>)> = Vec::new();
    let extra_entries = before.extra_entries.as_ref().map(|entries| {
        entries
            .iter()
            .map(|entry| {
                if !extras.iter().any(|extra| Rc::ptr_eq(extra, entry)) {
                    return entry.clone();
                }
                let changed = Rc::new(WorkingEntry {
                    stop: Some(Some(nearer)),
                    ..(**entry).clone()
                });
                original_extras.push((changed.clone(), entry.clone()));
                changed
            })
            .collect()
    });
    let originals = Rc::new(originals);
    let original_extras = Rc::new(original_extras);
    let original: OriginalOf = {
        let originals = originals.clone();
        Rc::new(move |order: &Rc<Order>| {
            originals
                .iter()
                .find(|(changed, _)| Rc::ptr_eq(changed, order))
                .map_or_else(|| order.clone(), |(_, original)| original.clone())
        })
    };
    let mut projected = before.clone();
    projected.orders = orders;
    projected.extra_entries = extra_entries;
    {
        let (native, original) = (before.native_remaining.clone(), original.clone());
        projected.native_remaining = Rc::new(move |order: &Rc<Order>| native(&original(order)));
    }
    {
        let (hook, original, originals) = (
            before.bracket_stop_of.clone(),
            original.clone(),
            originals.clone(),
        );
        projected.bracket_stop_of = Some(Rc::new(move |order: &Rc<Order>| {
            if originals
                .iter()
                .any(|(changed, _)| Rc::ptr_eq(changed, order))
            {
                Some(Some(nearer))
            } else {
                hook.as_ref().and_then(|hook| hook(&original(order)))
            }
        }));
    }
    {
        let (hook, original) = (before.known_stops_of.clone(), original.clone());
        projected.known_stops_of = Some(Rc::new(move |order: &Rc<Order>| {
            hook.as_ref().and_then(|hook| hook(&original(order)))
        }));
    }
    {
        let (hook, original) = (before.bracket_unread_of.clone(), original.clone());
        projected.bracket_unread_of = Some(Rc::new(move |order: &Rc<Order>| {
            hook.as_ref().is_some_and(|hook| hook(&original(order)))
        }));
    }
    {
        let (hook, original) = (before.worst_fill_of.clone(), original.clone());
        projected.worst_fill_of = Some(Rc::new(move |order: &Rc<Order>| {
            hook.as_ref().and_then(|hook| hook(&original(order)))
        }));
    }
    {
        let (hook, original) = (before.entry_stop_replacement_of.clone(), original.clone());
        projected.entry_stop_replacement_of = Some(Rc::new(move |order: &Rc<Order>| {
            hook.as_ref().and_then(|hook| hook(&original(order)))
        }));
    }
    {
        let (hook, original) = (before.leg_of.clone(), original.clone());
        projected.leg_of = Some(Rc::new(move |order: &Rc<Order>| {
            hook.as_ref().and_then(|hook| hook(&original(order)))
        }));
    }
    {
        let hook = before.reservation_of.clone();
        projected.reservation_of = Some(Rc::new(move |entry: &Rc<WorkingEntry>| {
            let entry = original_extras
                .iter()
                .find(|(changed, _)| Rc::ptr_eq(changed, entry))
                .map_or_else(|| entry.clone(), |(_, original)| original.clone());
            hook.as_ref().and_then(|hook| hook(&entry))
        }));
    }
    let past = |price: f64| if long { nearer < price } else { nearer > price };
    let count = rows.len() + extras.len();
    let closer_works = (if edit.order_id.is_some() {
        count > 0
    } else {
        count == 1
    }) && valid_price(Some(nearer))
        && rows.iter().all(|order| past(fill_price_of(order, side)))
        && extras.iter().all(|entry| past(entry.price))
        && matches!(
            decide_entry_stop_amend(
                before,
                &projected,
                side,
                &EntryStopAmend {
                    to_stop: Some(nearer),
                    ..edit.clone()
                },
            ),
            StopEditDecision::Allow(_)
        );
    StopEditDecision::Refuse(StopEditRefuse {
        reason: StopEditRefusal::RemovesEntryStop,
        max_loss_price: None,
        message: format!(
            "Entry's stop loss not removed. Without a stop of its own the entry could fill after the position closes, with no stop to close it. {}",
            if closer_works {
                "Move it closer."
            } else {
                "Cancel the entry instead."
            }
        ),
        warning: None,
        message_info: Some(MessageInfo::CheckedAdvice(CheckedAdviceParams::default())),
        unknown_bracket_entries: None,
    })
}

/// TS: decideEntryStopAmendStrict. R5 for an amend that moves or removes a resting entry's stop.
#[allow(clippy::neg_cmp_op_on_partial_ord)] // JS `!(a <= b)`: NaN reads as over
pub(crate) fn decide_entry_stop_amend_strict(
    before: &Book,
    after: &Book,
    side: PositionSide,
    edit: &EntryStopAmend,
) -> StopEditDecision {
    let AccountPolicy::Enforced(policy) = &after.policy else {
        return allow();
    };
    if not_enforced_market(&after.ctx.market) {
        return allow();
    }
    let long = side == PositionSide::Long;
    let Some(to_stop) = edit.to_stop else {
        return refuse_entry_stop_removal(before, side, edit);
    };
    let closer = match edit.from_stop {
        Some(from) if valid_price(Some(from)) && valid_price(Some(to_stop)) => {
            if long {
                to_stop >= from
            } else {
                to_stop <= from
            }
        }
        _ => false,
    };
    let refuse_entry_stop = |reason: StopEditRefusal, why: &Message| {
        if closer {
            refuse_entry_stop_move(reason, why)
        } else {
            entry_stop_refuser(edit, reason, why)
        }
    };
    // a missing record stays missing: an unread entry beside it still refuses rather than price at the new stop
    let recorded = per_side(Some(&after.farthest_brackets), side);
    let folded = if valid_price(recorded) && valid_price(Some(to_stop)) {
        farther_of(side, recorded, Some(to_stop))
    } else {
        recorded
    };
    let mut after_folded = after.clone();
    if folded != recorded {
        match side {
            PositionSide::Long => after_folded.farthest_brackets.long = folded,
            PositionSide::Short => after_folded.farthest_brackets.short = folded,
        }
    }
    let mut read: Vec<(TradeModel, SidePosition)> = Vec::new();
    for book in [before, &after_folded] {
        if !book.positions_loaded {
            return refuse_entry_stop(
                StopEditRefusal::UnknownSize,
                &refusal_message(Refusal::PositionsNotLoaded, None, false),
            );
        }
        if !valid_price(book.reference_price) || !conversion_ready(&book.ctx) {
            return refuse_entry_stop(
                StopEditRefusal::NoPrice,
                &refusal_message(Refusal::NoPrice, None, false),
            );
        }
        if !costs_ready(&book.ctx, policy) {
            return refuse_entry_stop(
                StopEditRefusal::InvalidFeeOrBuffer,
                &refusal_message(Refusal::InvalidFeeOrBuffer, None, false),
            );
        }
        let Some(position) = side_position(book, side) else {
            return refuse_entry_stop(
                StopEditRefusal::UnknownSize,
                &refusal_message(Refusal::UnknownSize, None, false),
            );
        };
        let model = model_trade(book, side, policy, &position, &ModelOptions::default());
        if let Some(unknown) = model.unknown {
            let entries = model.unknown_bracket_entries.as_deref();
            return with_entries(
                refuse_entry_stop(
                    unknown.into(),
                    &refusal_message(unknown.into(), entries, false),
                ),
                entries,
            );
        }
        read.push((model, position));
    }
    let [(was, position_was), (now, position_now)] = &read[..] else {
        return allow();
    };
    if closer {
        // Nearer never loses more: a closer bracket exits at the market, earlier; only stranding is judged
        if covers_every_entry(now) {
            return allow();
        }
        // entries the old stop left beyond on their own are set aside, found again in `after` (review A B2, B1 round 3)
        let walk_was = |excluded: &[EntrySource]| {
            model_trade(before, side, policy, position_was, &excluding(excluded))
        };
        let alone_was: Vec<AloneWalk> = walk_alone(was, &walk_was, None).collect();
        let already = stranded_alone(&alone_was);
        let same = |a: &BeyondCause, b: &BeyondCause| same_entry(&a.named, &b.named);
        let mut stranded: EntrySet = Vec::new();
        for cause in now.resting.iter().flatten() {
            if already.iter().any(|old| same(old, cause)) && !stranded.contains(&cause.source) {
                stranded.push(cause.source.clone());
            }
        }
        let walk_now = |excluded: &[EntrySource]| {
            model_trade(
                &after_folded,
                side,
                policy,
                position_now,
                &excluding(excluded),
            )
        };
        let rest = walk_now(&stranded);
        // Flat, TEAL-540 may strand unread entries and leave the walk unbounded: a stopless heard fill waits
        let unproven = already
            .iter()
            .any(|cause| cause.stop.is_none() && !cause.filled);
        let waiting: Vec<Rc<BeyondCause>> = if position_was.native_size <= 0.0 && unproven {
            now.resting
                .iter()
                .flatten()
                .filter(|cause| cause.filled && !valid_price(cause.stop.flatten()))
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        let newly = newly_beyond(
            was,
            now,
            &already,
            Some(&same),
            Some(AloneWalks {
                was: &alone_was,
                now: walk_alone(now, &walk_now, None),
            }),
            false,
        );
        let mut fresh: Vec<Rc<BeyondCause>> = Vec::new();
        for cause in newly.into_iter().chain(waiting) {
            if !fresh.iter().any(|other| other.source == cause.source) {
                fresh.push(cause);
            }
        }
        if fresh.is_empty() && rest.unknown.is_none() && covers_every_entry(&rest) {
            return allow();
        }
        let cleared = entries_to_clear(&walk_now, &stranded).unwrap_or_default();
        let entries: Vec<UnknownBracketEntry> = fresh
            .iter()
            .cloned()
            .chain(
                cleared
                    .into_iter()
                    .filter(|cause| !fresh.iter().any(|seen| seen.source == cause.source)),
            )
            .map(|cause| (*cause.named).clone())
            .collect();
        let why = risk_message(
            MessageInfo::EntryStopEntriesStranded(EntriesParams {
                entries: entries.clone(),
            }),
            stranded_entries_text(Some(&entries), None, true),
        );
        let decision = refuse_entry_stop_move(StopEditRefusal::BeyondLastStop, &why);
        return match decision {
            StopEditDecision::Refuse(refuse) if !entries.is_empty() => {
                StopEditDecision::Refuse(StopEditRefuse {
                    unknown_bracket_entries: Some(entries),
                    ..refuse
                })
            }
            decision => decision,
        };
    }
    // the book may count more than the venue holds (an unknown bracket at the record): only the max loss bounds it
    if now.committed_loss <= now.max_loss + LOSS_EPSILON {
        return allow();
    }
    // over only where the budget reads the book before over too (TEAL-525); the book after stays strict
    if !(was.committed_loss <= was.max_loss + LOSS_EPSILON)
        && listed_committed_loss(before, side, policy, position_was, was, None)
            > was.max_loss + LOSS_EPSILON
    {
        return refuse_entry_stop(
            StopEditRefusal::OverRisked,
            &refusal_message(Refusal::OverRisked, None, false),
        );
    }
    refuse_entry_stop(
        StopEditRefusal::ExceedsMaxLoss,
        &risk_message(
            MessageInfo::EntryStopExceedsMaxLoss(EmptyParams {}),
            "That price risks more than the max loss.".to_string(),
        ),
    )
}

/// TS: projectEntryStopReplacement. The book after a confirmed replacement (fresh `Rc`s for
/// projected entries; the hooks map them back to the originals).
#[allow(clippy::neg_cmp_op_on_partial_ord)] // JS `!(x > 0)`: NaN reads as not positive
pub(crate) fn project_entry_stop_replacement(
    before: &Book,
    book: &Book,
    side: PositionSide,
    edit: &EntryStopAmend,
) -> Option<Book> {
    let order_id = edit.order_id.as_ref()?;
    let to_stop = edit.to_stop.filter(|stop| valid_price(Some(*stop)))?;
    let row = book
        .orders
        .iter()
        .find(|order| {
            &order.id == order_id
                && is_working_opening_order(order, entry_side_of(side), book.leg_of.as_ref())
        })?
        .clone();
    if !((book.native_remaining)(&row) > 0.0) {
        return None;
    }
    let replacement = book
        .entry_stop_replacement_of
        .as_ref()
        .and_then(|replacement_of| replacement_of(&row));
    if !replacement.is_some_and(|replacement| {
        replacement.scope == EntryStopReplacementScope::Order && replacement.replaces_previous
    }) {
        return None;
    }
    let record = per_side(Some(&before.farthest_brackets), side);
    if valid_price(record) && farther_of(side, record, Some(to_stop)) != record {
        return None;
    }
    let stop = move |old: Option<f64>| {
        farther_of(side, valid_or_undefined(old), Some(to_stop)).unwrap_or(f64::NAN)
    };
    let mut originals: Vec<(Rc<WorkingEntry>, Rc<WorkingEntry>)> = Vec::new();
    let extra_entries = book.extra_entries.as_ref().map(|entries| {
        entries
            .iter()
            .map(|entry| {
                let reserved = book
                    .reservation_of
                    .as_ref()
                    .and_then(|reservation_of| reservation_of(entry))
                    .and_then(|reservation| reservation.order_id);
                if reserved.as_ref() != Some(order_id) {
                    return entry.clone();
                }
                let projected = Rc::new(WorkingEntry {
                    bracket_unread: false,
                    stop: Some(Some(stop(entry.stop.flatten()))),
                    known_stops: Some(with_number(
                        entry.known_stops.as_deref().unwrap_or(&[]),
                        to_stop,
                    )),
                    ..(**entry).clone()
                });
                originals.push((projected.clone(), entry.clone()));
                projected
            })
            .collect()
    });
    let mut projected = book.clone();
    // Folding this proposal cannot supply a prior bound for unrelated unread entries.
    if !valid_price(record) {
        match side {
            PositionSide::Long => projected.farthest_brackets.long = None,
            PositionSide::Short => projected.farthest_brackets.short = None,
        }
    }
    {
        let (hook, row) = (book.bracket_stop_of.clone(), row.clone());
        projected.bracket_stop_of = Some(Rc::new(move |order: &Rc<Order>| {
            let old = hook.as_ref().and_then(|hook| hook(order));
            if Rc::ptr_eq(order, &row) {
                Some(Some(stop(old.flatten())))
            } else {
                old
            }
        }));
    }
    {
        let (hook, row) = (book.known_stops_of.clone(), row.clone());
        projected.known_stops_of = Some(Rc::new(move |order: &Rc<Order>| {
            let old = hook.as_ref().and_then(|hook| hook(order));
            if Rc::ptr_eq(order, &row) {
                Some(with_number(old.as_deref().unwrap_or(&[]), to_stop))
            } else {
                old
            }
        }));
    }
    {
        let (hook, row) = (book.bracket_unread_of.clone(), row.clone());
        projected.bracket_unread_of = Some(Rc::new(move |order: &Rc<Order>| {
            !Rc::ptr_eq(order, &row) && hook.as_ref().is_some_and(|hook| hook(order))
        }));
    }
    projected.extra_entries = extra_entries;
    {
        let hook = book.reservation_of.clone();
        projected.reservation_of = Some(Rc::new(move |entry: &Rc<WorkingEntry>| {
            let entry = originals
                .iter()
                .find(|(projected, _)| Rc::ptr_eq(projected, entry))
                .map_or_else(|| entry.clone(), |(_, original)| original.clone());
            hook.as_ref().and_then(|hook| hook(&entry))
        }));
    }
    Some(projected)
}

/// TS: decideEntryStopAmend. A newly known entry stop may clear a refusal only when its confirmed
/// book is independently bounded by the max loss.
pub fn decide_entry_stop_amend(
    before: &Book,
    after: &Book,
    side: PositionSide,
    edit: &EntryStopAmend,
) -> StopEditDecision {
    let strict = decide_entry_stop_amend_strict(before, after, side, edit);
    if matches!(strict, StopEditDecision::Allow(_)) || valid_price(edit.from_stop) {
        return strict;
    }
    let Some(projected) = project_entry_stop_replacement(before, after, side, edit) else {
        return strict;
    };
    let AccountPolicy::Enforced(policy) = &projected.policy else {
        return strict;
    };
    // the strict path's readiness refusals stand: the budget read used to apply them here
    let ready = projected.positions_loaded
        && valid_price(projected.reference_price)
        && conversion_ready(&projected.ctx)
        && costs_ready(&projected.ctx, policy);
    if !ready {
        return strict;
    }
    let Some(position) = side_position(&projected, side) else {
        return strict;
    };
    // the model alone, not the budget: the budget's warning checks entry-stop adds through this decision
    let model = model_trade(
        &projected,
        side,
        policy,
        &position,
        &ModelOptions::default(),
    );
    if model.unknown.is_none() && model.committed_loss <= model.max_loss + LOSS_EPSILON {
        allow()
    } else {
        strict
    }
}

/// TS: entryStopAdvice. Advice names a stop only after the replacement and the opening pass.
pub(crate) fn entry_stop_advice(
    book: &Book,
    side: PositionSide,
    entries: &[UnknownBracketEntry],
    candidate: &Candidate,
) -> Vec<UnknownBracketEntry> {
    let tick = book.ctx.market.precision.price;
    if book.auto_stop_loss || !valid_price(Some(tick)) {
        return entries.to_vec();
    }
    entries
        .iter()
        .map(|entry| {
            if entry.filled {
                return entry.clone();
            }
            let Some(order_id) = &entry.order_id else {
                return entry.clone();
            };
            let Some(row) = book.orders.iter().find(|order| &order.id == order_id) else {
                return entry.clone();
            };
            let to_stop = stop_tick_past_fill(fill_price_of(row, side), tick, side);
            let amend = EntryStopAmend {
                from_stop: None,
                to_stop: Some(to_stop),
                order_id: Some(order_id.clone()),
            };
            if !matches!(
                decide_entry_stop_amend(book, book, side, &amend),
                StopEditDecision::Allow(_)
            ) {
                return entry.clone();
            }
            let Some(projected) = project_entry_stop_replacement(book, book, side, &amend) else {
                return entry.clone();
            };
            match decide_with_bracket_only(&projected, candidate, GateMode::Cap, false).decision {
                Decision::Fits(_) => UnknownBracketEntry {
                    add_stop_at: Some(to_stop),
                    ..entry.clone()
                },
                _ => entry.clone(),
            }
        })
        .collect()
}
